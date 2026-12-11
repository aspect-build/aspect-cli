//! Flags a repository's `config.axl` injects through `BazelTrait`'s
//! `extra_*_flags` fields reach Bazel, in every shape the fields take: a plain
//! string, a `(flag, version)` pair and a `(flag, version, command)` triple,
//! whether appended to the list or added with `+=`.
//!
//! Each case runs `aspect build` in a fresh workspace against the `basil` fake;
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
    Command::new(aspect_cli())
        .arg("build")
        .arg("--bazel-startup-flag=--nosystem_rc")
        .arg("--bazel-startup-flag=--nohome_rc")
        .arg("//...")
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
    t.extra_flags += [("--jobs=7", ">=7.0.0"), "--keep_going"]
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
    for unwanted in ["--test_env=FOO=1", "--output=label", "--show_make_env"] {
        assert!(!argv.contains(unwanted), "no `{unwanted}` in: {argv}");
    }
}
