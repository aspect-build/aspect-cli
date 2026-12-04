//! The embedded task catalog lets a run leave the builtin task files out of
//! phase 1: every command reads the same with `ASPECT_TASK_CATALOG=on` as
//! with `off`, which evaluates every file up front, a dispatched task's file
//! is evaluated when it runs, and the builtin files a config needed are kept
//! for the next run to evaluate in phase 1. Each run says which it wants,
//! since a cargo debug build evaluates every file unless told otherwise.
//!
//! Spawns the real CLI, each test with a cache of its own.

mod common;

use common::base_env;
use std::process::Output;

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
load("./lib/extra.axl", "extra")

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
        // Out of `.aspect/` itself, whose files are discovered as task files.
        std::fs::create_dir(aspect.join("lib")).expect(".aspect/lib");
        std::fs::write(aspect.join("lib/extra.axl"), EXTRA).expect("extra.axl");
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

    /// `aspect <args>`, with the task catalog or, `catalog` false, without.
    fn run_with(&self, catalog: bool, env: &[(&str, &str)], args: &[&str]) -> Output {
        let root = self.dir.path();
        let mut command = common::aspect_command();
        command
            .args(args)
            .current_dir(root)
            .env_clear()
            .envs(base_env())
            .env("ASPECT_CLI_CACHE", root.join("cache"))
            .env("ASPECT_HISTORY_DIR", root.join("history"))
            .env("HOME", root.join("home"))
            .envs(env.iter().copied());
        command.env("ASPECT_TASK_CATALOG", if catalog { "on" } else { "off" });
        command
            .output()
            .unwrap_or_else(|e| panic!("running `aspect {}`: {e}", args.join(" ")))
    }

    fn run(&self, catalog: bool, args: &[&str]) -> Output {
        self.run_with(catalog, &[], args)
    }

    /// What the repository's `.eager-task-files` lists, if it was kept.
    fn eager_task_files(&self) -> Option<Vec<String>> {
        let deps = self.dir.path().join("cache/axl/deps");
        let kept: Vec<String> = std::fs::read_dir(deps)
            .ok()?
            .filter_map(|e| std::fs::read_to_string(e.ok()?.path().join(".eager-task-files")).ok())
            .collect();
        match kept.as_slice() {
            [] => None,
            [one] => Some(one.lines().skip(1).map(str::to_owned).collect()),
            more => panic!("one workspace keeps one list: {more:?}"),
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

#[test]
fn every_command_reads_the_same_with_the_catalog_as_without() {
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
        assert_eq!(
            shown(&ws.run(false, args)),
            shown(&ws.run(true, args)),
            "aspect {}: if you changed builtin AXL, run tools/gen_task_catalog.sh",
            args.join(" ")
        );
    }
}

#[test]
fn a_dispatched_task_file_is_evaluated_only_when_deferred() {
    let ws = Workspace::without_config();
    let traced = |catalog: bool| {
        let output = ws.run_with(catalog, &[("ASPECT_DEBUG", "1")], &["history", "list"]);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        String::from_utf8_lossy(&output.stderr)
            .contains("evaluating deferred task file @aspect//history.axl")
    };
    assert!(
        traced(true),
        "the catalog matches the tree, so history.axl waits; if you changed builtin AXL, \
         run tools/gen_task_catalog.sh"
    );
    assert!(!traced(false), "nothing is deferred without the catalog");
}

#[test]
fn the_files_a_config_needs_are_kept_for_the_next_run() {
    let ws = Workspace::without_config();
    ws.run(true, &["version"]);
    assert_eq!(
        ws.eager_task_files(),
        None,
        "phase 1 evaluated all it needed"
    );

    let ws = Workspace::new();
    let output = ws.run(true, &["version"]);
    assert!(output.stderr.is_empty(), "{output:?}");
    assert_eq!(ws.eager_task_files(), Some(vec!["history.axl".to_owned()]));
}

/// A config whose lookup fails keeps no list: one typo would otherwise make
/// the files it touched on the way eager for the rest of the CLI version.
/// Fixed, the config's run defers as before.
#[test]
fn a_config_that_fails_keeps_no_list() {
    let ws = Workspace::without_config();
    let config = ws.dir.path().join(".aspect/config.axl");
    std::fs::write(
        &config,
        "def config(ctx):\n    ctx.tasks[\"history/lisst\"]\n",
    )
    .unwrap();
    ws.run(true, &["version"]);
    assert_eq!(ws.eager_task_files(), None);

    std::fs::write(&config, "def config(ctx):\n    pass\n").unwrap();
    let output = ws.run_with(true, &[("ASPECT_DEBUG", "1")], &["history", "list"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("evaluating deferred task file @aspect//history.axl"),
        "{output:?}"
    );
}
