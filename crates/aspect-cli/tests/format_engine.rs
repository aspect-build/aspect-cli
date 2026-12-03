//! `aspect format` with formatters from `config.axl` (`engine.formatter`):
//! the tool is pinned in the repository's `.aspect/tools.lock.json` and
//! served by a local HTTP server, runs on the files its `srcs` match, and a
//! file whose current content it already formatted is skipped on the next
//! run. An exit code the module doesn't declare fails the task and records
//! nothing.
//!
//! Spawns the real CLI in a scratch git repository.

mod common;

use common::{aspect_cli, base_env, multitool_host, serve};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Strips trailing spaces from each file it is given and appends its
/// arguments, one run per line, to `$FAKEFMT_LOG`. With `$FAKEFMT_FAIL` set
/// it exits 3 instead.
const FAKEFMT: &[u8] = br#"#!/bin/sh
if [ -n "$FAKEFMT_FAIL" ]; then echo "boom on $*" >&2; exit 3; fi
echo "$*" >> "$FAKEFMT_LOG"
for f in "$@"; do perl -pi -e 's/ +$//' "$f"; done
"#;

const MODULE: &str = r#"
load("@aspect//engine.axl", "engine")

fakefmt = engine.formatter(
    name = "fakefmt",
    tool = engine.binary("fakefmt"),
    srcs = ["**/*.txt"],
    inputs = ["**/fakefmt.cfg"],
    format = lambda files: files,
)
"#;

struct Repo {
    _dir: tempfile::TempDir,
    root: PathBuf,
    cache: PathBuf,
    log: PathBuf,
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

/// A git repository whose `config.axl` sets `config_body` (indented into
/// `config(ctx)`), with `fakefmt` pinned in `.aspect/tools.lock.json` and
/// `a.txt`, `sub/b.txt` and `c.md` committed with trailing spaces.
fn repo(config_body: &str) -> Repo {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().join("repo");
    let aspect = root.join(".aspect");
    std::fs::create_dir_all(&aspect).unwrap();
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("MODULE.bazel"), "").unwrap();
    std::fs::write(aspect.join("fakefmt.axl"), MODULE).unwrap();
    std::fs::write(
        aspect.join("config.axl"),
        format!("load(\"./fakefmt.axl\", \"fakefmt\")\n\ndef config(ctx):\n    {config_body}\n"),
    )
    .unwrap();
    let (os, cpu) = multitool_host();
    let sha256: String = Sha256::digest(FAKEFMT)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let lock = serde_json::json!({
        "fakefmt": {"binaries": [{
            "kind": "file",
            "url": format!("{}/fakefmt", serve(vec![("/fakefmt", FAKEFMT.to_vec())]).0),
            "sha256": sha256,
            "os": os,
            "cpu": cpu,
        }]},
    });
    std::fs::write(aspect.join("tools.lock.json"), lock.to_string()).unwrap();
    std::fs::write(root.join("a.txt"), "a  \n").unwrap();
    std::fs::write(root.join("sub/b.txt"), "b  \n").unwrap();
    std::fs::write(root.join("c.md"), "c  \n").unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "init"]);
    Repo {
        cache: dir.path().join("cache"),
        log: dir.path().join("calls.log"),
        root,
        _dir: dir,
    }
}

impl Repo {
    /// `aspect format <args>` in `cwd` (relative to the root), clearing the
    /// call log first.
    fn format_in(&self, cwd: &str, args: &[&str], fail: bool) -> Output {
        let _ = std::fs::remove_file(&self.log);
        let mut cmd = Command::new(aspect_cli());
        cmd.arg("format")
            .args(args)
            .current_dir(self.root.join(cwd))
            .env_clear()
            .envs(base_env())
            .env("ASPECT_CLI_CACHE", &self.cache)
            .env("HOME", self.root.parent().unwrap().join("home"))
            .env("FAKEFMT_LOG", &self.log);
        if fail {
            cmd.env("FAKEFMT_FAIL", "1");
        }
        cmd.output().expect("spawn aspect-cli")
    }

    fn format(&self, args: &[&str]) -> Output {
        self.format_in(".", args, false)
    }

    /// The file lists fakefmt was run with since the last `format`.
    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.root.join(path)).unwrap()
    }

    fn write(&self, path: &str, content: &str) {
        std::fs::write(self.root.join(path), content).unwrap();
    }
}

fn assert_exit(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

const FORMATTERS: &str = r#"ctx.tasks["format"].args.formatters = [fakefmt]"#;

#[test]
fn formats_matching_files_and_skips_them_once_formatted() {
    let repo = repo(FORMATTERS);

    let first = repo.format(&["--scope=all"]);
    assert_exit(&first, 0);
    assert_eq!(repo.calls(), ["a.txt sub/b.txt"]);
    assert_eq!(repo.read("a.txt"), "a\n");
    assert_eq!(repo.read("c.md"), "c  \n", "c.md matches no srcs");

    let second = repo.format(&["--scope=all"]);
    assert_exit(&second, 0);
    assert!(repo.calls().is_empty(), "{:?}", repo.calls());

    repo.write("sub/b.txt", "edited  \n");
    assert_exit(&repo.format(&["--scope=all"]), 0);
    assert_eq!(repo.calls(), ["sub/b.txt"]);
    assert_eq!(repo.read("sub/b.txt"), "edited\n");
}

#[test]
fn result_cache_off_runs_every_file() {
    let repo = repo(FORMATTERS);
    assert_exit(&repo.format(&["--scope=all"]), 0);
    assert_exit(&repo.format(&["--scope=all", "--result-cache=off"]), 0);
    assert_eq!(repo.calls(), ["a.txt sub/b.txt"]);
}

#[test]
fn scope_follows_the_current_directory_and_positional_files() {
    let repo = repo(FORMATTERS);
    assert_exit(&repo.format_in("sub", &["--scope=all"], false), 0);
    assert_eq!(repo.calls(), ["sub/b.txt"]);
    assert_eq!(repo.read("a.txt"), "a  \n");

    assert_exit(&repo.format_in("sub", &["../a.txt"], false), 0);
    assert_eq!(repo.calls(), ["a.txt"]);
    assert_eq!(repo.read("a.txt"), "a\n");
}

#[test]
fn a_positional_folder_formats_the_files_under_it() {
    let repo = repo(FORMATTERS);
    assert_exit(&repo.format(&["sub"]), 0);
    assert_eq!(repo.calls(), ["sub/b.txt"]);
    assert_eq!(repo.read("a.txt"), "a  \n");

    assert_exit(&repo.format_in("sub", &[".."], false), 0);
    assert_eq!(repo.calls(), ["a.txt"]);
}

#[test]
fn a_generated_file_is_an_input_but_never_formatted() {
    let repo = repo(FORMATTERS);
    repo.write(
        ".gitattributes",
        "fakefmt.cfg linguist-generated\ngen.txt linguist-generated\n",
    );
    repo.write("fakefmt.cfg", "1\n");
    repo.write("gen.txt", "gen  \n");
    assert_exit(&repo.format(&["--scope=all"]), 0);
    assert_eq!(repo.calls(), ["a.txt sub/b.txt"]);
    assert_eq!(repo.read("gen.txt"), "gen  \n");

    repo.write("fakefmt.cfg", "2\n");
    assert_exit(&repo.format(&["--scope=all", "gen.txt", "a.txt"]), 0);
    assert_eq!(
        repo.calls(),
        ["a.txt"],
        "a changed input reruns the formatter"
    );
    assert_eq!(repo.read("gen.txt"), "gen  \n");
}

#[test]
fn an_undeclared_exit_code_fails_and_records_nothing() {
    let repo = repo(FORMATTERS);
    let failed = repo.format_in(".", &["--scope=all"], true);
    assert_exit(&failed, 3);
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("fakefmt exited with code 3 on 2 files"),
        "{stderr}"
    );
    assert!(stderr.contains("boom on a.txt sub/b.txt"), "{stderr}");

    assert_exit(&repo.format(&["--scope=all"]), 0);
    assert_eq!(repo.calls(), ["a.txt sub/b.txt"]);
}

#[test]
fn a_value_that_is_not_a_formatter_is_rejected_in_config() {
    let repo = repo(r#"ctx.tasks["format"].args.formatters = ["fakefmt"]"#);
    let output = repo.format(&["--scope=all"]);
    assert_exit(&output, 1);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(r#"arg "formatters": value `["fakefmt"]` does not match arg type"#),
        "{stderr}"
    );
}
