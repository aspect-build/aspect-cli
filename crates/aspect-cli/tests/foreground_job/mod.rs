//! A CLI run on a pseudo-terminal as a job-control shell runs a foreground
//! job, for the tests that give the terminal away and take it back.
//!
//! A test that makes the CLI its pty's session leader (`setsid` and
//! `TIOCSCTTY`) runs it in an orphaned process group, which the kernel never
//! stops for SIGTTOU or SIGTTIN: a CLI that touches the terminal from the
//! background passes there and stops in a person's shell. Here the session
//! leader is a stub standing for the shell, and the CLI runs in a process
//! group of its own, the terminal's foreground group, whose parent (the
//! stub) is in the same session: not orphaned, so a stop stops it. The stub
//! waits for it with `WUNTRACED` and fails on any stop: it kills the CLI's
//! group and the terminal's foreground group, and exits with
//! [`STOPPED_EXIT`] plus the stop signal. Otherwise it exits with the CLI's
//! exit code, or 128 plus the signal that ended it. The terminal stops
//! background writers (`stty tostop`), as some people's do, so a write to
//! it from the background stops the CLI too.
//!
//! The CLI's group is made by one side alone: the job calls `setpgid(0, 0)`
//! and says so (`ready`), and only then does the stub make it the
//! terminal's foreground group (`tcsetpgrp`) and let it go on (`go`). The
//! stub never calls `setpgid` for it too, as a shell may: under load, XNU
//! can leave the two racing calls with the terminal and the job in two
//! group objects of one id, the job's first write then stopped by `tostop`
//! though `tcgetpgrp` names its group.
//!
//! Compiled into the test crates that declare `mod foreground_job;`.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;

/// A pseudo-terminal, `(master, slave)`, each close-on-exec from the moment
/// it exists: a process another test spawns meanwhile never inherits
/// either, as it could one `openpty` made (an end held open elsewhere
/// keeps the terminal and its foreground group alive past the test that
/// made it). Asked again for up to 10s where none is free: many test
/// processes at once can hold every pseudo-terminal the system allows.
#[allow(dead_code)]
pub fn open_pty() -> (OwnedFd, OwnedFd) {
    // `ptsname` returns a buffer of its own, which two tests at once share.
    static PTSNAME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // SAFETY: posix_openpt, grantpt, unlockpt and ptsname on the master
    // this makes, the name copied out under the lock before open.
    unsafe {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let master = loop {
            let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC);
            if master >= 0 || std::time::Instant::now() >= deadline {
                break master;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        assert!(
            master >= 0,
            "posix_openpt: {}",
            std::io::Error::last_os_error()
        );
        let master = OwnedFd::from_raw_fd(master);
        assert!(
            libc::grantpt(master.as_raw_fd()) == 0 && libc::unlockpt(master.as_raw_fd()) == 0,
            "grantpt: {}",
            std::io::Error::last_os_error()
        );
        let name = {
            let _held = PTSNAME.lock().unwrap_or_else(|p| p.into_inner());
            let name = libc::ptsname(master.as_raw_fd());
            assert!(
                !name.is_null(),
                "ptsname: {}",
                std::io::Error::last_os_error()
            );
            std::ffi::CStr::from_ptr(name).to_owned()
        };
        let slave = libc::open(
            name.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        );
        assert!(
            slave >= 0,
            "open {name:?}: {}",
            std::io::Error::last_os_error()
        );
        (master, OwnedFd::from_raw_fd(slave))
    }
}

/// What the stub exits with, plus the stop signal, when the CLI was stopped.
pub const STOPPED_EXIT: i32 = 192;

/// Run `cmd`, its stdio already the pty's slave end `tty`, as the
/// foreground job of a stub session leader ([module docs](self)): the
/// spawned child is the stub, the CLI its child.
// Each test binary that includes this module uses one of the two.
#[allow(dead_code)]
pub fn run_as_foreground_job(cmd: &mut Command, tty: RawFd) {
    foreground_job(cmd, tty, None);
}

/// The CLI's pid as the stub reports it ([`run_as_foreground_job_with_pid`]),
/// read once it is spawned: no `ps`, which a loaded machine can stall.
#[allow(dead_code)]
pub struct JobPid {
    reader: std::io::PipeReader,
    pid: Option<i32>,
}

#[allow(dead_code)]
impl JobPid {
    /// The CLI's pid, its process group's id too; None where the stub never
    /// said (it could not fork). Blocks until the stub says, or until the
    /// command that holds the writer is dropped and the stub is gone.
    pub fn pid(&mut self) -> Option<i32> {
        if self.pid.is_none() {
            use std::io::Read;
            let mut bytes = [0u8; 4];
            if self.reader.read_exact(&mut bytes).is_ok() {
                self.pid = Some(i32::from_ne_bytes(bytes));
            }
        }
        self.pid
    }
}

/// [`run_as_foreground_job`], the stub telling the test the CLI's pid as
/// it forks it ([`JobPid`]). The pipe's write end lives in the command's
/// spawn hook alone, so it closes as the command is dropped.
#[allow(dead_code)]
pub fn run_as_foreground_job_with_pid(cmd: &mut Command, tty: RawFd) -> JobPid {
    let (reader, writer) = std::io::pipe().expect("pipe");
    foreground_job(cmd, tty, Some(OwnedFd::from(writer)));
    JobPid { reader, pid: None }
}

/// [`run_as_foreground_job`], the stub writing the CLI's pid to `report`
/// (owned by the spawn hook, inherited by the spawn) before it closes the
/// test's descriptors.
fn foreground_job(cmd: &mut Command, tty: RawFd, report: Option<OwnedFd>) {
    // SAFETY: only async-signal-safe calls between the fork and the exec,
    // and in the stub, which never returns from here.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() < 0 || libc::ioctl(tty, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut modes: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(tty, &mut modes) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            modes.c_lflag |= libc::TOSTOP;
            if libc::tcsetattr(tty, libc::TCSANOW, &modes) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // The CLI waits on `go` until its group is the foreground one,
            // so it never starts in the background; the stub on `ready`
            // until that group exists.
            let mut go = [0 as libc::c_int; 2];
            let mut ready = [0 as libc::c_int; 2];
            if libc::pipe(go.as_mut_ptr()) < 0 || libc::pipe(ready.as_mut_ptr()) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let job = libc::fork();
            if job < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if job == 0 {
                // Its own group, made here alone (see the module docs).
                libc::setpgid(0, 0);
                libc::close(ready[0]);
                libc::write(ready[1], [1u8].as_ptr().cast(), 1);
                libc::close(ready[1]);
                libc::close(go[1]);
                read_byte(go[0]);
                libc::close(go[0]);
                return Ok(());
            }
            libc::close(ready[1]);
            if let Some(report) = &report {
                libc::write(report.as_raw_fd(), job.to_ne_bytes().as_ptr().cast(), 4);
            }
            read_byte(ready[0]);
            libc::close(ready[0]);
            if libc::tcsetpgrp(0, job) < 0 {
                let err = *errno();
                say(
                    b"foreground job stub: tcsetpgrp failed, errno ",
                    i64::from(err),
                );
            }
            libc::write(go[1], [1u8].as_ptr().cast(), 1);
            // Nothing of the test's kept open here: spawn() reads its exec
            // report pipe to its end, and a pty master held open here would
            // never hang up.
            let mut limit: libc::rlimit = std::mem::zeroed();
            let top = if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 {
                limit.rlim_cur.min(1 << 16) as libc::c_int
            } else {
                1 << 16
            };
            for fd in 3..top {
                libc::close(fd);
            }
            stub_wait(job)
        });
    }
}

/// The stub's wait for `job`, the CLI: never returns.
unsafe fn stub_wait(job: libc::pid_t) -> ! {
    loop {
        let mut status = 0;
        // SAFETY: waitpid on the stub's own child.
        if unsafe { libc::waitpid(job, &mut status, libc::WUNTRACED) } < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            unsafe { libc::_exit(127) };
        }
        // SAFETY: signals to the CLI's group and the terminal's foreground
        // group, both the test's, then the stub's own exit.
        unsafe {
            if libc::WIFSTOPPED(status) {
                let stop = libc::WSTOPSIG(status);
                let foreground = libc::tcgetpgrp(0);
                // Why, on the terminal, for the test's failure to show.
                say_stopped(stop, foreground, job);
                libc::kill(-job, libc::SIGKILL);
                if foreground > 0 && foreground != job {
                    libc::kill(-foreground, libc::SIGKILL);
                }
                libc::waitpid(job, &mut status, 0);
                libc::_exit(STOPPED_EXIT + stop);
            }
            if libc::WIFEXITED(status) {
                libc::_exit(libc::WEXITSTATUS(status));
            }
            if libc::WIFSIGNALED(status) {
                libc::_exit(128 + libc::WTERMSIG(status));
            }
        }
    }
}

/// Read one byte from `fd`, again where a signal cut the read short: until
/// the byte comes or the writer is gone. Async-signal-safe.
unsafe fn read_byte(fd: libc::c_int) {
    let mut byte = 0u8;
    // SAFETY: a read into a byte on the stack.
    while unsafe { libc::read(fd, (&mut byte as *mut u8).cast(), 1) } < 0
        && unsafe { *errno() } == libc::EINTR
    {}
}

/// This thread's `errno`.
unsafe fn errno() -> *mut libc::c_int {
    #[cfg(target_os = "macos")]
    return unsafe { libc::__error() };
    #[cfg(not(target_os = "macos"))]
    return unsafe { libc::__errno_location() };
}

/// Write `what` and `n` as a line to fd 2, the terminal,
/// async-signal-safely: no allocation, SIGTTOU ignored first, since the
/// stub's group is an orphaned background one, whose writes `tostop` would
/// otherwise refuse (EIO).
unsafe fn say(what: &[u8], n: i64) {
    let mut line = [0u8; 160];
    let mut at = 0;
    let mut put = |bytes: &[u8]| {
        for &b in bytes {
            if at < line.len() {
                line[at] = b;
                at += 1;
            }
        }
    };
    put(b"\r\n");
    put(what);
    let mut digits = [0u8; 20];
    let mut k = digits.len();
    let mut v = n.unsigned_abs();
    loop {
        k -= 1;
        digits[k] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    if n < 0 {
        put(b"-");
    }
    put(&digits[k..]);
    put(b"\r\n");
    // SAFETY: a disposition change and a write of a stack buffer to fd 2.
    unsafe {
        libc::signal(libc::SIGTTOU, libc::SIG_IGN);
        libc::write(2, line.as_ptr().cast(), at);
    }
}

/// Say what stopped the job: the signal, the terminal's foreground group
/// and the job's ([`say`]).
unsafe fn say_stopped(stop: i32, foreground: libc::pid_t, job: libc::pid_t) {
    // SAFETY: as `say`.
    unsafe {
        say(b"foreground job stopped by signal ", i64::from(stop));
        say(b"terminal's foreground group ", i64::from(foreground));
        say(b"the job's group ", i64::from(job));
    }
}
