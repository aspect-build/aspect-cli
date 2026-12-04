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

/// Strips trailing spaces from each file it is given, or with `$FAKEFMT_GROW`
/// set appends a `#` line to it (a formatter that never settles), and
/// appends its arguments, one run per line, to `$FAKEFMT_LOG`, and again to
/// `$FAKEFMT_LOG.done` once it has formatted them. It prints
/// `$FAKEFMT_SAY` on stdout. With `$FAKEFMT_FAIL` set it exits 3 instead.
/// Given `--crash` first, it appends a line with trailing spaces to each
/// file and then exits 3: a tool that fails after rewriting files.
///
/// `$FAKEFMT_EDIT=<args>|<n>|<path>` makes the `<n>`th run with arguments
/// `<args>` append an unformatted line to `<path>` once `<path>` is
/// formatted: right after formatting it when `<path>` is among `<args>`,
/// else once a run with arguments `<path>` is done. That stands in for an
/// edit made while `aspect format` runs.
const FAKEFMT: &[u8] = br##"#!/bin/sh
if [ -n "$FAKEFMT_FAIL" ]; then echo "boom on $*" >&2; exit 3; fi
if [ "$1" = "--crash" ]; then
  echo "$*" >> "$FAKEFMT_LOG"
  shift
  for f in "$@"; do printf 'crashed  \n' >> "$f"; done
  exit 3
fi
echo "$*" >> "$FAKEFMT_LOG"
[ -z "$FAKEFMT_SAY" ] || echo "$FAKEFMT_SAY"
for f in "$@"; do
  if [ -n "$FAKEFMT_GROW" ]; then echo "#" >> "$f"; else perl -pi -e 's/ +$//' "$f"; fi
done
echo "$*" >> "$FAKEFMT_LOG.done"
[ -n "$FAKEFMT_EDIT" ] || exit 0
IFS='|' read -r args n path <<EDIT
$FAKEFMT_EDIT
EDIT
[ "$*" = "$args" ] && [ "$(grep -cxF -- "$args" "$FAKEFMT_LOG")" = "$n" ] || exit 0
i=0
while ! grep -qxF -- "$path" "$FAKEFMT_LOG.done" && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done
printf 'edit  \n' >> "$path"
"##;

const MODULE: &str = r#"
load("@aspect//engine.axl", "engine")

def _fakefmt(name, batch_size = 64, ok = None, flags = []):
    return engine.formatter(
        name = name,
        tool = engine.binary("fakefmt"),
        srcs = ["**/*.txt"],
        inputs = ["**/fakefmt.cfg"],
        format = lambda files: flags + files,
        batch_size = batch_size,
        ok = ok,
    )

fakefmt = _fakefmt("fakefmt")

# One file per run, so the files run in separate, possibly parallel, batches.
fakefmt_single = _fakefmt("fakefmt_single", batch_size = 1)

# Exit code 0 counts only with "formatted" on stdout.
fakefmt_checked = _fakefmt("fakefmt_checked", ok = lambda exit_code, stdout, stderr: "formatted" in stdout)

# Rewrites every file, then fails.
fakefmt_crash = _fakefmt("fakefmt_crash", flags = ["--crash"])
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

fn head(root: &Path) -> String {
    let out = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(root)
        .output()
        .expect("git");
    assert!(out.status.success(), "git rev-parse HEAD");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A `config.axl` that loads the fakefmt modules and sets `body` (indented
/// into `config(ctx)`).
fn config_axl(body: &str) -> String {
    format!(
        "load(\"./fakefmt.axl\", \"fakefmt\", \"fakefmt_checked\", \"fakefmt_crash\", \"fakefmt_single\")\n\ndef config(ctx):\n    {body}\n"
    )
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
    std::fs::write(aspect.join("config.axl"), config_axl(config_body)).unwrap();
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
    /// `aspect format <args>` in `cwd` (relative to the root) with `env`
    /// added, clearing the call logs first.
    fn format_with(&self, cwd: &str, args: &[&str], env: &[(&str, &str)]) -> Output {
        let _ = std::fs::remove_file(&self.log);
        let _ = std::fs::remove_file(self.log.with_extension("log.done"));
        Command::new(aspect_cli())
            .arg("format")
            .args(args)
            .current_dir(self.root.join(cwd))
            .env_clear()
            .envs(base_env())
            .env("ASPECT_CLI_CACHE", &self.cache)
            .env("HOME", self.root.parent().unwrap().join("home"))
            .env("FAKEFMT_LOG", &self.log)
            .envs(env.iter().copied())
            .output()
            .expect("spawn aspect-cli")
    }

    fn format_in(&self, cwd: &str, args: &[&str]) -> Output {
        self.format_with(cwd, args, &[])
    }

    fn format(&self, args: &[&str]) -> Output {
        self.format_in(".", args)
    }

    /// The file lists fakefmt was run with since the last `format`, in
    /// the order the runs started.
    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// `calls`, sorted: for runs whose order parallelism decides.
    fn sorted_calls(&self) -> Vec<String> {
        let mut calls = self.calls();
        calls.sort();
        calls
    }

    /// Replaces `config.axl` with one that sets `body` (see `config_axl`).
    fn configure(&self, body: &str) {
        self.write(".aspect/config.axl", &config_axl(body));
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

    repo.write("a.txt", "a\n");
    let first = repo.format(&["--scope=all"]);
    assert_exit(&first, 0);
    assert_eq!(
        repo.calls(),
        ["a.txt sub/b.txt", "sub/b.txt"],
        "the second pass runs only on the file the first one rewrote"
    );
    assert_eq!(repo.read("sub/b.txt"), "b\n");
    assert_eq!(repo.read("c.md"), "c  \n", "c.md matches no srcs");

    let second = repo.format(&["--scope=all"]);
    assert_exit(&second, 0);
    assert!(repo.calls().is_empty(), "{:?}", repo.calls());

    repo.write("sub/b.txt", "edited  \n");
    assert_exit(&repo.format(&["--scope=all"]), 0);
    assert_eq!(repo.calls(), ["sub/b.txt", "sub/b.txt"]);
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
    assert_exit(&repo.format_in("sub", &["--scope=all"]), 0);
    assert_eq!(repo.calls(), ["sub/b.txt", "sub/b.txt"]);
    assert_eq!(repo.read("a.txt"), "a  \n");

    assert_exit(&repo.format_in("sub", &["../a.txt"]), 0);
    assert_eq!(repo.calls(), ["a.txt", "a.txt"]);
    assert_eq!(repo.read("a.txt"), "a\n");
}

#[test]
fn scope_changed_runs_the_changed_files_under_the_current_directory() {
    let repo = repo(FORMATTERS);
    let base = head(&repo.root);
    repo.write("a.txt", "a2  \n");
    repo.write("sub/b.txt", "b2  \n");
    repo.write("sub/d.txt", "d  \n");
    git(&repo.root, &["add", "-A"]);
    git(&repo.root, &["commit", "-qm", "change"]);
    repo.write("sub/d.txt", "d\n");
    git(&repo.root, &["commit", "-qam", "format d"]);
    let merge_base = format!("--merge-base={base}");

    assert_exit(&repo.format_in("sub", &[&merge_base]), 0);
    assert_eq!(repo.calls(), ["sub/b.txt sub/d.txt", "sub/b.txt"]);
    assert_eq!(repo.read("a.txt"), "a2  \n", "a.txt is outside sub");

    assert_exit(&repo.format(&[&merge_base]), 0);
    assert_eq!(repo.calls(), ["a.txt", "a.txt"]);
}

#[test]
fn formatters_outside_a_git_repository_fail_with_a_message() {
    let repo = repo(FORMATTERS);
    std::fs::remove_dir_all(repo.root.join(".git")).unwrap();
    for args in [&[][..], &["--scope=all"], &["a.txt"]] {
        let output = repo.format(args);
        assert_exit(&output, 1);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("is not in a git repository"), "{stderr}");
        assert!(!stderr.contains("Traceback"), "{stderr}");
        assert!(repo.calls().is_empty(), "{:?}", repo.calls());
    }
}

/// Each batch's output goes to files of its own: a run of many more batches
/// than the process may hold descriptors open must not run out of them.
#[test]
fn many_batches_keep_no_descriptor_open_per_batch() {
    let repo = repo(r#"ctx.tasks["format"].args.formatters = [fakefmt_single]"#);
    repo.write("a.txt", "a\n");
    repo.write("sub/b.txt", "b\n");
    std::fs::create_dir_all(repo.root.join("many")).unwrap();
    for i in 0..300 {
        repo.write(&format!("many/f{i:03}.txt"), "f\n");
    }
    let output = Command::new("/bin/sh")
        .args(["-c", "ulimit -n 256 && exec \"$0\" format --scope=all"])
        .arg(aspect_cli())
        .current_dir(&repo.root)
        .env_clear()
        .envs(base_env())
        .env("ASPECT_CLI_CACHE", &repo.cache)
        .env("HOME", repo.root.parent().unwrap().join("home"))
        .env("FAKEFMT_LOG", &repo.log)
        .output()
        .expect("spawn aspect-cli");
    assert_exit(&output, 0);
    assert_eq!(repo.calls().len(), 302);
}

#[test]
fn a_positional_folder_formats_the_files_under_it() {
    let repo = repo(FORMATTERS);
    assert_exit(&repo.format(&["sub"]), 0);
    assert_eq!(repo.calls(), ["sub/b.txt", "sub/b.txt"]);
    assert_eq!(repo.read("a.txt"), "a  \n");

    assert_exit(&repo.format_in("sub", &[".."]), 0);
    assert_eq!(repo.calls(), ["a.txt", "a.txt"]);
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
    assert_eq!(repo.calls(), ["a.txt sub/b.txt", "a.txt sub/b.txt"]);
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
    let failed = repo.format_with(".", &["--scope=all"], &[("FAKEFMT_FAIL", "1")]);
    assert_exit(&failed, 3);
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("fakefmt exited with code 3 on 2 files"),
        "{stderr}"
    );
    assert!(stderr.contains("boom on a.txt sub/b.txt"), "{stderr}");

    assert_exit(&repo.format(&["--scope=all"]), 0);
    assert_eq!(repo.calls(), ["a.txt sub/b.txt", "a.txt sub/b.txt"]);
}

#[test]
fn a_run_its_ok_check_rejects_fails_and_records_nothing() {
    let repo = repo(r#"ctx.tasks["format"].args.formatters = [fakefmt_checked]"#);
    let failed = repo.format(&["--scope=all"]);
    assert_exit(&failed, 1);
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("fakefmt_checked exited with code 0 on 2 files, and the module's `ok` check rejected its output"),
        "{stderr}"
    );
    assert_eq!(
        repo.calls(),
        ["a.txt sub/b.txt"],
        "no second pass after a failure"
    );

    let ok = repo.format_with(".", &["--scope=all"], &[("FAKEFMT_SAY", "formatted")]);
    assert_exit(&ok, 0);
    assert_eq!(repo.calls(), ["a.txt sub/b.txt"], "nothing was recorded");
    assert_exit(&repo.format(&["--scope=all"]), 0);
    assert!(repo.calls().is_empty(), "{:?}", repo.calls());
}

#[test]
fn an_edit_between_batches_is_never_recorded_as_formatted() {
    let repo = repo(r#"ctx.tasks["format"].args.formatters = [fakefmt_single]"#);
    // sub/b.txt's batch edits a.txt after a.txt's batch has formatted it.
    let edit = [("FAKEFMT_EDIT", "sub/b.txt|1|a.txt")];
    assert_exit(&repo.format_with(".", &["--scope=all"], &edit), 0);
    assert_eq!(
        repo.sorted_calls(),
        ["a.txt", "a.txt", "sub/b.txt", "sub/b.txt"]
    );
    assert_eq!(
        repo.read("a.txt"),
        "a\nedit\n",
        "the second pass formats the edit"
    );

    // The content the edit left behind, which hashing after the batches saw.
    repo.write("a.txt", "a\nedit  \n");
    assert_exit(&repo.format(&["--scope=all"]), 0);
    assert_eq!(repo.calls(), ["a.txt", "a.txt"]);
    assert_eq!(repo.read("a.txt"), "a\nedit\n");

    assert_exit(&repo.format(&["--scope=all"]), 0);
    assert!(repo.calls().is_empty(), "{:?}", repo.calls());
}

#[test]
fn an_edit_during_the_second_pass_is_never_recorded_as_formatted() {
    let repo = repo(FORMATTERS);
    let edit = [("FAKEFMT_EDIT", "a.txt sub/b.txt|2|a.txt")];
    assert_exit(&repo.format_with(".", &["--scope=all"], &edit), 0);
    assert_eq!(repo.calls(), ["a.txt sub/b.txt", "a.txt sub/b.txt"]);
    assert_eq!(repo.read("a.txt"), "a\nedit  \n");

    assert_exit(&repo.format(&["--scope=all"]), 0);
    assert_eq!(
        repo.calls(),
        ["a.txt", "a.txt"],
        "sub/b.txt was recorded, a.txt was not"
    );
    assert_eq!(repo.read("a.txt"), "a\nedit\n");
}

#[test]
fn a_formatter_that_never_settles_is_never_recorded_and_named_in_a_warning() {
    let repo = repo(FORMATTERS);
    let grow = [("FAKEFMT_GROW", "1")];
    for _ in 0..2 {
        let output = repo.format_with(".", &["--scope=all"], &grow);
        assert_exit(&output, 0);
        assert_eq!(repo.calls(), ["a.txt sub/b.txt", "a.txt sub/b.txt"]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("WARNING: fakefmt changed 2 files again when run a second time, so their results are not cached: a.txt, sub/b.txt. Either they were edited during the run, or fakefmt is not idempotent."),
            "{stderr}"
        );
    }
    assert_eq!(repo.read("a.txt"), "a  \n#\n#\n#\n#\n");
}

#[test]
fn the_unsettled_warning_names_at_most_ten_files() {
    let repo = repo(FORMATTERS);
    for i in 1..=11 {
        repo.write(&format!("f{i:02}.txt"), "f\n");
    }
    let output = repo.format_with(".", &["--scope=all"], &[("FAKEFMT_GROW", "1")]);
    assert_exit(&output, 0);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("WARNING: fakefmt changed 13 files again when run a second time, so their results are not cached: a.txt, f01.txt, f02.txt, f03.txt, f04.txt, f05.txt, f06.txt, f07.txt, f08.txt, f09.txt and 3 more. Either"),
        "{stderr}"
    );
}

#[test]
fn a_file_a_failed_formatter_rewrote_runs_through_the_next_formatter() {
    let repo = repo(FORMATTERS);
    repo.write("a.txt", "a\n");
    assert_exit(&repo.format(&["--scope=all"]), 0);

    repo.configure(r#"ctx.tasks["format"].args.formatters = [fakefmt_crash, fakefmt]"#);
    let output = repo.format(&["--scope=all"]);
    assert_exit(&output, 3);
    assert_eq!(
        repo.calls(),
        [
            "--crash a.txt sub/b.txt",
            "a.txt sub/b.txt",
            "a.txt sub/b.txt"
        ],
        "fakefmt's results for the content fakefmt_crash replaced are no hit"
    );
    assert_eq!(repo.read("a.txt"), "a\ncrashed\n");
    assert_eq!(repo.read("sub/b.txt"), "b\ncrashed\n");
}

#[test]
fn result_cache_off_skips_the_second_pass() {
    let repo = repo(FORMATTERS);
    assert_exit(&repo.format(&["--scope=all", "--result-cache=off"]), 0);
    assert_eq!(repo.calls(), ["a.txt sub/b.txt"]);
}

#[test]
fn a_positional_path_with_nothing_to_format_is_named_in_a_warning() {
    let repo = repo(FORMATTERS);
    repo.write(".gitignore", "ignored.txt\nbuild/\n");
    repo.write(".gitattributes", "gen.txt linguist-generated\n");
    repo.write("ignored.txt", "i  \n");
    std::fs::create_dir_all(repo.root.join("build")).unwrap();
    repo.write("build/out.txt", "o  \n");
    repo.write("gen.txt", "g  \n");
    let output = repo.format(&[
        "ignored.txt",
        "build/out.txt",
        "gen.txt",
        "missing.txt",
        "../elsewhere.txt",
        "a.txt",
    ]);
    assert_exit(&output, 0);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("WARNING: Not formatting 5 paths: ../elsewhere.txt (outside the repository), ignored.txt (ignored by git), build/out.txt (ignored by git), gen.txt (excluded by .gitattributes), missing.txt (not found)."),
        "{stderr}"
    );
    assert_eq!(repo.calls(), ["a.txt", "a.txt"]);
    assert_eq!(repo.read("ignored.txt"), "i  \n");

    let quiet = repo.format(&["a.txt"]);
    assert!(!String::from_utf8_lossy(&quiet.stderr).contains("Not formatting"));
}

#[test]
fn the_positional_path_warning_names_at_most_ten_paths() {
    let repo = repo(FORMATTERS);
    let missing: Vec<String> = (1..=12).map(|i| format!("m{i:02}.txt")).collect();
    let mut args: Vec<&str> = missing.iter().map(String::as_str).collect();
    args.push("a.txt");
    let output = repo.format(&args);
    assert_exit(&output, 0);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("WARNING: Not formatting 12 paths: m01.txt (not found), m02.txt (not found), m03.txt (not found), m04.txt (not found), m05.txt (not found), m06.txt (not found), m07.txt (not found), m08.txt (not found), m09.txt (not found), m10.txt (not found) and 2 more."),
        "{stderr}"
    );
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
