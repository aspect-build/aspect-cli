//! Flags a repository's `config.axl` injects through `BazelTrait`'s
//! `extra_*_flags` fields reach Bazel, in every shape the fields take: a plain
//! string, a `(flag, version)` pair and a `(flag, version, command)` triple,
//! whether appended to the list, added with `+=` or assigned. An entry whose
//! version condition or section is malformed ends the task before Bazel runs,
//! naming the field. A flag a `BazelTrait.rc_flags` hook returns comes after
//! every other injected flag, in `build`, `run`, `format`, `gazelle` and
//! delivery's release build alike, so it wins an option they both set.
//!
//! Each case runs a task in a fresh workspace against the `basil` fake;
//! `BASIL_ARGV_LOG` records every command line Bazel was given.

mod common;

use std::path::Path;
use std::process::{Command, Output, Stdio};

use common::{aspect_cli, base_env, basil_bin};

/// A workspace with no rc file and `.aspect/config.axl` running `body` in its
/// `config` (Starlark statements, each line indented four spaces).
fn workspace_with_config(body: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    std::fs::write(root.join("MODULE.bazel"), "").expect("MODULE.bazel");
    std::fs::write(root.join("MODULE.aspect"), "").expect("MODULE.aspect");
    std::fs::create_dir(root.join(".aspect")).expect(".aspect");
    std::fs::write(
        root.join(".aspect/config.axl"),
        format!(
            "load(\"@aspect//traits.axl\", \"BazelTrait\")\n\ndef config(ctx: ConfigContext):\n{body}\n"
        ),
    )
    .expect("config.axl");
    dir
}

/// Runs `aspect build //...` in `root` against basil, with no system or home
/// rc.
fn aspect_build(root: &Path) -> Output {
    aspect_task(root, &["build", "//..."])
}

/// Runs `aspect <args>` in `root` against basil, with no system or home rc.
/// `args[0]` is the task.
fn aspect_task(root: &Path, args: &[&str]) -> Output {
    Command::new(aspect_cli())
        .arg(args[0])
        .arg("--bazel-startup-flag=--nosystem_rc")
        .arg("--bazel-startup-flag=--nohome_rc")
        .args(&args[1..])
        .current_dir(root)
        .env_clear()
        .envs(base_env())
        .env("BAZEL_REAL", basil_bin())
        .env("BASIL_ARGV_LOG", root.join("argv.log"))
        .env("ASPECT_HISTORY_DIR", root.join("history"))
        .env("ASPECT_CREDENTIALS_FILE", root.join("credentials.json"))
        .env("HOME", root.join("home"))
        .env("DO_NOT_TRACK", "1")
        .stdin(Stdio::null())
        .output()
        .expect("running aspect")
}

/// The one Bazel `build` command line basil logged in `root`.
fn build_argv(root: &Path) -> String {
    let log = std::fs::read_to_string(root.join("argv.log")).unwrap_or_default();
    let builds: Vec<&str> = log
        .lines()
        .filter(|l| l.split_whitespace().any(|a| a == "build"))
        .collect();
    assert_eq!(builds.len(), 1, "one build: {log}");
    builds[0].to_owned()
}

#[test]
fn tuple_entries_from_config_reach_bazel() {
    let dir = workspace_with_config(
        r#"    t = ctx.traits[BazelTrait]
    t.extra_flags.append(("--remote_cache=grpc://cache:9092", "", "always"))
    t.extra_flags += [("--jobs=7", ">=7.0.0"), "--keep_going", ("--old=1", "<8.0.0")]
    t.extra_build_flags = [("--verbose_failures", "", "build")]
    t.extra_test_flags.append(("--test_env=FOO=1", "", "test"))
    t.extra_query_flags += [("--output=label", "")]
    t.extra_info_flags.append(("--show_make_env", ""))"#,
    );
    let output = aspect_build(dir.path());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let argv = build_argv(dir.path());
    for want in [
        "--remote_cache=grpc://cache:9092",
        "--jobs=7",
        "--keep_going",
        "--verbose_failures",
    ] {
        assert!(argv.contains(want), "`{want}` in: {argv}");
    }
    // basil reports Bazel 9.0.0, so the `<8.0.0` entry is gated off.
    for unwanted in [
        "--old=1",
        "--test_env=FOO=1",
        "--output=label",
        "--show_make_env",
    ] {
        assert!(!argv.contains(unwanted), "no `{unwanted}` in: {argv}");
    }
}

/// The startup options of the one Bazel `build` command line basil logged in
/// `root`: the tokens before the command.
fn build_startup_options(root: &Path) -> Vec<String> {
    build_argv(root)
        .split_whitespace()
        .take_while(|a| *a != "build")
        .map(str::to_owned)
        .collect()
}

#[test]
fn a_startup_section_entry_reaches_the_startup_options() {
    let dir = workspace_with_config(
        r#"    t = ctx.traits[BazelTrait]
    t.extra_flags.append(("--host_jvm_args=-Dfrom_field=1", "", "startup"))
    t.task_flags.append(lambda c: [("--host_jvm_args=-Dfrom_hook=1", ">=7.0.0", "startup")])"#,
    );
    let output = aspect_build(dir.path());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let startup = build_startup_options(dir.path());
    for want in [
        "--host_jvm_args=-Dfrom_field=1",
        "--host_jvm_args=-Dfrom_hook=1",
    ] {
        assert!(
            startup.iter().any(|a| a == want),
            "`{want}` among the startup options: {startup:?}"
        );
    }
}

/// `aspect build` with `body` in `config.axl` was refused with `message`: exit
/// 2, the message as an ERROR line, no traceback, and no Bazel `build`.
fn assert_refused(body: &str, message: &str) {
    let dir = workspace_with_config(body);
    let output = aspect_build(dir.path());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains(&format!("ERROR: {message}")),
        "expected `ERROR: {message}` in:\n{stderr}"
    );
    assert!(!stderr.contains("Traceback"), "no traceback:\n{stderr}");
    let log = std::fs::read_to_string(dir.path().join("argv.log")).unwrap_or_default();
    assert!(
        !log.lines()
            .any(|l| l.split_whitespace().any(|a| a == "build")),
        "Bazel never ran build: {log}"
    );
}

#[test]
fn a_malformed_version_condition_names_its_field() {
    assert_refused(
        r#"    ctx.traits[BazelTrait].extra_test_flags.append(("--x=1", "bogus"))"#,
        "Invalid version condition 'bogus' for --x=1 set in BazelTrait.extra_test_flags: ",
    );
}

#[test]
fn an_unknown_section_names_its_field() {
    assert_refused(
        r#"    ctx.traits[BazelTrait].extra_flags.append(("--x=1", "", "biuld"))"#,
        "Invalid rc section 'biuld' for --x=1 set in BazelTrait.extra_flags: name a Bazel command, 'always', 'common' or 'startup'",
    );
    assert_refused(
        r#"    ctx.traits[BazelTrait].task_flags.append(lambda c: [("--x=1", "", "tset")])"#,
        "Invalid rc section 'tset' for --x=1 set by a BazelTrait.task_flags hook: ",
    );
}

/// `config.axl` statements setting `--jobs` twice: `extra_flags` (rank 10) and
/// `extra_build_flags` (rank 11) to 7 and 8, and an `rc_flags` hook (rank 14)
/// to 9, as a version-gated pair, with a gated-off pair that must not land.
const JOBS_FROM_FIELDS_AND_HOOK: &str = r#"    t = ctx.traits[BazelTrait]
    t.extra_flags.append("--jobs=7")
    t.extra_build_flags.append("--jobs=8")
    t.rc_flags.append(lambda ctx, rc, command: [("--jobs=9", ">=7.0.0"), ("--jobs=1", "<7.0.0")])"#;

/// The value of the last `--jobs=` in `argv`.
fn last_jobs(argv: &str) -> Option<&str> {
    argv.split_whitespace()
        .filter_map(|a| a.strip_prefix("--jobs="))
        .next_back()
}

#[test]
fn a_hook_flag_wins_over_the_fields_in_build() {
    let dir = workspace_with_config(JOBS_FROM_FIELDS_AND_HOOK);
    let output = aspect_build(dir.path());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let argv = build_argv(dir.path());
    assert_eq!(
        last_jobs(&argv),
        Some("9"),
        "the hook's --jobs last: {argv}"
    );
}

/// A workspace running `body` in its `config` where basil's `runnable`
/// scenario builds `//:t`, a target that exits 0.
fn runnable_workspace(body: &str) -> tempfile::TempDir {
    let dir = workspace_with_config(&format!(
        "{body}\n    ctx.traits[BazelTrait].extra_flags.append(\"--scenario=runnable\")"
    ));
    std::fs::write(dir.path().join("t.sh"), "#!/bin/sh\nexit 0\n").expect("t.sh");
    std::fs::write(dir.path().join("t.basil.json"), r#"{"executable": "t.sh"}"#)
        .expect("t.basil.json");
    dir
}

#[test]
fn a_hook_flag_wins_over_the_fields_in_run() {
    let dir = runnable_workspace(JOBS_FROM_FIELDS_AND_HOOK);
    let output = aspect_task(dir.path(), &["run", "//:t"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let argv = build_argv(dir.path());
    assert_eq!(
        last_jobs(&argv),
        Some("9"),
        "the hook's --jobs last: {argv}"
    );
}

/// `format` and `gazelle` build their binary and then fail against basil,
/// which writes no runnable output for it; their one build is what counts.
#[test]
fn a_hook_flag_wins_over_the_fields_in_format_and_gazelle() {
    for args in [&["format", "--scope=all"][..], &["gazelle"][..]] {
        let dir = workspace_with_config(JOBS_FROM_FIELDS_AND_HOOK);
        let output = aspect_task(dir.path(), args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let argv = build_argv(dir.path());
        assert_eq!(
            last_jobs(&argv),
            Some("9"),
            "{args:?}: the hook's --jobs last: {argv}\n{stderr}"
        );
    }
}

/// Delivery's release build: with no remote cache, `--mode=always
/// --dry-run=build --track-state=false` skips phases 1 and 2, so phase 3 is
/// the one build. The hook reads the release rc, so it sees the
/// `--release-bazel-flag`s.
#[test]
fn a_hook_flag_wins_over_the_fields_in_the_release_build() {
    let dir = workspace_with_config(
        r#"    t = ctx.traits[BazelTrait]
    t.extra_flags.append("--jobs=7")
    t.extra_build_flags.append("--jobs=8")
    t.rc_flags.append(lambda ctx, rc, command: ["--jobs=9", "--build_metadata=HOOK_SAW_STAMP=%s" % rc.bool_flag("--stamp", command = command)])
    ctx.tasks["delivery"].args.release_bazel_flags = ["--stamp"]"#,
    );
    let output = aspect_task(
        dir.path(),
        &[
            "delivery",
            "--mode=always",
            "--dry-run=build",
            "--track-state=false",
            "--commit-sha=0000000000000000000000000000000000000000",
            "//:t",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let argv = build_argv(dir.path());
    assert_eq!(
        last_jobs(&argv),
        Some("9"),
        "the hook's --jobs last: {argv}\n{stderr}"
    );
    assert!(
        argv.contains("--build_metadata=HOOK_SAW_STAMP=True"),
        "the hook read the release rc: {argv}\n{stderr}"
    );
}

/// A hook's `--remote_download_outputs=minimal` reaches the download floor
/// `ctx.bazel.run` adds, which raises it to `toplevel` after it.
#[test]
fn a_hook_flags_minimal_download_is_raised_in_run() {
    let dir = runnable_workspace(
        r#"    ctx.traits[BazelTrait].rc_flags.append(lambda ctx, rc, command: ["--remote_download_outputs=minimal"])"#,
    );
    let output = aspect_task(dir.path(), &["run", "//:t"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let argv = build_argv(dir.path());
    let modes: Vec<&str> = argv
        .split_whitespace()
        .filter_map(|a| a.strip_prefix("--remote_download_outputs="))
        .collect();
    assert_eq!(modes, ["minimal", "toplevel"], "{argv}");
}
