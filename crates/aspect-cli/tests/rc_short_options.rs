//! Short options (`-c opt`, `-j 8`, `-k`) in an rc file reach Bazel in a form it
//! parses: one `--default_override` per token, as Bazel's own client restates
//! them, never `-c=opt`, which Bazel refuses with `Invalid options syntax`.
//!
//! Each case runs `aspect build` in a fresh workspace against the `basil` fake,
//! which refuses a short option written with `=` as Bazel does, so a rendering
//! Bazel would reject fails the build; `BASIL_ARGV_LOG` records every command
//! line Bazel was given.

mod common;

use std::path::Path;
use std::process::{Command, Output, Stdio};

use common::{aspect_cli, base_env, basil_bin};

/// A workspace whose only rc file is `bazelrc`.
fn workspace(bazelrc: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    std::fs::write(root.join("MODULE.bazel"), "").expect("MODULE.bazel");
    std::fs::write(root.join("MODULE.aspect"), "").expect("MODULE.aspect");
    std::fs::write(root.join(".bazelrc"), bazelrc).expect(".bazelrc");
    dir
}

/// Runs `aspect build <args>` in `root` against basil, with no system or home
/// rc.
fn aspect_build(root: &Path, args: &[&str]) -> Output {
    Command::new(aspect_cli())
        .arg("build")
        .arg("--bazel-startup-flag=--nosystem_rc")
        .arg("--bazel-startup-flag=--nohome_rc")
        .args(args)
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
fn short_options_in_an_rc_build() {
    let dir = workspace("build -c opt\ncommon -k\nbuild -j 8\nbuild:dbg -c dbg\n");
    let output = aspect_build(dir.path(), &["//..."]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    let argv = build_argv(dir.path());
    for pair in [
        "--default_override=0:build=-c --default_override=0:build=opt",
        "--default_override=0:build=-j --default_override=0:build=8",
    ] {
        assert!(argv.contains(pair), "{pair} in {argv}");
    }
    assert!(argv.contains("--default_override=0:common=-k"), "{argv}");
}

/// A config's short options, whether an rc line or the command line asks for
/// it, and a short option typed on the command line over the rc's.
#[test]
fn short_options_from_a_config_or_the_command_line_build() {
    for (bazelrc, args, want) in [
        (
            "build:opt -c opt\nbuild --config=opt\n",
            &["//..."][..],
            &["--default_override=0:build=-c --default_override=0:build=opt"][..],
        ),
        (
            "build:opt -c opt\n",
            &["--config=opt", "//..."][..],
            &[" -c opt"][..],
        ),
        (
            "build -c dbg\n",
            &["-c", "opt", "//..."][..],
            &[
                "--default_override=0:build=-c --default_override=0:build=dbg",
                " -c opt",
            ][..],
        ),
    ] {
        let dir = workspace(bazelrc);
        let output = aspect_build(dir.path(), args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{bazelrc} {args:?}: {stderr}"
        );
        let argv = build_argv(dir.path());
        for want in want {
            assert!(argv.contains(want), "{bazelrc} {args:?}: {want} in {argv}");
        }
    }
}

/// A long flag's value may itself look like a short option with `=`; Bazel
/// takes it as the value, typed or in an rc line, and so does basil.
#[test]
fn a_long_flags_value_like_a_short_option_builds() {
    let dir = workspace("build --copt -DBAR=2\n");
    let output = aspect_build(dir.path(), &["--copt", "-DFOO=1", "//..."]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    let argv = build_argv(dir.path());
    for want in [
        "--default_override=0:build=--copt --default_override=0:build=-DBAR=2",
        " --copt -DFOO=1",
    ] {
        assert!(argv.contains(want), "{want} in {argv}");
    }
}

/// A short option written with `=` fails as Bazel fails it.
#[test]
fn a_short_option_written_with_eq_is_refused() {
    let dir = workspace("");
    let output = aspect_build(dir.path(), &["--bazel-flag=-c=opt", "//..."]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("Invalid options syntax: -c=opt"),
        "{stderr}"
    );
}
