//! The terminal given back when the process ends without a release: a
//! crash handler's async-signal-safe restore from state set aside at each
//! take ([`CrashState`]), and the panic hook's release.
//!
//! The state is written by whichever thread takes or resumes the screen and
//! read by a crash handler on whichever thread faults, so it is never
//! changed in place: each take builds a new one and publishes it whole
//! ([`SignalSafeSlot`]). A handler sees one complete state or none, without
//! a lock, and one still reading an old state finds it intact.

use std::marker::PhantomData;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Mutex, Once, PoisonError};
use std::time::Instant;

use nix::sys::termios::Termios;

use super::capture::Order;
use super::replies::wheel_restore;
use super::{HELD, LEAVE, lock_until, release};

/// What a crash handler needs to give the terminal back, without allocating
/// or locking: published while a screen is held. Its three descriptors are
/// the process's own copies, kept at the same numbers across takes and
/// never closed ([`KEPT`]), so a handler still reading an older state
/// writes to open descriptors.
pub(super) struct CrashState {
    tty: RawFd,
    termios: libc::termios,
    stdout: RawFd,
    stderr: RawFd,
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
pub(super) struct SignalSafeSlot<T> {
    value: AtomicPtr<T>,
    readers: AtomicUsize,
    owns: PhantomData<Box<T>>,
}

impl<T> SignalSafeSlot<T> {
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
            // SAFETY: from `Box::into_raw` above, swapped out once, here, and
            // loaded by no reader: one that comes now loads `new`.
            drop(unsafe { Box::from_raw(old) });
        }
    }

    /// `f` on the value published now, if any. Async-signal-safe as long as
    /// `f` is.
    pub(super) fn with<R>(&self, f: impl FnOnce(&T) -> R) -> Option<R> {
        self.readers.fetch_add(1, Ordering::SeqCst);
        // SAFETY: a published value is never written, and not freed while
        // `readers` counts this reader.
        let r = unsafe { self.value.load(Ordering::SeqCst).as_ref() }.map(f);
        self.readers.fetch_sub(1, Ordering::SeqCst);
        r
    }
}

static CRASH: SignalSafeSlot<CrashState> = SignalSafeSlot::new();

/// The crash state's three descriptors (tty, stdout, stderr), set by the
/// first take and renewed by each later one at the same numbers, so the
/// process keeps three copies however often a screen is taken.
static KEPT: Mutex<Option<[RawFd; 3]>> = Mutex::new(None);

/// Set aside what [`restore_terminal_after_crash`] needs while a screen is
/// held: copies of the terminal and of the process's real stdout and
/// stderr, the terminal's modes from before the take, and the crash note,
/// published whole.
pub(super) fn remember_for_crash(tty: RawFd, termios: &Termios, stdout: RawFd, stderr: RawFd) {
    // SAFETY: plain descriptor duplicates; -1 on failure, which the
    // handler's calls then fail on harmlessly. `dup2` onto a kept number
    // clears close-on-exec, so it is set again.
    let keep = |fd: RawFd| unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
    let renew = |at: RawFd, fd: RawFd| unsafe {
        if at < 0 || libc::dup2(fd, at) < 0 {
            return keep(fd);
        }
        libc::fcntl(at, libc::F_SETFD, libc::FD_CLOEXEC);
        at
    };
    let mut kept = KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    let fds = match *kept {
        None => [keep(tty), keep(stdout), keep(stderr)],
        Some([t, o, e]) => [renew(t, tty), renew(o, stdout), renew(e, stderr)],
    };
    *kept = Some(fds);
    let (note, note_len) = crash_note();
    CRASH.replace(Some(Box::new(CrashState {
        tty: fds[0],
        termios: termios.clone().into(),
        stdout: fds[1],
        stderr: fds[2],
        note,
        note_len,
    })));
}

/// Withdraw the crash state: the screen's terminal is given back.
pub(super) fn forget_for_crash() {
    CRASH.replace(None);
}

/// For a crash handler: give back the terminal a held screen has, so the
/// crash report reaches it and the shell is usable after. Async-signal-safe:
/// only atomics, `tcsetattr`, `write` and `dup2` on descriptors set aside
/// when the screen was taken. What was captured is not replayed.
pub fn restore_terminal_after_crash() {
    // SAFETY: descriptors that are never closed, and a termios and note
    // that live in the state.
    CRASH.with(|s| unsafe {
        libc::tcsetattr(s.tty, libc::TCSANOW, &s.termios);
        libc::write(s.tty, LEAVE.as_ptr().cast(), LEAVE.len());
        let wheel = wheel_restore();
        libc::write(s.tty, wheel.as_ptr().cast(), wheel.len());
        libc::dup2(s.stdout, 1);
        libc::dup2(s.stderr, 2);
        if s.note_len > 0 {
            libc::write(2, s.note.as_ptr().cast(), s.note_len);
        }
    });
}

pub(super) fn install_panic_hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // Only where a panic ends the process: an unwinding one may not
            // (a task's thread, a tokio task), and the build goes on. The
            // panicking thread may hold the lock, so it is tried once, not
            // waited on.
            if cfg!(panic = "abort") {
                match lock_until(&HELD, Instant::now()) {
                    Some(mut held) => {
                        let _ = release(held.take(), true, None, &mut Order::none());
                    }
                    None => restore_terminal_after_crash(),
                }
            }
            previous(info);
        }));
    });
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd;
    use std::os::unix::thread::JoinHandleExt;
    use std::sync::atomic::AtomicBool;

    use super::super::fd::tests::private_pty;
    use super::*;

    /// Taking the screen again and again keeps the same three descriptors
    /// for a crash, rather than three more each time, and the modes of the
    /// latest take.
    #[test]
    fn the_crash_descriptors_are_kept_across_takes() {
        let pty = private_pty();
        let tty = pty.slave.as_raw_fd();
        let termios = nix::sys::termios::tcgetattr(&pty.slave).unwrap();
        let mut later = termios.clone();
        later
            .local_flags
            .toggle(nix::sys::termios::LocalFlags::ECHO);
        let kept = || {
            CRASH
                .with(|s| (s.tty, s.stdout, s.stderr, s.termios.c_lflag))
                .unwrap()
        };
        remember_for_crash(tty, &termios, 1, 2);
        let (t, o, e, _) = kept();
        for _ in 0..20 {
            remember_for_crash(tty, &later, 1, 2);
        }
        let later_lflag = libc::termios::from(later).c_lflag;
        assert_eq!(kept(), (t, o, e, later_lflag));
        for fd in [t, o, e] {
            assert!(unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC != 0);
        }
        forget_for_crash();
        assert!(CRASH.with(|_| ()).is_none());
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
    static SEEN: AtomicUsize = AtomicUsize::new(0);
    static TORN: AtomicUsize = AtomicUsize::new(0);
    static READ: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn on_probe_signal(_: libc::c_int) {
        if let Some(found) = SLOT.with(whole) {
            SEEN.fetch_add(1, Ordering::SeqCst);
            if found.is_none() {
                TORN.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    /// A signal handler run on the writing thread, mid-replace, and a reader
    /// on another thread both only ever see one whole value, while the
    /// writer publishes, clears and frees values as fast as it can.
    #[test]
    fn readers_and_a_signal_mid_replace_see_one_whole_value() {
        const GENERATIONS: u64 = 20000;
        // SAFETY: a handler that only touches atomics and the slot, for a
        // signal nothing else in this process uses; the old one is put back.
        let previous = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_probe_signal as *const () as usize;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            let mut previous: libc::sigaction = std::mem::zeroed();
            assert_eq!(libc::sigaction(libc::SIGUSR1, &action, &mut previous), 0);
            previous
        };
        let written = std::sync::Arc::new(AtomicBool::new(false));
        let signalled = std::sync::Arc::new(AtomicBool::new(false));
        let writer = std::thread::spawn({
            let (written, signalled) = (written.clone(), signalled.clone());
            move || {
                // On past the minimum until both readers have seen values,
                // however the threads are scheduled, within a bound.
                let mut g = 0;
                while g < GENERATIONS
                    || (g < 10 * GENERATIONS
                        && (SEEN.load(Ordering::SeqCst) < 100 || READ.load(Ordering::SeqCst) < 100))
                {
                    g += 1;
                    SLOT.replace(Some(Box::new(Probe([g; 64]))));
                    if g % 7 == 0 {
                        SLOT.replace(None);
                    }
                }
                written.store(true, Ordering::SeqCst);
                // Alive until the last signal is sent: one sent to a thread
                // that has ended is undefined.
                while !signalled.load(Ordering::SeqCst) {
                    std::hint::spin_loop();
                }
            }
        });
        let reader = std::thread::spawn({
            let written = written.clone();
            move || {
                let mut torn = 0usize;
                while !written.load(Ordering::SeqCst) {
                    if let Some(found) = SLOT.with(whole) {
                        READ.fetch_add(1, Ordering::SeqCst);
                        torn += usize::from(found.is_none());
                    }
                }
                torn
            }
        });
        let mut sent = 0usize;
        while !written.load(Ordering::SeqCst) {
            // SAFETY: the writer is alive until `signalled` is set below.
            assert_eq!(
                unsafe { libc::pthread_kill(writer.as_pthread_t(), libc::SIGUSR1) },
                0
            );
            sent += 1;
        }
        signalled.store(true, Ordering::SeqCst);
        writer.join().unwrap();
        let read_torn = reader.join().unwrap();
        // SAFETY: the action saved above.
        unsafe { libc::sigaction(libc::SIGUSR1, &previous, std::ptr::null_mut()) };
        SLOT.replace(None);

        assert!(
            sent > 0 && SEEN.load(Ordering::SeqCst) > 0,
            "no signal saw a value"
        );
        assert!(READ.load(Ordering::SeqCst) > 0, "the reader saw no value");
        assert_eq!(TORN.load(Ordering::SeqCst), 0, "a signal saw a torn value");
        assert_eq!(read_torn, 0, "the reader saw a torn value");
    }
}
