//! Pseudo-terminals for the integration tests that run the CLI on one.
//! Kept apart from `common`, which every test crate compiles: this needs
//! `libc`, which only the pty tests depend on.

#![cfg(unix)]

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// A new pty's master and slave, neither inherited across exec.
///
/// `openpty` returns descriptors that survive exec. A CLI another test
/// thread spawned before the caller dropped its slave would inherit that
/// slave and hold the terminal open, and a read of the master would see no
/// end of file until that CLI exits. The caller's own CLI gets its copies of
/// the slave dup2'ed into place as its stdio, which clears the flag on them.
pub fn openpty_cloexec() -> (OwnedFd, OwnedFd) {
    let (mut master, mut slave) = (0, 0);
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
    assert_eq!(rc, 0, "openpty");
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
