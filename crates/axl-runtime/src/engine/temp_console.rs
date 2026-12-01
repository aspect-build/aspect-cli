//! Raw console logs of builds in a task that keeps no history
//! (`task(keep_history = True)` not set), each in a private temp folder
//! `aspect-console-<random>` ([`PREFIX`]) of its own.
//!
//! The task and its hooks read a log while the task runs (`build.output_log`,
//! the failure summary). Once `wait()` has a build's outcome it decides
//! ([`TempLog::decide`]): a build that failed, or whose console hid lines
//! or named the log itself ([`bazel::console::LogUse::needed`]), keeps its
//! folder, named as a kept log is; any other is removed when the build is
//! dropped or the task ends ([`remove_decided`]), and named nowhere. A folder
//! not decided (a build never waited for, or cut off by a signal) is kept.
//!
//! The list is the process's own, so the signal backstop that exits without
//! ending the task removes the decided folders too. What a crash, a SIGKILL
//! or a kept folder leaves is swept by `aspect gc` once older than its age
//! limit.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

/// The name every temp console folder starts with.
pub const PREFIX: &str = "aspect-console-";

const UNDECIDED: u8 = 0;
const KEEP: u8 = 1;
const REMOVE: u8 = 2;

/// One build's temp console folder.
#[derive(Debug)]
pub struct TempLog {
    dir: PathBuf,
    state: AtomicU8,
}

impl TempLog {
    /// The folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Keep the folder past the task, or have it removed.
    pub fn decide(&self, keep: bool) {
        self.state
            .store(if keep { KEEP } else { REMOVE }, Ordering::SeqCst);
    }

    /// Whether the folder stays after the task: until decided, it would.
    pub fn kept(&self) -> bool {
        self.state.load(Ordering::SeqCst) != REMOVE
    }

    /// Remove the folder now if it was decided to go.
    pub fn remove_if_decided(&self) {
        if self.state.load(Ordering::SeqCst) == REMOVE
            && let Err(e) = std::fs::remove_dir_all(&self.dir)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!("could not remove {}: {e}", self.dir.display());
        }
    }
}

static LOGS: Mutex<Vec<Arc<TempLog>>> = Mutex::new(Vec::new());

/// Note `dir`, a temp console folder, undecided.
pub fn register(dir: PathBuf) -> Arc<TempLog> {
    let log = Arc::new(TempLog {
        dir,
        state: AtomicU8::new(UNDECIDED),
    });
    LOGS.lock().unwrap().push(log.clone());
    log
}

/// Remove every folder decided to go, and forget every decided one: at the
/// end of the task, and from the signal backstop before it exits.
pub fn remove_decided() {
    LOGS.lock().unwrap().retain(|log| {
        log.remove_if_decided();
        log.state.load(Ordering::SeqCst) == UNDECIDED
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_folder_decided_to_go_is_removed() {
        let scratch = tempfile::tempdir().unwrap();
        let made = |name: &str| {
            let dir = scratch.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("console.log"), "raw").unwrap();
            register(dir)
        };
        let (gone, kept, undecided) = (made("gone"), made("kept"), made("undecided"));
        gone.decide(false);
        kept.decide(true);
        assert!(!gone.kept() && kept.kept() && undecided.kept());
        remove_decided();
        assert!(!gone.dir().exists());
        assert!(kept.dir().exists());
        assert!(undecided.dir().exists());
    }
}
