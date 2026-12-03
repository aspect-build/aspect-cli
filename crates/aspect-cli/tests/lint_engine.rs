//! `aspect lint` with linters from `config.axl` (`engine.linter`): the tool
//! is pinned in the repository's `.aspect/tools.lock.json` and served by a
//! local HTTP server, lints the changed files (every file under a strategy
//! that keeps every finding), and a file whose content and inputs it already
//! linted reports its recorded findings without running. An exit code the
//! module doesn't declare, or its findings code with no findings in the
//! output, fails the run under any strategy.
//!
//! Spawns the real CLI in a scratch git repository.

mod common;

use common::{aspect_cli, base_env, multitool_host, serve};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Prints `<file>:<line>:<text>` for every line holding `TODO` in the files
/// it is given and exits 1 when it printed any. Appends its arguments to
/// `$FAKELINT_LOG`; with `$FAKELINT_FAIL` set it exits 3 instead, with
/// `$FAKELINT_NO_REPORT` set it exits 1 (its findings code) before linting,
/// with `$FAKELINT_KILL` set it kills itself, and with `$FAKELINT_STRAY` set
/// it also reports a finding on `elsewhere.txt`, a file it wasn't given.
const FAKELINT: &[u8] = br#"#!/bin/sh
if [ -n "$FAKELINT_FAIL" ]; then echo "boom" >&2; exit 3; fi
if [ -n "$FAKELINT_NO_REPORT" ]; then echo "launcher failed" >&2; exit 1; fi
if [ -n "$FAKELINT_KILL" ]; then kill -KILL $$; fi
echo "$*" >> "$FAKELINT_LOG"
if [ -n "$FAKELINT_STRAY" ]; then echo "elsewhere.txt:1:TODO stray"; fi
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
    tool = engine.binary("fakelint"),
    srcs = ["**/*.txt"],
    inputs = ["fakelint.cfg"],
    check = lambda files: files,
    parse = _parse,
)
"#;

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
}

/// A git repository with `fakelint` pinned and selected in config.axl:
/// `main` holds `old.txt` (one TODO) and `clean.txt`; the checked-out
/// branch `feature` adds `new.txt` (one TODO).
fn repo() -> Repo {
    repo_with_config("")
}

/// `repo()` with `extra` appended to config.axl's `config` function body
/// (four-space indented lines).
fn repo_with_config(extra: &str) -> Repo {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().join("repo");
    let aspect = root.join(".aspect");
    std::fs::create_dir_all(&aspect).unwrap();
    std::fs::write(root.join("MODULE.bazel"), "").unwrap();
    std::fs::write(aspect.join("fakelint.axl"), MODULE).unwrap();
    std::fs::write(
        aspect.join("config.axl"),
        format!(
            "load(\"@aspect//engine.axl\", \"engine\")\nload(\"@aspect//traits.axl\", \"LintTrait\")\nload(\"./fakelint.axl\", \"fakelint\")\n\ndef config(ctx):\n    ctx.tasks[\"lint\"].args.linters = [fakelint]\n{extra}"
        ),
    )
    .unwrap();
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
    Repo {
        cache: dir.path().join("cache"),
        log: dir.path().join("calls.log"),
        root,
        _dir: dir,
    }
}

impl Repo {
    /// `aspect lint --base-ref=main <args>` with `env` set, clearing the
    /// call log first.
    fn lint(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let _ = std::fs::remove_file(&self.log);
        let mut cmd = Command::new(aspect_cli());
        cmd.arg("lint")
            .arg("--base-ref=main")
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .envs(base_env())
            .env("ASPECT_CLI_CACHE", &self.cache)
            .env("HOME", self.root.parent().unwrap().join("home"))
            .env("FAKELINT_LOG", &self.log)
            .envs(env.iter().copied());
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

const FAIL: &[(&str, &str)] = &[("FAKELINT_FAIL", "1")];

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
fn findings_on_changed_files_are_reported_and_reused() {
    let repo = repo();
    let first = repo.lint(&[], &[]);
    assert_exit(&first, 1);
    assert_eq!(repo.calls(), ["new.txt"]);
    assert!(
        text(&first).contains("new.txt:1 · fakelint · todo — TODO new"),
        "{}",
        text(&first)
    );
    assert!(!text(&first).contains("old.txt"), "{}", text(&first));

    let second = repo.lint(&[], &[]);
    assert_exit(&second, 1);
    assert!(repo.calls().is_empty(), "{:?}", repo.calls());
    assert!(
        text(&second).contains("new.txt:1 · fakelint · todo — TODO new"),
        "{}",
        text(&second)
    );
}

#[test]
fn a_strategy_that_keeps_every_finding_lints_every_file() {
    let repo = repo();
    let output = repo.lint(&["--strategy=soft"], &[]);
    assert_exit(&output, 0);
    assert_eq!(repo.calls(), ["clean.txt new.txt old.txt"]);
    assert!(
        text(&output).contains("old.txt:2 · fakelint · todo — TODO old"),
        "{}",
        text(&output)
    );
}

#[test]
fn a_changed_input_invalidates_recorded_findings() {
    let repo = repo();
    assert_exit(&repo.lint(&[], &[]), 1);
    std::fs::write(repo.root.join("fakelint.cfg"), "v2\n").unwrap();
    assert_exit(&repo.lint(&[], &[]), 1);
    assert_eq!(repo.calls(), ["new.txt"]);
}

#[test]
fn result_cache_off_lints_again() {
    let repo = repo();
    assert_exit(&repo.lint(&[], &[]), 1);
    assert_exit(&repo.lint(&["--result-cache=off"], &[]), 1);
    assert_eq!(repo.calls(), ["new.txt"]);
}

#[test]
fn an_undeclared_exit_code_fails_under_any_strategy() {
    let repo = repo();
    let output = repo.lint(&["--strategy=soft"], FAIL);
    assert_exit(&output, 1);
    assert!(
        text(&output).contains("fakelint exited with code 3 on 3 files"),
        "{}",
        text(&output)
    );

    // Nothing was recorded: the next run lints again.
    assert_exit(&repo.lint(&["--strategy=soft"], &[]), 0);
    assert_eq!(repo.calls(), ["clean.txt new.txt old.txt"]);
}

#[test]
fn a_finding_on_no_file_of_its_batch_is_reported_again() {
    let repo = repo();
    let stray = &[("FAKELINT_STRAY", "1")];
    for run in ["cold", "warm"] {
        let output = repo.lint(&["--strategy=soft"], stray);
        assert_exit(&output, 0);
        assert!(
            text(&output).contains("elsewhere.txt:1 · fakelint · todo — TODO stray"),
            "{run}: {}",
            text(&output)
        );
        assert_eq!(repo.calls(), ["clean.txt new.txt old.txt"], "{run}");
    }
}

#[test]
fn a_finding_on_no_file_of_several_batches_is_reported_once() {
    let repo = repo_with_config(
        "    ctx.tasks[\"lint\"].args.linters = [engine.linter(name = fakelint.name, tool = fakelint.tool, srcs = fakelint.srcs, inputs = fakelint.inputs, check = fakelint.check, parse = fakelint.parse, batch_size = 1)]\n",
    );
    let output = repo.lint(&["--strategy=soft"], &[("FAKELINT_STRAY", "1")]);
    assert_exit(&output, 0);
    assert_eq!(
        text(&output).matches("elsewhere.txt:1 · fakelint").count(),
        1,
        "{}",
        text(&output)
    );
}

#[test]
fn a_batch_without_an_exit_code_did_not_finish() {
    let repo = repo();
    let output = repo.lint(&["--strategy=soft"], &[("FAKELINT_KILL", "1")]);
    assert_exit(&output, 1);
    assert!(
        text(&output).contains("fakelint did not finish on 3 files"),
        "{}",
        text(&output)
    );
    assert!(
        !text(&output).contains("exited with code"),
        "{}",
        text(&output)
    );
}

#[test]
fn a_findings_exit_code_without_findings_fails() {
    let repo = repo();
    let output = repo.lint(&["--strategy=soft"], &[("FAKELINT_NO_REPORT", "1")]);
    assert_exit(&output, 1);
    assert!(
        text(&output).contains(
            "fakelint exited with code 1 on 3 files, which means findings, but reported none:\nlauncher failed"
        ),
        "{}",
        text(&output)
    );

    // Nothing was recorded: the next run lints again, and records its
    // findings, so the run after that lints nothing.
    assert_exit(&repo.lint(&["--strategy=soft"], &[]), 0);
    assert_eq!(repo.calls(), ["clean.txt new.txt old.txt"]);
    let warm = repo.lint(&["--strategy=soft"], &[]);
    assert_exit(&warm, 0);
    assert!(repo.calls().is_empty(), "{:?}", repo.calls());
    assert!(
        text(&warm).contains("old.txt:2 · fakelint · todo — TODO old"),
        "{}",
        text(&warm)
    );
}

/// config.axl lines that print each `lint_report` SARIF the hooks get, and,
/// from a `lint_end` hook, whether each report is still readable and the
/// directory the reports are in. A second linter, `nothing`, matches no
/// file.
const REPORT_HOOKS: &str = r#"    ctx.tasks["lint"].args.linters = [fakelint, engine.linter(name = "nothing", tool = fakelint.tool, srcs = ["**/*.none"], check = fakelint.check, parse = fakelint.parse)]
    seen = []

    def _report(ctx, path):
        seen.append(path)
        for run in json.decode(ctx.std.fs.read_to_string(path))["runs"]:
            print("lint_report: %s %s %d" % (path.split("/")[-1], run["tool"]["driver"]["name"], len(run["results"])))
            for r in run["results"]:
                loc = r["locations"][0]["physicalLocation"]
                print("lint_report: %s:%d %s" % (loc["artifactLocation"]["uri"], loc["region"]["startLine"], r["ruleId"]))

    def _end(ctx, _relevant):
        for path in seen:
            print("lint_end: %s readable %s" % (path.split("/")[-1], ctx.std.fs.exists(path)))
            print("reports in: " + path[:path.rfind("/")])

    ctx.traits[LintTrait].lint_report.append(_report)
    ctx.traits[LintTrait].lint_end.append(_end)
"#;

/// The directory the `REPORT_HOOKS` hooks saw the reports in.
fn reports_dir(output: &Output) -> PathBuf {
    let out = text(output);
    let line = out
        .lines()
        .find_map(|l| l.strip_prefix("reports in: "))
        .unwrap_or_else(|| panic!("no report directory: {out}"));
    PathBuf::from(line)
}

#[test]
fn findings_reach_lint_report_hooks_as_sarif() {
    let repo = repo_with_config(REPORT_HOOKS);
    let output = repo.lint(&["--strategy=soft"], &[]);
    assert_exit(&output, 0);
    for want in [
        "lint_report: fakelint.sarif fakelint 2",
        "lint_report: new.txt:1 todo",
        "lint_report: old.txt:2 todo",
        "lint_end: fakelint.sarif readable True",
    ] {
        assert!(text(&output).contains(want), "{want}: {}", text(&output));
    }
    assert!(
        !text(&output).contains("nothing.sarif"),
        "{}",
        text(&output)
    );
    let dir = reports_dir(&output);
    assert!(!dir.exists(), "{} outlived the task", dir.display());
}

#[test]
fn a_linter_that_finds_nothing_sends_an_empty_report() {
    let repo = repo_with_config(REPORT_HOOKS);
    std::fs::write(repo.root.join("new.txt"), "done\n").unwrap();
    for run in ["cold", "warm"] {
        let output = repo.lint(&[], &[]);
        assert_exit(&output, 0);
        assert!(
            text(&output).contains("lint_report: fakelint.sarif fakelint 0"),
            "{run}: {}",
            text(&output)
        );
    }
}

#[test]
fn a_linter_whose_every_batch_fails_sends_no_report() {
    let repo = repo_with_config(REPORT_HOOKS);
    let output = repo.lint(&["--strategy=soft"], FAIL);
    assert_exit(&output, 1);
    assert!(!text(&output).contains("lint_report:"), "{}", text(&output));
}

#[test]
fn target_patterns_are_ignored_with_a_warning() {
    let repo = repo();
    let output = repo.lint(&["--strategy=soft", "old.txt"], &[]);
    assert_exit(&output, 0);
    assert!(
        text(&output).contains("Ignoring the target patterns"),
        "{}",
        text(&output)
    );
    assert_eq!(repo.calls(), ["clean.txt new.txt old.txt"]);

    let output = repo.lint(&["--strategy=soft"], &[]);
    assert!(!text(&output).contains("Ignoring"), "{}", text(&output));
}

#[test]
fn two_linters_with_one_name_are_refused() {
    let repo = repo_with_config("    ctx.tasks[\"lint\"].args.linters = [fakelint, fakelint]\n");
    let output = repo.lint(&[], &[]);
    assert_ne!(output.status.code(), Some(0), "{}", text(&output));
    assert!(
        text(&output).contains("two entries of `linters` are named \"fakelint\""),
        "{}",
        text(&output)
    );
    assert!(repo.calls().is_empty(), "{:?}", repo.calls());
}
