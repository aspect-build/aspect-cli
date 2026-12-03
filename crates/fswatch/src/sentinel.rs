//! The sentinel of an FSEvents stream: a directory of the subscription's
//! own that the stream also watches, whose probe files show when the stream
//! has delivered every change before them (see [`crate::notify_backend`]).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::debounce::Pending;

/// How long a probe's round trip ([`Sentinel::round_trip`]) may take, when
/// subscribing and when draining. A busy fseventsd delivers seconds late;
/// past this the watch goes on unconfirmed.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// A directory of the subscription's own that the FSEvents stream also
/// watches; a probe written there shows when the stream has delivered every
/// change before it.
///
/// It lives in `aspect-fswatch-<uid>` under the temporary directory, a
/// directory made with mode 0700 and checked, when a sentinel is made, to be
/// a real directory of this user with no group or other permission bits, as
/// `<pid>-<n>`, a name the process never uses twice, made with a plain
/// `create_dir`, so no one else can plant an entry in the way. Removed on
/// drop; making one removes those of processes that are gone. Should the
/// path be redirected after the check (a temporary directory others may
/// write to without the sticky bit), probes are written without following a
/// symbolic link or truncating, and removal ([`remove_sentinel_dir`])
/// unlinks only `probe-<n>` entries and then the empty directory, so the
/// most a redirect can cost is probe files.
pub(crate) struct Sentinel {
    /// The directory the per-user directory is in.
    base: PathBuf,
    /// The per-user directory, as FSEvents reports it (`/var` is
    /// `/private/var`).
    pub(crate) parent: PathBuf,
    /// The directory, what its probes are, and where the event callback is
    /// with them, shared with the callback.
    pub(crate) state: Arc<Mutex<ProbeState>>,
}

/// What the event callback knows of a [`Sentinel`]'s probes.
///
/// Every write and the removal of probe `probe-<m>` happen before its round
/// trip returns, so in event-id order each event of it comes before every
/// change made after that round trip, timed out or not: any probe of the
/// current directory numbered up to the last written may clear pending
/// changes. Only the last written one completes a round trip.
pub(crate) struct ProbeState {
    /// The sentinel directory now; events under the per-user directory
    /// elsewhere are dropped.
    dir: PathBuf,
    /// The number of the last probe written; each round trip writes the next.
    written: usize,
    /// The highest probe number whose event arrived while it was the last
    /// written.
    reached: usize,
}

impl ProbeState {
    /// What the event callback does with `path` under the per-user
    /// directory: a probe of the current directory numbered from 1 up to
    /// the last written clears `pending`, and the last written one is
    /// recorded as reached. Anything else, such as a probe of an earlier
    /// sentinel directory, does nothing.
    pub(crate) fn on_probe(&mut self, path: &Path, pending: &Mutex<Pending>) {
        if path.parent() != Some(self.dir.as_path()) {
            return;
        }
        let m = probe_number(path);
        if m == 0 || m > self.written {
            return;
        }
        pending.lock().unwrap().clear();
        if m == self.written {
            self.reached = m;
        }
    }
}

impl Sentinel {
    /// A new sentinel in the per-user directory under `base`, after
    /// sweeping those of processes that are gone.
    pub(crate) fn new_in(base: &Path) -> io::Result<Sentinel> {
        let parent = per_user_dir(base)?;
        sweep(&parent);
        let dir = make_sentinel_dir(&parent)?;
        Ok(Sentinel {
            base: base.to_path_buf(),
            parent,
            state: Arc::new(Mutex::new(ProbeState {
                dir,
                written: 0,
                reached: 0,
            })),
        })
    }

    pub(crate) fn dir(&self) -> PathBuf {
        self.state.lock().unwrap().dir.clone()
    }

    /// Replaces a sentinel directory that is gone with a new one, which the
    /// caller adds to the stream.
    pub(crate) fn renew(&mut self) -> io::Result<PathBuf> {
        let dir = make_sentinel_dir(&per_user_dir(&self.base)?)?;
        self.state.lock().unwrap().dir = dir.clone();
        Ok(dir)
    }

    /// Writes probe `probe-<n>`, a number no probe had, and waits up to
    /// [`PROBE_TIMEOUT`] for the stream to report it, writing it again every
    /// 200 ms in case an event is lost. The event callback clears `pending`
    /// when the probe arrives (see [`ProbeState`]), so every change made
    /// before the call is discarded and none made after it returns. Returns
    /// whether the probe came back; when it did not, `pending` is cleared
    /// now, and a late probe event clears it again when it comes. Fails when
    /// the probe cannot be written.
    pub(crate) fn round_trip(&mut self, pending: &Mutex<Pending>) -> io::Result<bool> {
        let (n, probe) = {
            let mut st = self.state.lock().unwrap();
            st.written += 1;
            (st.written, st.dir.join(format!("probe-{}", st.written)))
        };
        let start = Instant::now();
        let mut written: Option<Instant> = None;
        let mut result = Ok(false);
        while start.elapsed() <= PROBE_TIMEOUT {
            if self.state.lock().unwrap().reached == n {
                result = Ok(true);
                break;
            }
            if written.is_none_or(|w| w.elapsed() > Duration::from_millis(200)) {
                if let Err(e) = write_probe(&probe) {
                    result = Err(e);
                    break;
                }
                written = Some(Instant::now());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // A thread descheduled past the timeout may find the probe in.
        if matches!(result, Ok(false)) && self.state.lock().unwrap().reached == n {
            result = Ok(true);
        }
        if !matches!(result, Ok(true)) {
            pending.lock().unwrap().clear();
        }
        let _ = std::fs::remove_file(&probe);
        result
    }
}

impl Drop for Sentinel {
    fn drop(&mut self) {
        remove_sentinel_dir(&self.dir());
    }
}

/// Removes the sentinel directory `dir`: unlinks the probe files in it, then
/// the directory itself only if that leaves it empty. Were `dir` swapped for
/// a symbolic link, the probe files of its target would go too, but nothing
/// that is not a `probe-<n>` file or an empty directory can.
fn remove_sentinel_dir(dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if probe_number(&path) != 0 && entry.file_type().is_ok_and(|t| !t.is_dir()) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    let _ = std::fs::remove_dir(dir);
}

/// The per-user directory `aspect-fswatch-<uid>` under `base`, made with
/// mode 0700 if need be, as FSEvents spells it. A real directory of this
/// user that others may enter is set back to 0700. Fails unless it is a
/// real directory (not a symbolic link) owned by this user with no group or
/// other permission bits.
#[cfg(unix)]
fn per_user_dir(base: &Path) -> io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let dir = base
        .canonicalize()
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", base.display())))?
        .join(format!("aspect-fswatch-{uid}"));
    match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let mut m = std::fs::symlink_metadata(&dir)?;
    if m.file_type().is_dir() && m.uid() == uid && m.mode() & 0o077 != 0 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        m = std::fs::symlink_metadata(&dir)?;
    }
    if !m.file_type().is_dir() || m.uid() != uid || m.mode() & 0o077 != 0 {
        return Err(io::Error::other(format!(
            "{} is not a directory only this user may enter",
            dir.display()
        )));
    }
    Ok(dir)
}

/// Writes a byte to probe `path`, creating it, without following a symbolic
/// link there (it fails instead) or truncating what is there.
fn write_probe(path: &Path) -> io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)?.write_all(b"x")
}

/// Without Unix permissions there is no per-user directory to trust, so no
/// sentinel; FSEvents, the one stream that uses one, is macOS's.
#[cfg(not(unix))]
fn per_user_dir(_base: &Path) -> io::Result<PathBuf> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "sentinel directories need Unix permissions",
    ))
}

/// A new sentinel directory `<pid>-<n>` in the per-user directory `parent`,
/// with an `n` this process has not used before: a sentinel dropped earlier
/// in the process may still get late events, which must not reach a new one.
fn make_sentinel_dir(parent: &Path) -> io::Result<PathBuf> {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let pid = std::process::id();
    for _ in 0..1000 {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = parent.join(format!("{pid}-{n}"));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other(format!(
        "no free sentinel name in {}",
        parent.display()
    )))
}

/// Removes the sentinel directories in the per-user directory `parent` of
/// processes that are gone, left by a process that was killed, with
/// [`remove_sentinel_dir`].
fn sweep(parent: &Path) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    let own = std::process::id();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.split_once('-'))
            .and_then(|(pid, _)| pid.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == own || process_alive(pid) {
            continue;
        }
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            remove_sentinel_dir(&entry.path());
        }
    }
}

/// Whether process `pid` exists.
#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 checks for the process without sending anything.
    let sent = unsafe { libc::kill(pid, 0) } == 0;
    sent || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Whether process `pid` exists: assumed, so nothing is swept.
#[cfg(not(unix))]
fn process_alive(_pid: u32) -> bool {
    true
}

/// The number of probe file `path` (`probe-<n>`), or 0 for any other path.
pub(crate) fn probe_number(path: &Path) -> usize {
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix("probe-"))
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ChangeKind;

    #[test]
    fn probe_numbers_come_from_probe_file_names() {
        assert_eq!(probe_number(Path::new("/s/probe-7")), 7);
        assert_eq!(probe_number(Path::new("/s/probe-12345")), 12345);
        assert_eq!(probe_number(Path::new("/s/probe-")), 0);
        assert_eq!(probe_number(Path::new("/s/probe-x")), 0);
        assert_eq!(probe_number(Path::new("/s/other")), 0);
        assert_eq!(probe_number(Path::new("/s")), 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_sentinel_is_a_private_directory_removed_on_drop() {
        use std::os::unix::fs::MetadataExt;
        let base = tempfile::tempdir().unwrap();
        let s = Sentinel::new_in(base.path()).unwrap();
        let dir = s.dir();
        assert!(dir.is_dir());
        assert_eq!(dir.parent(), Some(s.parent.as_path()));
        assert_eq!(fs_mode(&s.parent) & 0o777, 0o700);
        assert_eq!(
            std::fs::metadata(&s.parent).unwrap().uid(),
            // SAFETY: getuid has no preconditions and cannot fail.
            unsafe { libc::getuid() }
        );
        let parent = s.parent.clone();
        drop(s);
        assert!(!dir.exists());
        assert!(parent.is_dir(), "the per-user directory stays");
    }

    #[cfg(unix)]
    fn fs_mode(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::symlink_metadata(p).unwrap().permissions().mode()
    }

    /// A directory a planted link could point at that would pass every check
    /// but the one that the entry itself is a directory: ours, mode 0700.
    #[cfg(unix)]
    fn private_victim() -> tempfile::TempDir {
        use std::os::unix::fs::PermissionsExt;
        let victim = tempfile::tempdir().unwrap();
        std::fs::set_permissions(victim.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        victim
    }

    /// A symbolic link planted where the per-user directory goes is refused,
    /// and nothing it points at is touched, then or on drop.
    #[cfg(unix)]
    #[test]
    fn a_planted_symlink_is_refused_and_its_target_left_alone() {
        let base = tempfile::tempdir().unwrap();
        let victim = private_victim();
        std::fs::write(victim.path().join("keep.txt"), "x").unwrap();
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        std::os::unix::fs::symlink(
            victim.path(),
            base.path().join(format!("aspect-fswatch-{uid}")),
        )
        .unwrap();
        let err = Sentinel::new_in(base.path()).err().expect("refused");
        assert!(err.to_string().contains("not a directory"), "{err}");
        assert!(victim.path().join("keep.txt").is_file());
        assert_eq!(std::fs::read_dir(victim.path()).unwrap().count(), 1);
    }

    /// A per-user directory of this user that others may enter is set back
    /// to 0700 and used.
    #[cfg(unix)]
    #[test]
    fn a_per_user_directory_others_may_enter_is_made_private() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().unwrap();
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        let dir = base.path().join(format!("aspect-fswatch-{uid}"));
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let s = Sentinel::new_in(base.path()).unwrap();
        assert_eq!(fs_mode(&s.parent) & 0o777, 0o700);
    }

    /// A symbolic link planted at the next probe's path is not followed: the
    /// round trip fails, and the file it points at is left as it was.
    #[cfg(unix)]
    #[test]
    fn a_planted_probe_symlink_is_not_followed() {
        let base = tempfile::tempdir().unwrap();
        let victim = tempfile::tempdir().unwrap();
        let target = victim.path().join("keep.txt");
        std::fs::write(&target, "keep").unwrap();
        let mut s = Sentinel::new_in(base.path()).unwrap();
        std::os::unix::fs::symlink(&target, s.dir().join("probe-1")).unwrap();
        let pending = Mutex::new(Pending::default());
        assert!(s.round_trip(&pending).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
    }

    /// Making a sentinel removes those of processes that are gone, and only
    /// real directories: a symbolic link of that name is left, as is what it
    /// points at.
    #[cfg(unix)]
    #[test]
    fn sentinels_of_gone_processes_are_swept() {
        let base = tempfile::tempdir().unwrap();
        let first = Sentinel::new_in(base.path()).unwrap();
        let parent = first.parent.clone();
        let gone = parent.join("999999999-0");
        std::fs::create_dir(&gone).unwrap();
        std::fs::write(gone.join("probe-1"), "").unwrap();
        let victim = tempfile::tempdir().unwrap();
        std::fs::write(victim.path().join("keep.txt"), "x").unwrap();
        std::fs::write(victim.path().join("probe-1"), "").unwrap();
        let link = parent.join("999999998-0");
        std::os::unix::fs::symlink(victim.path(), &link).unwrap();
        let second = Sentinel::new_in(base.path()).unwrap();
        assert!(!gone.exists(), "a gone process's sentinel is swept");
        assert!(first.dir().is_dir(), "this process's sentinels stay");
        assert!(second.dir().is_dir());
        assert!(std::fs::symlink_metadata(&link).is_ok());
        assert!(victim.path().join("keep.txt").is_file());
        assert!(
            victim.path().join("probe-1").is_file(),
            "the sweep followed a link"
        );
    }

    /// A sentinel name is never used twice in a process: a dropped
    /// sentinel's late probes must not reach a new one.
    #[cfg(unix)]
    #[test]
    fn sentinel_names_are_not_reused_in_a_process() {
        let base = tempfile::tempdir().unwrap();
        let a = Sentinel::new_in(base.path()).unwrap();
        let a_dir = a.dir();
        drop(a);
        let b = Sentinel::new_in(base.path()).unwrap();
        assert_ne!(b.dir(), a_dir);
    }

    /// A [`ProbeState`] of `/s/1-7` whose last written probe is `written`,
    /// and its pending changes.
    fn probes(written: usize) -> (ProbeState, Mutex<Pending>) {
        let st = ProbeState {
            dir: PathBuf::from("/s/1-7"),
            written,
            reached: 0,
        };
        (st, Mutex::new(Pending::default()))
    }

    fn change(pending: &Mutex<Pending>) {
        pending
            .lock()
            .unwrap()
            .record(PathBuf::from("/r/out"), ChangeKind::Modified);
    }

    fn kept(pending: &Mutex<Pending>) -> bool {
        pending
            .lock()
            .unwrap()
            .try_take(Duration::ZERO, Duration::ZERO)
            .is_some()
    }

    /// A probe numbered above the last written, one of an earlier sentinel
    /// directory, or another file clears nothing; the last written probe
    /// clears and completes its round trip.
    #[test]
    fn only_written_probes_of_this_sentinel_clear() {
        let (mut st, pending) = probes(2);
        change(&pending);
        st.on_probe(Path::new("/s/1-7/probe-5"), &pending);
        st.on_probe(Path::new("/s/1-6/probe-2"), &pending);
        st.on_probe(Path::new("/s/1-7/other"), &pending);
        assert_eq!(st.reached, 0);
        assert!(kept(&pending), "a stale probe cleared");
        change(&pending);
        st.on_probe(Path::new("/s/1-7/probe-2"), &pending);
        assert_eq!(st.reached, 2);
        assert!(!kept(&pending), "the awaited probe did not clear");
    }

    /// A late probe of a round trip that timed out, or of an earlier one,
    /// still clears what came before it, as each of its events precedes
    /// every change made after that round trip returned; only the last
    /// written probe completes a round trip.
    #[test]
    fn a_late_probe_still_clears() {
        let (mut st, pending) = probes(3);
        change(&pending);
        st.on_probe(Path::new("/s/1-7/probe-1"), &pending);
        assert!(!kept(&pending), "a late probe did not clear");
        assert_eq!(st.reached, 0, "a late probe completed a later round trip");
        change(&pending);
        st.on_probe(Path::new("/s/1-7/probe-3"), &pending);
        assert!(!kept(&pending));
        assert_eq!(st.reached, 3);
    }

    /// A round trip whose probe never comes back (no stream watches the
    /// sentinel here) gives up after the timeout and clears then, even with
    /// a later probe number already reached.
    #[cfg(unix)]
    #[test]
    fn a_round_trip_without_its_probe_times_out_and_clears() {
        let base = tempfile::tempdir().unwrap();
        let mut s = Sentinel::new_in(base.path()).unwrap();
        s.state.lock().unwrap().reached = 5;
        let pending = Mutex::new(Pending::default());
        pending
            .lock()
            .unwrap()
            .record(PathBuf::from("/r/out"), ChangeKind::Modified);
        assert!(!s.round_trip(&pending).unwrap());
        let left = pending
            .lock()
            .unwrap()
            .try_take(Duration::ZERO, Duration::ZERO);
        assert!(left.is_none(), "{left:?}");
    }

    /// A symbolic link at the per-user path whose own mode is 0700 is still
    /// refused: it is not a directory. (Only macOS sets a link's own mode.)
    /// The owner check needs a second user, so no test covers it.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_planted_symlink_with_a_private_mode_is_refused() {
        use std::os::unix::ffi::OsStrExt;
        let base = tempfile::tempdir().unwrap();
        let victim = private_victim();
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        let link = base.path().join(format!("aspect-fswatch-{uid}"));
        std::os::unix::fs::symlink(victim.path(), &link).unwrap();
        let c = std::ffi::CString::new(link.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c` is a valid NUL-terminated path.
        let changed =
            unsafe { libc::fchmodat(libc::AT_FDCWD, c.as_ptr(), 0o700, libc::AT_SYMLINK_NOFOLLOW) };
        assert_eq!(changed, 0, "{}", io::Error::last_os_error());
        assert_eq!(fs_mode(&link) & 0o777, 0o700);
        let err = Sentinel::new_in(base.path()).err().expect("refused");
        assert!(err.to_string().contains("not a directory"), "{err}");
        assert_eq!(std::fs::read_dir(victim.path()).unwrap().count(), 0);
    }

    /// The sweep leaves the sentinel of a process that is alive, even one it
    /// may not signal (pid 1).
    #[cfg(unix)]
    #[test]
    fn the_sweep_keeps_sentinels_of_live_processes() {
        let base = tempfile::tempdir().unwrap();
        let s = Sentinel::new_in(base.path()).unwrap();
        let live = s.parent.join("1-0");
        std::fs::create_dir(&live).unwrap();
        let _again = Sentinel::new_in(base.path()).unwrap();
        assert!(live.is_dir());
    }

    /// Removing a sentinel directory unlinks probe files and nothing else,
    /// and leaves a directory that is not empty then.
    #[test]
    fn removing_a_sentinel_takes_only_probes() {
        let dir = tempfile::tempdir().unwrap();
        let s = dir.path().join("1-0");
        std::fs::create_dir(&s).unwrap();
        std::fs::write(s.join("probe-3"), "").unwrap();
        std::fs::write(s.join("other.txt"), "x").unwrap();
        remove_sentinel_dir(&s);
        assert!(!s.join("probe-3").exists());
        assert!(s.join("other.txt").is_file());
        std::fs::remove_file(s.join("other.txt")).unwrap();
        std::fs::write(s.join("probe-4"), "").unwrap();
        remove_sentinel_dir(&s);
        assert!(!s.exists());
    }
}
