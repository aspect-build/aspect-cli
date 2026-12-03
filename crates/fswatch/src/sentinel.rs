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

/// How long a round trip waits for a probe before writing another, in case
/// an event is lost.
const PROBE_RETRY: Duration = Duration::from_millis(200);

/// A directory of the subscription's own that the FSEvents stream also
/// watches; a probe written there shows when the stream has delivered every
/// change before it.
///
/// It is `<pid>-<n>`, a name the process never uses twice, in a directory
/// of the user's own cache directory (`fswatch` in the CLI's, see
/// [`crate::notify_backend`]), which is made with mode 0700 and checked to
/// be a real directory of this user. Removed on drop; making one removes
/// those of processes that are gone. The root may be on another volume:
/// FSEvents event ids are system-wide, not per volume, and a stream delivers
/// its events in event-id order, so the probe orders against changes under
/// the root all the same.
pub(crate) struct Sentinel {
    /// The directory the sentinel directories are made in, as given.
    requested: PathBuf,
    /// That directory as FSEvents reports it (`/var` is `/private/var`).
    pub(crate) parent: PathBuf,
    /// The directory, what its probes are, and where the event callback is
    /// with them, shared with the callback.
    pub(crate) state: Arc<Mutex<ProbeState>>,
}

/// What the event callback knows of a [`Sentinel`]'s probes.
///
/// Every probe of a round trip is written and removed before the round trip
/// returns, so in event-id order each event of it comes before every change
/// made after that round trip, timed out or not: any probe of the current
/// directory numbered up to the last written may clear pending changes. A
/// round trip writes a new number on each retry and completes when a probe
/// numbered from its first onward arrives, as each was written after the
/// round trip began.
pub(crate) struct ProbeState {
    /// The sentinel directory now; events elsewhere under
    /// [`Sentinel::parent`] are dropped.
    dir: PathBuf,
    /// The number of the last probe written; each write takes the next.
    written: usize,
    /// The highest probe number whose event has arrived.
    reached: usize,
}

impl ProbeState {
    /// What the event callback does with `path` under [`Sentinel::parent`]:
    /// a probe of the current directory numbered from 1 up to the last
    /// written clears `pending` and is recorded as reached. Anything else,
    /// such as a probe of an earlier sentinel directory, does nothing.
    pub(crate) fn on_probe(&mut self, path: &Path, pending: &Mutex<Pending>) {
        if path.parent() != Some(self.dir.as_path()) {
            return;
        }
        let m = probe_number(path);
        if m == 0 || m > self.written {
            return;
        }
        pending.lock().unwrap().clear();
        self.reached = self.reached.max(m);
    }
}

impl Sentinel {
    /// A new sentinel in `dir` (made if need be), after sweeping those of
    /// processes that are gone.
    pub(crate) fn new_in(dir: &Path) -> io::Result<Sentinel> {
        let parent = private_dir(dir)?;
        sweep(&parent);
        let sentinel_dir = make_sentinel_dir(&parent)?;
        Ok(Sentinel {
            requested: dir.to_path_buf(),
            parent,
            state: Arc::new(Mutex::new(ProbeState {
                dir: sentinel_dir,
                written: 0,
                reached: 0,
            })),
        })
    }

    pub(crate) fn dir(&self) -> PathBuf {
        self.state.lock().unwrap().dir.clone()
    }

    /// Replaces a sentinel directory that is gone with a new one, once `add`
    /// has added it to the stream. When `add` fails the new directory is
    /// removed and the sentinel keeps the one that is gone, so the next
    /// round trip fails as this one did and renews again.
    pub(crate) fn renew(&mut self, add: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
        let dir = make_sentinel_dir(&private_dir(&self.requested)?)?;
        if let Err(e) = add(&dir) {
            remove_sentinel_dir(&dir);
            return Err(e);
        }
        self.state.lock().unwrap().dir = dir;
        Ok(())
    }

    /// Writes probe `probe-<n>`, a number no probe had, and waits up to
    /// [`PROBE_TIMEOUT`] for the stream to report it, writing a probe with
    /// the next number every 200 ms in case an event is lost. The event
    /// callback clears `pending` when a probe arrives (see [`ProbeState`]),
    /// so every change made before the call is discarded and none made after
    /// it returns. Returns whether a probe came back; when none did,
    /// `pending` is cleared now, and a late probe event clears it again when
    /// it comes. Fails when a probe cannot be written.
    pub(crate) fn round_trip(&mut self, pending: &Mutex<Pending>) -> io::Result<bool> {
        self.round_trip_within(pending, PROBE_TIMEOUT)
    }

    /// [`Sentinel::round_trip`], waiting up to `timeout`.
    fn round_trip_within(
        &mut self,
        pending: &Mutex<Pending>,
        timeout: Duration,
    ) -> io::Result<bool> {
        let first = self.state.lock().unwrap().written + 1;
        let start = Instant::now();
        let mut probes = Vec::new();
        let mut last_write: Option<Instant> = None;
        let result = loop {
            if last_write.is_none_or(|w| w.elapsed() > PROBE_RETRY) {
                let probe = {
                    let mut st = self.state.lock().unwrap();
                    st.written += 1;
                    st.dir.join(format!("probe-{}", st.written))
                };
                probes.push(probe.clone());
                if let Err(e) = write_probe(&probe) {
                    break Err(e);
                }
                last_write = Some(Instant::now());
            }
            std::thread::sleep(Duration::from_millis(5));
            // Before the timeout, so a probe that came in while this thread
            // was descheduled past it still counts.
            if self.state.lock().unwrap().reached >= first {
                break Ok(true);
            }
            if start.elapsed() > timeout {
                break Ok(false);
            }
        };
        if !matches!(result, Ok(true)) {
            pending.lock().unwrap().clear();
        }
        for probe in probes {
            let _ = std::fs::remove_file(probe);
        }
        result
    }
}

impl Drop for Sentinel {
    fn drop(&mut self) {
        remove_sentinel_dir(&self.dir());
    }
}

/// Removes the sentinel directory `dir`: unlinks the probe files in it, then
/// the directory itself only if that leaves it empty, so nothing else that
/// is there goes with it.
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

/// The directory `dir` the sentinel directories go in, made with mode 0700
/// (its parents as need be) and spelled as FSEvents reports it. Fails unless
/// it is a real directory (not a symbolic link) of this user.
fn private_dir(dir: &Path) -> io::Result<PathBuf> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    let created = {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(dir)
    };
    #[cfg(not(unix))]
    let created = std::fs::create_dir(dir);
    match created {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let m = std::fs::symlink_metadata(dir)?;
    #[cfg(unix)]
    // SAFETY: getuid has no preconditions and cannot fail.
    let owned = std::os::unix::fs::MetadataExt::uid(&m) == unsafe { libc::getuid() };
    #[cfg(not(unix))]
    let owned = true;
    if !m.file_type().is_dir() || !owned {
        return Err(io::Error::other(format!(
            "{} is not a directory of this user",
            dir.display()
        )));
    }
    dir.canonicalize()
}

/// Writes a byte to probe `path`, creating it, without following a symbolic
/// link there, blocking on a FIFO there (both fail instead) or truncating
/// what is there.
fn write_probe(path: &Path) -> io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    options.open(path)?.write_all(b"x")
}

/// A new sentinel directory `<pid>-<n>` in `parent`, with an `n` this
/// process has not used before: a sentinel dropped earlier in the process
/// may still get late events, which must not reach a new one.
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

/// Removes the sentinel directories in `parent` of processes that are gone,
/// left by a process that was killed, with [`remove_sentinel_dir`].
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

    /// The directory sentinels go in, under a fresh `base`.
    #[cfg(unix)]
    fn fswatch_dir(base: &tempfile::TempDir) -> PathBuf {
        base.path().join("aspect").join("fswatch")
    }

    /// The sentinels' directory is made, with its parents, as a directory of
    /// this user with mode 0700; a sentinel is removed on drop and that
    /// directory stays.
    #[cfg(unix)]
    #[test]
    fn a_sentinel_is_a_private_directory_removed_on_drop() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let base = tempfile::tempdir().unwrap();
        let s = Sentinel::new_in(&fswatch_dir(&base)).unwrap();
        let dir = s.dir();
        assert!(dir.is_dir());
        assert_eq!(dir.parent(), Some(s.parent.as_path()));
        let m = std::fs::symlink_metadata(&s.parent).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, 0o700);
        // SAFETY: getuid has no preconditions and cannot fail.
        assert_eq!(m.uid(), unsafe { libc::getuid() });
        let parent = s.parent.clone();
        drop(s);
        assert!(!dir.exists());
        assert!(parent.is_dir(), "the sentinels' directory stays");
    }

    /// A symbolic link where the sentinels' directory goes is refused, and
    /// nothing it points at is touched.
    #[cfg(unix)]
    #[test]
    fn a_symlink_for_the_sentinels_directory_is_refused() {
        let base = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let dir = fswatch_dir(&base);
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), &dir).unwrap();
        let err = Sentinel::new_in(&dir).err().expect("refused");
        assert!(err.to_string().contains("not a directory"), "{err}");
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    }

    /// A symbolic link at the next probe's path is not followed: the round
    /// trip fails, and the file it points at is left as it was.
    #[cfg(unix)]
    #[test]
    fn a_probe_symlink_is_not_followed() {
        let base = tempfile::tempdir().unwrap();
        let victim = tempfile::tempdir().unwrap();
        let target = victim.path().join("keep.txt");
        std::fs::write(&target, "keep").unwrap();
        let mut s = Sentinel::new_in(&fswatch_dir(&base)).unwrap();
        std::os::unix::fs::symlink(&target, s.dir().join("probe-1")).unwrap();
        let pending = Mutex::new(Pending::default());
        assert!(s.round_trip(&pending).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
    }

    /// A FIFO at the next probe's path fails the round trip at once rather
    /// than blocking it on an open no reader will ever finish.
    #[cfg(unix)]
    #[test]
    fn a_probe_fifo_fails_without_blocking() {
        use std::os::unix::ffi::OsStrExt;
        let base = tempfile::tempdir().unwrap();
        let mut s = Sentinel::new_in(&fswatch_dir(&base)).unwrap();
        let fifo = std::ffi::CString::new(s.dir().join("probe-1").as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo` is a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let pending = Mutex::new(Pending::default());
            let _ = tx.send(s.round_trip(&pending).map_err(|e| e.kind()));
        });
        let result = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the round trip blocked on the FIFO");
        assert!(result.is_err(), "{result:?}");
    }

    /// Making a sentinel removes those of processes that are gone, and only
    /// real directories: a symbolic link of that name is left, as is what it
    /// points at.
    #[cfg(unix)]
    #[test]
    fn sentinels_of_gone_processes_are_swept() {
        let base = tempfile::tempdir().unwrap();
        let first = Sentinel::new_in(&fswatch_dir(&base)).unwrap();
        let parent = first.parent.clone();
        let gone = parent.join("999999999-0");
        std::fs::create_dir(&gone).unwrap();
        std::fs::write(gone.join("probe-1"), "").unwrap();
        let other = tempfile::tempdir().unwrap();
        std::fs::write(other.path().join("keep.txt"), "x").unwrap();
        std::fs::write(other.path().join("probe-1"), "").unwrap();
        let link = parent.join("999999998-0");
        std::os::unix::fs::symlink(other.path(), &link).unwrap();
        let second = Sentinel::new_in(&fswatch_dir(&base)).unwrap();
        assert!(!gone.exists(), "a gone process's sentinel is swept");
        assert!(first.dir().is_dir(), "this process's sentinels stay");
        assert!(second.dir().is_dir());
        assert!(std::fs::symlink_metadata(&link).is_ok());
        assert!(other.path().join("keep.txt").is_file());
        assert!(
            other.path().join("probe-1").is_file(),
            "the sweep followed a link"
        );
    }

    /// A sentinel name is never used twice in a process: a dropped
    /// sentinel's late probes must not reach a new one.
    #[cfg(unix)]
    #[test]
    fn sentinel_names_are_not_reused_in_a_process() {
        let base = tempfile::tempdir().unwrap();
        let a = Sentinel::new_in(&fswatch_dir(&base)).unwrap();
        let a_dir = a.dir();
        drop(a);
        let b = Sentinel::new_in(&fswatch_dir(&base)).unwrap();
        assert_ne!(b.dir(), a_dir);
    }

    /// A renewal whose `add` fails removes the directory it made and keeps
    /// the one that is gone, so the next round trip fails as before and
    /// renews again; one whose `add` succeeds moves the sentinel there.
    #[cfg(unix)]
    #[test]
    fn a_renewal_that_cannot_be_added_is_undone() {
        let base = tempfile::tempdir().unwrap();
        let mut s = Sentinel::new_in(&fswatch_dir(&base)).unwrap();
        let gone = s.dir();
        std::fs::remove_dir(&gone).unwrap();
        let pending = Mutex::new(Pending::default());
        let first = s.round_trip(&pending).unwrap_err();
        assert_eq!(first.kind(), io::ErrorKind::NotFound);
        let mut made = None;
        let err = s
            .renew(|dir| {
                made = Some(dir.to_path_buf());
                Err(io::Error::other("cannot add"))
            })
            .unwrap_err();
        assert_eq!(err.to_string(), "cannot add");
        let made = made.expect("add was called");
        assert!(!made.exists(), "the new directory was left");
        assert_eq!(s.dir(), gone);
        let again = s.round_trip(&pending).unwrap_err();
        assert_eq!(again.kind(), io::ErrorKind::NotFound);
        s.renew(|_| Ok(())).unwrap();
        assert_ne!(s.dir(), gone);
        assert!(s.dir().is_dir());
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
    /// directory, or another file clears nothing and reaches nothing; a
    /// written probe clears and is reached.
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

    /// A late probe of a round trip that timed out still clears what came
    /// before it, as each of its events precedes every change made after
    /// that round trip returned, but does not complete a later round trip
    /// (here one whose first probe is 2, retried as 3); any probe of that
    /// round trip's numbers does, and an earlier one arriving after it does
    /// not lower what was reached.
    #[test]
    fn a_late_probe_still_clears() {
        let (mut st, pending) = probes(3);
        let first = 2;
        change(&pending);
        st.on_probe(Path::new("/s/1-7/probe-1"), &pending);
        assert!(!kept(&pending), "a late probe did not clear");
        assert!(
            st.reached < first,
            "a late probe completed a later round trip"
        );
        change(&pending);
        st.on_probe(Path::new("/s/1-7/probe-2"), &pending);
        assert!(!kept(&pending));
        assert!(st.reached >= first);
        st.on_probe(Path::new("/s/1-7/probe-1"), &pending);
        assert_eq!(st.reached, 2);
    }

    /// A round trip whose first probe is lost completes when the probe of a
    /// retry, written under the next number, comes back.
    #[cfg(unix)]
    #[test]
    fn a_retry_probe_completes_the_round_trip() {
        let base = tempfile::tempdir().unwrap();
        let mut s = Sentinel::new_in(&fswatch_dir(&base)).unwrap();
        let pending = Arc::new(Mutex::new(Pending::default()));
        change(&pending);
        let retry = s.dir().join("probe-2");
        let state = Arc::clone(&s.state);
        let sink = Arc::clone(&pending);
        // Stands in for a stream that loses probe 1's event.
        let deliver = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !retry.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            state.lock().unwrap().on_probe(&retry, &sink);
        });
        let came_back = s
            .round_trip_within(&pending, Duration::from_secs(30))
            .unwrap();
        deliver.join().unwrap();
        assert!(
            came_back,
            "the retry's probe did not complete the round trip"
        );
        assert!(!kept(&pending));
        assert_eq!(
            std::fs::read_dir(s.dir()).unwrap().count(),
            0,
            "probes left"
        );
    }

    /// A probe that is in by the time the round trip finds its timeout
    /// passed still completes it: here one reached before the round trip
    /// begins stands in for one that arrived while it slept past the
    /// timeout.
    #[cfg(unix)]
    #[test]
    fn a_probe_in_when_the_timeout_passes_completes_the_round_trip() {
        let base = tempfile::tempdir().unwrap();
        let mut s = Sentinel::new_in(&fswatch_dir(&base)).unwrap();
        s.state.lock().unwrap().reached = 1;
        let pending = Mutex::new(Pending::default());
        assert!(s.round_trip_within(&pending, Duration::ZERO).unwrap());
    }

    /// A round trip none of whose probes comes back (no stream watches the
    /// sentinel here) gives up after the timeout, clears then, and removes
    /// its probes, even with an earlier round trip's probe reached.
    #[cfg(unix)]
    #[test]
    fn a_round_trip_without_its_probe_times_out_and_clears() {
        let base = tempfile::tempdir().unwrap();
        let mut s = Sentinel::new_in(&fswatch_dir(&base)).unwrap();
        {
            let mut st = s.state.lock().unwrap();
            st.written = 4;
            st.reached = 4;
        }
        let pending = Mutex::new(Pending::default());
        change(&pending);
        assert!(
            !s.round_trip_within(&pending, Duration::from_millis(500))
                .unwrap()
        );
        assert!(!kept(&pending));
        assert!(s.state.lock().unwrap().written > 5, "no retry was written");
        assert_eq!(
            std::fs::read_dir(s.dir()).unwrap().count(),
            0,
            "probes left"
        );
    }

    /// The sweep leaves the sentinel of a process that is alive, even one it
    /// may not signal (pid 1).
    #[cfg(unix)]
    #[test]
    fn the_sweep_keeps_sentinels_of_live_processes() {
        let base = tempfile::tempdir().unwrap();
        let s = Sentinel::new_in(&fswatch_dir(&base)).unwrap();
        let live = s.parent.join("1-0");
        std::fs::create_dir(&live).unwrap();
        let _again = Sentinel::new_in(&fswatch_dir(&base)).unwrap();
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
