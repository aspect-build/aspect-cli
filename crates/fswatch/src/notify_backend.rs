//! [`crate::Backend::Notify`]: in-process watcher via the `notify` crate.
//!
//! A subscription is live when [`subscribe`] returns, when the backend can
//! confirm it: every change made after it returns is reported, where the OS
//! delivers it. inotify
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
//! the event callback clears pending changes at the probe itself. The
//! sentinel lives in the user's cache directory, `<cache>/aspect/fswatch`.
//!
//! A round trip that does not complete within [`PROBE_TIMEOUT`], or a
//! sentinel that cannot be made, leaves the watch unconfirmed rather than
//! failed: it goes on, and [`Subscription::notice`] says so once. A watch
//! with no sentinel says so when it subscribes and not at each drain.

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use notify::event::{ModifyKind, RenameMode};
use notify::{
    Config as NotifyConfig, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    WatcherKind,
};

use crate::debounce::Pending;
use crate::sentinel::{PROBE_TIMEOUT, Sentinel};
use crate::{ChangeBatch, ChangeKind, Subscription, WatchConfig, WatchError, ignored, non_empty};

pub(crate) fn subscribe(config: WatchConfig) -> Result<Box<dyn Subscription>, WatchError> {
    let sentinels = dirs::cache_dir().map(|d| d.join("aspect").join("fswatch"));
    subscribe_with(config, sentinels.as_deref())
}

/// [`subscribe`], making the sentinel in `sentinels`, the directory that
/// holds them, or making none when there is no such directory.
fn subscribe_with(
    config: WatchConfig,
    sentinels: Option<&Path>,
) -> Result<Box<dyn Subscription>, WatchError> {
    let pending = Arc::new(Mutex::new(Pending::default()));
    let error = Arc::new(Mutex::new(None));
    let new_dirs = Arc::new(Mutex::new(Vec::new()));
    let fsevents = <RecommendedWatcher as Watcher>::kind() == WatcherKind::Fsevent;
    let mut notice = None;
    let mut sentinel = None;
    if fsevents {
        let made = sentinels
            .ok_or_else(|| io::Error::other("there is no user cache directory"))
            .and_then(Sentinel::new_in);
        match made {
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
    if fsevents {
        // One start of the stream for both paths: each start may miss what
        // happens while fseventsd registers it.
        let mut paths = watcher.paths_mut();
        paths
            .add(&config.root, RecursiveMode::Recursive)
            .map_err(|e| WatchError::Backend(e.to_string()))?;
        if let Some(s) = &sentinel
            && let Err(e) = paths.add(&s.dir(), RecursiveMode::NonRecursive)
        {
            notice = Some(unconfirmed(&format!(
                "cannot watch the sentinel directory: {e}"
            )));
            sentinel = None;
        }
        // notify 8.2's commit always returns Ok.
        let _ = paths.commit();
    }
    if let Some(s) = &mut sentinel {
        // What arrives before the probe predates the subscription, such as
        // FSEvents replaying the creation of a just-made root.
        if let Some(why) = round_trip_failure(s.round_trip(&pending), "watch") {
            notice = Some(unconfirmed(&why));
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
        notices: notice.into_iter().collect(),
    }))
}

/// The notice of a watch that could not confirm it is live, for `why`.
fn unconfirmed(why: &str) -> String {
    format!(
        "the file watcher has not confirmed it is running, so a change made in the next moments may be reported late or missed. Reason: {why}."
    )
}

/// The notice of a drain that could not confirm it, for `why`.
fn drain_unconfirmed(why: &str) -> String {
    format!(
        "the file watcher is still running but could not confirm it discarded every earlier change, so a change made before the drain may still be reported. Reason: {why}."
    )
}

/// Why a probe's round trip for `what` (the watch, a drain) did not confirm
/// it, or None when it did.
fn round_trip_failure(result: io::Result<bool>, what: &str) -> Option<String> {
    match result {
        Ok(true) => None,
        Ok(false) => Some(format!(
            "FSEvents did not confirm the {what} within {}s",
            PROBE_TIMEOUT.as_secs()
        )),
        Err(e) => Some(format!("cannot write a probe for the {what}: {e}")),
    }
}

/// A watcher over `config.root` feeding `pending`: with `fsevents`, an
/// FSEvents watcher with no path yet, to which the caller adds the root
/// (recursively) and the sentinel's directory in one start (see the module
/// docs); without, the per-directory watches of [`watch_root`]. The callback
/// hands events under the sentinel's per-user directory to it and no one
/// else.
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
    if !fsevents {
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
    /// What the user should know about the watch, oldest first, until taken.
    notices: VecDeque<String>,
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
        self.notices.pop_front()
    }

    fn drain(&mut self) {
        if self.fsevents {
            // A probe's round trip clears at the probe, keeping the stream.
            // A sentinel directory that is gone (a cleaned cache directory)
            // is made again and swapped into the stream, in one restart,
            // then tried again. A drain it cannot confirm queues a notice
            // for `notice()`; a watch with no sentinel said so when it
            // subscribed, so its drains only clear.
            let Some(sentinel) = &mut self.sentinel else {
                self.pending.lock().unwrap().clear();
                return;
            };
            let mut result = sentinel.round_trip(&self.pending);
            if result
                .as_ref()
                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            {
                let old = sentinel.dir();
                let watcher = self.watcher.as_mut().expect("watcher is present");
                result = sentinel
                    .renew(|dir| {
                        let mut paths = watcher.paths_mut();
                        let _ = paths.remove(&old);
                        let added = paths.add(dir, RecursiveMode::NonRecursive);
                        // Committed whatever adding gave: the stream is
                        // stopped until it is. notify 8.2's commit always
                        // returns Ok.
                        let _ = paths.commit();
                        added.map_err(io::Error::other)
                    })
                    .and_then(|()| sentinel.round_trip(&self.pending));
            }
            if let Some(why) = round_trip_failure(result, "drain") {
                // A round trip that failed cleared already; one that never
                // ran (the sentinel could not be remade) clears here.
                self.pending.lock().unwrap().clear();
                self.notices.push_back(drain_unconfirmed(&why));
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
    use std::time::Duration;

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
            rescan(Path::new("/r/.git/objects")).add_path(PathBuf::from("/r/src"))
        ));
        assert!(take(
            Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan)
        ));
    }

    /// A watch whose sentinel cannot be made (a symbolic link where the
    /// sentinels' directory goes, or no cache directory) still subscribes,
    /// unconfirmed, and says so in its first notice and not again. Without
    /// FSEvents there is no sentinel and no notice.
    #[cfg(unix)]
    #[test]
    fn a_watch_without_a_sentinel_says_so_once() {
        let root = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let sentinels = base.path().join("fswatch");
        std::os::unix::fs::symlink(elsewhere.path(), &sentinels).unwrap();
        let fsevents = <RecommendedWatcher as Watcher>::kind() == WatcherKind::Fsevent;
        for (dir, why) in [
            (Some(sentinels.as_path()), "not a directory"),
            (None, "no user cache directory"),
        ] {
            let config = WatchConfig::new(root.path().canonicalize().unwrap());
            let mut sub = subscribe_with(config, dir).unwrap();
            let notice = sub.notice();
            if fsevents {
                let notice = notice.expect("a notice");
                assert!(notice.contains("has not confirmed"), "{notice}");
                assert!(
                    notice.contains("cannot make a sentinel directory"),
                    "{notice}"
                );
                assert!(notice.contains(why), "{notice}");
            } else {
                assert_eq!(notice, None);
            }
            sub.drain();
            assert_eq!(sub.notice(), None);
        }
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    }

    /// Each drain the watch cannot confirm (its sentinel directory gone and
    /// unable to be made again) queues a notice of its own, after any notice
    /// not yet taken, and says the watch is still running.
    #[cfg(target_os = "macos")]
    #[test]
    fn unconfirmed_drains_queue_their_notices() {
        let root = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let sentinels = base.path().join("fswatch");
        let config = WatchConfig::new(root.path().canonicalize().unwrap());
        let mut sub = subscribe_with(config, Some(&sentinels)).unwrap();
        std::fs::remove_dir_all(&sentinels).unwrap();
        std::fs::write(&sentinels, "not a directory").unwrap();
        sub.drain();
        sub.drain();
        let notices: Vec<String> = std::iter::from_fn(|| sub.notice()).collect();
        // A watch FSEvents was too slow to confirm has its notice first.
        let (subscribed, drains) = notices.split_at(notices.len().saturating_sub(2));
        assert!(subscribed.len() <= 1, "{notices:?}");
        for notice in subscribed {
            assert!(notice.contains("has not confirmed"), "{notices:?}");
        }
        assert_eq!(drains.len(), 2, "{notices:?}");
        for notice in drains {
            assert!(notice.contains("is still running"), "{notices:?}");
            assert!(notice.contains("before the drain"), "{notices:?}");
        }
    }
}
