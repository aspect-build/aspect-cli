//! Raw console logs of builds in a task that keeps no history
//! (`task(keep_history = True)` not set), each in a private temp folder
//! `aspect-console-<random>` ([`PREFIX`]) of its own.
//!
//! The task and its hooks read a log while the task runs (`build.output_log`,
//! the failure summary). Once `wait()` has a build's outcome it decides
//! ([`TempLog::decide`]): a build that failed, or whose console hid lines,
//! named the log itself or wrote it cut short
//! ([`bazel::console::LogUse::needed`]), keeps its folder, named as a kept
//! log is. A task with its own `bazel.output.processor` and no failure
//! summary has the console name the log, so it keeps its folder on every
//! build. Any other folder is removed when the build is dropped or the task
//! ends ([`end`]), and named nowhere. One never decided (a build never
//! waited for) is removed at the end too unless its console needed it.
//!
//! The list is the process's own, so the signal backstop that exits without
//! ending the task removes what a normal end would ([`cut_off`]), but for
//! the folders of builds still running, which it keeps and names once it
//! has stopped them, unless their log is empty ([`name_cut_off`]). A panic
//! unwinding out of the task runs [`end`] in a build that unwinds; release
//! builds abort on a panic, and what that, a SIGKILL or a kept folder
//! leaves is swept by `aspect gc` once older than its age limit.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use bazel::console::LogUse;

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
    /// What its console made of the log, once the build spawned.
    used: Mutex<Option<LogUse>>,
}

impl TempLog {
    /// The folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Note what the build's console made of the log, for a folder still
    /// undecided when the task ends.
    pub fn set_use(&self, used: LogUse) {
        *self.used.lock().unwrap() = Some(used);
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
    let log = undecided(dir);
    LOGS.lock().unwrap().push(log.clone());
    log
}

fn undecided(dir: PathBuf) -> Arc<TempLog> {
    Arc::new(TempLog {
        dir,
        state: AtomicU8::new(UNDECIDED),
        used: Mutex::new(None),
    })
}

/// The task has ended: remove every folder decided to go, and every one
/// still undecided that its console did not need, and forget them all.
pub fn end() {
    end_of(std::mem::take(&mut *LOGS.lock().unwrap()));
}

fn end_of(logs: Vec<Arc<TempLog>>) {
    for log in logs {
        if log.state.load(Ordering::SeqCst) == UNDECIDED {
            let needed = log
                .used
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(LogUse::needed);
            log.decide(needed);
        }
        log.remove_if_decided();
    }
}

/// The task is handing its process over to another command (`exec()`): remove
/// every folder its end would, but for the folders of builds still running,
/// whose consoles have not ended, which stay registered for the end that
/// follows where one does (a run the TUI shows waits on the program, then
/// ends with [`end`]); a process an exec replaces has none, and `aspect gc`
/// sweeps what it leaves.
pub fn before_exec() {
    let logs = std::mem::take(&mut *LOGS.lock().unwrap());
    let running = cut_off_of(logs);
    LOGS.lock().unwrap().extend(running);
}

/// The signal backstop is exiting without ending the task, before it stops
/// the task's children: remove every folder a normal end would, and give
/// back the folders of builds still running, whose consoles have not ended,
/// for [`name_cut_off`] once they have been stopped.
pub fn cut_off() -> Vec<Arc<TempLog>> {
    cut_off_of(std::mem::take(&mut *LOGS.lock().unwrap()))
}

fn cut_off_of(logs: Vec<Arc<TempLog>>) -> Vec<Arc<TempLog>> {
    let mut running = vec![];
    for log in logs {
        if log.state.load(Ordering::SeqCst) == UNDECIDED {
            let used = log.used.lock().unwrap().clone();
            match used {
                Some(used) if !used.ended() => {
                    running.push(log);
                    continue;
                }
                used => log.decide(used.is_some_and(|u| u.needed())),
            }
        }
        log.remove_if_decided();
    }
    running
}

/// The raw logs of the builds the backstop cut off ([`cut_off`]), which
/// stay, for it to name; one that holds nothing is removed instead.
pub fn name_cut_off(logs: Vec<Arc<TempLog>>) -> Vec<PathBuf> {
    let mut named = vec![];
    for log in logs {
        let path = log.dir.join(bazel::console::log::FILE_NAME);
        let written = std::fs::metadata(&path).is_ok_and(|m| m.len() > 0);
        log.decide(written);
        log.remove_if_decided();
        if written {
            named.push(path);
        }
    }
    named
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A decided folder goes or stays as decided; an undecided one with no
    /// console still writing goes, at the end and at the backstop; a cut-off
    /// build's log is named unless empty. On lists of their own, as the
    /// process's is shared with every test running tasks.
    #[test]
    fn folders_go_or_stay_as_decided() {
        let scratch = tempfile::tempdir().unwrap();
        let made = |name: &str| {
            let dir = scratch.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("console.log"), "raw").unwrap();
            undecided(dir)
        };
        let (gone, kept, open) = (made("gone"), made("kept"), made("undecided"));
        gone.decide(false);
        kept.decide(true);
        assert!(!gone.kept() && kept.kept() && open.kept());
        end_of(vec![gone.clone(), kept.clone(), open.clone()]);
        assert!(!gone.dir().exists());
        assert!(kept.dir().exists());
        assert!(!open.dir().exists(), "nothing named it");

        let (gone, stopped) = (made("gone-2"), made("stopped"));
        gone.decide(false);
        assert_eq!(cut_off_of(vec![gone.clone(), stopped.clone()]).len(), 0);
        assert!(!gone.dir().exists());
        assert!(!stopped.dir().exists(), "no console still writing it");

        let (written, empty) = (made("written"), made("empty"));
        std::fs::write(empty.dir().join("console.log"), "").unwrap();
        assert_eq!(
            name_cut_off(vec![written.clone(), empty.clone()]),
            [written.dir().join("console.log")]
        );
        assert!(!empty.dir().exists(), "an empty log is not kept");
        assert!(written.dir().exists(), "a build the backstop cut off stays");
    }
}
