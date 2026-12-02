//! Questions about other processes: is one alive, does one hold a path open.
//! Everything that differs per OS (procfs, `proc_pidinfo`) is here. Stopping
//! one is [`signal`].

use std::io;
use std::path::Path;

pub mod signal;

/// Returns `false` when the process does not exist (ESRCH) or is a zombie.
/// EPERM (process exists but we can't signal it) is treated as alive, and
/// so is one whose state can't be read (a sandbox denying it): only one
/// proven a zombie counts as exited.
pub fn is_pid_alive(pid: u32) -> bool {
    // SAFETY: kill(pid, 0) is the standard POSIX existence check. Signal 0 is
    // never delivered; the call only validates the pid and our permission to
    // signal it.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc != 0 {
        return io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
    }
    // kill(pid, 0) succeeds for zombie processes: they still hold a PID slot
    // until the parent calls waitpid, but they have already exited and will
    // never create new files. Treat them as dead so callers don't spin forever.
    !is_pid_zombie(pid)
}

#[cfg(target_os = "linux")]
fn is_pid_zombie(pid: u32) -> bool {
    use procfs::process::Process;
    Process::new(pid as i32)
        .and_then(|p| p.stat())
        .map(|s| s.state == 'Z')
        .unwrap_or(false)
}

#[cfg(target_os = "macos")]
fn is_pid_zombie(pid: u32) -> bool {
    use std::mem;
    // SAFETY: `info` is a zeroed `proc_bsdinfo` and the size passed is its
    // own; the kernel writes at most that many bytes.
    let (ret, errno, status) = unsafe {
        let mut info: libc::proc_bsdinfo = mem::zeroed();
        let ret = libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut _ as *mut libc::c_void,
            mem::size_of::<libc::proc_bsdinfo>() as libc::c_int,
        );
        (
            ret,
            io::Error::last_os_error().raw_os_error().unwrap_or(0),
            info.pbi_status,
        )
    };
    bsdinfo_says_zombie(ret, errno, status)
}

/// Whether `proc_pidinfo(PROC_PIDTBSDINFO)` of a pid `kill(pid, 0)` just
/// found says it is a zombie: info given with `pbi_status` SZOMB, or none
/// with ESRCH, which is what macOS gives for a zombie (the pid slot held
/// until `wait()`, the process gone). Any other failure, EPERM from a
/// sandbox that denies `process-info-pidinfo` above all, says nothing, so
/// the process counts as alive, as an EPERM from `kill` does.
#[cfg(target_os = "macos")]
fn bsdinfo_says_zombie(ret: libc::c_int, errno: i32, status: u32) -> bool {
    const SZOMB: u32 = 5;
    if ret > 0 {
        status == SZOMB
    } else {
        errno == libc::ESRCH
    }
}

#[cfg(target_os = "linux")]
pub fn is_path_open_for_pid(path: &Path, pid: u32) -> io::Result<bool> {
    use procfs::process::{FDTarget, Process};
    // A dead pid has no /proc/<pid> directory. Treat that as "not open"
    // rather than propagating an error: callers use this to decide whether
    // to keep waiting for more bytes, and a dead writer can never write more.
    if !is_pid_alive(pid) {
        return Ok(false);
    }
    let proc = match Process::new(pid as i32) {
        Ok(p) => p,
        // Race: pid was alive a moment ago but exited before we could open
        // its procfs entry. Same logical answer — no longer holding the file.
        Err(_) => return Ok(false),
    };
    for fd in proc.fd().map_err(|err| io::Error::other(err))? {
        // An fd closed since the listing says nothing about the others.
        let Ok(fd) = fd else { continue };
        if let FDTarget::Path(fd_path) = &fd.target {
            if fd_path == path {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(target_os = "macos")]
pub fn is_path_open_for_pid(path: &Path, pid: u32) -> io::Result<bool> {
    use proc_pidinfo::*;
    // proc_pidinfo silently returns 0 fds for a dead pid on macOS, so the
    // loop below would already report "not open" — but skip it explicitly
    // to keep the cross-platform contract identical with the Linux branch.
    if !is_pid_alive(pid) {
        return Ok(false);
    }
    let pid_val = Pid(pid);
    for fd in proc_pidinfo_list::<ProcFDInfo>(pid_val)? {
        // An fd closed since the listing says nothing about the others.
        let Ok(info) = proc_pidfdinfo::<VnodeFdInfoWithPath>(pid_val, fd.proc_fd) else {
            continue;
        };
        match info {
            Some(vnode) => match vnode.path() {
                Ok(p) => {
                    if path == p {
                        return Ok(true);
                    }
                }
                _ => continue,
            },
            None => continue,
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};

    /// A `sleep 30` killed and reaped when dropped, a failed assert
    /// included, so no test leaves one behind.
    struct Sleeping(Child);

    impl Sleeping {
        fn spawn() -> Self {
            Self(Command::new("sleep").arg("30").spawn().unwrap())
        }

        fn id(&self) -> u32 {
            self.0.id()
        }
    }

    impl Drop for Sleeping {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Waits for `child` to exit without reaping it, leaving a zombie.
    fn wait_for_zombie(child: &std::process::Child) {
        // SAFETY: waitid with WNOWAIT only reports the exit; `info` is ours.
        let rc = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(
                libc::P_PID,
                child.id() as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(rc, 0, "waitid: {}", io::Error::last_os_error());
    }

    #[test]
    fn a_zombie_and_a_reaped_pid_are_not_alive_and_a_running_one_is() {
        let running = Sleeping::spawn();
        assert!(is_pid_alive(running.id()));
        drop(running);

        let mut child = Command::new("true").spawn().unwrap();
        wait_for_zombie(&child);
        assert!(!is_pid_alive(child.id()), "a zombie counts as exited");
        child.wait().unwrap();
        assert!(!is_pid_alive(child.id()), "a reaped pid is gone");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn only_szomb_or_esrch_reads_as_a_zombie() {
        assert!(bsdinfo_says_zombie(136, 0, 5));
        assert!(bsdinfo_says_zombie(0, libc::ESRCH, 0));
        assert!(!bsdinfo_says_zombie(136, 0, 2), "running");
        assert!(!bsdinfo_says_zombie(0, libc::EPERM, 0), "denied");
        assert!(!bsdinfo_says_zombie(-1, libc::EINVAL, 0));
    }

    /// The pid that `a_live_process_whose_state_is_denied_is_alive` hands
    /// to itself, run again inside the sandbox.
    #[cfg(target_os = "macos")]
    const DENIED_PID: &str = "BAZEL_PROCESS_TEST_DENIED_PID";

    /// A Seatbelt profile that lets signals through but denies
    /// `proc_pidinfo` (EPERM): a live process must not read as a zombie.
    /// Skipped where `sandbox-exec` can't apply a profile (already inside
    /// a sandbox, say).
    #[cfg(target_os = "macos")]
    #[test]
    fn a_live_process_whose_state_is_denied_is_alive() {
        if let Ok(pid) = std::env::var(DENIED_PID) {
            let pid: u32 = pid.parse().unwrap();
            // SAFETY: as in `is_pid_zombie`.
            let (ret, errno) = unsafe {
                let mut info: libc::proc_bsdinfo = std::mem::zeroed();
                let ret = libc::proc_pidinfo(
                    pid as libc::c_int,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    &mut info as *mut _ as *mut libc::c_void,
                    std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int,
                );
                (ret, io::Error::last_os_error().raw_os_error())
            };
            assert_eq!(
                (ret, errno),
                (0, Some(libc::EPERM)),
                "the sandbox denies proc_pidinfo"
            );
            assert!(is_pid_alive(pid), "a live process whose state is denied");
            return;
        }
        const PROFILE: &str = "(version 1)(allow default)(deny process-info-pidinfo)";
        let applies = Command::new("sandbox-exec")
            .args(["-p", PROFILE, "/usr/bin/true"])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !applies {
            eprintln!("skipped: sandbox-exec can't apply a profile here");
            return;
        }
        let live = Sleeping::spawn();
        // It inherits the environment: without `__CF_USER_TEXT_ENCODING`
        // the test binary dies (SIGTRAP) in CoreFoundation's start under
        // this profile, so no `env_clear()`.
        let out = Command::new("sandbox-exec")
            .args(["-p", PROFILE])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "process::tests::a_live_process_whose_state_is_denied_is_alive",
                "--nocapture",
            ])
            .env(DENIED_PID, live.id().to_string())
            .output()
            .unwrap();
        drop(live);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "inside the sandbox: {}\n{stdout}{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
