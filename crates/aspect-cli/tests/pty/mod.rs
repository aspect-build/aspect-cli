//! Pseudo-terminals for the integration tests that run the CLI on one, and
//! [`run`], which runs a command on one to its end.
//! Kept apart from `common`, which every test crate compiles: this needs
//! `libc`, which only the pty tests depend on. `run` uses
//! `crate::common::descendants`, so a crate compiling `pty` needs
//! `mod common;` beside it.

#![cfg(unix)]

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// A new pty's master and slave, neither inherited across exec.
///
/// `openpty` returns descriptors that survive exec. A CLI another test
/// thread spawned before the caller dropped its slave would inherit that
/// slave and hold the terminal open, and a read of the master would see no
/// end of file until that CLI exits. The caller's own CLI gets its copies of
/// the slave dup2'ed into place as its stdio, which clears the flag on them.
///
/// Under parallel load macOS can refuse a pty for a moment, so a failed
/// `openpty` is tried again, with backoff, for about 0.6 s.
pub fn openpty_cloexec() -> (OwnedFd, OwnedFd) {
    let (mut master, mut slave) = (0, 0);
    let mut backoff = Duration::from_millis(5);
    loop {
        // SAFETY: openpty fills the two descriptors it returns.
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if rc == 0 {
            break;
        }
        let err = std::io::Error::last_os_error();
        assert!(backoff < Duration::from_millis(640), "openpty: {err}");
        std::thread::sleep(backoff);
        backoff *= 2;
    }
    // SAFETY: both are ours from openpty.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        // SAFETY: F_SETFD on a descriptor this function owns.
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
            0,
            "FD_CLOEXEC"
        );
    }
    (master, slave)
}

/// `cmd` in a session of its own on a pty of `size` (columns, rows), its
/// stdin, stdout and stderr: its exit status and what it wrote, once the pty
/// reads end of file. Fails after 120s, its session and every process under
/// it killed.
#[allow(dead_code)]
pub fn run(cmd: Command, size: (u16, u16)) -> (ExitStatus, String) {
    run_answering(cmd, size, None)
}

/// [`run`], typing `answer.1` at the pty once what the command wrote holds
/// `answer.0` (a prompt), as a person answering it would.
#[allow(dead_code)]
pub fn run_answering(
    mut cmd: Command,
    size: (u16, u16),
    mut answer: Option<(&str, &str)>,
) -> (ExitStatus, String) {
    use std::io::Read;
    use std::io::Write;
    use std::os::unix::process::CommandExt;
    use std::sync::mpsc::RecvTimeoutError;

    let (master, slave) = openpty_cloexec();
    let tty = slave.as_raw_fd();
    let winsize = libc::winsize {
        ws_row: size.1,
        ws_col: size.0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCSWINSZ from a live winsize, on our pty.
    assert_eq!(
        unsafe { libc::ioctl(tty, libc::TIOCSWINSZ as _, &winsize) },
        0,
        "winsize"
    );
    let tty_stdio = || Stdio::from(slave.try_clone().expect("dup"));
    cmd.stdin(tty_stdio())
        .stdout(tty_stdio())
        .stderr(tty_stdio());
    // SAFETY: setsid and ioctl are async-signal-safe.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() < 0 || libc::ioctl(tty, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().expect("spawn");
    // The command keeps its copies of the slave, which would hold the pty
    // open on Linux once the CLI exits.
    drop(cmd);
    drop(slave);
    let (send, chunks) = std::sync::mpsc::channel();
    let mut keyboard = std::fs::File::from(master.try_clone().expect("dup"));
    let mut screen = std::fs::File::from(master);
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = screen.read(&mut buf) {
            let _ = send.send(buf[..n].to_vec());
        }
    });
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut raw = Vec::new();
    loop {
        match chunks.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(chunk) => {
                raw.extend(chunk);
                if let Some((prompt, typed)) = answer
                    && String::from_utf8_lossy(&raw).contains(prompt)
                {
                    keyboard
                        .write_all(typed.as_bytes())
                        .expect("type the answer");
                    answer = None;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                for pid in crate::common::descendants(child.id()) {
                    // SAFETY: SIGKILL to processes this test started.
                    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
                }
                // SAFETY: SIGKILL to the session `setsid` made, whose pgid is
                // the CLI's pid, so an orphan of the CLI's goes too.
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "the pty stayed open past 120s: {}",
                    String::from_utf8_lossy(&raw)
                );
            }
        }
    }
    let status = child.wait().expect("wait");
    (status, String::from_utf8_lossy(&raw).into_owned())
}
