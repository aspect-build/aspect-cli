//! File-watching abstraction for watch mode.
//!
//! Consumers depend only on the backend-agnostic surface here ([`Subscription`],
//! [`ChangeBatch`], [`watch`]); the concrete watcher behind it is chosen by
//! [`Backend`]: the in-process `notify` crate (FSEvents/inotify/etc) or the
//! `watchman` CLI. Further backends plug in as another [`Backend`] variant
//! without touching consumers.

mod debounce;
mod notify_backend;
mod sentinel;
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
    /// The backend lost track of state (event queue overflow, daemon restart).
    /// Consumers must assume anything may have changed.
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
    /// build): every change made before the call, including those the
    /// backend delivers later, and none made after it returns. That holds
    /// where the backend confirms its delivery: inotify and watchman always,
    /// FSEvents through its sentinel's probe. An FSEvents drain with no
    /// sentinel, or whose probe does not come back in time, discards only
    /// what has arrived and may still report a change made before the call
    /// that arrives later. One whose probe does not come back queues a
    /// notice ([`Subscription::notice`]); a watch with no sentinel said so
    /// in its first notice, and its drains queue none.
    fn drain(&mut self);

    /// The next notice the user should see about the watch, oldest first,
    /// each returned once: that the backend could not confirm it is live
    /// when subscribing, so a change made right after [`watch`] returned may
    /// be reported late or missed, or that it could not confirm a later
    /// [`Subscription::drain`]. None when there is none.
    fn notice(&mut self) -> Option<String> {
        None
    }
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

/// Start watching. The returned [`Subscription`] owns the backend resources
/// and reports every change made after this returns, where the OS delivers
/// it, unless its first [`Subscription::notice`] says the backend could not
/// confirm it is live.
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
