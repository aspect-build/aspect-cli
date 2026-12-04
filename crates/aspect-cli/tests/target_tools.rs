//! `aspect lint` with a linter whose tool is a Bazel target
//! (`engine.target(label)`), against basil: the CLI builds the target with
//! `ctx.bazel.run_all`, runs it on batches of files with absolute paths, and
//! keys the result cache by the content of its runfiles.
//!
//! basil answers the build from its `BASIL_RUNNABLES` fixture (see
//! `crates/basil/src/runnables.rs`); a `/bin/sleep` stands in for the Bazel
//! server, whose pid `bazel info server_pid` reports.

mod common;

use common::{aspect_cli, base_env, basil_bin};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};

/// Prints `<file>:<line>:<text>` for every line holding `TODO` in the files
/// it is given, exits 1 when it printed any, appends its arguments to
/// `$FAKELINT_LOG`, writes its working directory and
/// `$BUILD_WORKING_DIRECTORY` to `$FAKELINT_LOG.dirs`, and `$BAZEL_BINDIR`
/// to `$FAKELINT_LOG.bindir`.
const FAKELINT: &str = r#"#!/bin/sh
echo "$*" >> "$FAKELINT_LOG"
printf '%s\n%s\n' "$(pwd -P)" "$BUILD_WORKING_DIRECTORY" > "$FAKELINT_LOG.dirs"
printf '%s' "${BAZEL_BINDIR-unset}" > "$FAKELINT_LOG.bindir"
grep -Hn TODO "$@" && exit 1
exit 0
"#;

const MODULE: &str = r#"
load("@aspect//engine.axl", "engine")

def _parse(stdout, _stderr):
    out = []
    for line in stdout.splitlines():
        file, n, text = line.split(":", 2)
        out.append({
            "tool": "fakelint",
            "file": file,
            "line": int(n),
            "end_line": int(n),
            "rule_id": "todo",
            "severity": "error",
            "message": text.strip(),
            "has_fix": False,
            "related_files": [],
        })
    return out

fakelint = engine.linter(
    name = "fakelint",
    tool = engine.target("//tools:fakelint"),
    srcs = ["**/*.txt"],
    check = lambda files: files,
    parse = _parse,
)
"#;

fn fixture(rules: &str, fail: bool) -> String {
    fixture_with_env(rules, fail, serde_json::json!({}))
}

/// [`fixture`] with the target's `RunEnvironmentInfo` set to `env`.
fn fixture_with_env(rules: &str, fail: bool, env: serde_json::Value) -> String {
    serde_json::json!({
        "//tools:fakelint": {
            "executable": FAKELINT,
            "runfiles": {"_main/tools/rules.cfg": rules},
            "env": env,
            "fail": fail,
        },
    })
    .to_string()
}

fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(["-c", "user.email=t@example.com", "-c", "user.name=t"])
        .args(args)
        .current_dir(root)
        .status()
        .expect("git");
    assert!(status.success(), "git {args:?}");
}

struct Repo {
    _dir: tempfile::TempDir,
    root: PathBuf,
    daemon: Child,
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

/// A git repository selecting the target-tool linter: `main` holds
/// `old.txt` (one TODO); the checked-out `feature` adds `new.txt` (one TODO).
fn repo() -> Repo {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().join("repo");
    let aspect = root.join(".aspect");
    std::fs::create_dir_all(&aspect).unwrap();
    std::fs::write(root.join("MODULE.bazel"), "").unwrap();
    std::fs::write(aspect.join("fakelint.axl"), MODULE).unwrap();
    std::fs::write(
        aspect.join("config.axl"),
        "load(\"./fakelint.axl\", \"fakelint\")\n\ndef config(ctx):\n    ctx.tasks[\"lint\"].args.linters = [fakelint]\n",
    )
    .unwrap();
    std::fs::write(root.join(".gitignore"), "/fixture.json\n").unwrap();
    std::fs::write(root.join("old.txt"), "x\nTODO old\n").unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "init"]);
    git(&root, &["checkout", "-qb", "feature"]);
    std::fs::write(root.join("new.txt"), "TODO new\n").unwrap();
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "feature"]);
    let daemon = Command::new("/bin/sleep")
        .arg("600")
        .spawn()
        .expect("spawning the daemon stand-in");
    Repo {
        _dir: dir,
        root,
        daemon,
    }
}

impl Repo {
    fn dir(&self) -> &Path {
        self.root.parent().unwrap()
    }

    fn log(&self) -> PathBuf {
        self.dir().join("calls.log")
    }

    /// `aspect lint --base-ref=main` with basil serving `fixture`.
    fn lint(&self, fixture: &str) -> Output {
        self.lint_in(&self.root, fixture)
    }

    /// `aspect lint --base-ref=main`, invoked from `cwd`.
    fn lint_in(&self, cwd: &Path, fixture: &str) -> Output {
        let _ = std::fs::remove_file(self.log());
        let fixture_path = self.dir().join("fixture.json");
        std::fs::write(&fixture_path, fixture).unwrap();
        Command::new(aspect_cli())
            .args([
                "lint",
                "--base-ref=main",
                "--remote-result-cache=off",
                "--bazel-startup-flag=--nosystem_rc",
                "--bazel-startup-flag=--nohome_rc",
            ])
            .current_dir(cwd)
            .env_clear()
            .envs(base_env())
            .env("BAZEL_REAL", basil_bin())
            .env("BASIL_SERVER_PID", self.daemon.id().to_string())
            .env("BASIL_OUTPUT_BASE", self.dir().join("output_base"))
            .env("BASIL_RUNNABLES", &fixture_path)
            .env("ASPECT_CLI_CACHE", self.dir().join("cache"))
            .env(
                "ASPECT_CREDENTIALS_FILE",
                self.dir().join("credentials.json"),
            )
            .env("ASPECT_HISTORY_DIR", self.dir().join("history"))
            .env("HOME", self.dir().join("home"))
            .env("FAKELINT_LOG", self.log())
            .output()
            .expect("spawn aspect-cli")
    }

    /// The `BAZEL_BINDIR` the tool last ran with, or `unset`.
    fn bindir(&self) -> String {
        std::fs::read_to_string(self.dir().join("calls.log.bindir")).unwrap()
    }

    /// The argument lists the tool was run with since the last `lint`.
    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.log())
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn assert_exit(output: &Output, code: i32) {
    assert_eq!(output.status.code(), Some(code), "{}", text(output));
}

#[test]
fn a_target_tool_lints_with_absolute_paths_and_is_cached() {
    let repo = repo();
    let first = repo.lint(&fixture("v1", false));
    assert_exit(&first, 1);
    let root = std::fs::canonicalize(&repo.root).unwrap();
    assert_eq!(repo.calls(), [format!("{}/new.txt", root.display())]);
    assert!(
        text(&first).contains("new.txt:1 · fakelint · todo — TODO new"),
        "{}",
        text(&first)
    );

    let second = repo.lint(&fixture("v1", false));
    assert_exit(&second, 1);
    assert!(repo.calls().is_empty(), "{:?}", repo.calls());
    assert!(
        text(&second).contains("new.txt:1 · fakelint · todo — TODO new"),
        "{}",
        text(&second)
    );
}

#[test]
fn a_change_to_the_tool_runfiles_lints_again() {
    let repo = repo();
    assert_exit(&repo.lint(&fixture("v1", false)), 1);
    assert_exit(&repo.lint(&fixture("v2", false)), 1);
    assert_eq!(repo.calls().len(), 1, "{:?}", repo.calls());
}

#[test]
fn a_target_tool_that_does_not_build_fails_the_run() {
    let repo = repo();
    let output = repo.lint(&fixture("v1", true));
    assert_exit(&output, 1);
    assert!(
        text(&output).contains("The lint tool //tools:fakelint can't run"),
        "{}",
        text(&output)
    );
    assert!(repo.calls().is_empty(), "{:?}", repo.calls());
}

#[test]
fn a_target_tool_runs_in_the_git_root_wherever_the_task_was_invoked() {
    let repo = repo();
    let sub = repo.root.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    assert_exit(&repo.lint_in(&sub, &fixture("v1", false)), 1);
    let root = std::fs::canonicalize(&repo.root).unwrap();
    let dirs = std::fs::read_to_string(repo.dir().join("calls.log.dirs")).unwrap();
    let dirs: Vec<PathBuf> = dirs
        .lines()
        .map(|d| std::fs::canonicalize(d).unwrap())
        .collect();
    assert_eq!(dirs, [root.clone(), root]);
}

/// The tools build as any build of the task does: the features' `rc_flags`
/// (where a deployment adds the remote cache's credentials) reach Bazel,
/// `build_start` and `build_end` fire around it, its events reach the BES
/// sinks and the `build_event` hooks, and the execution log goes to the
/// trait's sinks.
#[test]
fn a_target_tool_builds_with_the_tasks_build_hooks() {
    let repo = repo();
    let scratch = repo.dir().join("scratch");
    let bep = repo.dir().join("bep.binpb");
    let exec_log = repo.dir().join("exec.log");
    std::fs::write(
        repo.root.join(".aspect/config.axl"),
        format!(
            r#"load("@aspect//traits.axl", "BazelTrait")
load("./fakelint.axl", "fakelint")

def config(ctx):
    ctx.tasks["lint"].args.linters = [fakelint]
    t = ctx.traits[BazelTrait]
    t.rc_flags.append(lambda _ctx, _rc, _command: ["--basil-scratch={}"])
    t.build_start.append(lambda _ctx: print("build_start hook"))
    t.build_end.append(lambda _ctx, code: print("build_end hook: %d" % code))
    t.build_event.append(lambda _ctx, e: print("build_event hook: " + e.kind) if e.kind == "target_completed" else None)
    t.build_event_sinks.append(bazel.build_events.file(path = "{}"))
    t.execution_log_sinks.append(bazel.execution_log.compact_file(path = "{}"))
"#,
            scratch.display(),
            bep.display(),
            exec_log.display()
        ),
    )
    .unwrap();
    let output = repo.lint(&fixture("v1", false));
    assert_exit(&output, 1);
    let out = text(&output);
    let start = out
        .find("build_start hook")
        .unwrap_or_else(|| panic!("{out}"));
    let end = out
        .find("build_end hook: 0")
        .unwrap_or_else(|| panic!("{out}"));
    let event = out
        .find("build_event hook: target_completed")
        .unwrap_or_else(|| panic!("{out}"));
    assert!(start < event && event < end, "{out}");
    let args = std::fs::read_to_string(scratch.join("args"))
        .unwrap_or_else(|e| panic!("the rc_flags hook's flag never reached Bazel ({e}): {out}"));
    assert!(
        args.lines()
            .any(|a| a.starts_with("--execution_log_compact_file")),
        "{args}"
    );
    assert!(
        std::fs::metadata(&bep).map(|m| m.len()).unwrap_or(0) > 0,
        "no build events in {}",
        bep.display()
    );
    assert_eq!(repo.calls().len(), 1, "{:?}", repo.calls());
}

#[test]
fn a_target_tool_gets_bazel_bindir_unless_it_sets_its_own() {
    let repo = repo();
    assert_exit(&repo.lint(&fixture("v1", false)), 1);
    assert_eq!(repo.bindir(), ".");

    let own = fixture_with_env(
        "v2",
        false,
        serde_json::json!({"BAZEL_BINDIR": "bazel-out/x/bin"}),
    );
    assert_exit(&repo.lint(&own), 1);
    assert_eq!(repo.calls().len(), 1, "{:?}", repo.calls());
    assert_eq!(repo.bindir(), "bazel-out/x/bin");
}
