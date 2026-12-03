//! [`crate::Backend::Notify`]: in-process watcher via the `notify` crate.
//!
//! A subscription is live when [`subscribe`] returns, when the backend can
//! confirm it: every change made after it returns is reported. inotify
//! watches are live once added. An FSEvents stream is not: fseventsd
//! registers it asynchronously, so a change made just after
//! `FSEventStreamStart` can predate the stream's start and never be
//! delivered, and every further path added to the stream stops it and starts
//! a new one, which loses what the old one had not delivered yet. So with
//! FSEvents the root is watched recursively by one stream (FSEvents does not
//! traverse symlinks, so the per-directory registration inotify needs is not
//! needed), which also watches a private [`Sentinel`] directory. FSEvents
//! delivers a stream's events in event-id order, so when a probe written
//! there comes back, the stream has delivered every change made before the
//! probe and will deliver every change made after it. [`subscribe`] waits
//! for one round trip, and a drain is one round trip that keeps the stream;
//! the event callback clears pending changes at the probe itself.
//!
//! A round trip that does not complete within [`PROBE_TIMEOUT`], or a
//! sentinel that cannot be made, leaves the watch unconfirmed rather than
//! failed: it goes on, and [`Subscription::notice`] says so once.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use notify::event::{ModifyKind, RenameMode};
use notify::{
    Config as NotifyConfig, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    WatcherKind,
};

use crate::debounce::Pending;
use crate::{ChangeBatch, ChangeKind, Subscription, WatchConfig, WatchError, ignored, non_empty};

pub(crate) fn subscribe(config: WatchConfig) -> Result<Box<dyn Subscription>, WatchError> {
    subscribe_with(config, &std::env::temp_dir())
}

/// [`subscribe`], making the sentinel under `sentinel_base`.
fn subscribe_with(
    config: WatchConfig,
    sentinel_base: &Path,
) -> Result<Box<dyn Subscription>, WatchError> {
    let pending = Arc::new(Mutex::new(Pending::default()));
    let error = Arc::new(Mutex::new(None));
    let new_dirs = Arc::new(Mutex::new(Vec::new()));
    let fsevents = <RecommendedWatcher as Watcher>::kind() == WatcherKind::Fsevent;
    let mut notice = None;
    let mut sentinel = None;
    if fsevents {
        match Sentinel::new_in(sentinel_base) {
            Ok(s) => sentinel = Some(s),
            Err(e) => {
                notice = Some(unconfirmed(&format!(
                    "cannot make a sentinel directory: {e}"
                )))
            }
        }
    }
    let mut watcher = create_watcher(
        &config,
        &pending,
        &error,
        &new_dirs,
        fsevents,
        sentinel.as_ref(),
    )?;
    if let Some(s) = &sentinel
        && let Err(e) = watcher.watch(&s.dir(), RecursiveMode::NonRecursive)
    {
        notice = Some(unconfirmed(&format!(
            "cannot watch the sentinel directory: {e}"
        )));
        sentinel = None;
    }
    if let Some(s) = &mut sentinel {
        // What arrives before the probe predates the subscription, such as
        // FSEvents replaying the creation of a just-made root.
        match s.round_trip(&pending) {
            Ok(true) => {}
            Ok(false) => {
                notice = Some(unconfirmed(&format!(
                    "no probe came back within {PROBE_TIMEOUT:?}"
                )))
            }
            Err(e) => notice = Some(unconfirmed(&format!("cannot write a probe: {e}"))),
        }
    }
    Ok(Box::new(NotifySubscription {
        watcher: Some(watcher),
        pending,
        error,
        new_dirs,
        config,
        fsevents,
        sentinel,
        notice,
    }))
}

/// The notice of a watch that could not confirm it is live, for `why`.
fn unconfirmed(why: &str) -> String {
    format!(
        "the file watcher has not confirmed it is running, so a change made in the next moments may be reported late or missed. {why}"
    )
}

/// How long a probe's round trip ([`Sentinel::round_trip`]) may take, when
/// subscribing and when draining. A busy fseventsd delivers seconds late;
/// past this the watch goes on unconfirmed.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// A directory of the subscription's own that the FSEvents stream also
/// watches; a probe written there shows when the stream has delivered every
/// change before it.
///
/// It lives in `aspect-fswatch-<uid>` under the temporary directory, a
/// directory made with mode 0700 and checked, when a sentinel is made, to be
/// a real directory of this user with no group or other permission bits, as
/// `<pid>-<n>`, a name the process never uses twice, made with a plain
/// `create_dir`, so no one else can plant an entry in the way. Removed on
/// drop; making one removes those of processes that are gone. Removal
/// ([`remove_sentinel_dir`]) unlinks only probe files and then the empty
/// directory, so even a path redirected after the check loses nothing else.
struct Sentinel {
    /// The per-user directory, as FSEvents reports it (`/var` is
    /// `/private/var`).
    parent: PathBuf,
    /// The directory, what its probes are, and where the event callback is
    /// with them, shared with the callback.
    state: Arc<Mutex<ProbeState>>,
    /// The number of the last probe written; each round trip writes the next.
    last: usize,
}

/// What the event callback knows of a [`Sentinel`]'s probes.
struct ProbeState {
    /// The sentinel directory now; events under the per-user directory
    /// elsewhere are dropped.
    dir: PathBuf,
    /// When not 0, the number of the probe whose arrival clears pending
    /// changes; only that exact probe does, as a late probe of an earlier
    /// round trip says nothing about this one.
    clear_at: usize,
    /// The number of the last probe that arrived while it was `clear_at`.
    reached: usize,
}

impl ProbeState {
    /// What the event callback does with `path` under the per-user
    /// directory: when it is the awaited probe of the current directory,
    /// clears `pending` and records it as reached.
    fn on_probe(&mut self, path: &Path, pending: &Mutex<Pending>) {
        if self.clear_at == 0 || path.parent() != Some(self.dir.as_path()) {
            return;
        }
        if probe_number(path) == self.clear_at {
            pending.lock().unwrap().clear();
            self.reached = self.clear_at;
            self.clear_at = 0;
        }
    }
}

impl Sentinel {
    fn new_in(base: &Path) -> io::Result<Sentinel> {
        let parent = per_user_dir(base)?;
        sweep(&parent);
        let dir = make_sentinel_dir(&parent)?;
        Ok(Sentinel {
            parent,
            state: Arc::new(Mutex::new(ProbeState {
                dir,
                clear_at: 0,
                reached: 0,
            })),
            last: 0,
        })
    }

    fn dir(&self) -> PathBuf {
        self.state.lock().unwrap().dir.clone()
    }

    /// Replaces a sentinel directory that is gone with a new one, which the
    /// caller adds to the stream.
    fn renew(&mut self) -> io::Result<PathBuf> {
        let dir = make_sentinel_dir(&per_user_dir(self.parent.parent().unwrap_or(&self.parent))?)?;
        self.state.lock().unwrap().dir = dir.clone();
        Ok(dir)
    }

    /// Writes probe `probe-<n>`, a number no probe had, and waits up to
    /// [`PROBE_TIMEOUT`] for the stream to report that exact probe, writing
    /// it again every 200 ms in case an event is lost. The event callback
    /// clears `pending` when the probe arrives, so every change made before
    /// the call is discarded and none made after it returns. Returns whether
    /// the probe came back; when it did not, `pending` is cleared now
    /// instead. Fails when the probe cannot be written.
    fn round_trip(&mut self, pending: &Mutex<Pending>) -> io::Result<bool> {
        self.last += 1;
        let n = self.last;
        let probe = {
            let mut st = self.state.lock().unwrap();
            st.clear_at = n;
            st.dir.join(format!("probe-{n}"))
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
                if let Err(e) = std::fs::write(&probe, "") {
                    result = Err(e);
                    break;
                }
                written = Some(Instant::now());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if !matches!(result, Ok(true)) {
            self.state.lock().unwrap().clear_at = 0;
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
/// the directory itself only if that leaves it empty. Nothing is followed,
/// and nothing but probe files and an empty directory can go.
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
/// mode 0700 if need be, as FSEvents spells it. Fails unless it is a real
/// directory (not a symbolic link) owned by this user with no group or other
/// permission bits.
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
    let m = std::fs::symlink_metadata(&dir)?;
    if !m.file_type().is_dir() || m.uid() != uid || m.mode() & 0o077 != 0 {
        return Err(io::Error::other(format!(
            "{} is not a directory only this user may enter",
            dir.display()
        )));
    }
    Ok(dir)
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
fn process_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 checks for the process without sending anything.
    let sent = unsafe { libc::kill(pid, 0) } == 0;
    sent || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// The number of probe file `path` (`probe-<n>`), or 0 for any other path.
fn probe_number(path: &Path) -> usize {
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix("probe-"))
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

/// A watcher over `config.root` feeding `pending`: with `fsevents`, one
/// recursive stream over the root, to which the caller adds the sentinel's
/// directory (see the module docs); without, the per-directory watches of
/// [`watch_root`]. The callback hands events under the sentinel's per-user
/// directory to it and no one else.
fn create_watcher(
    config: &WatchConfig,
    pending: &Arc<Mutex<Pending>>,
    error: &Arc<Mutex<Option<String>>>,
    new_dirs: &Arc<Mutex<Vec<PathBuf>>>,
    fsevents: bool,
    sentinel: Option<&Sentinel>,
) -> Result<RecommendedWatcher, WatchError> {
    let probes = sentinel.map(|s| (s.parent.clone(), Arc::clone(&s.state)));
    let ignore_prefixes = config.ignore_prefixes.clone();
    let root = config.root.clone();
    let canonical_root = root
        .canonicalize()
        .map_err(|e| WatchError::Backend(format!("cannot canonicalize {root:?}: {e}")))?;
    let sink = Arc::clone(pending);
    let error_sink = Arc::clone(error);
    let new_dirs_sink = Arc::clone(new_dirs);
    let mut watcher = RecommendedWatcher::new(
        move |res: Result<Event, notify::Error>| match res {
            Ok(event)
                if probes.as_ref().is_some_and(|(parent, _)| {
                    event.paths.iter().any(|p| p.starts_with(parent))
                }) =>
            {
                let (_, state) = probes.as_ref().expect("matched above");
                let mut st = state.lock().unwrap();
                for p in &event.paths {
                    st.on_probe(p, &sink);
                }
            }
            Ok(mut event) => {
                // Native backends may canonicalize watched paths (notably
                // FSEvents turns /tmp into /private/tmp). Re-root them at the
                // caller-spelled root so ignore prefixes and consumers see a
                // consistent path vocabulary across backends.
                for path in &mut event.paths {
                    if let Ok(relative) = path.strip_prefix(&canonical_root) {
                        *path = root.join(relative);
                    }
                }
                // A directory appearing directly under the root (created or
                // renamed in) needs its own recursive watch where the root
                // itself is watched non-recursively (see watch_root);
                // registration happens on the next try_recv, which owns the
                // watcher.
                if !fsevents
                    && matches!(
                        event.kind,
                        EventKind::Create(_)
                            | EventKind::Modify(ModifyKind::Name(
                                RenameMode::To | RenameMode::Both | RenameMode::Any
                            ))
                    )
                {
                    for path in &event.paths {
                        if path.parent() == Some(root.as_path()) && !ignored(path, &ignore_prefixes)
                        {
                            new_dirs_sink.lock().unwrap().push(path.clone());
                        }
                    }
                }
                ingest(&mut sink.lock().unwrap(), &event, &ignore_prefixes)
            }
            // Backend errors (queue overflow, watch-limit exhaustion) mean
            // events may have been missed and the watch may stay degraded.
            // Surface the error through try_recv rather than silence.
            Err(e) => {
                error_sink.lock().unwrap().get_or_insert(e.to_string());
            }
        },
        NotifyConfig::default().with_follow_symlinks(false),
    )
    .map_err(|e| WatchError::Backend(e.to_string()))?;
    if fsevents {
        watcher
            .watch(&config.root, RecursiveMode::Recursive)
            .map_err(|e| WatchError::Backend(e.to_string()))?;
    } else {
        watch_root(&mut watcher, &config.root, &config.ignore_prefixes)?;
    }
    Ok(watcher)
}

/// Watch `root` without recursing through ignored or symlinked entries, for
/// inotify and the other backends that register a watch per directory.
///
/// A blanket recursive watch would traverse the bazel convenience symlinks
/// into the execroot on backends that follow symlinks while walking (inotify):
/// `ignore_prefixes` filter events, not watch registrations, so that would
/// exhaust watch descriptors on large outputs. Instead: the root itself is
/// watched non-recursively (top-level files and new entries), and each
/// non-ignored, non-symlink top-level directory gets its own recursive watch.
fn watch_root(
    watcher: &mut RecommendedWatcher,
    root: &Path,
    ignore_prefixes: &[PathBuf],
) -> Result<(), WatchError> {
    watcher
        .watch(root, RecursiveMode::NonRecursive)
        .map_err(|e| WatchError::Backend(e.to_string()))?;
    let entries = std::fs::read_dir(root).map_err(|e| WatchError::Backend(e.to_string()))?;
    for entry in entries {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if ignored(&path, ignore_prefixes) {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            watcher
                .watch(&path, RecursiveMode::Recursive)
                .map_err(|e| WatchError::Backend(e.to_string()))?;
        }
    }
    Ok(())
}

/// Records what `event` changed in `pending`, leaving out paths under
/// `ignore_prefixes`. A rescan, which says events were lost under its paths,
/// is left out too when every path it names is ignored: a single recursive
/// stream also reports overflow in ignored trees such as `.git`.
fn ingest(pending: &mut Pending, event: &Event, ignore_prefixes: &[PathBuf]) {
    if event.need_rescan() {
        if event.paths.is_empty() || !event.paths.iter().all(|p| ignored(p, ignore_prefixes)) {
            pending.record_rescan();
        }
        return;
    }
    let kinds: &[ChangeKind] = match event.kind {
        EventKind::Access(_) => return,
        EventKind::Create(_) => &[ChangeKind::Created],
        EventKind::Remove(_) => &[ChangeKind::Removed],
        EventKind::Modify(ModifyKind::Name(RenameMode::From)) => &[ChangeKind::Removed],
        EventKind::Modify(ModifyKind::Name(RenameMode::To)) => &[ChangeKind::Created],
        // Rename with both endpoints in one event: paths are [from, to].
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
            &[ChangeKind::Removed, ChangeKind::Created]
        }
        // An ambiguous rename with both endpoints: same shape as Both. With a
        // single path the destination may be unreported (kqueue); Modified
        // plus the on-disk reconciliation below recovers the removal side.
        EventKind::Modify(ModifyKind::Name(RenameMode::Any)) if event.paths.len() == 2 => {
            &[ChangeKind::Removed, ChangeKind::Created]
        }
        EventKind::Modify(_) | EventKind::Any | EventKind::Other => &[ChangeKind::Modified],
    };
    for (i, path) in event.paths.iter().enumerate() {
        if ignored(path, ignore_prefixes) {
            continue;
        }
        // When kinds has one entry it applies to every path; otherwise zip.
        let kind = if kinds.len() == 1 {
            kinds[0]
        } else {
            kinds[i.min(kinds.len() - 1)]
        };
        pending.record(path.clone(), kind);
    }
}

/// FSEvents coalesces flags per path (a created-then-removed file can surface
/// as `Created`), so event kinds alone are untrustworthy. Settle each change
/// against what is actually on disk. Only a definitive NotFound downgrades to
/// Removed; a permission or transient I/O error keeps the reported kind.
fn reconcile(mut batch: ChangeBatch) -> ChangeBatch {
    for change in &mut batch.changes {
        change.kind = match std::fs::symlink_metadata(&change.path) {
            Ok(_) if change.kind == ChangeKind::Removed => ChangeKind::Modified,
            Ok(_) => change.kind,
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.kind() == std::io::ErrorKind::NotADirectory =>
            {
                ChangeKind::Removed
            }
            Err(_) => change.kind,
        };
    }
    batch
}

struct NotifySubscription {
    watcher: Option<RecommendedWatcher>,
    pending: Arc<Mutex<Pending>>,
    error: Arc<Mutex<Option<String>>>,
    new_dirs: Arc<Mutex<Vec<PathBuf>>>,
    config: WatchConfig,
    /// Whether the watcher is an FSEvents stream (see the module docs).
    fsevents: bool,
    /// The stream's sentinel, when it could be made.
    sentinel: Option<Sentinel>,
    /// What the user should know about the watch, until taken.
    notice: Option<String>,
}

impl Subscription for NotifySubscription {
    fn try_recv(&mut self) -> Result<Option<ChangeBatch>, WatchError> {
        if let Some(err) = self.error.lock().unwrap().take() {
            return Err(WatchError::Backend(err));
        }
        // Register recursive watches for directories that appeared under a
        // root since the last poll. Contents written before the watch lands
        // are covered by the directory's own Created event, which consumers
        // treat as a change to act on. Drained before registering: holding
        // the mutex across watch() could deadlock against the event-callback
        // thread taking the same lock.
        let pending_dirs: Vec<PathBuf> = self.new_dirs.lock().unwrap().drain(..).collect();
        for dir in pending_dirs {
            // symlink_metadata: a symlink to a directory must not get its
            // target recursively watched.
            let is_dir = std::fs::symlink_metadata(&dir)
                .map(|m| m.file_type().is_dir())
                .unwrap_or(false);
            if !is_dir {
                continue;
            }
            if let Err(e) = self
                .watcher
                .as_mut()
                .expect("watcher is present outside drain")
                .watch(&dir, RecursiveMode::Recursive)
            {
                // A vanished path is a benign race; anything else leaves the
                // subscription silently incomplete, so surface it.
                if dir.exists() {
                    self.error.lock().unwrap().get_or_insert(e.to_string());
                }
            }
        }
        let batch = self
            .pending
            .lock()
            .unwrap()
            .try_take(self.config.debounce, self.config.max_delay);
        Ok(batch.map(reconcile).and_then(non_empty))
    }

    fn notice(&mut self) -> Option<String> {
        self.notice.take()
    }

    fn drain(&mut self) {
        if self.fsevents {
            // A probe's round trip clears at the probe, keeping the stream.
            // A sentinel directory that is gone (a cleaned temporary
            // directory) is made again and added to the stream first.
            let Some(sentinel) = &mut self.sentinel else {
                self.pending.lock().unwrap().clear();
                return;
            };
            match sentinel.round_trip(&self.pending) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    let old = sentinel.dir();
                    let renewed = sentinel.renew().and_then(|dir| {
                        let watcher = self.watcher.as_mut().expect("watcher is present");
                        let _ = watcher.unwatch(&old);
                        watcher
                            .watch(&dir, RecursiveMode::NonRecursive)
                            .map_err(io::Error::other)
                    });
                    if renewed.is_err() || !matches!(sentinel.round_trip(&self.pending), Ok(true)) {
                        self.pending.lock().unwrap().clear();
                    }
                }
                _ => {}
            }
            return;
        }
        // notify's inotify backend requests shutdown on drop without waiting
        // for callbacks to stop. Give the new watcher separate event state so
        // callbacks from the old watcher cannot add events after the drain.
        drop(self.watcher.take());
        self.pending = Arc::new(Mutex::new(Pending::default()));
        self.new_dirs = Arc::new(Mutex::new(Vec::new()));
        self.error = Arc::new(Mutex::new(None));
        match create_watcher(
            &self.config,
            &self.pending,
            &self.error,
            &self.new_dirs,
            false,
            None,
        ) {
            Ok(watcher) => {
                self.watcher = Some(watcher);
                self.pending.lock().unwrap().clear();
                self.new_dirs.lock().unwrap().clear();
            }
            Err(e) => {
                let WatchError::Backend(message) = e;
                self.error.lock().unwrap().replace(message);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_numbers_come_from_probe_file_names() {
        assert_eq!(probe_number(Path::new("/s/probe-7")), 7);
        assert_eq!(probe_number(Path::new("/s/probe-12345")), 12345);
        assert_eq!(probe_number(Path::new("/s/probe-")), 0);
        assert_eq!(probe_number(Path::new("/s/probe-x")), 0);
        assert_eq!(probe_number(Path::new("/s/other")), 0);
        assert_eq!(probe_number(Path::new("/s")), 0);
    }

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

    fn fs_mode(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::symlink_metadata(p).unwrap().permissions().mode()
    }

    /// A symbolic link planted where the per-user directory goes is refused,
    /// and nothing it points at is touched, then or on drop.
    #[test]
    fn a_planted_symlink_is_refused_and_its_target_left_alone() {
        let base = tempfile::tempdir().unwrap();
        let victim = tempfile::tempdir().unwrap();
        std::fs::write(victim.path().join("keep.txt"), "x").unwrap();
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        std::os::unix::fs::symlink(
            victim.path(),
            base.path().join(format!("aspect-fswatch-{uid}")),
        )
        .unwrap();
        let err = Sentinel::new_in(base.path()).err().expect("refused");
        assert!(
            err.to_string().contains("only this user may enter"),
            "{err}"
        );
        assert!(victim.path().join("keep.txt").is_file());
        assert_eq!(std::fs::read_dir(victim.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_per_user_directory_others_may_enter_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().unwrap();
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        let dir = base.path().join(format!("aspect-fswatch-{uid}"));
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Sentinel::new_in(base.path()).is_err());
    }

    /// Making a sentinel removes those of processes that are gone, and only
    /// real directories: a symbolic link of that name is left, as is what it
    /// points at.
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
        let link = parent.join("999999998-0");
        std::os::unix::fs::symlink(victim.path(), &link).unwrap();
        let second = Sentinel::new_in(base.path()).unwrap();
        assert!(!gone.exists(), "a gone process's sentinel is swept");
        assert!(first.dir().is_dir(), "this process's sentinels stay");
        assert!(second.dir().is_dir());
        assert!(std::fs::symlink_metadata(&link).is_ok());
        assert!(victim.path().join("keep.txt").is_file());
    }

    fn rescan(path: &Path) -> Event {
        Event::new(EventKind::Other)
            .set_flag(notify::event::Flag::Rescan)
            .add_path(path.to_path_buf())
    }

    /// A rescan under an ignored tree (`.git` overflowing) reaches no one; a
    /// rescan of the root, of a kept path, or of no path does.
    #[test]
    fn a_rescan_of_an_ignored_tree_is_left_out() {
        let ignore = [PathBuf::from("/r/.git")];
        let take = |event: Event| {
            let mut pending = Pending::default();
            ingest(&mut pending, &event, &ignore);
            pending
                .try_take(Duration::ZERO, Duration::ZERO)
                .is_some_and(|b| b.rescan)
        };
        assert!(!take(rescan(Path::new("/r/.git/objects"))));
        assert!(take(rescan(Path::new("/r"))));
        assert!(take(rescan(Path::new("/r/src"))));
        assert!(take(
            Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan)
        ));
    }

    /// A sentinel name is never used twice in a process: a dropped
    /// sentinel's late probes must not reach a new one.
    #[test]
    fn sentinel_names_are_not_reused_in_a_process() {
        let base = tempfile::tempdir().unwrap();
        let a = Sentinel::new_in(base.path()).unwrap();
        let a_dir = a.dir();
        drop(a);
        let b = Sentinel::new_in(base.path()).unwrap();
        assert_ne!(b.dir(), a_dir);
    }

    /// Only the awaited probe of the current directory clears: a late probe
    /// with a higher number, or one of an earlier sentinel directory, does
    /// not end a round trip, and leaves pending changes alone.
    #[test]
    fn only_the_awaited_probe_clears() {
        let pending = Mutex::new(Pending::default());
        let change = || {
            pending
                .lock()
                .unwrap()
                .record(PathBuf::from("/r/out"), ChangeKind::Modified)
        };
        let kept = || {
            pending
                .lock()
                .unwrap()
                .try_take(Duration::ZERO, Duration::ZERO)
                .is_some()
        };
        let mut st = ProbeState {
            dir: PathBuf::from("/s/1-7"),
            clear_at: 2,
            reached: 0,
        };
        change();
        st.on_probe(Path::new("/s/1-7/probe-5"), &pending);
        st.on_probe(Path::new("/s/1-6/probe-2"), &pending);
        assert_eq!((st.clear_at, st.reached), (2, 0));
        assert!(kept(), "a stale probe cleared");
        change();
        st.on_probe(Path::new("/s/1-7/probe-2"), &pending);
        assert_eq!((st.clear_at, st.reached), (0, 2));
        assert!(!kept(), "the awaited probe did not clear");
        change();
        st.on_probe(Path::new("/s/1-7/probe-2"), &pending);
        assert!(kept(), "a probe arriving again cleared");
    }

    /// A round trip whose probe never comes back (no stream watches the
    /// sentinel here) gives up after the timeout and clears then, even with
    /// a later probe number already reached.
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
        let victim = tempfile::tempdir().unwrap();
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
