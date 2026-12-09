//! The Reproduce block a task prints at its end (`print_repro_and_fix`)
//! lists the whole-run commands once, under every built-in preset, on a
//! terminal with `CI` set, on GitHub Actions and on Buildkite, and prints
//! nothing on a terminal without `CI`.
//!
//! The fixture hands it the entries `bazel_results` builds for failing
//! targets: a whole-run `aspect`/`bazel` pair over every failure, then a
//! per-failure pair for each (`target` set), which status surfaces render
//! beneath that failure. With one failure the two pairs are the same
//! commands, so printing both repeats the pair.

#![cfg(unix)]

mod common;

use std::os::unix::fs::PermissionsExt;

use axl_runtime::console::PRESETS;
use common::base_env;

const TASKS: &str = r#"
load("@aspect//private/lib/lifecycle.axl", "ReproFixCommand")
load("@aspect//private/lib/repro_commands.axl", "print_repro_and_fix")

def _pair(labels, target = ""):
    return [
        ReproFixCommand(command = "aspect build -- " + " ".join(labels), slug = "build-repro-aspect", target = target),
        ReproFixCommand(command = "bazel build -- " + " ".join(labels), slug = "build-repro-vanilla-bazel", target = target),
    ]

def _repro(labels):
    def _impl(ctx):
        commands = _pair(labels)
        for label in labels:
            commands += _pair([label], target = label)
        print_repro_and_fix(ctx, {"repro_commands": commands, "fix_commands": []}, "failed")
        return 1
    return _impl

one = task(implementation = _repro(["//:a"]), summary = "Print the Reproduce block for one failure.")
two = task(implementation = _repro(["//:a", "//:b"]), summary = "Print the Reproduce block for two failures.")
"#;

/// A `buildkite-agent` that accepts every call, so the Buildkite annotations
/// feature runs as it does on a real agent.
const FAKE_AGENT: &str = "#!/bin/sh\ncat >/dev/null\nexit 0\n";

/// Run `aspect <task> --console:template-preset=<preset>` in a scratch
/// workspace with `env` set; returns its stderr.
fn run(task: &str, preset: &str, env: &[(&str, &str)]) -> String {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    std::fs::write(root.join("MODULE.aspect"), "").expect("MODULE.aspect");
    std::fs::create_dir(root.join(".aspect")).expect(".aspect");
    std::fs::write(root.join(".aspect/tasks.axl"), TASKS).expect("tasks.axl");
    let bin = root.join("bin");
    std::fs::create_dir(&bin).expect("bin");
    let agent = bin.join("buildkite-agent");
    std::fs::write(&agent, FAKE_AGENT).expect("fake agent");
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let preset_flag = format!("--console:template-preset={preset}");
    let out = common::aspect_command()
        .args([task, preset_flag.as_str()])
        .current_dir(root)
        .env_clear()
        .envs(base_env())
        .env("PATH", path)
        .env("HOME", root.join("home"))
        .env("ASPECT_CLI_CACHE", root.join("cache"))
        .env("ASPECT_CREDENTIALS_FILE", root.join("credentials.json"))
        .envs(env.iter().copied())
        .output()
        .expect("spawn aspect-cli");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(
        out.status.code(),
        Some(1),
        "{task} under {preset}, {env:?}:\n{stderr}"
    );
    stderr
}

/// How many lines of `text` are exactly `line`.
fn count(text: &str, line: &str) -> usize {
    text.lines().filter(|l| *l == line).count()
}

const CI_HOSTS: [&[(&str, &str)]; 3] = [
    &[("CI", "true")],
    &[("CI", "true"), ("GITHUB_ACTIONS", "true")],
    &[("CI", "true"), ("BUILDKITE", "true")],
];

#[test]
fn one_failure_prints_its_pair_once_on_every_ci_host_and_preset() {
    for env in CI_HOSTS {
        for preset in PRESETS {
            let err = run("one", preset.name, env);
            let ctx = format!("{} on {env:?}:\n{err}", preset.name);
            assert_eq!(count(&err, "aspect build -- //:a"), 1, "{ctx}");
            assert_eq!(count(&err, "bazel build -- //:a"), 1, "{ctx}");
            assert_eq!(err.matches("Reproduce:").count(), 1, "{ctx}");
        }
    }
}

#[test]
fn several_failures_print_the_whole_run_pair_alone() {
    for env in CI_HOSTS {
        let err = run("two", "full", env);
        assert_eq!(
            count(&err, "aspect build -- //:a //:b"),
            1,
            "{env:?}:\n{err}"
        );
        assert_eq!(
            count(&err, "bazel build -- //:a //:b"),
            1,
            "{env:?}:\n{err}"
        );
        for per_failure in [
            "aspect build -- //:a",
            "bazel build -- //:a",
            "aspect build -- //:b",
            "bazel build -- //:b",
        ] {
            assert_eq!(
                count(&err, per_failure),
                0,
                "{per_failure} on {env:?}:\n{err}"
            );
        }
    }
}

#[test]
fn a_terminal_without_ci_prints_no_reproduce_block() {
    for preset in PRESETS {
        let err = run("one", preset.name, &[]);
        assert!(!err.contains("Reproduce:"), "{}:\n{err}", preset.name);
        assert_eq!(
            count(&err, "aspect build -- //:a"),
            0,
            "{}:\n{err}",
            preset.name
        );
    }
}
