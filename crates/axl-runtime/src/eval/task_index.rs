//! The task index: the recorded CLI surface of the tasks each builtin task
//! file defines, so a run can leave the files out of phase 1 and evaluate
//! only those it needs ([`super::MultiPhaseEval::defer_tasks`]).
//!
//! An index describes the builtin tree alone, which is a pure function of
//! the tree and of the binary evaluating it, so whoever names the file it is
//! kept in names it by those two. Nothing a repository or a user configures
//! goes in: their files are evaluated on every run.
//!
//! On disk it is one header line, `<FORMAT> <checksum>`, and the index as
//! JSON, each distinct arg stored once ([`StoredIndex`]): the tasks that wrap
//! Bazel share lists of its flags far longer than the rest of the index.
//! [`TaskIndex::read`] takes anything else, a checksum that does not match
//! included, as no index at all; [`TaskIndex::write`] publishes with a
//! rename, so a reader never sees half of one.

use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::engine::arg::Arg;
use crate::engine::deferred_task::TaskSurface;

/// The header's first word: changes whenever what a [`TaskSurface`] records
/// does.
const FORMAT: &str = "aspect-task-index-v1";

/// The recorded tasks of builtin task files.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(into = "StoredIndex", try_from = "StoredIndex")]
pub struct TaskIndex {
    files: Vec<IndexedFile>,
}

/// One `use_task(label, *symbols)` of the builtin module, and the task each
/// symbol names.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IndexedFile<A = Arg> {
    pub label: String,
    pub symbols: Vec<String>,
    /// One per symbol, in the same order.
    pub tasks: Vec<TaskSurface<A>>,
}

/// A [`TaskIndex`] as stored: each task's args by their place in `args`,
/// where each distinct arg is once.
#[derive(Serialize, Deserialize)]
struct StoredIndex {
    args: Vec<Arg>,
    files: Vec<IndexedFile<usize>>,
}

impl From<TaskIndex> for StoredIndex {
    fn from(index: TaskIndex) -> StoredIndex {
        let mut args: Vec<Arg> = vec![];
        let mut seen: std::collections::HashMap<String, usize> = Default::default();
        let mut intern = |arg: Arg| -> Result<usize, std::convert::Infallible> {
            // Every recorded arg serializes: `TaskSurface::of` checked.
            let key = serde_json::to_string(&arg).unwrap_or_default();
            Ok(*seen.entry(key).or_insert_with(|| {
                args.push(arg);
                args.len() - 1
            }))
        };
        let files = index
            .files
            .into_iter()
            .map(|file| IndexedFile {
                label: file.label,
                symbols: file.symbols,
                tasks: file
                    .tasks
                    .into_iter()
                    .map(|task| match task.try_map_args(&mut intern) {
                        Ok(task) => task,
                    })
                    .collect(),
            })
            .collect();
        StoredIndex { args, files }
    }
}

impl TryFrom<StoredIndex> for TaskIndex {
    type Error = String;

    fn try_from(stored: StoredIndex) -> Result<TaskIndex, String> {
        let arg = |at: usize| {
            stored
                .args
                .get(at)
                .cloned()
                .ok_or_else(|| format!("no stored arg {at}"))
        };
        let files = stored
            .files
            .into_iter()
            .map(|file| {
                Ok(IndexedFile {
                    label: file.label,
                    symbols: file.symbols,
                    tasks: file
                        .tasks
                        .into_iter()
                        .map(|task| task.try_map_args(arg))
                        .collect::<Result<_, String>>()?,
                })
            })
            .collect::<Result<_, String>>()?;
        Ok(TaskIndex { files })
    }
}

impl TaskIndex {
    /// The index of `files`, ordered by label so one tree always writes the
    /// same bytes.
    pub fn new(mut files: Vec<IndexedFile>) -> TaskIndex {
        files.sort_by(|a, b| a.label.cmp(&b.label));
        TaskIndex { files }
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// The recorded file `use_task(label, *symbols)` names, when it was
    /// recorded with exactly those symbols.
    pub fn file(&self, label: &str, symbols: &[String]) -> Option<&IndexedFile> {
        let at = self.position(label, symbols)?;
        Some(&self.files[at])
    }

    /// [`Self::file`], taken out of the index.
    pub fn take_file(&mut self, label: &str, symbols: &[String]) -> Option<IndexedFile> {
        let at = self.position(label, symbols)?;
        Some(self.files.swap_remove(at))
    }

    fn position(&self, label: &str, symbols: &[String]) -> Option<usize> {
        self.files.iter().position(|f| {
            f.label == label && f.symbols == symbols && f.tasks.len() == symbols.len()
        })
    }

    /// The index at `path`, or `None` when there is none or it is not one
    /// this binary wrote whole.
    pub fn read(path: &Path) -> Option<TaskIndex> {
        let bytes = std::fs::read(path).ok()?;
        let newline = bytes.iter().position(|&b| b == b'\n')?;
        let header = std::str::from_utf8(&bytes[..newline]).ok()?;
        let body = &bytes[newline + 1..];
        if header != format!("{FORMAT} {}", checksum(body)) {
            return None;
        }
        serde_json::from_slice(body).ok()
    }

    /// Write the index to `path`, replacing whatever is there, by a rename
    /// from a temporary file beside it.
    pub fn write(&self, path: &Path) -> std::io::Result<()> {
        let dir = path
            .parent()
            .ok_or_else(|| std::io::Error::other("the task index path has no directory"))?;
        std::fs::create_dir_all(dir)?;
        let body = serde_json::to_vec(self)?;
        let tmp = dir.join(format!(".task-index.{}.tmp", uuid::Uuid::new_v4()));
        let written = std::fs::File::create(&tmp).and_then(|mut file| {
            writeln!(file, "{FORMAT} {}", checksum(&body))?;
            file.write_all(&body)
        });
        let published = written.and_then(|()| std::fs::rename(&tmp, path));
        if published.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        published
    }
}

/// A digest of `body` that changes when any byte of it does. Not
/// cryptographic: it catches a damaged file, not a forged one.
fn checksum(body: &[u8]) -> String {
    let mut hasher = std::hash::DefaultHasher::new();
    body.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::task::TaskDisplay;

    fn index() -> TaskIndex {
        TaskIndex::new(vec![IndexedFile {
            label: "build.axl".into(),
            symbols: vec!["build".into()],
            tasks: vec![TaskSurface {
                kind: "build".into(),
                group: vec![],
                path: "build.axl".into(),
                summary: "Build.".into(),
                description: String::new(),
                category: String::new(),
                friendly_kind: "Build".into(),
                show_task_options: true,
                keep_history: true,
                display: TaskDisplay::Pane,
                args: vec![],
            }],
        }])
    }

    #[test]
    fn an_index_reads_back_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/index.json");
        index().write(&path).unwrap();
        let read = TaskIndex::read(&path).expect("reads back");
        assert!(read.file("build.axl", &["build".into()]).is_some());
        assert!(
            read.file("build.axl", &["build".into(), "x".into()])
                .is_none()
        );
        assert!(read.file("test.axl", &["build".into()]).is_none());
    }

    #[test]
    fn a_damaged_or_foreign_file_is_no_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.json");
        assert!(TaskIndex::read(&path).is_none(), "missing");

        index().write(&path).unwrap();
        let good = std::fs::read(&path).unwrap();

        let mut flipped = good.clone();
        let last = flipped.len() - 2;
        flipped[last] ^= 1;
        std::fs::write(&path, &flipped).unwrap();
        assert!(TaskIndex::read(&path).is_none(), "a changed byte");

        std::fs::write(&path, &good[..good.len() - 1]).unwrap();
        assert!(TaskIndex::read(&path).is_none(), "truncated");

        let newline = good.iter().position(|&b| b == b'\n').unwrap();
        let mut other_format = b"aspect-task-index-v0".to_vec();
        other_format.extend_from_slice(&good[FORMAT.len()..]);
        assert_eq!(other_format.iter().position(|&b| b == b'\n'), Some(newline));
        std::fs::write(&path, &other_format).unwrap();
        assert!(TaskIndex::read(&path).is_none(), "another format");

        std::fs::write(&path, b"not an index").unwrap();
        assert!(TaskIndex::read(&path).is_none(), "garbage");
    }
}
