//! `aspect lint` and `aspect format` without a change set, driven end to end
//! against basil.
//!
//! Each case runs the real CLI in a scratch repository, most with
//! `--merge-base` naming a commit that isn't there, so change detection has
//! nothing to diff against. A run that needs the changed files must fail
//! before the build, and the Buildkite annotation it opened must end on that
//! failure and say why. For lint that is a strategy that scopes findings to
//! the change set (`hold-the-line`, `hold-the-file`, as the run's strategy or
//! one linter's override); for format it is `--scope=changed`, and
//! `--scope=git` outside a git work tree. `lint --strategy=hard` keeps every
//! finding and `format --scope=all` lists no files, so both go on to build; a
//! format run with nothing to format ends before it. basil's argv record
//! shows whether a build was asked for.
//!
//! The environment is the test's own: no ambient `GIT_*` variable, no system
//! or global git config, its own `HOME`, and a fake `buildkite-agent` on `PATH`
//! that records every `annotate` body.

#![cfg(unix)]

mod common;

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

use common::{base_env, basil_bin};

/// A commit no scratch repository holds.
const MISSING_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

/// The error a run that needs a change set ends on.
const NO_CHANGE_SET: &str = "Could not determine the changed files";

/// The part of that error that names an unreadable `--merge-base`.
const MISSING_MERGE_BASE: &str = "could not read or fetch the --merge-base commit";

/// The error `--scope=git` ends on outside a git work tree.
const NO_GIT_LISTING: &str = "Could not list the files git knows about";

/// Appends each `annotate` body to `$AGENT_LOG`, separated by a marker line.
const FAKE_AGENT: &str = r#"#!/bin/sh
if [ "$1" = "annotate" ]; then
  cat >> "$AGENT_LOG"
  echo "--- end annotate ---" >> "$AGENT_LOG"
fi
exit 0
"#;

struct Run {
    code: Option<i32>,
    stderr: String,
    /// basil's argv record, one line per Bazel invocation; empty when the
    /// CLI never ran Bazel.
    argv: String,
    /// Every Buildkite annotation body, in the order the CLI sent them.
    annotations: Vec<String>,
}

fn env(root: &Path) -> HashMap<String, String> {
    let mut env: HashMap<String, String> = base_env()
        .into_iter()
        .filter(|(k, _)| !k.starts_with("GIT_"))
        .collect();
    let path = |rel: &str| root.join(rel).to_string_lossy().into_owned();
    env.insert("HOME".into(), path("home"));
    env.insert("XDG_CONFIG_HOME".into(), path("home/.config"));
    env.insert("GIT_CONFIG_NOSYSTEM".into(), "1".into());
    env.insert("GIT_CONFIG_GLOBAL".into(), path("home/.gitconfig"));
    env.insert("GIT_CEILING_DIRECTORIES".into(), path(""));
    env
}

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(root.join("repo"))
        .env_clear()
        .envs(env(root))
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Runs `aspect <args>` under Buildkite in a fresh directory holding
/// `MODULE.bazel` and `MODULE.aspect`, committed to a one-commit git
/// repository when `git_repo`.
fn aspect(args: &[&str], git_repo: bool) -> Run {
    aspect_configured(args, git_repo, None)
}

/// [`aspect`], with `.aspect/config.axl`'s `config` body `config`, its
/// `BazelTrait` as `t`, when given.
fn aspect_configured(args: &[&str], git_repo: bool, config: Option<&str>) -> Run {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    let repo = root.join("repo");
    for d in ["home", "bin", "tmp", "repo"] {
        std::fs::create_dir_all(root.join(d)).expect("mkdir");
    }
    std::fs::write(repo.join("MODULE.bazel"), "").expect("MODULE.bazel");
    std::fs::write(repo.join("MODULE.aspect"), "").expect("MODULE.aspect");
    if let Some(body) = config {
        std::fs::create_dir_all(repo.join(".aspect")).expect(".aspect");
        std::fs::write(
            repo.join(".aspect/config.axl"),
            format!(
                "load(\"@aspect//traits.axl\", \"BazelTrait\")\n\ndef config(ctx: ConfigContext):\n    t = ctx.traits[BazelTrait]\n{body}"
            ),
        )
        .expect("config.axl");
    }
    if git_repo {
        git(root, &["init", "-q"]);
        git(root, &["add", "-A"]);
        git(root, &["commit", "-q", "-m", "init"]);
    }

    let agent = root.join("bin/buildkite-agent");
    std::fs::write(&agent, FAKE_AGENT).expect("fake agent");
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let agent_log = root.join("annotate.log");
    let argv_log = root.join("argv.log");

    // Stands in for the Bazel server: `bazel info server_pid` names it, and the
    // execution-log reader asks whether it is still alive.
    let mut daemon = Command::new("/bin/sleep")
        .arg("600")
        .spawn()
        .expect("spawning the daemon stand-in");

    let mut env = env(root);
    let path = format!(
        "{}:{}",
        root.join("bin").display(),
        env.get("PATH").cloned().unwrap_or_default()
    );
    let out = common::aspect_command()
        .args(args)
        .current_dir(&repo)
        .env_clear()
        .envs(env.drain())
        .env("PATH", path)
        .env("BUILDKITE", "true")
        .env("AGENT_LOG", &agent_log)
        .env("BAZEL_REAL", basil_bin())
        .env("BASIL_SERVER_PID", daemon.id().to_string())
        .env("BASIL_ARGV_LOG", &argv_log)
        .env("TMPDIR", root.join("tmp"))
        .env(
            "ASPECT_CREDENTIALS_FILE",
            root.join("home/credentials.json"),
        )
        .env("ASPECT_HISTORY_DIR", root.join("history"))
        .env("DO_NOT_TRACK", "1")
        .stdin(Stdio::null())
        .output()
        .expect("spawn aspect-cli");
    let _ = daemon.kill();
    let _ = daemon.wait();

    Run {
        code: out.status.code(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        argv: std::fs::read_to_string(&argv_log).unwrap_or_default(),
        annotations: std::fs::read_to_string(&agent_log)
            .unwrap_or_default()
            .split("--- end annotate ---\n")
            .filter(|b| !b.is_empty())
            .map(str::to_owned)
            .collect(),
    }
}

/// `aspect lint --merge-base=<MISSING_SHA> <extra> //...` in a git repository.
fn lint(extra: &[&str]) -> Run {
    let merge_base = format!("--merge-base={MISSING_SHA}");
    let mut args = vec!["lint", merge_base.as_str()];
    args.extend_from_slice(extra);
    args.push("//...");
    aspect(&args, true)
}

/// `aspect format --formatter-target=//:fmt <extra>`.
fn format(extra: &[&str], git_repo: bool) -> Run {
    let mut args = vec!["format", "--formatter-target=//:fmt"];
    args.extend_from_slice(extra);
    aspect(&args, git_repo)
}

fn built(run: &Run) -> bool {
    run.argv
        .lines()
        .any(|line| line.split_whitespace().any(|word| word == "build"))
}

/// Fails with `error` before the build, and the last annotation reads as a
/// failure of `title` that gives `error` as the reason.
fn assert_fails_before_the_build(run: &Run, title: &str, error: &str) {
    assert_eq!(run.code, Some(1), "{}", run.stderr);
    assert!(run.stderr.contains(error), "{}", run.stderr);
    assert!(!built(run), "built anyway:\n{}\n{}", run.argv, run.stderr);
    let last = run
        .annotations
        .last()
        .unwrap_or_else(|| panic!("no annotation was written:\n{}", run.stderr));
    assert!(
        last.contains(&format!("{title} · Failed")),
        "last annotation:\n{last}"
    );
    assert!(last.contains(error), "last annotation:\n{last}");
}

#[test]
fn hold_the_line_fails_before_the_build() {
    assert_fails_before_the_build(&lint(&[]), "lint //...", MISSING_MERGE_BASE);
}

#[test]
fn a_hold_the_file_override_fails_before_the_build() {
    let run = lint(&["--strategy=soft", "--linter-strategy=ruff=hold-the-file"]);
    assert_fails_before_the_build(&run, "lint //...", MISSING_MERGE_BASE);
}

#[test]
fn hard_goes_on_to_build() {
    let run = lint(&["--strategy=hard"]);
    assert!(!run.stderr.contains(NO_CHANGE_SET), "{}", run.stderr);
    assert!(built(&run), "never built:\n{}\n{}", run.argv, run.stderr);
}

#[test]
fn format_changed_fails_before_the_build() {
    let run = format(&[&format!("--merge-base={MISSING_SHA}")], true);
    assert!(run.stderr.contains(NO_CHANGE_SET), "{}", run.stderr);
    assert_fails_before_the_build(&run, "format //:fmt", MISSING_MERGE_BASE);
}

#[test]
fn format_git_outside_a_work_tree_fails_before_the_build() {
    let run = format(&["--scope=git"], false);
    assert_fails_before_the_build(&run, "format //:fmt", NO_GIT_LISTING);
}

#[test]
fn format_with_nothing_to_format_never_builds() {
    let run = format(&["--merge-base=HEAD"], true);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert!(run.stderr.contains("No files to format"), "{}", run.stderr);
    assert!(!built(&run), "built anyway:\n{}\n{}", run.argv, run.stderr);
}

#[test]
fn format_all_goes_on_to_build() {
    let run = format(&["--scope=all"], true);
    assert!(built(&run), "never built:\n{}\n{}", run.argv, run.stderr);
}

/// `run` built, through the console processor as `aspect build`'s does:
/// its build carries the console's capture flags.
fn assert_builds_through_the_console(run: &Run) {
    let build = run
        .argv
        .lines()
        .find(|line| line.split_whitespace().any(|word| word == "build"))
        .unwrap_or_else(|| panic!("never built:\n{}\n{}", run.argv, run.stderr));
    for flag in ["--isatty=0", "--curses=yes", "--show_progress"] {
        assert!(
            build.split_whitespace().any(|word| word == flag),
            "{flag} in {build}"
        );
    }
}

#[test]
fn format_builds_through_the_console() {
    assert_builds_through_the_console(&format(&["--scope=all"], true));
}

#[test]
fn gazelle_builds_through_the_console() {
    assert_builds_through_the_console(&aspect(&["gazelle", "--gazelle-target=//:gz"], true));
}

#[test]
fn format_runs_the_console_hooks() {
    let run = aspect_configured(
        &["format", "--formatter-target=//:fmt", "--scope=all"],
        true,
        Some(common::CONSOLE_HOOKS),
    );
    common::assert_console_hooks_ran(&run.stderr);
}

#[test]
fn gazelle_runs_the_console_hooks() {
    let run = aspect_configured(
        &["gazelle", "--gazelle-target=//:gz"],
        true,
        Some(common::CONSOLE_HOOKS),
    );
    common::assert_console_hooks_ran(&run.stderr);
}
