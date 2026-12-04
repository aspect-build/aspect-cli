//! `aspect lint` with a project-scoped linter (`scope = engine.PROJECT`):
//! it runs once over every file its `srcs` match in the repository, whatever
//! the change set, its findings are cached as one result until any of those
//! files changes, and its `build` targets are built just before it runs, when
//! its result isn't cached (by basil, the fake Bazel, with a `/bin/sleep`
//! standing in for the server). Under a strategy that keeps only findings on
//! changed files, it doesn't run when nothing it reads changed.
//!
//! Spawns the real CLI in a scratch git repository.

mod common;

use common::{aspect_cli, base_env, basil_bin, multitool_host, serve};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output};

/// Prints `<file>:<line>:<text>` for every line holding `TODO` in the files
/// it is given and exits 1 when it printed any. Appends its arguments to
/// `$FAKELINT_LOG`; with `$FAKELINT_FAIL` set it exits 3 instead.
const FAKELINT: &[u8] = br#"#!/bin/sh
if [ -n "$FAKELINT_FAIL" ]; then echo "boom" >&2; exit 3; fi
echo "$*" >> "$FAKELINT_LOG"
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

def _fakelint(name, build):
    return engine.linter(
        name = name,
        tool = engine.binary("fakelint"),
        srcs = ["**/*.txt"],
        inputs = ["fakelint.cfg"],
        check = lambda files: files,
        parse = _parse,
        scope = engine.PROJECT,
        build = build,
    )

fakelint = _fakelint("fakelint", ["//gen:py"])
other = _fakelint("other", ["//gen:other"])
"#;

const CONFIG: &str = "load(\"./fakelint.axl\", \"fakelint\", \"other\")\n\ndef config(ctx):\n    ctx.tasks[\"lint\"].args.linters = [fakelint]\n";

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
    cache: PathBuf,
    log: PathBuf,
    daemon: Child,
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

/// A git repository with `fakelint` pinned and selected in config.axl:
/// `main` holds `old.txt` (one TODO) and `clean.txt`; the checked-out
/// branch `feature` adds `new.txt` (one TODO).
fn repo() -> Repo {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().join("repo");
    let aspect = root.join(".aspect");
    std::fs::create_dir_all(&aspect).unwrap();
    std::fs::write(root.join("MODULE.bazel"), "").unwrap();
    std::fs::write(aspect.join("fakelint.axl"), MODULE).unwrap();
    std::fs::write(aspect.join("config.axl"), CONFIG).unwrap();
    let (os, cpu) = multitool_host();
    let sha256: String = Sha256::digest(FAKELINT)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let lock = serde_json::json!({
        "fakelint": {"binaries": [{
            "kind": "file",
            "url": format!("{}/fakelint", serve(vec![("/fakelint", FAKELINT.to_vec())]).0),
            "sha256": sha256,
            "os": os,
            "cpu": cpu,
        }]},
    });
    std::fs::write(aspect.join("tools.lock.json"), lock.to_string()).unwrap();
    std::fs::write(root.join("fakelint.cfg"), "v1\n").unwrap();
    std::fs::write(root.join("old.txt"), "x\nTODO old\n").unwrap();
    std::fs::write(root.join("clean.txt"), "fine\n").unwrap();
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
        cache: dir.path().join("cache"),
        log: dir.path().join("calls.log"),
        root,
        _dir: dir,
        daemon,
    }
}

impl Repo {
    /// `aspect lint --base-ref=main <args>`, clearing the call log first.
    fn lint(&self, args: &[&str], fail: bool) -> Output {
        self.lint_in(&self.root, args, fail)
    }

    /// `lint` from the directory `cwd`.
    fn lint_in(&self, cwd: &Path, args: &[&str], fail: bool) -> Output {
        self.lint_with(cwd, args, fail, &[])
    }

    /// `lint_in` with more environment variables.
    fn lint_with(&self, cwd: &Path, args: &[&str], fail: bool, env: &[(&str, &Path)]) -> Output {
        let _ = std::fs::remove_file(&self.log);
        let mut cmd = Command::new(aspect_cli());
        cmd.arg("lint")
            .args([
                "--base-ref=main",
                "--remote-result-cache=off",
                "--bazel-startup-flag=--nosystem_rc",
                "--bazel-startup-flag=--nohome_rc",
            ])
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .envs(base_env())
            .env("ASPECT_CLI_CACHE", &self.cache)
            .env("HOME", self.root.parent().unwrap().join("home"))
            .env("FAKELINT_LOG", &self.log)
            .env("BAZEL_REAL", basil_bin())
            .env("BASIL_SERVER_PID", self.daemon.id().to_string())
            .env(
                "BASIL_OUTPUT_BASE",
                self.root.parent().unwrap().join("output_base"),
            )
            .env(
                "ASPECT_CREDENTIALS_FILE",
                self.root.parent().unwrap().join("credentials.json"),
            )
            .env(
                "ASPECT_HISTORY_DIR",
                self.root.parent().unwrap().join("history"),
            );
        if fail {
            cmd.env("FAKELINT_FAIL", "1");
        }
        cmd.envs(env.iter().copied());
        cmd.output().expect("spawn aspect-cli")
    }

    /// The file lists fakelint was run with since the last `lint`.
    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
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
fn a_project_linter_runs_once_over_every_file_and_keeps_changed_lines() {
    let repo = repo();
    let output = repo.lint(&[], false);
    assert_exit(&output, 1);
    assert_eq!(repo.calls(), ["clean.txt new.txt old.txt"]);
    assert!(
        text(&output).contains("new.txt:1 · fakelint · todo — TODO new"),
        "{}",
        text(&output)
    );
    assert!(!text(&output).contains("TODO old"), "{}", text(&output));
}

#[test]
fn its_result_is_reused_until_any_file_changes() {
    let repo = repo();
    assert_exit(&repo.lint(&[], false), 1);
    let again = repo.lint(&[], false);
    assert_exit(&again, 1);
    assert!(repo.calls().is_empty(), "{:?}", repo.calls());
    assert!(
        text(&again).contains("new.txt:1 · fakelint · todo — TODO new"),
        "{}",
        text(&again)
    );

    // A file outside the change set changes: the whole project runs again.
    std::fs::write(repo.root.join("clean.txt"), "still fine\n").unwrap();
    assert_exit(&repo.lint(&[], false), 1);
    assert_eq!(repo.calls(), ["clean.txt new.txt old.txt"]);
}

#[test]
fn a_build_target_that_fails_fails_the_run() {
    let repo = repo();
    let output = repo.lint(&["--bazel-flag=--scenario=nonzero_exit"], false);
    assert_exit(&output, 1);
    assert!(
        text(&output).contains("fakelint didn't run: its `build` targets (//gen:py) didn't build."),
        "{}",
        text(&output)
    );
    assert!(repo.calls().is_empty(), "{:?}", repo.calls());
}

#[test]
fn a_cached_result_needs_no_build() {
    let repo = repo();
    assert_exit(&repo.lint(&[], false), 1);
    // Building now would fail; the result comes from the cache instead, and
    // a Bazel flag for the build that didn't happen is no cause for a warning.
    let again = repo.lint(
        &["--bazel-flag=--scenario=nonzero_exit", "--keep_going"],
        false,
    );
    assert_exit(&again, 1);
    assert!(!text(&again).contains("didn't build"), "{}", text(&again));
    assert!(
        !text(&again).contains("would have no effect"),
        "{}",
        text(&again)
    );
    assert!(
        text(&again).contains("new.txt:1 · fakelint · todo — TODO new"),
        "{}",
        text(&again)
    );
}

impl Repo {
    /// Checks out a branch off `main` whose one commit writes `path`.
    fn change_only(&self, path: &str) {
        git(&self.root, &["checkout", "-qb", "only", "main"]);
        std::fs::write(self.root.join(path), "changed\n").unwrap();
        git(&self.root, &["add", "-A"]);
        git(&self.root, &["commit", "-qm", "only"]);
    }
}

const NOT_RUN: &str = "fakelint: not run, as no changed file matches its `srcs` or `inputs` and hold-the-line keeps only findings on changed files";

#[test]
fn under_hold_the_line_a_change_to_nothing_it_reads_skips_it() {
    let repo = repo();
    repo.change_only("notes.md");
    // A build would fail: the linter doesn't build, run or report.
    let output = repo.lint(&["--bazel-flag=--scenario=nonzero_exit"], false);
    assert_exit(&output, 0);
    assert!(repo.calls().is_empty(), "{:?}", repo.calls());
    assert!(text(&output).contains(NOT_RUN), "{}", text(&output));
    assert!(!text(&output).contains("didn't build"), "{}", text(&output));

    let file = repo.lint(&["--strategy=hold-the-file"], false);
    assert_exit(&file, 0);
    assert!(repo.calls().is_empty(), "{:?}", repo.calls());
}

#[test]
fn a_change_to_its_inputs_alone_still_runs_it() {
    let repo = repo();
    // A tool can report on its own configuration, or fail on it.
    repo.change_only("fakelint.cfg");
    let output = repo.lint(&[], false);
    assert_exit(&output, 0);
    assert_eq!(repo.calls(), ["clean.txt old.txt"]);
    assert!(!text(&output).contains("not run"), "{}", text(&output));
}

#[test]
fn a_whole_tree_strategy_or_verify_runs_it_whatever_changed() {
    let repo = repo();
    repo.change_only("notes.md");
    let hard = repo.lint(&["--strategy=hard"], false);
    assert_exit(&hard, 1);
    assert_eq!(repo.calls(), ["clean.txt old.txt"]);
    assert!(text(&hard).contains("TODO old"), "{}", text(&hard));

    let verify = repo.lint(&["--result-cache=verify"], false);
    assert_exit(&verify, 0);
    assert_eq!(repo.calls(), ["clean.txt old.txt"]);
    assert!(!text(&verify).contains("not run"), "{}", text(&verify));
}

/// The `build` targets build as any build of the task does: the features'
/// `rc_flags` (where a deployment adds the remote cache's credentials) reach
/// Bazel, `build_start` and `build_end` fire around it, and its events reach
/// the BES sinks and the `build_event` hooks, so the console's summary counts
/// the target.
#[test]
fn a_build_target_builds_with_the_tasks_build_hooks() {
    let repo = repo();
    let bep = repo.root.parent().unwrap().join("bep.binpb");
    std::fs::write(
        repo.root.join(".aspect/config.axl"),
        format!(
            r#"load("@aspect//traits.axl", "BazelTrait")
load("./fakelint.axl", "fakelint")

def config(ctx):
    ctx.tasks["lint"].args.linters = [fakelint]
    t = ctx.traits[BazelTrait]
    t.rc_flags.append(lambda _ctx, _rc, _command: ["--scenario=one_target_built"])
    t.build_start.append(lambda _ctx: print("build_start hook"))
    t.build_end.append(lambda _ctx, code: print("build_end hook: %d" % code))
    t.build_event_sinks.append(bazel.build_events.file(path = "{}"))
"#,
            bep.display()
        ),
    )
    .unwrap();
    let output = repo.lint(&[], false);
    assert_exit(&output, 1);
    let out = text(&output);
    assert!(out.contains("1 built, 0 failed"), "{out}");
    let start = out
        .find("build_start hook")
        .unwrap_or_else(|| panic!("{out}"));
    let end = out
        .find("build_end hook: 0")
        .unwrap_or_else(|| panic!("{out}"));
    assert!(start < end, "{out}");
    assert!(
        std::fs::metadata(&bep).map(|m| m.len()).unwrap_or(0) > 0,
        "no build events in {}",
        bep.display()
    );
}

#[test]
fn a_failed_build_fails_only_its_own_linter() {
    let repo = repo();
    std::fs::write(
        repo.root.join(".aspect/config.axl"),
        CONFIG.replace("[fakelint]", "[fakelint, other]"),
    )
    .unwrap();
    // The first build fails, every later one succeeds.
    let marker = repo.root.parent().unwrap().join("failed-once");
    let output = repo.lint_with(
        &repo.root,
        &["--bazel-flag=--scenario=failed_action_once"],
        false,
        &[("BASIL_FAILED_ONCE", &marker)],
    );
    assert_exit(&output, 1);
    assert!(
        text(&output).contains("fakelint didn't run: its `build` targets (//gen:py) didn't build."),
        "{}",
        text(&output)
    );
    assert!(
        !text(&output).contains("other didn't run"),
        "{}",
        text(&output)
    );
    assert_eq!(repo.calls(), ["clean.txt new.txt old.txt"]);
    assert!(text(&output).contains("TODO new"), "{}", text(&output));
}

#[test]
fn a_project_run_over_the_command_line_budget_fails_without_running() {
    let repo = repo();
    // 2,000 paths of about 70 characters: past the 128,000-character budget.
    let pad = repo.root.join("pad");
    std::fs::create_dir(&pad).unwrap();
    for i in 0..2000 {
        std::fs::write(pad.join(format!("{i:05}-{}.txt", "x".repeat(55))), "fine\n").unwrap();
    }
    let output = repo.lint(&[], false);
    assert_exit(&output, 1);
    assert!(
        text(&output).contains("command-line budget"),
        "{}",
        text(&output)
    );
    assert!(repo.calls().is_empty(), "{:?}", repo.calls());
}

#[test]
fn under_a_whole_tree_strategy_it_reports_the_current_directory() {
    let repo = repo();
    let sub = repo.root.join("sub");
    std::fs::create_dir(&sub).unwrap();
    std::fs::write(sub.join("s.txt"), "TODO sub\n").unwrap();
    let output = repo.lint_in(&sub, &["--strategy=hard"], false);
    assert_exit(&output, 1);
    assert_eq!(repo.calls(), ["clean.txt new.txt old.txt sub/s.txt"]);
    assert!(text(&output).contains("TODO sub"), "{}", text(&output));
    assert!(!text(&output).contains("TODO old"), "{}", text(&output));
    assert!(!text(&output).contains("TODO new"), "{}", text(&output));
}

#[test]
fn each_project_result_is_logged_on_its_own() {
    let repo = repo();
    for i in 0..3 {
        std::fs::write(repo.root.join("clean.txt"), format!("fine {i}\n")).unwrap();
        assert_exit(&repo.lint(&[], false), 1);
    }
    let logs: Vec<String> = std::fs::read_dir(repo.cache.join("results/v1"))
        .unwrap()
        .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
        .collect();
    assert_eq!(logs.len(), 3, "{logs:?}");
    for log in &logs {
        assert_eq!(log.matches("<project>").count(), 1, "{log}");
    }
}
