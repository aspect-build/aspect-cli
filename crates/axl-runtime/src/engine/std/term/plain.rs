//! A plain run's background query: with no screen held, the terminal asked
//! its background once, for the theme, at the first theme lookup, before the
//! task runs ([`ask`]).
//!
//! The ask runs only from normal line mode (`ICANON` and `ECHO` set), so a
//! run that finds another's changed modes (another run asking at once)
//! leaves them alone, and only with no keys typed ahead, which are the
//! task's. For its wait, [`super::replies::BACKGROUND_WAIT`] at most, the
//! terminal reads keys as they come, unechoed, Ctrl+C still a signal and
//! Ctrl+\ only a key ([`Unechoed`]); its modes go back before the ask
//! returns, on every path, and the crash path puts them back meanwhile.
//!
//! A late answer is not chased: after the wait the modes go back as they
//! were, so an answer slower than the wait reaches the shell's prompt (or
//! whatever reads the terminal next) once. The caller asks only terminals
//! known to answer at once. Keys typed during the wait are dropped. On
//! Linux, line mode coming back makes a partial line typed ahead a whole one
//! (`n_tty_set_termios`), so the task or shell reads it without its newline;
//! no check in line mode sees a partial line.

use std::fs::File;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::Ordering;
use std::time::Duration;

use nix::sys::termios::{self, LocalFlags, SetArg, SpecialCharacterIndices, Termios};

use super::crash::{forget_ask_for_crash, remember_ask_for_crash};
use super::replies::{ANSWER_DUE, query_background};

/// Normal line mode, which the ask needs.
const LINE_MODE: LocalFlags = LocalFlags::ICANON.union(LocalFlags::ECHO);

/// The terminal's background asked on `tty` (`Some(true)` when dark),
/// waiting `wait` at most, as the module says: None out of line mode, with
/// keys typed ahead (counted before and again once out of line mode, which
/// counts only whole lines), when the terminal does not say in time, or on
/// any error. The modes are back as they were when it returns.
pub(super) fn ask(tty: &mut File, wait: Duration) -> Option<bool> {
    let saved = termios::tcgetattr(&*tty).ok()?;
    if !saved.local_flags.contains(LINE_MODE) || typed_ahead(tty) {
        return None;
    }
    let _unechoed = Unechoed::enter(tty, &saved)?;
    if typed_ahead(tty) {
        return None;
    }
    let (dark, _) = query_background(tty, wait);
    // The OSC 11 answer can come in time and its DA1 late. That DA1 goes to
    // the shell, so no screen's suspend later may wait for it.
    ANSWER_DUE.store(false, Ordering::SeqCst);
    dark
}

/// The terminal's modes set for the query's wait: keys read as they come,
/// unechoed, Ctrl+C still a signal and Ctrl+\ only a key. Ctrl+\ is off
/// because SIGQUIT's default action kills the process at once, with no
/// handler and no `Drop` to put the modes back. `restore` is put back when
/// dropped, unwinding too, and by the crash path until then.
struct Unechoed {
    fd: RawFd,
    restore: Termios,
}

impl Unechoed {
    /// `tty` set so, `restore` the modes to put back; None when they could
    /// not be set.
    fn enter(tty: &File, restore: &Termios) -> Option<Unechoed> {
        let mut quiet = restore.clone();
        quiet.local_flags.remove(LINE_MODE);
        quiet.control_chars[SpecialCharacterIndices::VMIN as usize] = 0;
        quiet.control_chars[SpecialCharacterIndices::VTIME as usize] = 0;
        quiet.control_chars[SpecialCharacterIndices::VQUIT as usize] = libc::_POSIX_VDISABLE as _;
        remember_ask_for_crash(tty.as_raw_fd(), restore);
        let entered = Unechoed {
            fd: tty.as_raw_fd(),
            restore: restore.clone(),
        };
        termios::tcsetattr(tty, SetArg::TCSANOW, &quiet).ok()?;
        Some(entered)
    }
}

impl Drop for Unechoed {
    fn drop(&mut self) {
        let restore: libc::termios = self.restore.clone().into();
        // SAFETY: a descriptor the caller keeps open while this lives.
        unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &restore) };
        forget_ask_for_crash();
    }
}

/// Whether `tty` has input waiting to be read (`FIONREAD`), or cannot say.
fn typed_ahead(tty: &File) -> bool {
    let mut waiting: libc::c_int = 0;
    // SAFETY: FIONREAD into an int, on a descriptor `tty` keeps open.
    unsafe { libc::ioctl(tty.as_raw_fd(), libc::FIONREAD, &mut waiting) != 0 || waiting > 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::{MutexGuard, PoisonError};
    use std::time::Instant;

    use super::super::crash::tests::CRASH_TESTS;
    use super::super::fd::tests::private_pty;
    use super::super::fd::tty_readable;

    const DARK: &[u8] = b"\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\\x1b[?62;22c";

    /// The plain tests one at a time: the crash path's slot for the ask's
    /// modes is the process's.
    fn serial() -> MutexGuard<'static, ()> {
        CRASH_TESTS.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A private pty: its master and its slave.
    fn pty() -> (File, File) {
        let pty = private_pty();
        (File::from(pty.master), File::from(pty.slave))
    }

    /// What the slave wrote to `master` (its queries and echoes) within
    /// 200ms of each read; the slave is held open meanwhile.
    fn written(master: &File) -> Vec<u8> {
        let mut got = vec![];
        let mut buf = [0u8; 64];
        while tty_readable(master.as_raw_fd(), Duration::from_millis(200)) {
            match (&*master).read(&mut buf) {
                Ok(n @ 1..) => got.extend_from_slice(&buf[..n]),
                _ => break,
            }
        }
        got
    }

    /// What `tty` has unread, read in raw mode within `wait` of each byte.
    fn unread(tty: &File, wait: Duration) -> Vec<u8> {
        let mut raw = termios::tcgetattr(tty).unwrap();
        termios::cfmakeraw(&mut raw);
        termios::tcsetattr(tty, SetArg::TCSANOW, &raw).unwrap();
        let mut got = vec![];
        let mut buf = [0u8; 64];
        while tty_readable(tty.as_raw_fd(), wait) {
            match (&*tty).read(&mut buf) {
                Ok(n @ 1..) => got.extend_from_slice(&buf[..n]),
                _ => break,
            }
        }
        got
    }

    /// The local modes, but for PENDIN, the kernel's own, which going back
    /// to line mode sets, and the Ctrl+\ character.
    fn modes(tty: &File) -> (LocalFlags, libc::cc_t) {
        let t = termios::tcgetattr(tty).unwrap();
        (
            t.local_flags - LocalFlags::PENDIN,
            t.control_chars[SpecialCharacterIndices::VQUIT as usize],
        )
    }

    /// Answered in time: dark, read unechoed with Ctrl+\ only a key, the
    /// modes as they were after, and nothing echoed.
    #[test]
    fn an_answer_in_time_is_read_unechoed_and_the_modes_put_back() {
        let _one = serial();
        let (mut master, mut tty) = pty();
        let before = modes(&tty);
        let during = tty.try_clone().unwrap();
        let answer = std::thread::spawn(move || {
            let mut asked = [0u8; 64];
            let _ = master.read(&mut asked);
            let quiet = termios::tcgetattr(&during).unwrap();
            master.write_all(DARK).unwrap();
            (master, quiet)
        });
        assert_eq!(ask(&mut tty, Duration::from_secs(5)), Some(true));
        let (master, quiet) = answer.join().unwrap();
        assert!(
            !quiet.local_flags.intersects(LINE_MODE),
            "unechoed, keys as they come"
        );
        assert_eq!(
            quiet.control_chars[SpecialCharacterIndices::VQUIT as usize],
            libc::_POSIX_VDISABLE as libc::cc_t,
            "Ctrl+\\ only a key"
        );
        assert_eq!(modes(&tty), before);
        assert_eq!(written(&master), b"", "nothing echoed");
    }

    /// A terminal that never answers: the ask gives up after its wait,
    /// with the modes as they were and nothing left in the input.
    #[test]
    fn no_answer_puts_the_modes_back_after_the_wait() {
        let _one = serial();
        let (master, mut tty) = pty();
        let before = modes(&tty);
        let started = Instant::now();
        assert_eq!(ask(&mut tty, Duration::from_millis(150)), None);
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(modes(&tty), before);
        assert!(written(&master).starts_with(b"\x1b]11;?"), "asked");
        assert_eq!(unread(&tty, Duration::from_millis(100)), b"");
    }

    /// Out of line mode, another's changed modes: nothing asked.
    #[test]
    fn nothing_is_asked_out_of_line_mode() {
        let _one = serial();
        let (master, mut tty) = pty();
        let mut t = termios::tcgetattr(&tty).unwrap();
        t.local_flags.remove(LocalFlags::ECHO);
        termios::tcsetattr(&tty, SetArg::TCSANOW, &t).unwrap();
        assert_eq!(ask(&mut tty, Duration::from_secs(5)), None);
        assert_eq!(written(&master), b"", "no query");
    }

    /// Keys typed ahead are the task's, a whole line or a partial one, which
    /// line mode does not count as waiting: nothing is asked, nothing of
    /// them read, and the modes are put back.
    #[test]
    fn keys_typed_ahead_are_left_unasked() {
        let _one = serial();
        for typed in [&b"x\n"[..], b"partial"] {
            let (mut master, mut tty) = pty();
            let before = modes(&tty);
            master.write_all(typed).unwrap();
            // The echo says the terminal has the keys.
            let mut echo = [0u8; 64];
            let _ = master.read(&mut echo);
            assert_eq!(ask(&mut tty, Duration::from_secs(5)), None);
            assert_eq!(modes(&tty), before);
            assert_eq!(
                unread(&tty, Duration::from_millis(500)),
                typed,
                "{typed:?} kept"
            );
        }
    }

    /// Linux's line mode, back after the ask, makes a partial line typed
    /// ahead a whole one, which a read in line mode then returns without
    /// its newline: a known limit of asking.
    #[cfg(target_os = "linux")]
    #[test]
    fn on_linux_a_partial_line_typed_ahead_is_read_as_a_line() {
        let _one = serial();
        let (mut master, mut tty) = pty();
        master.write_all(b"abc").unwrap();
        let mut echo = [0u8; 64];
        let _ = master.read(&mut echo);
        assert_eq!(ask(&mut tty, Duration::from_secs(5)), None);
        assert!(tty_readable(tty.as_raw_fd(), Duration::from_secs(1)));
        let mut line = [0u8; 64];
        let n = tty.read(&mut line).unwrap();
        assert_eq!(&line[..n], b"abc");
    }

    /// A crash while the ask's modes are set puts back the modes it found.
    #[test]
    fn a_crash_puts_back_the_modes_the_ask_found() {
        let _one = serial();
        let (_master, tty) = pty();
        let before = modes(&tty);
        let unechoed = Unechoed::enter(&tty, &termios::tcgetattr(&tty).unwrap()).unwrap();
        assert_ne!(modes(&tty), before);
        super::super::restore_terminal_after_crash();
        assert_eq!(modes(&tty), before);
        drop(unechoed);
    }

    /// Once the ask's modes are back, the crash path forgets them: a crash
    /// later leaves the modes a program set since alone.
    #[test]
    fn the_crash_path_forgets_the_asks_modes_after_it() {
        let _one = serial();
        let (_master, tty) = pty();
        drop(Unechoed::enter(&tty, &termios::tcgetattr(&tty).unwrap()).unwrap());
        let mut later = termios::tcgetattr(&tty).unwrap();
        later.local_flags.remove(LocalFlags::ECHO);
        termios::tcsetattr(&tty, SetArg::TCSANOW, &later).unwrap();
        let set = modes(&tty);
        super::super::restore_terminal_after_crash();
        assert_eq!(modes(&tty), set);
    }

    /// An OSC 11 answer in time with its DA1 late: the background is read,
    /// and no answer is left due for a later screen's suspend to wait for.
    #[test]
    fn an_answer_whose_da1_is_late_is_due_no_longer() {
        let _one = serial();
        let (mut master, mut tty) = pty();
        let answer = std::thread::spawn(move || {
            let mut asked = [0u8; 64];
            let _ = master.read(&mut asked);
            master.write_all(b"\x1b]11;rgb:1e1e/1e1e/1e1e\x07").unwrap();
            master
        });
        assert_eq!(ask(&mut tty, Duration::from_millis(150)), Some(true));
        assert!(!ANSWER_DUE.load(Ordering::SeqCst));
        drop(answer.join());
    }

    /// A take asks only where the terminal has not said its background yet.
    #[test]
    fn a_take_reads_the_background_already_learnt() {
        let _one = serial();
        let (mut master, mut tty) = pty();
        let learnt = Some(aspect_theme::Appearance::Dark);
        assert_eq!(
            super::super::screen_background(&mut tty, learnt),
            (Some(true), vec![])
        );
        assert_eq!(written(&master), b"", "not asked");
        let mut raw = termios::tcgetattr(&tty).unwrap();
        termios::cfmakeraw(&mut raw);
        termios::tcsetattr(&tty, SetArg::TCSANOW, &raw).unwrap();
        let answer = std::thread::spawn(move || {
            let mut asked = [0u8; 64];
            let _ = master.read(&mut asked);
            master.write_all(DARK).unwrap();
            master
        });
        let asked = super::super::screen_background(&mut tty, None);
        drop(answer.join());
        assert_eq!(asked, (Some(true), vec![]));
    }
}
