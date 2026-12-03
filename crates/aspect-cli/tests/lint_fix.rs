//! `aspect lint --fix` with a linter from `config.axl` whose module declares
//! a fix (`engine.fix`): the fixer runs only when patches are wanted, never
//! writes the work tree itself, its patches are kept per hunk by the
//! linter's strategy and applied, and a file whose content and inputs it
//! already fixed takes its patch from the result cache without running.
//!
//! Spawns the real CLI in a scratch git repository, with the tool pinned in
//! the repository's `.aspect/tools.lock.json` and served by a local HTTP
//! server.

mod common;

use common::{aspect_cli, base_env, multitool_host, serve};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// `fakelint check <files>` prints `<file>:<line>:<text>` for every line
/// holding `TODO` and exits 1 when it printed any. `fakelint fix <file>`
/// reads the file on stdin and prints it with `TODO` turned into `DONE`,
/// appending the file name to `$FAKELINT_FIX_LOG`; with `$FAKELINT_FIX_FAIL`
/// set it exits 3 instead.
const FAKELINT: &[u8] = br#"#!/bin/sh
mode="$1"; shift
if [ "$mode" = fix ]; then
  if [ -n "$FAKELINT_FIX_FAIL" ]; then echo "fixer broke" >&2; exit 3; fi
  echo "$1" >> "$FAKELINT_FIX_LOG"
  sed s/TODO/DONE/
  exit 0
fi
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
            "has_fix": True,
            "related_files": [],
        })
    return out

fakelint = engine.linter(
    name = "fakelint",
    tool = engine.binary("fakelint"),
    srcs = ["**/*.txt"],
    check = lambda files: ["check"] + files,
    parse = _parse,
    fix = engine.fix(args = lambda files: ["fix"] + files, output = engine.STDIN),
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

/// `big.txt` as `main` holds it: a TODO on line 1, then 19 plain lines.
fn big_on_main() -> String {
    let mut s = String::from("TODO first\n");
    for i in 2..=20 {
        s.push_str(&format!("line {i}\n"));
    }
    s
}

struct Repo {
    _dir: tempfile::TempDir,
    root: PathBuf,
    cache: PathBuf,
    log: PathBuf,
}

/// A git repository with `fakelint` pinned and selected in config.axl:
/// `main` holds `old.txt` (one TODO) and `big.txt` (a TODO on line 1); the
/// checked-out branch `feature` adds `new.txt` (one TODO) and puts a TODO on
/// `big.txt`'s last line, far from its first.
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
    std::fs::write(root.join("old.txt"), "x\nTODO old\n").unwrap();
    std::fs::write(root.join("big.txt"), big_on_main()).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "init"]);
    git(&root, &["checkout", "-qb", "feature"]);
    std::fs::write(root.join("new.txt"), "TODO new\n").unwrap();
    std::fs::write(
        root.join("big.txt"),
        big_on_main().replace("line 20\n", "TODO last\n"),
    )
    .unwrap();
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "feature"]);
    Repo {
        cache: dir.path().join("cache"),
        log: dir.path().join("fixes.log"),
        root,
        _dir: dir,
    }
}

impl Repo {
    /// `aspect lint --base-ref=main <args>`, clearing the fix log first.
    fn lint(&self, args: &[&str], fail: bool) -> Output {
        let _ = std::fs::remove_file(&self.log);
        let mut cmd = Command::new(aspect_cli());
        cmd.arg("lint")
            .arg("--base-ref=main")
            .arg("--remote-result-cache=off")
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .envs(base_env())
            .env("ASPECT_CLI_CACHE", &self.cache)
            .env("HOME", self.root.parent().unwrap().join("home"))
            .env("FAKELINT_FIX_LOG", &self.log);
        if fail {
            cmd.env("FAKELINT_FIX_FAIL", "1");
        }
        cmd.output().expect("spawn aspect-cli")
    }

    /// The files fakelint fixed since the last `lint`.
    fn fixed(&self) -> Vec<String> {
        let mut out: Vec<String> = std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect();
        out.sort();
        out
    }

    fn read(&self, file: &str) -> String {
        std::fs::read_to_string(self.root.join(file)).unwrap()
    }

    /// Paths `git status --porcelain` lists as changed.
    fn dirty(&self) -> String {
        let out = Command::new("git")
            .args(["status", "--porcelain"])
            .current_dir(&self.root)
            .output()
            .expect("git status");
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn reset(&self) {
        git(&self.root, &["checkout", "-q", "--", "."]);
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
fn without_fix_the_fixer_never_runs_and_the_tree_is_untouched() {
    let repo = repo();
    assert_exit(&repo.lint(&[], false), 1);
    assert!(repo.fixed().is_empty(), "{:?}", repo.fixed());
    assert_eq!(repo.dirty(), "");
}

#[test]
fn fix_applies_the_fixes_on_changed_lines_only() {
    let repo = repo();
    let output = repo.lint(&["--fix"], false);
    // The findings are reported as linted, before the fix.
    assert_exit(&output, 1);
    assert_eq!(repo.fixed(), ["big.txt", "new.txt"]);
    assert_eq!(repo.read("new.txt"), "DONE new\n");

    // hold-the-line: the fix on big.txt's changed last line is applied, the
    // one on its untouched first line is dropped, and old.txt, which the
    // branch didn't change, isn't fixed at all.
    let big = repo.read("big.txt");
    assert!(big.starts_with("TODO first\n"), "{big}");
    assert!(big.ends_with("DONE last\n"), "{big}");
    assert_eq!(repo.read("old.txt"), "x\nTODO old\n");
}

#[test]
fn a_strategy_that_keeps_every_finding_fixes_every_file() {
    let repo = repo();
    assert_exit(&repo.lint(&["--fix", "--strategy=soft"], false), 0);
    assert_eq!(repo.read("old.txt"), "x\nDONE old\n");
    assert!(repo.read("big.txt").starts_with("DONE first\n"));
}

#[test]
fn a_warm_cache_fixes_without_running_the_fixer() {
    let repo = repo();
    assert_exit(&repo.lint(&["--fix"], false), 1);
    assert_eq!(repo.fixed(), ["big.txt", "new.txt"]);
    repo.reset();

    assert_exit(&repo.lint(&["--fix"], false), 1);
    assert!(repo.fixed().is_empty(), "{:?}", repo.fixed());
    assert_eq!(repo.read("new.txt"), "DONE new\n");
    repo.reset();

    // `verify` runs the fixer again and finds the recorded fixes right.
    let verified = repo.lint(&["--fix", "--result-cache=verify"], false);
    assert_exit(&verified, 1);
    assert_eq!(repo.fixed(), ["big.txt", "new.txt"]);
    assert!(
        !text(&verified).contains("--result-cache=verify"),
        "{}",
        text(&verified)
    );
}

#[test]
fn a_fixer_with_an_undeclared_exit_code_fails_the_run_and_records_nothing() {
    let repo = repo();
    let output = repo.lint(&["--fix", "--strategy=soft"], true);
    assert_exit(&output, 1);
    assert!(
        text(&output).contains("fakelint could not fix 1 file (exit code 3)"),
        "{}",
        text(&output)
    );
    assert_eq!(repo.dirty(), "");

    // Nothing was recorded: the next run fixes again.
    assert_exit(&repo.lint(&["--fix", "--strategy=soft"], false), 0);
    assert_eq!(repo.fixed(), ["big.txt", "new.txt", "old.txt"]);
}
