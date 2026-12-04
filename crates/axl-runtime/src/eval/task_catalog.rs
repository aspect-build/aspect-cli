//! The task catalog: the recorded [`TaskDescriptor`] of every task each
//! builtin task file defines, so a run can leave the files out of phase 1
//! and evaluate only those it needs ([`super::MultiPhaseEval::defer_tasks`]).
//!
//! A catalog describes one builtin tree as one build of the runtime
//! evaluates it, and names the tree by its content hash
//! ([`TaskCatalog::tree`]). The CLI embeds one generated from its own tree
//! and checked by a test that evaluates every builtin task file, and defers
//! only when the tree it runs is the one the catalog names.
//!
//! As JSON, each distinct arg is stored once ([`StoredCatalog`]): the tasks
//! that wrap Bazel share lists of its flags far longer than the rest of the
//! catalog.

use serde::{Deserialize, Serialize};

use crate::engine::arg::Arg;
use crate::engine::deferred_task::TaskDescriptor;

/// The recorded tasks of the builtin task files of one tree.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(into = "StoredCatalog", try_from = "StoredCatalog")]
pub struct TaskCatalog {
    tree: String,
    files: Vec<CatalogFile>,
}

/// One `use_task(label, *symbols)` of the builtin module, and the task each
/// symbol names.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CatalogFile<A = Arg> {
    pub label: String,
    pub symbols: Vec<String>,
    /// One per symbol, in the same order.
    pub tasks: Vec<TaskDescriptor<A>>,
}

/// What a stored catalog says of itself, for whoever opens the file.
const NOTE: &str = "Generated: the builtin task files' tasks, as the runtime evaluates them. \
                    Regenerate with tools/gen_task_catalog.sh.";

/// A [`TaskCatalog`] as stored: each task's args by their place in `args`,
/// where each distinct arg is once.
#[derive(Serialize, Deserialize)]
struct StoredCatalog {
    #[serde(default)]
    note: String,
    tree: String,
    args: Vec<Arg>,
    files: Vec<CatalogFile<usize>>,
}

impl From<TaskCatalog> for StoredCatalog {
    fn from(catalog: TaskCatalog) -> StoredCatalog {
        let mut args: Vec<Arg> = vec![];
        let mut intern = |arg: Arg| -> Result<usize, std::convert::Infallible> {
            Ok(args.iter().position(|a| a == &arg).unwrap_or_else(|| {
                args.push(arg);
                args.len() - 1
            }))
        };
        let files = catalog
            .files
            .into_iter()
            .map(|file| CatalogFile {
                label: file.label,
                symbols: file.symbols,
                tasks: file
                    .tasks
                    .into_iter()
                    .map(|task| {
                        let Ok(task) = task.try_map_args(&mut intern);
                        task
                    })
                    .collect(),
            })
            .collect();
        StoredCatalog {
            note: NOTE.to_owned(),
            tree: catalog.tree,
            args,
            files,
        }
    }
}

impl TryFrom<StoredCatalog> for TaskCatalog {
    type Error = String;

    fn try_from(stored: StoredCatalog) -> Result<TaskCatalog, String> {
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
                Ok(CatalogFile {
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
        Ok(TaskCatalog {
            tree: stored.tree,
            files,
        })
    }
}

impl TaskCatalog {
    /// The catalog of `files` of the builtin tree `tree`, ordered by label so
    /// one tree always makes the same catalog.
    pub fn new(tree: String, mut files: Vec<CatalogFile>) -> TaskCatalog {
        files.sort_by(|a, b| a.label.cmp(&b.label));
        TaskCatalog { tree, files }
    }

    /// The content hash of the builtin tree it describes.
    pub fn tree(&self) -> &str {
        &self.tree
    }

    /// The catalog stored as `json` ([`Self::to_json`]).
    pub fn from_json(json: &[u8]) -> serde_json::Result<TaskCatalog> {
        serde_json::from_slice(json)
    }

    /// The catalog as stored, one field to a line so a change to a task
    /// reads as a small diff.
    pub fn to_json(&self) -> String {
        let mut json = serde_json::to_string_pretty(self).expect("a catalog serializes");
        json.push('\n');
        json
    }

    /// The recorded file `use_task(label, *symbols)` names, when it was
    /// recorded with exactly those symbols.
    pub fn file(&self, label: &str, symbols: &[String]) -> Option<&CatalogFile> {
        let at = self.position(label, symbols)?;
        Some(&self.files[at])
    }

    /// [`Self::file`], taken out of the catalog.
    pub fn take_file(&mut self, label: &str, symbols: &[String]) -> Option<CatalogFile> {
        let at = self.position(label, symbols)?;
        Some(self.files.swap_remove(at))
    }

    fn position(&self, label: &str, symbols: &[String]) -> Option<usize> {
        self.files.iter().position(|f| {
            f.label == label && f.symbols == symbols && f.tasks.len() == symbols.len()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::task::TaskDisplay;

    fn task(kind: &str, flags: Vec<String>) -> TaskDescriptor {
        let flags = Arg::StringList {
            required: false,
            default: flags,
            short: None,
            long: None,
            description: None,
            config_only: true,
        };
        TaskDescriptor {
            kind: kind.into(),
            group: vec![],
            path: format!("{kind}.axl").into(),
            summary: "Summary.".into(),
            description: String::new(),
            category: String::new(),
            friendly_kind: kind.into(),
            show_task_options: true,
            keep_history: true,
            display: TaskDisplay::Pane,
            args: vec![("flags".into(), flags)],
        }
    }

    fn catalog() -> TaskCatalog {
        let flags = vec!["--a".to_string(), "--b".to_string()];
        TaskCatalog::new(
            "tree".into(),
            ["test", "build"]
                .map(|kind| CatalogFile {
                    label: format!("{kind}.axl"),
                    symbols: vec![kind.into()],
                    tasks: vec![task(kind, flags.clone())],
                })
                .into(),
        )
    }

    #[test]
    fn a_catalog_reads_back_as_stored_with_shared_args_once() {
        let json = catalog().to_json();
        assert_eq!(json.matches("\"--a\"").count(), 1, "{json}");
        let read = TaskCatalog::from_json(json.as_bytes()).expect("reads back");
        assert_eq!(read, catalog());
        assert_eq!(read.tree(), "tree");
        assert_eq!(read.files[0].label, "build.axl", "ordered by label");
    }

    #[test]
    fn a_file_is_found_only_with_the_symbols_it_was_recorded_with() {
        let mut catalog = catalog();
        assert!(catalog.file("build.axl", &["build".into()]).is_some());
        assert!(
            catalog
                .file("build.axl", &["build".into(), "x".into()])
                .is_none()
        );
        assert!(catalog.file("lint.axl", &["build".into()]).is_none());
        assert!(catalog.take_file("build.axl", &["build".into()]).is_some());
        assert!(catalog.file("build.axl", &["build".into()]).is_none());
    }

    #[test]
    fn an_arg_out_of_range_is_no_catalog() {
        let mut json: serde_json::Value = serde_json::from_str(&catalog().to_json()).unwrap();
        json["files"][0]["tasks"][0]["args"][0][1] = 7.into();
        assert!(TaskCatalog::from_json(json.to_string().as_bytes()).is_err());
    }
}
