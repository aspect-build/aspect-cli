//! [`crate::Backend::Notify`]: in-process watcher via the `notify` crate.
//!
//! FSEvents watches the root with one recursive stream: every path added to
//! a stream stops it and starts a new one, which loses what the old one had
//! not delivered yet, and a stream never traverses symlinks, so registering
//! directories one by one buys nothing. Ignored paths are filtered as events
//! arrive, and a drain clears what has arrived and keeps the stream.
//!
//! The other backends (inotify, Windows, kqueue, poll) watch the root
//! non-recursively and each top-level directory that is neither ignored nor
//! a symlink recursively ([`watch_root`]), and a drain rebuilds the watcher.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use notify::event::{ModifyKind, RenameMode};
use notify::{
    Config as NotifyConfig, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    WatcherKind,
};

use crate::debounce::Pending;
use crate::{ChangeBatch, ChangeKind, Subscription, WatchConfig, WatchError, ignored, non_empty};

pub(crate) fn subscribe(config: WatchConfig) -> Result<Box<dyn Subscription>, WatchError> {
    Ok(Box::new(new_subscription(config)?))
}

/// Whether notify's watcher here is an FSEvents stream (see the module docs).
pub(crate) fn uses_fsevents() -> bool {
    <RecommendedWatcher as Watcher>::kind() == WatcherKind::Fsevent
}

fn new_subscription(config: WatchConfig) -> Result<NotifySubscription, WatchError> {
    let pending = Arc::new(Mutex::new(Pending::default()));
    let error = Arc::new(Mutex::new(None));
    let new_dirs = Arc::new(Mutex::new(Vec::new()));
    let fsevents = uses_fsevents();
    let watcher = create_watcher(&config, &pending, &error, &new_dirs, fsevents)?;
    Ok(NotifySubscription {
        watcher: Some(watcher),
        pending,
        error,
        new_dirs,
        config,
        fsevents,
    })
}

/// A watcher over `config.root` feeding `pending`: with `fsevents`, one
/// recursive FSEvents stream over the root (see the module docs); without,
/// the per-directory watches of [`watch_root`].
fn create_watcher(
    config: &WatchConfig,
    pending: &Arc<Mutex<Pending>>,
    error: &Arc<Mutex<Option<String>>>,
    new_dirs: &Arc<Mutex<Vec<PathBuf>>>,
    fsevents: bool,
) -> Result<RecommendedWatcher, WatchError> {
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
/// into the execroot on backends that follow symlinks while walking
/// (inotify), and `ignore_prefixes` filter events, not watch registrations,
/// so that would exhaust watch descriptors on large outputs. Instead: the
/// root itself is watched non-recursively (top-level files and new entries),
/// and each non-ignored, non-symlink top-level directory gets its own
/// recursive watch.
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
/// stream can report overflow in ignored trees such as `.git`.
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
    /// Whether the watcher is one FSEvents stream (see the module docs).
    fsevents: bool,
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

    fn idle(&self) -> bool {
        self.pending.lock().unwrap().is_empty()
    }

    fn drain(&mut self) {
        if self.fsevents {
            // Restarting the stream would open a window in which changes are
            // lost, so the drain keeps it. A change made before the drain
            // that FSEvents delivers after it is reported, which costs a
            // spurious change rather than a missed one.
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
            self.fsevents,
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
    use std::time::Duration;

    fn rescan(path: &Path) -> Event {
        Event::new(EventKind::Other)
            .set_flag(notify::event::Flag::Rescan)
            .add_path(path.to_path_buf())
    }

    /// A rescan under an ignored tree (`.git` overflowing) reaches no one; a
    /// rescan of the root, of a kept path, of an ignored and a kept path, or
    /// of no path does.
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
            rescan(Path::new("/r/.git/objects")).add_path(PathBuf::from("/r/src"))
        ));
        assert!(take(
            Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan)
        ));
    }

    /// An FSEvents drain keeps the stream and its event state, clearing what
    /// has arrived; the other backends' drain rebuilds both.
    #[test]
    fn only_a_non_fsevents_drain_rebuilds_the_watcher() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut sub = new_subscription(WatchConfig::new(root.clone())).unwrap();
        sub.pending
            .lock()
            .unwrap()
            .record(root.join("noise.txt"), ChangeKind::Modified);
        let before = Arc::clone(&sub.pending);
        sub.drain();
        assert!(sub.watcher.is_some());
        assert_eq!(Arc::ptr_eq(&before, &sub.pending), sub.fsevents);
        assert!(
            sub.pending
                .lock()
                .unwrap()
                .try_take(Duration::ZERO, Duration::ZERO)
                .is_none()
        );
    }
}
