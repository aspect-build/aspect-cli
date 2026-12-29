//! The terminal given back when the process ends without a release: a
//! crash handler's async-signal-safe restore from state set aside at each
//! take ([`CrashState`]), and the panic hook's release.
//!
//! The state is written by whichever thread takes or resumes the screen and
//! read by a crash handler on whichever thread faults, so it is never
//! changed in place: each take builds a new one and publishes it whole
//! ([`SignalSafeSlot`]). A handler sees one complete state or none, without
//! a lock, and one still reading an old state finds it intact. Each state
//! belongs to the screen that published it, by generation, and only that
//! screen's release or suspend withdraws it ([`CRASH_WRITER`]): a screen
//! released after another was taken leaves the newer one's state in place.
//! A screen moving to or from the alternate screen publishes its state
//! again ([`crash_alternate`]). Fds 1 and 2 a program's lend captured are
//! published the same way ([`LENT`]), for a crash while no screen is held,
//! as are the modes a plain run's background query changes for its wait
//! ([`ASKING`]).

use std::marker::PhantomData;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Mutex, Once, PoisonError};
use std::time::{Duration, Instant};

use nix::sys::termios::Termios;

use super::capture::Order;
use super::fd::writable;
use super::replies::wheel_restore;
use super::{HELD, LOCK_WAIT, leave, lock_until, release};

/// What a crash handler needs to give the terminal back, without allocating
/// or locking: published while a screen is held. Its three descriptors are
/// the process's own copies, kept at the same numbers across takes and
/// never closed ([`CRASH_WRITER`]), so a handler still reading an older state
/// writes to open descriptors.
#[derive(Clone)]
pub(super) struct CrashState {
    tty: RawFd,
    termios: libc::termios,
    stdout: RawFd,
    stderr: RawFd,
    /// Whether the screen is on the alternate screen, which the restore
    /// leaves; a screen drawn inline never entered it.
    alternate: bool,
    /// `output: <output.ansi>\n`, written to stderr after the restore: the
    /// screen's dump cannot be made from a signal handler.
    note: [u8; CRASH_NOTE],
    note_len: usize,
}

/// The longest crash note kept, a path's line.
const CRASH_NOTE: usize = 1024;

/// The crash note for the task's `output.ansi`, cut to fit.
fn crash_note() -> ([u8; CRASH_NOTE], usize) {
    let mut note = [0u8; CRASH_NOTE];
    let Some(path) = crate::out::output_ansi_path() else {
        return (note, 0);
    };
    let line = format!("output: {}\n", path.display());
    let n = line.len().min(CRASH_NOTE);
    note[..n].copy_from_slice(&line.as_bytes()[..n]);
    (note, n)
}

/// A value that a signal handler on any thread reads while other threads
/// replace it, with only lock-free atomics on the reading side. Each value
/// is boxed, never changed once published, and swapped in by pointer, so a
/// reader sees one whole value or none.
///
/// A replaced value is freed only when no reader is in [`Self::with`],
/// and leaked otherwise: a reader there may still be using it, and may
/// never leave (a crash handler ends the process). The readers' count and
/// the pointer are both `SeqCst`, so a writer that sees no reader after
/// its swap knows every later reader loads the new pointer. Release and
/// acquire alone would let that reader's load see the old one.
///
/// `T` is `Send + Sync` because a value made on one thread is read on
/// others and dropped by whichever thread replaces it.
pub(super) struct SignalSafeSlot<T: Send + Sync> {
    value: AtomicPtr<T>,
    readers: AtomicUsize,
    owns: PhantomData<Box<T>>,
}

impl<T: Send + Sync> SignalSafeSlot<T> {
    pub(super) const fn new() -> Self {
        Self {
            value: AtomicPtr::new(std::ptr::null_mut()),
            readers: AtomicUsize::new(0),
            owns: PhantomData,
        }
    }

    /// Publish `value` (None: nothing), and free the one it replaces when
    /// no reader can still hold it.
    pub(super) fn replace(&self, value: Option<Box<T>>) {
        let new = value.map_or(std::ptr::null_mut(), Box::into_raw);
        let old = self.value.swap(new, Ordering::SeqCst);
        if !old.is_null() && self.readers.load(Ordering::SeqCst) == 0 {
            // SAFETY: from `Box::into_raw` in some `replace`, swapped out
            // once, here, and held by no reader: one that comes now loads
            // `new` or a later value.
            drop(unsafe { Box::from_raw(old) });
        }
    }

    /// `f` on the value published now, if any. Async-signal-safe as long as
    /// `f` is.
    pub(super) fn with<R>(&self, f: impl FnOnce(&T) -> R) -> Option<R> {
        /// Counts its reader out on leaving, `f` unwinding too.
        struct Reading<'a>(&'a AtomicUsize);
        impl Drop for Reading<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        self.readers.fetch_add(1, Ordering::SeqCst);
        let _reading = Reading(&self.readers);
        // SAFETY: a published value is never written, and not freed while
        // `readers` counts this reader.
        unsafe { self.value.load(Ordering::SeqCst).as_ref() }.map(f)
    }
}

static CRASH: SignalSafeSlot<CrashState> = SignalSafeSlot::new();

/// The writers' side of [`CRASH`], which changes only under this lock.
struct CrashWriter {
    /// The crash state's three descriptors (tty, stdout, stderr), set by
    /// the first take and renewed by each later one at the same numbers, so
    /// the process keeps three copies however often a screen is taken.
    fds: Option<[RawFd; 3]>,
    /// The generation of the screen whose state is published, and a copy
    /// of that state, to publish again changed ([`crash_alternate`]).
    generation: Option<u64>,
    published: Option<CrashState>,
}

static CRASH_WRITER: Mutex<CrashWriter> = Mutex::new(CrashWriter {
    fds: None,
    generation: None,
    published: None,
});

/// Set aside what [`restore_terminal_after_crash`] needs while a screen is
/// held: copies of the terminal and of the process's real stdout and
/// stderr, the terminal's modes from before the take, whether it is on the
/// alternate screen (`alternate`), and the crash note, published whole for
/// the screen of `generation`.
pub(super) fn remember_for_crash(
    generation: u64,
    tty: RawFd,
    termios: &Termios,
    stdout: RawFd,
    stderr: RawFd,
    alternate: bool,
) {
    let mut writer = CRASH_WRITER.lock().unwrap_or_else(PoisonError::into_inner);
    let fds = match writer.fds {
        None => [keep(tty), keep(stdout), keep(stderr)],
        Some([t, o, e]) => [renew(t, tty), renew(o, stdout), renew(e, stderr)],
    };
    writer.fds = Some(fds);
    writer.generation = Some(generation);
    let (note, note_len) = crash_note();
    let state = CrashState {
        tty: fds[0],
        termios: termios.clone().into(),
        stdout: fds[1],
        stderr: fds[2],
        alternate,
        note,
        note_len,
    };
    writer.published = Some(state.clone());
    CRASH.replace(Some(Box::new(state)));
}

/// Note that the screen of `generation` moved to the alternate screen
/// (`on`) or back to the main one, for a crash's restore: its state
/// published again, changed. Nothing where another's state is published,
/// or none.
pub(super) fn crash_alternate(generation: u64, on: bool) {
    let Some(mut writer) = lock_until(&CRASH_WRITER, Instant::now() + LOCK_WAIT) else {
        return;
    };
    if writer.generation != Some(generation) {
        return;
    }
    if let Some(state) = writer.published.as_mut() {
        state.alternate = on;
        CRASH.replace(Some(Box::new(state.clone())));
    }
}

/// A copy of `fd` of the crash state's own, above the standard streams; -1
/// on failure, which a handler's calls then fail on harmlessly.
fn keep(fd: RawFd) -> RawFd {
    // SAFETY: a plain descriptor duplicate.
    unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) }
}

/// `fd` copied onto `at`, a number [`keep`] gave before, so a handler still
/// reading an older state never writes to a closed descriptor; a new copy
/// where there is none yet. `dup2` clears close-on-exec, so it is set again.
///
/// Where `dup3` takes `O_CLOEXEC` (Linux) both are one call. Elsewhere,
/// between the two, `at` is inheritable: a process another thread spawns
/// in that window (microseconds, at a take or a lend) keeps a copy of the
/// terminal open. A fresh close-on-exec copy swapped in would close that
/// window but leave the old number to close under a handler that read it,
/// or open for the life of the process at each take; macOS has no `dup3`
/// to do both at once. The copy is the terminal the child shares already.
fn renew(at: RawFd, fd: RawFd) -> RawFd {
    if at < 0 {
        return keep(fd);
    }
    // SAFETY: plain calls on descriptors the crash state owns.
    unsafe {
        // Copied and closed on exec at once, where the system can.
        #[cfg(target_os = "linux")]
        {
            if libc::dup3(fd, at, libc::O_CLOEXEC) < 0 {
                return keep(fd);
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            if libc::dup2(fd, at) < 0 {
                return keep(fd);
            }
            libc::fcntl(at, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        at
    }
}

/// Fds 1 and 2 as a lend found them ([`super::quiet_while_lent`]), for a
/// crash while a program has the terminal and no screen is held: each a
/// copy of the process's own (-1 for one the lend left as it was),
/// published whole as [`CRASH`] is.
struct LentFds([RawFd; 2]);

static LENT: SignalSafeSlot<LentFds> = SignalSafeSlot::new();

/// The terminal a plain run's background query has changed the modes of
/// for its wait ([`super::plain`]), and the modes to put back on it.
static ASKING: SignalSafeSlot<(RawFd, libc::termios)> = SignalSafeSlot::new();

/// Set aside `tty`'s modes `saved` before a plain run's background query
/// changes them, for a crash before [`forget_ask_for_crash`] to put back.
pub(super) fn remember_ask_for_crash(tty: RawFd, saved: &Termios) {
    ASKING.replace(Some(Box::new((tty, saved.clone().into()))));
}

/// The query's modes put back: nothing for a crash to restore.
pub(super) fn forget_ask_for_crash() {
    ASKING.replace(None);
}

/// The modes a plain run's background query changed, put back.
/// Async-signal-safe: a lock-free read and `tcsetattr`.
fn asked_modes_back() {
    ASKING.with(|(tty, saved)| {
        // SAFETY: a descriptor open while its state is published, and a
        // termios that lives in the state.
        unsafe { libc::tcsetattr(*tty, libc::TCSANOW, saved) };
    });
}

/// The numbers of [`LENT`]'s copies, kept across lends, as
/// [`CrashWriter::fds`] are: [`LENT`] changes only under this lock.
static LENT_WRITER: Mutex<[RawFd; 2]> = Mutex::new([-1, -1]);

/// Set aside fds 1 and 2 as a lend found them (`saved`, None for one it
/// left as it was), for a crash before the lend ends to put back.
pub(super) fn remember_lent(saved: [Option<RawFd>; 2]) {
    let mut kept = LENT_WRITER.lock().unwrap_or_else(PoisonError::into_inner);
    let mut fds = [-1; 2];
    for (i, fd) in saved.into_iter().enumerate() {
        if let Some(fd) = fd {
            kept[i] = renew(kept[i], fd);
            fds[i] = kept[i];
        }
    }
    LENT.replace(Some(Box::new(LentFds(fds))));
}

/// The lend over: a crash leaves fds 1 and 2 as they are. The lock is
/// waited on for [`LOCK_WAIT`] at most, as [`forget_for_crash`]'s is; a
/// state not withdrawn then stays, and a later crash puts back fds already
/// back.
pub(super) fn forget_lent() {
    let Some(_kept) = lock_until(&LENT_WRITER, Instant::now() + LOCK_WAIT) else {
        return;
    };
    LENT.replace(None);
}

/// Fds 1 and 2 back on what a lend found them on, where one has them
/// captured ([`remember_lent`]), so a crash's report reaches the terminal
/// rather than the capture's pipe, which no one reads after.
/// Async-signal-safe: atomics and `dup2`.
pub(super) fn lent_descriptors_back() {
    LENT.with(|l| {
        for (fd, target) in l.0.into_iter().zip([1, 2]) {
            if fd >= 0 {
                // SAFETY: a descriptor the lend's slot keeps open.
                unsafe { libc::dup2(fd, target) };
            }
        }
    });
}

/// Withdraw the crash state if the screen of `generation` published it: that
/// screen gives the terminal back. One taken since keeps its own.
///
/// The lock is waited on for [`LOCK_WAIT`] at most, so no release waits long
/// on another thread's writer. A state not withdrawn then stays, and a later
/// crash restores a terminal already restored.
pub(super) fn forget_for_crash(generation: u64) {
    let Some(mut writer) = lock_until(&CRASH_WRITER, Instant::now() + LOCK_WAIT) else {
        return;
    };
    if writer.generation == Some(generation) {
        writer.generation = None;
        writer.published = None;
        CRASH.replace(None);
    }
}

/// How long the crash path's restore waits for a descriptor to be ready for
/// a write: one that takes nothing (a terminal stopped, a pty nobody reads)
/// is skipped rather than waited on, so the restore returns.
const CRASH_WRITE_WAIT: Duration = Duration::from_millis(250);

/// Write `bytes` to `fd` if it is ready for a write within
/// [`CRASH_WRITE_WAIT`], else not at all; nothing to a descriptor that is
/// not one (-1), and no wait for nothing to write. Ready means only that
/// some bytes fit, so the write can still wait for the rest; a descriptor
/// `select` cannot watch (at or past `FD_SETSIZE`) is written to anyway,
/// and can block. Async-signal-safe: [`writable`]'s `select` (the one macOS
/// supports on terminals, where `poll` does not), the clock and the errno
/// read, and `write`.
///
/// # Safety
///
/// `fd` is an open descriptor, or negative.
unsafe fn write_if_ready(fd: RawFd, bytes: &[u8]) {
    if !bytes.is_empty() && fd >= 0 && writable(fd, CRASH_WRITE_WAIT) {
        // SAFETY: `bytes` is valid for its length.
        unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
    }
}

/// For a crash handler: give back the terminal a held screen has, so the
/// crash report reaches it and the shell is usable after: its modes, and
/// the alternate screen left only where the screen is on it; with none
/// held, the modes a plain run's background query changed put back
/// ([`asked_modes_back`]), fds 1 and 2 a lend captured put back
/// ([`lent_descriptors_back`]) and the interrupts a release left off on
/// again ([`interrupts_on_after_crash`]). Async-signal-safe: only atomics,
/// `tcsetattr`, `select`, the clock, the errno read, `write` and `dup2` on
/// descriptors set aside when the screen was taken or the terminal lent
/// (and, for the interrupts, `/dev/tty` opened and closed). What was
/// captured is not replayed. Also [`release_all`](super::release_all)'s
/// fallback when a release is stuck writing to a terminal that takes
/// nothing: each write waits a moment at most for the terminal to be ready
/// ([`write_if_ready`]), so this returns, unless a descriptor is one
/// `select` cannot watch.
pub fn restore_terminal_after_crash() {
    // SAFETY: descriptors that are never closed, and a termios and note
    // that live in the state.
    let restored = CRASH.with(|s| unsafe { restore(s) });
    if restored.is_none() {
        asked_modes_back();
        lent_descriptors_back();
        interrupts_on_after_crash();
    }
}

/// With no screen held, the terminal's interrupts on again where they were
/// left off for a take that never came ([`super::INTERRUPTS_OFF`]), as the
/// process's end otherwise puts them, so a crash does not leave the shell
/// without Ctrl+C. Async-signal-safe: an atomic load, then `open`,
/// `tcgetpgrp`, `tcgetattr`, `tcsetattr` and `close` of `/dev/tty`, from
/// the foreground only (from the background, `tcsetattr` would stop the
/// process).
fn interrupts_on_after_crash() {
    if !super::INTERRUPTS_OFF.load(Ordering::SeqCst) {
        return;
    }
    // SAFETY: plain calls on a descriptor opened here and closed here.
    unsafe {
        let fd = libc::open(c"/dev/tty".as_ptr(), libc::O_RDWR | libc::O_NOCTTY);
        if fd < 0 {
            return;
        }
        let mut modes: libc::termios = std::mem::zeroed();
        if libc::tcgetpgrp(fd) == libc::getpgrp() && libc::tcgetattr(fd, &mut modes) == 0 {
            modes.c_lflag |= libc::ISIG;
            libc::tcsetattr(fd, libc::TCSANOW, &modes);
        }
        libc::close(fd);
    }
}

/// [`restore_terminal_after_crash`] from `s`.
///
/// # Safety
///
/// `s`'s descriptors are open or -1, as the crash state keeps them.
unsafe fn restore(s: &CrashState) {
    // SAFETY: plain calls on the descriptors the caller vouches for.
    unsafe {
        libc::tcsetattr(s.tty, libc::TCSANOW, &s.termios);
        write_if_ready(s.tty, leave(s.alternate));
        write_if_ready(s.tty, wheel_restore());
        libc::dup2(s.stdout, 1);
        libc::dup2(s.stderr, 2);
        if s.note_len > 0 {
            write_if_ready(2, &s.note[..s.note_len]);
        }
    }
}

/// Release a held screen, or put back fds 1 and 2 a lend captured, when a
/// panic ends the process, before the report is written; installed at the
/// first take or lend, once.
pub(super) fn install_panic_hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // Only where a panic ends the process: an unwinding one may not
            // (a task's thread, a tokio task), and the build goes on. The
            // panicking thread may hold the lock, so it is tried once, not
            // waited on. With no screen held, fds 1 and 2 a lend captured
            // go back first, so the report reaches the terminal.
            if cfg!(panic = "abort") {
                match lock_until(&HELD, Instant::now()) {
                    Some(held) => {
                        if held.is_none() {
                            lent_descriptors_back();
                        }
                        let _ = release(held, true, None, &mut Order::none());
                    }
                    None => restore_terminal_after_crash(),
                }
            }
            previous(info);
        }));
    });
}

#[cfg(test)]
pub(super) mod tests {
    use std::os::fd::AsRawFd;
    use std::os::unix::thread::JoinHandleExt;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::thread::JoinHandle;

    use super::super::fd::tests::private_pty;
    use super::*;

    /// The tests that publish to [`CRASH`], one at a time.
    pub(in super::super) static CRASH_TESTS: Mutex<()> = Mutex::new(());

    /// The published crash state's descriptors and local modes.
    fn published() -> Option<(RawFd, RawFd, RawFd, libc::tcflag_t)> {
        CRASH.with(|s| (s.tty, s.stdout, s.stderr, s.termios.c_lflag))
    }

    /// Taking the screen again and again keeps the same three descriptors
    /// for a crash, rather than three more each time, and the modes of the
    /// latest take.
    #[test]
    fn the_crash_descriptors_are_kept_across_takes() {
        let _one = CRASH_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
        let pty = private_pty();
        let tty = pty.slave.as_raw_fd();
        let termios = nix::sys::termios::tcgetattr(&pty.slave).unwrap();
        let mut later = termios.clone();
        later
            .local_flags
            .toggle(nix::sys::termios::LocalFlags::ECHO);
        remember_for_crash(1, tty, &termios, 1, 2, true);
        let (t, o, e, _) = published().unwrap();
        for generation in 2..=21 {
            remember_for_crash(generation, tty, &later, 1, 2, true);
        }
        let later_lflag = libc::termios::from(later).c_lflag;
        assert_eq!(published(), Some((t, o, e, later_lflag)));
        for fd in [t, o, e] {
            assert!(unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC != 0);
        }
        forget_for_crash(21);
        assert_eq!(published(), None);
    }

    /// A screen released after another was taken leaves the new screen's
    /// crash state published, and the new screen's release withdraws it.
    #[test]
    fn a_release_withdraws_only_its_own_crash_state() {
        let _one = CRASH_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
        let pty = private_pty();
        let tty = pty.slave.as_raw_fd();
        let first = nix::sys::termios::tcgetattr(&pty.slave).unwrap();
        let mut second = first.clone();
        second
            .local_flags
            .toggle(nix::sys::termios::LocalFlags::ECHO);
        let second_lflag = libc::termios::from(second.clone()).c_lflag;
        remember_for_crash(101, tty, &first, 1, 2, true);
        remember_for_crash(102, tty, &second, 1, 2, true);
        forget_for_crash(101);
        assert_eq!(published().map(|p| p.3), Some(second_lflag));
        forget_for_crash(102);
        assert_eq!(published(), None);
    }

    /// Set in the child [`the_crash_restore_reaches_the_controlling_terminal`]
    /// runs, so [`crash_restore_in_a_session_of_its_own`] does its part there
    /// and nothing anywhere else.
    const CHILD_ENV: &str = "ASPECT_TEST_CRASH_RESTORE_CHILD";

    /// The child's part of [`the_crash_restore_reaches_the_controlling_terminal`]:
    /// with the pty as its controlling terminal, the crash state set aside
    /// for `/dev/tty`, as a take does, and the terminal given back.
    #[test]
    #[ignore = "run by the_crash_restore_reaches_the_controlling_terminal"]
    fn crash_restore_in_a_session_of_its_own() {
        if std::env::var_os(CHILD_ENV).is_none() {
            return;
        }
        let tty = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .unwrap();
        let termios = nix::sys::termios::tcgetattr(&tty).unwrap();
        remember_for_crash(1, tty.as_raw_fd(), &termios, 1, 2, true);
        restore_terminal_after_crash();
    }

    /// The crash path's restore writes the leave sequence to the
    /// controlling terminal opened as `/dev/tty`, as a take opens it, on
    /// which macOS's `poll` reports no readiness at all: run in a child
    /// whose controlling terminal is a pty the test reads.
    #[test]
    fn the_crash_restore_reaches_the_controlling_terminal() {
        use std::os::unix::process::CommandExt;

        let pty = private_pty();
        let slave = pty.slave.as_raw_fd();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "engine::std::term::crash::tests::crash_restore_in_a_session_of_its_own",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, "1")
            // Kept open in the child: macOS lets go of a controlling terminal
            // no descriptor holds.
            .stdin(pty.slave.try_clone().unwrap())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        // SAFETY: setsid and ioctl are async-signal-safe, as a pre-exec hook
        // needs.
        unsafe {
            child.pre_exec(move || {
                if libc::setsid() < 0 || libc::ioctl(slave, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = child.spawn().unwrap();
        drop(pty.slave);
        // Read as it comes, so a long panic never fills the pipe and stalls
        // the child.
        let mut stderr = child.stderr.take().unwrap();
        let said = std::thread::spawn(move || {
            let mut said = String::new();
            let _ = std::io::Read::read_to_string(&mut stderr, &mut said);
            said
        });
        let mut master = std::fs::File::from(pty.master);
        let mut got = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !got
            .windows(super::super::LEAVE.len())
            .any(|w| w == super::super::LEAVE)
            && Instant::now() < deadline
        {
            if !super::super::fd::pipe_readable(master.as_raw_fd(), Duration::from_millis(50)) {
                continue;
            }
            let mut buf = [0u8; 4096];
            match std::io::Read::read(&mut master, &mut buf) {
                Ok(n) if n > 0 => got.extend_from_slice(&buf[..n]),
                // The child gone and its terminal with it.
                _ => break,
            }
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let said = said.join().unwrap_or_default();
        let status = status.unwrap_or_else(|| panic!("the child did not end within 10 s: {said}"));
        assert!(status.success(), "the child failed: {status}: {said}");
        assert!(
            got.windows(super::super::LEAVE.len())
                .any(|w| w == super::super::LEAVE),
            "the leave sequence never reached the terminal: {:?}",
            String::from_utf8_lossy(&got)
        );
    }

    /// A screen moving to or from the alternate screen publishes its state
    /// again, changed; another screen's move leaves it as it is.
    #[test]
    fn a_move_to_the_main_screen_is_published_again() {
        let _one = CRASH_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
        let pty = private_pty();
        let tty = pty.slave.as_raw_fd();
        let termios = nix::sys::termios::tcgetattr(&pty.slave).unwrap();
        let alternate = || CRASH.with(|s| s.alternate);
        remember_for_crash(201, tty, &termios, 1, 2, true);
        crash_alternate(201, false);
        assert_eq!(alternate(), Some(false));
        crash_alternate(200, true);
        assert_eq!(alternate(), Some(false), "another screen's move");
        forget_for_crash(201);
        crash_alternate(201, true);
        assert_eq!(alternate(), None, "withdrawn: nothing published");
    }

    /// A crash's restore leaves the alternate screen only for a screen on
    /// it: one drawn inline never entered it, and leaving it would show
    /// whatever the terminal kept there.
    #[test]
    fn a_crash_leaves_the_alternate_screen_only_from_it() {
        use std::io::Read;
        for alternate in [false, true] {
            let pty = private_pty();
            let tty = pty.slave.as_raw_fd();
            let termios = nix::sys::termios::tcgetattr(&pty.slave).unwrap();
            let state = CrashState {
                tty,
                termios: termios.into(),
                stdout: -1,
                stderr: -1,
                alternate,
                note: [0; CRASH_NOTE],
                note_len: 0,
            };
            // SAFETY: the pty's slave, open; -1 for the standard streams,
            // which `dup2` refuses.
            unsafe { restore(&state) };
            let mut master = std::fs::File::from(pty.master);
            let mut got = vec![0u8; 4096];
            let n = master.read(&mut got).unwrap();
            let got = String::from_utf8_lossy(&got[..n]);
            assert!(got.contains("\x1b[?25h"), "{got:?}");
            assert_eq!(got.contains("\x1b[?1049l"), alternate, "{got:?}");
        }
    }

    /// What the stress test publishes: one generation in every word, so a
    /// reader that finds two saw a state torn by a write or reused after a
    /// free.
    struct Probe([u64; 64]);

    /// Whether `p` holds one generation throughout, and which.
    fn whole(p: &Probe) -> Option<u64> {
        p.0.iter().all(|&w| w == p.0[0]).then_some(p.0[0])
    }

    static SLOT: SignalSafeSlot<Probe> = SignalSafeSlot::new();
    /// How many threads besides the writer are running: it starts once both are.
    static READY: AtomicUsize = AtomicUsize::new(0);
    static SEEN: AtomicUsize = AtomicUsize::new(0);
    static SEEN_TORN: AtomicUsize = AtomicUsize::new(0);
    static READ: AtomicUsize = AtomicUsize::new(0);
    static READ_TORN: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn on_probe_signal(_: libc::c_int) {
        if let Some(found) = SLOT.with(whole) {
            SEEN.fetch_add(1, Ordering::SeqCst);
            if found.is_none() {
                SEEN_TORN.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    /// The stress test's threads and its SIGUSR1 handler, stopped, joined
    /// and put back however the test ends, a failed assertion too.
    struct Stress {
        stop: Arc<AtomicBool>,
        threads: Vec<JoinHandle<()>>,
        previous: libc::sigaction,
    }

    impl Stress {
        /// Stop the threads and join them: whether none panicked.
        fn finish(&mut self) -> bool {
            self.stop.store(true, Ordering::SeqCst);
            let mut ok = true;
            for t in self.threads.drain(..) {
                ok &= t.join().is_ok();
            }
            ok
        }
    }

    impl Drop for Stress {
        fn drop(&mut self) {
            self.finish();
            // SAFETY: the action saved when the handler was installed, put
            // back once the writer, the only thread signalled, has ended.
            unsafe { libc::sigaction(libc::SIGUSR1, &self.previous, std::ptr::null_mut()) };
        }
    }

    /// A signal handler run on the writing thread, mid-replace, and a reader
    /// on another thread both only ever see one whole value, while the
    /// writer publishes, clears and frees values as fast as it can. The
    /// writer starts once both are running and goes on until each has seen
    /// values, within a deadline, however the threads are scheduled.
    #[test]
    fn readers_and_a_signal_mid_replace_see_one_whole_value() {
        const GENERATIONS: u64 = 20000;
        const VIEWS: usize = 10;
        const DEADLINE: Duration = Duration::from_secs(5);
        // SAFETY: a handler that only touches atomics and the slot, for a
        // signal nothing else in this process uses; `Stress` puts the old
        // one back.
        let previous = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_probe_signal as *const () as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            let mut previous: libc::sigaction = std::mem::zeroed();
            assert_eq!(libc::sigaction(libc::SIGUSR1, &action, &mut previous), 0);
            previous
        };
        let mut stress = Stress {
            stop: Arc::new(AtomicBool::new(false)),
            threads: vec![],
            previous,
        };
        let stop = stress.stop.clone();
        let writer = std::thread::spawn(move || {
            while READY.load(Ordering::SeqCst) < 2 && !stop.load(Ordering::SeqCst) {
                std::hint::spin_loop();
            }
            let deadline = Instant::now() + DEADLINE;
            let mut g = 0;
            while !stop.load(Ordering::SeqCst) {
                g += 1;
                SLOT.replace(Some(Box::new(Probe([g; 64]))));
                if g % 7 == 0 {
                    SLOT.replace(None);
                }
                let viewed =
                    SEEN.load(Ordering::SeqCst) >= VIEWS && READ.load(Ordering::SeqCst) >= VIEWS;
                if (g >= GENERATIONS && viewed) || (g % 1024 == 0 && Instant::now() > deadline) {
                    break;
                }
            }
            stop.store(true, Ordering::SeqCst);
        });
        let target = writer.as_pthread_t();
        stress.threads.push(writer);
        let stop = stress.stop.clone();
        stress.threads.push(std::thread::spawn(move || {
            READY.fetch_add(1, Ordering::SeqCst);
            while !stop.load(Ordering::SeqCst) {
                if let Some(found) = SLOT.with(whole) {
                    READ.fetch_add(1, Ordering::SeqCst);
                    if found.is_none() {
                        READ_TORN.fetch_add(1, Ordering::SeqCst);
                    }
                }
                // Out of the slot most of the time, so the writer mostly
                // frees what it replaces rather than leaking it.
                std::thread::sleep(Duration::from_micros(20));
            }
        }));
        READY.fetch_add(1, Ordering::SeqCst);
        while !stress.stop.load(Ordering::SeqCst) && !stress.threads[0].is_finished() {
            // SAFETY: the writer is joined only after this loop, so its
            // thread ID stays valid; one that has ended answers ESRCH.
            let sent = unsafe { libc::pthread_kill(target, libc::SIGUSR1) };
            assert!(sent == 0 || sent == libc::ESRCH, "pthread_kill: {sent}");
        }
        assert!(stress.finish(), "a stress thread panicked");
        SLOT.replace(None);

        assert!(SEEN.load(Ordering::SeqCst) > 0, "no signal saw a value");
        assert!(READ.load(Ordering::SeqCst) > 0, "the reader saw no value");
        assert_eq!(
            SEEN_TORN.load(Ordering::SeqCst),
            0,
            "a signal saw a torn value"
        );
        assert_eq!(
            READ_TORN.load(Ordering::SeqCst),
            0,
            "the reader saw a torn value"
        );
    }
}
