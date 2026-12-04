//! The task index lets a run leave the builtin task files out of phase 1:
//! the first run in a fresh cache writes it, later ones read it, and every
//! command reads the same with it as without it. A damaged index is no
//! index; one that does not match the files it describes is removed as soon
//! as a run finds out, and that run falls back to evaluating every file.
//! The builtin files a config needed are kept for the next run to evaluate
//! in phase 1.
//!
//! Spawns the real CLI, each test with a cache of its own.

mod common;

use common::base_env;
use std::path::{Path, PathBuf};
use std::process::Output;

use axl_runtime::eval::TaskIndex;

/// A repository task, and a config that sets a builtin task's arg and adds a
/// task, so a hit has to evaluate a deferred file for a config.
const TASKS: &str = r#"
def _impl(ctx):
    return 0

mine = task(
    summary = "A repository task.",
    implementation = _impl,
)
"#;

const CONFIG: &str = r#"
load("./extra.axl", "extra")

def config(ctx):
    ctx.tasks["history/list"].args.limit = 7
    ctx.tasks.add(extra)
"#;

const EXTRA: &str = r#"
def _impl(ctx):
    return 0

extra = task(
    summary = "A task a config adds.",
    implementation = _impl,
)
"#;

/// A scratch workspace with the files above, its own cache and home.
struct Workspace {
    dir: tempfile::TempDir,
}

impl Workspace {
    fn new() -> Workspace {
        let ws = Workspace::without_config();
        let aspect = ws.dir.path().join(".aspect");
        std::fs::write(aspect.join("config.axl"), CONFIG).expect("config.axl");
        std::fs::write(aspect.join("extra.axl"), EXTRA).expect("extra.axl");
        ws
    }

    /// [`Workspace::new`] without its config, so nothing evaluates a
    /// deferred file before a dispatch.
    fn without_config() -> Workspace {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("MODULE.aspect"), "").expect("MODULE.aspect");
        let aspect = dir.path().join(".aspect");
        std::fs::create_dir(&aspect).expect(".aspect");
        std::fs::write(aspect.join("tasks.axl"), TASKS).expect("tasks.axl");
        Workspace { dir }
    }

    fn run(&self, args: &[&str]) -> Output {
        let root = self.dir.path();
        common::aspect_command()
            .args(args)
            .current_dir(root)
            .env_clear()
            .envs(base_env())
            .env("ASPECT_CLI_CACHE", root.join("cache"))
            .env("ASPECT_HISTORY_DIR", root.join("history"))
            .env("HOME", root.join("home"))
            .output()
            .unwrap_or_else(|e| panic!("running `aspect {}`: {e}", args.join(" ")))
    }

    /// The index files in the cache.
    fn indexes(&self) -> Vec<PathBuf> {
        let dir = self.dir.path().join("cache/axl/builtins/task-index");
        let Ok(entries) = std::fs::read_dir(dir) else {
            return vec![];
        };
        entries
            .map(|e| e.expect("entry").path())
            .filter(|p| p.extension().is_some_and(|e| e == "idx"))
            .collect()
    }

    /// The one index file in the cache.
    fn index(&self) -> PathBuf {
        match self.indexes().as_slice() {
            [one] => one.clone(),
            other => panic!("want one task index, have {other:?}"),
        }
    }

    fn remove_indexes(&self) {
        for path in self.indexes() {
            std::fs::remove_file(path).expect("remove index");
        }
    }
}

/// `output`'s exit code and streams, the closing line's time left out.
fn shown(output: &Output) -> (Option<i32>, String, String) {
    let strip = |bytes: &[u8]| -> String {
        String::from_utf8_lossy(bytes)
            .lines()
            .filter(|l| !l.contains(" task in ") && !l.contains(" ended with exit code "))
            .collect::<Vec<_>>()
            .join("\n")
    };
    (
        output.status.code(),
        strip(&output.stdout),
        strip(&output.stderr),
    )
}

/// Rewrite the index at `path` with `edit` applied to its JSON, under a
/// valid checksum.
fn rewrite_index(path: &Path, edit: impl FnOnce(&mut serde_json::Value)) {
    let bytes = std::fs::read(path).expect("read index");
    let newline = bytes.iter().position(|&b| b == b'\n').expect("header");
    let mut json: serde_json::Value = serde_json::from_slice(&bytes[newline + 1..]).expect("json");
    edit(&mut json);
    let index: TaskIndex = serde_json::from_value(json).expect("an index");
    index.write(path).expect("write index");
}

/// The recorded task `kind` of `label`'s file in an index's JSON.
fn task_mut<'a>(
    json: &'a mut serde_json::Value,
    label: &str,
    kind: &str,
) -> &'a mut serde_json::Value {
    json["files"]
        .as_array_mut()
        .expect("files")
        .iter_mut()
        .find(|f| f["label"] == label)
        .unwrap_or_else(|| panic!("{label} in the index"))["tasks"]
        .as_array_mut()
        .expect("tasks")
        .iter_mut()
        .find(|t| t["kind"] == kind)
        .unwrap_or_else(|| panic!("{kind} in {label}"))
}

#[test]
fn every_command_reads_the_same_with_the_index_as_without() {
    let ws = Workspace::new();
    for args in [
        &["--help"][..],
        &["help", "history"],
        &["describe"],
        &["describe", "history list"],
        &["describe", "feature console"],
        &["history", "list", "--help"],
        &["worktree", "add", "--help"],
        &["build", "--help"],
        &["version"],
        &["feature"],
        &["nosuchcommand"],
        &["history", "nosuch"],
        &["history", "list", "--nosuchflag"],
        &["history", "list"],
        &["mine"],
        &["extra"],
    ] {
        ws.remove_indexes();
        let without = shown(&ws.run(args));
        let written = ws.index();
        let modified = std::fs::metadata(&written).and_then(|m| m.modified()).ok();
        let with = shown(&ws.run(args));
        assert_eq!(without, with, "aspect {}", args.join(" "));
        assert_eq!(
            std::fs::metadata(ws.index())
                .and_then(|m| m.modified())
                .ok(),
            modified,
            "a hit rewrote the index: aspect {}",
            args.join(" ")
        );
    }
    // The file the config needed is evaluated in phase 1 from now on.
    let deps = ws.dir.path().join("cache/axl/deps");
    let kept: Vec<String> = std::fs::read_dir(deps)
        .expect("deps")
        .filter_map(|e| std::fs::read_to_string(e.ok()?.path().join(".eager-task-files")).ok())
        .collect();
    assert!(
        matches!(kept.as_slice(), [one] if one.lines().any(|l| l == "history.axl")),
        "{kept:?}"
    );
}

#[test]
fn help_comes_from_the_index_and_a_dispatch_checks_it() {
    let ws = Workspace::without_config();
    ws.run(&["version"]);
    let path = ws.index();
    rewrite_index(&path, |json| {
        task_mut(json, "history.axl", "list")["summary"] = "Recorded, not evaluated.".into();
    });

    let help = String::from_utf8_lossy(&ws.run(&["help", "history"]).stdout).into_owned();
    assert!(help.contains("Recorded, not evaluated."), "{help}");
    assert!(path.exists(), "nothing evaluated history.axl yet");

    // Dispatching the task evaluates its file, which shows the index wrong:
    // the run goes on from every file, and the index is gone.
    let output = ws.run(&["history", "list"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(!path.exists(), "a stale index is removed");

    let help = String::from_utf8_lossy(&ws.run(&["help", "history"]).stdout).into_owned();
    assert!(!help.contains("Recorded, not evaluated."), "{help}");
    assert!(ws.index().exists(), "the next run writes a fresh one");
}

#[test]
fn a_config_that_finds_the_index_wrong_falls_back() {
    let ws = Workspace::new();
    let expected = shown(&ws.run(&["describe", "history list"]));
    let path = ws.index();
    // `history list` is looked up by the config; recorded under another
    // name, the lookup finds the real task only once every file is in.
    rewrite_index(&path, |json| {
        task_mut(json, "history.axl", "list")["kind"] = "lisst".into();
    });
    assert_eq!(shown(&ws.run(&["describe", "history list"])), expected);
    assert!(!path.exists(), "a stale index is removed");
}

#[test]
fn a_damaged_index_is_no_index() {
    let ws = Workspace::new();
    let expected = shown(&ws.run(&["--help"]));
    let path = ws.index();
    let good = std::fs::read(&path).expect("index");
    for damaged in [b"garbage".to_vec(), good[..good.len() / 2].to_vec(), {
        let mut flipped = good.clone();
        let at = flipped.len() - 10;
        flipped[at] ^= 0x20;
        flipped
    }] {
        std::fs::write(&path, &damaged).expect("damage");
        assert_eq!(shown(&ws.run(&["--help"])), expected);
        assert!(
            TaskIndex::read(&ws.index()).is_some(),
            "the run wrote a good index again"
        );
    }
}
