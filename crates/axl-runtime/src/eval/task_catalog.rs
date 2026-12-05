//! The task catalog: the recorded [`TaskDescriptor`] of every task each
//! builtin task file defines, so a run can leave the files out of phase 1
//! and evaluate only those it needs ([`super::MultiPhaseEval::defer_tasks`]).
//!
//! A catalog describes one builtin tree as one build of the runtime
//! evaluates it. The CLI embeds one, generated from its own tree and checked
//! by a test that evaluates every builtin task file and compares what they
//! define; a builtin file that changes nothing a task shows the CLI leaves
//! it as it is.
//!
//! As JSON ([`StoredCatalog`]), each distinct arg is stored once, under a key
//! taken from its content, in a map sorted by key: the tasks that wrap Bazel
//! share lists of its flags far longer than the rest of the catalog, and
//! adding or changing one arg changes one entry and the tasks naming it, not
//! the numbering of every arg after it. [`StoredArg`] spells an [`Arg`] out
//! for the catalog alone, so AXL's `json.encode` cannot reach the runtime's
//! field names through an `args.Arg` value.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use starlark::values::FrozenValue;
use starlark::values::typing::TypeCompiled;

use crate::engine::arg::{Arg, PassthroughPosition};
use crate::engine::deferred_task::TaskDescriptor;

/// The recorded tasks of the builtin task files of one tree.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(into = "StoredCatalog", try_from = "StoredCatalog")]
pub struct TaskCatalog {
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

/// A [`TaskCatalog`] as stored: each task's args by their key in `args`
/// ([`arg_key`]).
#[derive(Serialize, Deserialize)]
struct StoredCatalog {
    #[serde(default)]
    note: String,
    args: BTreeMap<String, StoredArg>,
    files: Vec<CatalogFile<String>>,
}

/// An [`Arg`] as the catalog stores it.
#[derive(Clone, Serialize, Deserialize)]
struct StoredArg(#[serde(with = "ArgDef")] Arg);

/// [`Arg`]'s fields, spelled out for [`StoredArg`]. A custom arg holds
/// Starlark values and is never recorded ([`TaskDescriptor::of`]).
#[derive(Serialize, Deserialize)]
#[serde(remote = "Arg")]
enum ArgDef {
    String {
        required: bool,
        default: String,
        short: Option<String>,
        long: Option<String>,
        values: Option<Vec<String>>,
        description: Option<String>,
        bare: Option<String>,
        config_only: bool,
        secret: bool,
    },
    Boolean {
        required: bool,
        default: bool,
        short: Option<String>,
        long: Option<String>,
        description: Option<String>,
        config_only: bool,
    },
    Int {
        required: bool,
        default: i32,
        short: Option<String>,
        long: Option<String>,
        description: Option<String>,
        config_only: bool,
    },
    UInt {
        required: bool,
        default: u32,
        short: Option<String>,
        long: Option<String>,
        description: Option<String>,
        config_only: bool,
    },
    Positional {
        minimum: u32,
        maximum: u32,
        default: Option<Vec<String>>,
        description: Option<String>,
    },
    TrailingVarArgs {
        description: Option<String>,
    },
    Passthrough {
        position: PassthroughPosition,
        value_flags_from: Option<String>,
        known_flags_from: Option<String>,
        description: Option<String>,
    },
    StringList {
        required: bool,
        default: Vec<String>,
        short: Option<String>,
        long: Option<String>,
        description: Option<String>,
        config_only: bool,
    },
    BooleanList {
        required: bool,
        default: Vec<bool>,
        short: Option<String>,
        long: Option<String>,
        description: Option<String>,
        config_only: bool,
    },
    IntList {
        required: bool,
        default: Vec<i32>,
        short: Option<String>,
        long: Option<String>,
        description: Option<String>,
        config_only: bool,
    },
    UIntList {
        required: bool,
        default: Vec<u32>,
        short: Option<String>,
        long: Option<String>,
        description: Option<String>,
        config_only: bool,
    },
    #[serde(skip)]
    #[allow(dead_code)]
    Custom {
        typ: TypeCompiled<FrozenValue>,
        default: Option<FrozenValue>,
        description: Option<String>,
    },
}

/// The key `arg` is stored under: a SHA-256 of its stored JSON, cut to 16
/// hex digits, so it depends on nothing but the arg.
fn arg_key(arg: &StoredArg) -> String {
    let json = serde_json::to_string(arg).expect("a recorded arg serializes");
    sha256::digest(json)[..16].to_owned()
}

impl From<TaskCatalog> for StoredCatalog {
    fn from(catalog: TaskCatalog) -> StoredCatalog {
        let mut args = BTreeMap::new();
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
                        let Ok(task) = task.try_map_args(|arg| {
                            let stored = StoredArg(arg);
                            let key = arg_key(&stored);
                            args.entry(key.clone()).or_insert(stored);
                            Ok::<_, std::convert::Infallible>(key)
                        });
                        task
                    })
                    .collect(),
            })
            .collect();
        StoredCatalog {
            note: NOTE.to_owned(),
            args,
            files,
        }
    }
}

impl TryFrom<StoredCatalog> for TaskCatalog {
    type Error = String;

    fn try_from(stored: StoredCatalog) -> Result<TaskCatalog, String> {
        let arg = |key: String| {
            stored
                .args
                .get(&key)
                .map(|stored| stored.0.clone())
                .ok_or_else(|| format!("no stored arg {key}"))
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
        Ok(TaskCatalog { files })
    }
}

impl TaskCatalog {
    /// The catalog of `files`, ordered by label so one tree always makes
    /// the same catalog.
    pub fn new(mut files: Vec<CatalogFile>) -> TaskCatalog {
        files.sort_by(|a, b| a.label.cmp(&b.label));
        TaskCatalog { files }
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

    /// Where `self` and `other` first differ, named for a developer:
    /// `history.axl / history_list / args / limit / UInt / default: 20 -> 7`,
    /// each task's args inlined rather than by their stored keys. `None`
    /// when they are the same.
    pub fn difference(&self, other: &TaskCatalog) -> Option<String> {
        first_difference(&self.resolved(), &other.resolved(), &mut vec![])
    }

    /// The catalog as JSON with each arg in place: files by label, tasks by
    /// symbol, args by name.
    fn resolved(&self) -> serde_json::Value {
        use serde_json::{Map, Value};
        let mut files = Map::new();
        for file in &self.files {
            let mut tasks = Map::new();
            for (symbol, task) in file.symbols.iter().zip(&file.tasks) {
                let args: Map<String, Value> = task
                    .args
                    .iter()
                    .map(|(name, arg)| {
                        let stored = StoredArg(arg.clone());
                        let json =
                            serde_json::to_value(&stored).expect("a recorded arg serializes");
                        (name.clone(), json)
                    })
                    .collect();
                let Ok(fields) = task
                    .clone()
                    .try_map_args(|_| Ok::<_, std::convert::Infallible>(()));
                let mut fields = serde_json::to_value(fields).expect("a descriptor serializes");
                fields["args"] = Value::Object(args);
                tasks.insert(symbol.clone(), fields);
            }
            files.insert(file.label.clone(), Value::Object(tasks));
        }
        Value::Object(files)
    }

    /// The recorded file `use_task(label, *symbols)` names, when it was
    /// recorded with exactly those symbols.
    #[cfg(test)]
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

/// Where `a` and `b` first differ below `path`, keys in `a`'s order, then
/// `b`'s; see [`TaskCatalog::difference`].
fn first_difference(
    a: &serde_json::Value,
    b: &serde_json::Value,
    path: &mut Vec<String>,
) -> Option<String> {
    use serde_json::Value;
    let at = |path: &[String], what: String| format!("{}: {what}", path.join(" / "));
    let short = |v: &Value| {
        let text = v.to_string();
        if text.chars().count() > 80 {
            format!("{}...", text.chars().take(77).collect::<String>())
        } else {
            text
        }
    };
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            for key in x.keys().chain(y.keys().filter(|k| !x.contains_key(*k))) {
                path.push(key.clone());
                let found = match (x.get(key), y.get(key)) {
                    (Some(u), Some(v)) => first_difference(u, v, path),
                    (Some(_), None) => Some(at(path, "only in the first".to_owned())),
                    _ => Some(at(path, "only in the second".to_owned())),
                };
                path.pop();
                if found.is_some() {
                    return found;
                }
            }
            None
        }
        _ if a == b => None,
        _ => Some(at(path, format!("{} -> {}", short(a), short(b)))),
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

    /// A stored arg's key is a fixed function of its content: the same on
    /// every machine and toolchain, so a catalog regenerates identically.
    #[test]
    fn an_args_key_is_pinned() {
        let arg = StoredArg(Arg::TrailingVarArgs { description: None });
        assert_eq!(
            serde_json::to_string(&arg).unwrap(),
            r#"{"TrailingVarArgs":{"description":null}}"#
        );
        assert_eq!(arg_key(&arg), "386bf509225c2937");
    }

    #[test]
    fn a_difference_names_the_file_task_arg_and_field() {
        assert_eq!(catalog().difference(&catalog()), None);
        let mut changed = catalog();
        changed.files[0].tasks[0].args[0].1 = Arg::StringList {
            required: false,
            default: vec!["--a".to_string()],
            short: None,
            long: None,
            description: None,
            config_only: true,
        };
        assert_eq!(
            catalog().difference(&changed).as_deref(),
            Some(
                r#"build.axl / build / args / flags / StringList / default: ["--a","--b"] -> ["--a"]"#
            )
        );
        let mut retitled = catalog();
        retitled.files[1].tasks[0].summary = "Other.".into();
        assert_eq!(
            catalog().difference(&retitled).as_deref(),
            Some(r#"test.axl / test / summary: "Summary." -> "Other.""#)
        );
    }

    #[test]
    fn an_unknown_arg_key_is_no_catalog() {
        let mut json: serde_json::Value = serde_json::from_str(&catalog().to_json()).unwrap();
        json["files"][0]["tasks"][0]["args"][0][1] = "0000000000000000".into();
        assert!(TaskCatalog::from_json(json.to_string().as_bytes()).is_err());
    }

    /// An arg's key comes from its content alone, so one more arg is one
    /// more entry, and the others keep their keys.
    #[test]
    fn an_arg_is_stored_under_a_key_from_its_content() {
        let stored = |catalog: TaskCatalog| -> BTreeMap<String, String> {
            StoredCatalog::from(catalog)
                .args
                .into_iter()
                .map(|(key, arg)| (key, serde_json::to_string(&arg).unwrap()))
                .collect()
        };
        let before = stored(catalog());
        let mut more = catalog();
        more.files[0].tasks[0]
            .args
            .push(("other".into(), Arg::TrailingVarArgs { description: None }));
        let after = stored(more);
        assert_eq!(after.len(), before.len() + 1);
        assert!(before.iter().all(|(key, arg)| after.get(key) == Some(arg)));
        assert_eq!(
            before.keys().next().map(String::len),
            Some(16),
            "a 16-digit key"
        );
    }
}
