//! [`crate::Backend::Notify`]: in-process watcher via the `notify` crate.
//!
//! A subscription is live when [`subscribe`] returns: every change made after
//! it returns is reported. inotify watches are live once added. An FSEvents
//! stream is not: fseventsd registers it asynchronously, so a change made just
//! after `FSEventStreamStart` can predate the stream's start and never be
//! delivered, and every further path added to the stream stops it and starts
//! a new one, which loses what the old one had not delivered yet. So on macOS
//! the root is watched recursively by one stream (FSEvents does not traverse
//! symlinks, so the per-directory registration inotify needs is not), which
//! also watches a private [`Sentinel`] directory. FSEvents delivers a stream's
//! events in event-id order, so once a probe written there comes back, the
//! stream has delivered every change made before the probe and will deliver
//! every change made after it: [`subscribe`] returns after one round trip,
//! and a drain is one round trip, keeping the stream.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use notify::event::{ModifyKind, RenameMode};
use notify::{
    Config as NotifyConfig, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher as _,
};

use crate::debounce::Pending;
use crate::{ChangeBatch, ChangeKind, Subscription, WatchConfig, WatchError, ignored, non_empty};

pub(crate) fn subscribe(config: WatchConfig) -> Result<Box<dyn Subscription>, WatchError> {
    let pending = Arc::new(Mutex::new(Pending::default()));
    let error = Arc::new(Mutex::new(None));
    let new_dirs = Arc::new(Mutex::new(Vec::new()));
    let sentinel = if cfg!(target_os = "macos") {
        Some(Sentinel::new()?)
    } else {
        None
    };
    let watcher = create_watcher(&config, &pending, &error, &new_dirs, sentinel.as_ref())?;
    if sentinel.is_some() {
        // What arrived before the probe predates the subscription, such as
        // FSEvents replaying the creation of a just-made root.
        pending.lock().unwrap().clear();
    }
    Ok(Box::new(NotifySubscription {
        watcher: Some(watcher),
        pending,
        error,
        new_dirs,
        config,
        sentinel,
    }))
}

/// How long [`Sentinel::round_trip`] waits for the stream to deliver its
/// probe. A busy fseventsd delivers seconds late; past this the watch goes
/// on unconfirmed rather than failing, as it did before the probe existed.
const LIVE_TIMEOUT: Duration = Duration::from_secs(30);

/// A directory of the subscription's own, outside the watched root, that the
/// FSEvents stream also watches; a probe written there shows when the stream
/// has delivered every change before it. Removed on drop.
struct Sentinel {
    /// Canonical, as FSEvents reports paths (`/var` is `/private/var`).
    dir: PathBuf,
    /// The highest probe number the event callback has seen ([`probe_number`]).
    seen: Arc<AtomicUsize>,
    /// The number of the last probe written; each round trip writes the next.
    last: AtomicUsize,
}

impl Sentinel {
    fn new() -> Result<Sentinel, WatchError> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "aspect-fswatch-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let fail = |e: std::io::Error| {
            WatchError::Backend(format!("cannot create {}: {e}", dir.display()))
        };
        std::fs::create_dir_all(&dir).map_err(fail)?;
        let dir = dir.canonicalize().map_err(fail)?;
        Ok(Sentinel {
            dir,
            seen: Arc::new(AtomicUsize::new(0)),
            last: AtomicUsize::new(0),
        })
    }

    /// Writes probe `probe-<n>`, a number no probe had, and returns once the
    /// stream reports it or a later one: every change made before the call
    /// has been delivered then. Polls every 5 ms and writes the probe again
    /// every 200 ms in case an event is lost. Gives up with a warning after
    /// [`LIVE_TIMEOUT`]; fails only when the probe cannot be written.
    fn round_trip(&self) -> Result<(), WatchError> {
        let n = self.last.fetch_add(1, Ordering::SeqCst) + 1;
        let probe = self.dir.join(format!("probe-{n}"));
        let start = Instant::now();
        let mut written: Option<Instant> = None;
        while self.seen.load(Ordering::SeqCst) < n {
            if start.elapsed() > LIVE_TIMEOUT {
                tracing::warn!(
                    "the file watcher delivered nothing within {LIVE_TIMEOUT:?}; changes made now may be reported late or not at all"
                );
                break;
            }
            if written.is_none_or(|w| w.elapsed() > Duration::from_millis(200)) {
                std::fs::write(&probe, "")
                    .map_err(|e| WatchError::Backend(format!("cannot write the probe: {e}")))?;
                written = Some(Instant::now());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = std::fs::remove_file(&probe);
        Ok(())
    }
}

/// The number of probe file `path` (`probe-<n>`), or 0 for any other path.
fn probe_number(path: &Path) -> usize {
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix("probe-"))
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

impl Drop for Sentinel {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A watcher over `config.root` feeding `pending`, live when it returns (see
/// the module docs): with `sentinel` (macOS), one recursive stream over the
/// root and the sentinel, after a probe's round trip; without, the
/// per-directory watches of [`watch_root`].
fn create_watcher(
    config: &WatchConfig,
    pending: &Arc<Mutex<Pending>>,
    error: &Arc<Mutex<Option<String>>>,
    new_dirs: &Arc<Mutex<Vec<PathBuf>>>,
    sentinel: Option<&Sentinel>,
) -> Result<RecommendedWatcher, WatchError> {
    let sentinel_dir = sentinel.map(|s| s.dir.clone());
    let seen = sentinel.map(|s| Arc::clone(&s.seen));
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
                if sentinel_dir
                    .as_ref()
                    .is_some_and(|d| event.paths.iter().any(|p| p.starts_with(d))) =>
            {
                if let Some(seen) = &seen {
                    for p in &event.paths {
                        seen.fetch_max(probe_number(p), Ordering::SeqCst);
                    }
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
                // A directory appearing directly under the root — created or
                // renamed in — needs its own recursive watch where the root
                // itself is watched non-recursively (see watch_root);
                // registration happens on the next try_recv, which owns the
                // watcher.
                if sentinel_dir.is_none()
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
    match sentinel {
        Some(sentinel) => {
            for (path, mode) in [
                (config.root.as_path(), RecursiveMode::Recursive),
                (sentinel.dir.as_path(), RecursiveMode::NonRecursive),
            ] {
                watcher
                    .watch(path, mode)
                    .map_err(|e| WatchError::Backend(e.to_string()))?;
            }
            sentinel.round_trip()?;
        }
        None => watch_root(&mut watcher, &config.root, &config.ignore_prefixes)?,
    }
    Ok(watcher)
}

/// Watch `root` without recursing through ignored or symlinked entries, for
/// inotify and the other backends that register a watch per directory.
///
/// A blanket recursive watch would traverse the bazel convenience symlinks
/// into the execroot on backends that follow symlinks while walking (inotify)
/// — `ignore_prefixes` filter events, not watch registrations, so that would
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

fn ingest(pending: &mut Pending, event: &Event, ignore_prefixes: &[PathBuf]) {
    if event.need_rescan() {
        pending.record_rescan();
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
/// Removed — a permission or transient I/O error keeps the reported kind.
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
    /// On macOS, the stream's sentinel (see the module docs).
    sentinel: Option<Sentinel>,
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
                // subscription silently incomplete — surface it.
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

    fn drain(&mut self) {
        if let Some(sentinel) = &self.sentinel {
            // The stream has delivered every change made before the probe
            // comes back, so clearing then discards them all, and the stream
            // goes on unbroken.
            if let Err(WatchError::Backend(message)) = sentinel.round_trip() {
                self.error.lock().unwrap().get_or_insert(message);
            }
            self.pending.lock().unwrap().clear();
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
