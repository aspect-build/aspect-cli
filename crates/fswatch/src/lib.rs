//! File-watching abstraction for watch mode.
//!
//! Consumers depend only on the backend-agnostic surface here ([`Subscription`],
//! [`ChangeBatch`], [`watch`]); the concrete watcher behind it is chosen by
//! [`Backend`]: the in-process `notify` crate (FSEvents/inotify/etc) or the
//! `watchman` CLI. Further backends plug in as another [`Backend`] variant
//! without touching consumers.

mod debounce;
mod notify_backend;
mod watchman_backend;

use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum WatchError {
    #[error("watch backend error: {0}")]
    Backend(String),
}

/// What happened to a path, after coalescing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Created,
    Modified,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: PathBuf,
    pub kind: ChangeKind,
}

/// A debounced, coalesced set of changes.
#[derive(Debug, Clone, Default)]
pub struct ChangeBatch {
    pub changes: Vec<Change>,
    /// The backend lost track of state (event queue overflow, daemon
    /// restart, a volume mounted or unmounted under the root). Consumers
    /// must assume anything may have changed.
    pub rescan: bool,
}

#[derive(Debug, Clone)]
pub struct WatchConfig {
    /// The directory watched recursively.
    pub root: PathBuf,
    /// Absolute path prefixes whose events are dropped (e.g. `.git`, and the
    /// bazel convenience symlinks the caller lists by name).
    pub ignore_prefixes: Vec<PathBuf>,
    /// Quiet period that must elapse after the last event before a batch is
    /// released.
    pub debounce: Duration,
    /// Cap on how long a batch may be held back when events never go quiet.
    pub max_delay: Duration,
}

impl WatchConfig {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            ignore_prefixes: Vec::new(),
            debounce: Duration::from_millis(100),
            max_delay: Duration::from_secs(2),
        }
    }
}

/// A live watch. Dropping it stops the underlying watcher.
pub trait Subscription: Send {
    /// Non-blocking poll. Returns a batch once pending changes have settled
    /// for [`WatchConfig::debounce`] (or [`WatchConfig::max_delay`] elapsed),
    /// otherwise `None`.
    fn try_recv(&mut self) -> Result<Option<ChangeBatch>, WatchError>;

    /// Discard everything accumulated so far (e.g. writes caused by our own
    /// build). With inotify and watchman that is every change made before
    /// the call. With FSEvents it is every change delivered by then, and on
    /// an APFS volume a later report of a path whose status has not changed
    /// since the call; any other change made just before the call that
    /// FSEvents delivers after it is reported later, as a spurious change.
    /// Either way no change made after the call returns is lost to it,
    /// barring a wall clock stepped back below the call.
    fn drain(&mut self);

    /// Whether a change is pending: reported since the last batch
    /// [`Subscription::try_recv`] released or the last drain, settled or
    /// not. A consumer with idle-time work runs it only while this is
    /// false, so the work never runs ahead of a change the watcher has
    /// received. A change already on disk that the backend has not reported
    /// yet (FSEvents latency, watchman settling, a queued inotify event)
    /// does not count, so this can be false while such a change is on its
    /// way. A report that `try_recv` leaves out of its batch (on an APFS
    /// volume, an FSEvents report, late, of a change made before the watch
    /// started or drained) counts until the `try_recv` that takes it.
    fn pending(&self) -> bool;
}

/// Watch backend selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Backend {
    /// Watchman when the watched root carries a `.watchmanconfig` itself
    /// (no ancestor discovery: an enclosing monorepo's marker must not
    /// switch backends for a nested workspace), falling back to notify when
    /// watchman fails to start. Otherwise notify.
    #[default]
    Auto,
    /// In-process watcher via the `notify` crate.
    Notify,
    /// Out-of-process watcher via the `watchman` CLI, assumed to be on `PATH`.
    Watchman,
}

/// Start watching. The returned [`Subscription`] owns the backend resources.
/// With watchman it reports every change made after this returns. With
/// notify's per-directory backends (inotify, Windows) it does too, where the
/// OS delivers it, except that a file written quickly into a new directory,
/// before that directory is watched, is reported only through the
/// directory's own Created event. inotify watches a new nested directory once it has
/// handled the batch of events that created it; a new top-level directory
/// is watched at the next [`Subscription::try_recv`]. An FSEvents stream
/// starts asynchronously, so a change made in the first moments after this
/// returns can be missed. It also reports changes made before this was
/// called, seconds late when fseventsd is busy. On an APFS volume those
/// are dropped, except removals; the rest come through as spurious
/// changes.
pub fn watch(backend: Backend, config: WatchConfig) -> Result<Box<dyn Subscription>, WatchError> {
    match backend {
        Backend::Auto => {
            if in_watchman_project(&config.root) {
                match watchman_backend::subscribe(config.clone()) {
                    Ok(subscription) => return Ok(subscription),
                    Err(e) => {
                        tracing::warn!("watchman backend unavailable ({e}); falling back to notify")
                    }
                }
            }
            notify_backend::subscribe(config)
        }
        Backend::Notify => notify_backend::subscribe(config),
        Backend::Watchman => watchman_backend::subscribe(config),
    }
}

/// Whether `root` opts into watchman: a `.watchmanconfig` file in the watched
/// root itself. Deliberately no ancestor walk: a marker above the root (e.g.
/// an enclosing monorepo) must not switch backends for a nested workspace
/// that didn't ask for it. Canonicalized so relative/symlinked roots resolve.
fn in_watchman_project(root: &Path) -> bool {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    root.join(".watchmanconfig").is_file()
}

pub(crate) fn ignored(path: &Path, ignore_prefixes: &[PathBuf]) -> bool {
    ignore_prefixes
        .iter()
        .any(|prefix| path.starts_with(prefix))
}

/// A batch whose changes were entirely filtered away (and which carries no
/// rescan) is no batch at all; returning it would trigger consumers'
/// rebuild cycles for nothing.
pub(crate) fn non_empty(batch: ChangeBatch) -> Option<ChangeBatch> {
    if batch.changes.is_empty() && !batch.rescan {
        return None;
    }
    Some(batch)
}

#[cfg(test)]
mod tests;
