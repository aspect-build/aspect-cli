//! What a task does with a `--config` its Bazel command cannot expand: one no
//! rc file defines, or that only other commands' sections define.
//!
//! Wherever it was requested (typed, an rc line, a `config.axl` field), the
//! task ends as Bazel ends it: `Config value '<name>' is not defined in any .rc
//! file`, exit code 2, no traceback, before Bazel runs, and a history record
//! like any other refused run. Under `BazelTrait.undefined_configs = "warn"`
//! the config is dropped with a warning instead. Either names where the
//! request came from, and for a nested one the configs that reached it. A
//! defined config still expands, a sidecar command still drops a config only
//! the task's command defines, a missing platform config under
//! `--enable_platform_specific_config` is still no error, and a config
//! expanded twice warns as Bazel warns.
//!
//! Each case runs `aspect` in a fresh workspace against the `basil` fake;
//! `BASIL_ARGV_LOG` records every command line Bazel was given.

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

/// [`workspace`] with `.aspect/config.axl` running `body` in its `config`
/// (Starlark statements on lines of their own, indented four spaces).
fn workspace_with_config(bazelrc: &str, body: &str) -> tempfile::TempDir {
    let dir = workspace(bazelrc);
    let aspect = dir.path().join(".aspect");
    std::fs::create_dir(&aspect).expect(".aspect");
    std::fs::write(
        aspect.join("config.axl"),
        format!(
            "load(\"@aspect//traits.axl\", \"BazelTrait\")\n\ndef config(ctx: ConfigContext):\n    {body}\n"
        ),
    )
    .expect("config.axl");
    dir
}

/// Runs `aspect <verb> <args>` in `root` against basil, with no system or
/// home rc. `verb` is the task's words (`cache diff`).
fn aspect(root: &Path, verb: &str, args: &[&str]) -> Output {
    Command::new(aspect_cli())
        .args(verb.split_whitespace())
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

/// The command lines of the Bazel `<verb>` invocations basil logged in `root`.
fn invocations(root: &Path, verb: &str) -> Vec<String> {
    std::fs::read_to_string(root.join("argv.log"))
        .unwrap_or_default()
        .lines()
        .filter(|l| l.split_whitespace().any(|a| a == verb))
        .map(str::to_owned)
        .collect()
}

/// `needle` appears in `stderr` exactly once.
fn assert_once(stderr: &str, needle: &str) {
    assert_eq!(
        stderr.matches(needle).count(),
        1,
        "expected `{needle}` once in:\n{stderr}"
    );
}

/// The exit code the one task record in `root`'s history kept.
fn recorded_exit_code(root: &Path) -> Option<i64> {
    let records = common::history_entries(&root.join("history"));
    assert_eq!(records.len(), 1, "one task record: {records:?}");
    let task = std::fs::read_to_string(records[0].join("task.json")).expect("task.json");
    let task: serde_json::Value = serde_json::from_str(&task).expect("task.json parses");
    task["exit_code"].as_i64()
}

/// `aspect <verb> --config=... //...` in `root` was refused with `message`:
/// exit 2, the message as an ERROR line, no traceback, no Bazel `<verb>`, and
/// a history record of exit 2.
fn assert_refused(root: &Path, verb: &str, output: &Output, message: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains(&format!("ERROR: {message}")),
        "expected `ERROR: {message}` in:\n{stderr}"
    );
    assert!(!stderr.contains("Traceback"), "no traceback:\n{stderr}");
    assert!(
        invocations(root, verb).is_empty(),
        "Bazel never ran {verb}: {:?}",
        invocations(root, verb)
    );
    assert_eq!(
        recorded_exit_code(root),
        Some(2),
        "the history keeps exit 2"
    );
}

#[test]
fn a_typed_config_no_rc_defines_is_refused() {
    let dir = workspace("build:ci --jobs=3\n");
    for spelling in [&["--config=nope"][..], &["--config", "nope"][..]] {
        let _ = std::fs::remove_dir_all(dir.path().join("history"));
        let mut args = spelling.to_vec();
        args.push("//...");
        let output = aspect(dir.path(), "build", &args);
        assert_refused(
            dir.path(),
            "build",
            &output,
            "Config value 'nope' is not defined in any .rc file",
        );
    }
}

#[test]
fn an_rc_line_config_no_rc_defines_is_refused() {
    let dir = workspace("build --config=nope2\n");
    let output = aspect(dir.path(), "build", &["//..."]);
    assert_refused(
        dir.path(),
        "build",
        &output,
        "Config value 'nope2' is not defined in any .rc file",
    );
}

/// A typed config defined only for `test` is no config for `build`, as in
/// Bazel, and still expands for `test`, whose `info` sidecar, reading no
/// `test:` section, drops it.
#[test]
fn a_config_only_other_commands_define_is_refused() {
    let dir = workspace("test:tonly --test_output=errors\n");
    let output = aspect(dir.path(), "build", &["--config=tonly", "//..."]);
    assert_refused(
        dir.path(),
        "build",
        &output,
        "Config value 'tonly' is not defined in any .rc file\n  defined for: test\n  requested by --config=tonly typed on the command line",
    );

    let _ = std::fs::remove_dir_all(dir.path().join("history"));
    let output = aspect(dir.path(), "test", &["--config=tonly", "//..."]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    let tests = invocations(dir.path(), "test");
    assert!(
        tests.len() == 1 && tests[0].contains("--test_output=errors"),
        "test expands test:tonly: {tests:?}"
    );
}

#[test]
fn a_defined_config_expands() {
    let dir = workspace("build:ci --jobs=3\n");
    let output = aspect(dir.path(), "build", &["--config=ci", "//..."]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    let builds = invocations(dir.path(), "build");
    assert!(
        builds.len() == 1 && builds[0].contains("--jobs=3"),
        "the build gets build:ci: {builds:?}"
    );
}

/// `--enable_platform_specific_config` names the host OS's config, which an
/// rc need not define: Bazel adds nothing then, and so does the CLI.
#[test]
fn a_missing_platform_config_is_skipped() {
    let dir = workspace("build --enable_platform_specific_config\n");
    let output = aspect(dir.path(), "build", &["//..."]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(invocations(dir.path(), "build").len(), 1, "{stderr}");
}

/// A typed build-only config passes `aspect test` end to end: `test` reads
/// `build:` sections, and so does every sidecar it runs.
#[test]
fn a_build_only_config_passes_a_test() {
    let dir = workspace("build:bonly --jobs=3\n");
    let output = aspect(dir.path(), "test", &["--config=bonly", "//..."]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    let tests = invocations(dir.path(), "test");
    assert!(
        tests.len() == 1 && tests[0].contains("--jobs=3"),
        "test expands build:bonly: {tests:?}"
    );
}

/// `aspect run` checks configs for `run`, the command the user means, though
/// it builds with `bazel build`: a `run:`-only config is no error, and its
/// options are said not to reach the build.
#[test]
fn run_accepts_a_run_only_config_and_says_the_build_ignores_it() {
    let dir = workspace("run:ronly --run_under=echo\n");
    let output = aspect(dir.path(), "run", &["--config=ronly", "//pkg:lib"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_ne!(output.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("WARNING: --config=ronly: its run:ronly options are not applied to the `bazel build` this task runs"),
        "{stderr}"
    );
    let builds = invocations(dir.path(), "build");
    assert!(
        builds.len() == 1 && !builds[0].contains("--run_under"),
        "the build runs, without run:ronly: {builds:?}"
    );
}

#[test]
fn a_config_expanded_twice_warns_as_bazel_does() {
    let dir = workspace("build:ci --jobs=3\nbuild:all --config=ci\n");
    let output = aspect(
        dir.path(),
        "build",
        &["--config=all", "--config=ci", "//..."],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("WARNING: The following configs were expanded more than once: [ci]."),
        "{stderr}"
    );
}

/// An injected config scoped to a section the command never reads draws no
/// warning there, and still expands where it applies.
#[test]
fn a_section_scoped_injected_config_warns_only_where_it_applies() {
    let dir = workspace_with_config(
        "test:tonly --test_output=errors\n",
        "ctx.traits[BazelTrait].extra_test_flags.append(\"--config=tonly\")",
    );
    let output = aspect(dir.path(), "build", &["//..."]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("WARNING: --config=tonly"), "{stderr}");

    let output = aspect(dir.path(), "test", &["//..."]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("WARNING: --config=tonly"), "{stderr}");
    let tests = invocations(dir.path(), "test");
    assert!(
        tests.len() == 1 && tests[0].contains("--test_output=errors"),
        "test expands test:tonly: {tests:?}"
    );
}

/// A config scoped to a sidecar command is checked where the task runs that
/// command: an undefined one in `extra_info_flags` ends `aspect test
/// --coverage` when it asks `bazel info` for the coverage output path,
/// naming the field, and `"warn"` drops it, and one in `extra_query_flags`,
/// with a warning in setup.
#[test]
fn a_sidecar_scoped_config_is_checked_where_it_runs() {
    let dir = workspace_with_config(
        "",
        "ctx.traits[BazelTrait].extra_info_flags.append(\"--config=inope\")",
    );
    let output = aspect(dir.path(), "test", &["--coverage", "//..."]);
    assert_refused(
        dir.path(),
        "test",
        &output,
        "Config value 'inope' is not defined in any .rc file\n  requested by --config=inope set in BazelTrait.extra_info_flags",
    );

    let dir = workspace_with_config(
        "",
        "ctx.traits[BazelTrait].extra_info_flags.append(\"--config=inope\")\n    ctx.traits[BazelTrait].extra_query_flags.append(\"--config=qnope\")\n    ctx.traits[BazelTrait].undefined_configs = \"warn\"",
    );
    let output = aspect(dir.path(), "test", &["//..."]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    for (name, field, command) in [
        ("qnope", "extra_query_flags", "query"),
        ("inope", "extra_info_flags", "info"),
    ] {
        assert_once(
            &stderr,
            &format!(
                "WARNING: Config value '{name}' is not defined in any .rc file; ignored for bazel {command}\n  requested by --config={name} set in BazelTrait.{field}\n"
            ),
        );
    }
}

/// As in Bazel, a sidecar's own entries stay strict: a config only other
/// commands define, requested by `extra_info_flags`, `extra_query_flags` or
/// an `info` rc line, fails that sidecar; under `"warn"` it is dropped for
/// it, with a warning naming the command.
#[test]
fn a_sidecars_own_config_for_other_commands_is_checked() {
    for (bazelrc, body, origin) in [
        (
            "test:tonly --test_output=errors\n",
            "ctx.traits[BazelTrait].extra_info_flags.append(\"--config=tonly\")",
            "set in BazelTrait.extra_info_flags",
        ),
        (
            "info --config=tonly\ntest:tonly --test_output=errors\n",
            "pass",
            "at .bazelrc:1 (info)",
        ),
    ] {
        let dir = workspace_with_config(bazelrc, body);
        let output = aspect(dir.path(), "test", &["--coverage", "//..."]);
        assert_refused(
            dir.path(),
            "test",
            &output,
            &format!(
                "Config value 'tonly' is not defined in any .rc file\n  defined for: test\n  requested by --config=tonly {origin}\n"
            ),
        );
    }

    let dir = workspace_with_config(
        "build:bonly --jobs=2\n",
        "ctx.traits[BazelTrait].extra_query_flags.append(\"--config=bonly\")\n    ctx.traits[BazelTrait].undefined_configs = \"warn\"",
    );
    let output = aspect(dir.path(), "build", &["//..."]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_once(
        &stderr,
        "WARNING: Config value 'bonly' is not defined in any .rc file; ignored for bazel query\n  defined for: build\n  requested by --config=bonly set in BazelTrait.extra_query_flags\n",
    );
    assert_eq!(invocations(dir.path(), "build").len(), 1, "{stderr}");
}

/// A sidecar skips a config only other commands define when the request
/// starts outside the sidecar's own section: a `common` rc line naming a
/// `test:`-only config does not fail the `info` probes of `aspect test`.
#[test]
fn a_sidecar_tolerates_an_rc_lines_config_for_other_commands() {
    let dir = workspace("common --config=tonly\ntest:tonly --test_output=errors\n");
    let output = aspect(dir.path(), "test", &["//..."]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(!invocations(dir.path(), "info").is_empty(), "{stderr}");
}

/// An rc Bazel refuses ends the task with Bazel's message and exit code, and
/// no traceback: a config cycle, a bare `import` or `try-import` and an
/// `import` of a missing file exit 2, an rc file that cannot be read exits
/// 37.
#[test]
fn an_rc_bazel_refuses_ends_the_task_as_bazel_does() {
    let dir = workspace("build:a --config=b\nbuild:b --config=a\n");
    let output = aspect(dir.path(), "build", &["--config=a", "//..."]);
    assert_refused(
        dir.path(),
        "build",
        &output,
        "Config expansion has a cycle: config value a expands to itself, see inheritance chain [a, b]",
    );

    for line in ["import", "try-import"] {
        let dir = workspace(&format!("{line}\n"));
        let output = aspect(dir.path(), "build", &["//..."]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{line}: {stderr}");
        assert!(
            stderr.contains("ERROR: Invalid import declaration in config file '")
                && stderr.contains(&format!("': '{line}'"))
                && !stderr.contains("Traceback"),
            "{line}: {stderr}"
        );
    }

    let dir = workspace("import %workspace%/missing.bazelrc\n");
    let output = aspect(dir.path(), "build", &["//..."]);
    assert_refused(
        dir.path(),
        "build",
        &output,
        "Nonexistent path in import declaration in config file '",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "': 'import %workspace%/missing.bazelrc' (are you in your source checkout/WORKSPACE?)"
        ),
        "{stderr}"
    );

    let dir = workspace("build --jobs=2\n");
    let rc = dir.path().join(".bazelrc");
    std::fs::set_permissions(&rc, std::os::unix::fs::PermissionsExt::from_mode(0o000))
        .expect("chmod .bazelrc");
    if std::fs::read(&rc).is_ok() {
        // Running as root: nothing makes the file unreadable.
        return;
    }
    let output = aspect(dir.path(), "build", &["//..."]);
    std::fs::set_permissions(&rc, std::os::unix::fs::PermissionsExt::from_mode(0o644))
        .expect("chmod .bazelrc back");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(37), "{stderr}");
    assert!(
        stderr.contains("ERROR: Unexpected error reading config file '")
            && stderr.contains("': (error: 13): Permission denied")
            && !stderr.contains("Traceback"),
        "{stderr}"
    );
}

/// The last `annotate` body a fake `buildkite-agent` received while `aspect
/// <args>` ran in `root` on Buildkite, with the run's output.
fn last_annotation(root: &Path, args: &[&str]) -> (Output, String) {
    use std::os::unix::fs::PermissionsExt;

    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).expect("bin");
    let agent = bin.join("buildkite-agent");
    std::fs::write(
        &agent,
        "#!/bin/sh\nif [ \"$1\" = \"annotate\" ]; then cat >> \"$AGENT_LOG\"; echo \"--- end annotate ---\" >> \"$AGENT_LOG\"; fi\nexit 0\n",
    )
    .expect("fake agent");
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let log = root.join("annotate.log");
    let _ = std::fs::remove_file(&log);
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = Command::new(aspect_cli())
        .args(args)
        .arg("--bazel-startup-flag=--nosystem_rc")
        .arg("--bazel-startup-flag=--nohome_rc")
        .current_dir(root)
        .env_clear()
        .envs(base_env())
        .env("PATH", path)
        .env("AGENT_LOG", &log)
        .env("BUILDKITE", "true")
        .env("BAZEL_REAL", basil_bin())
        .env("ASPECT_HISTORY_DIR", root.join("history"))
        .env("ASPECT_CREDENTIALS_FILE", root.join("credentials.json"))
        .env("HOME", root.join("home"))
        .env("DO_NOT_TRACK", "1")
        .stdin(Stdio::null())
        .output()
        .expect("running aspect");
    let bodies = std::fs::read_to_string(&log).unwrap_or_default();
    let last = bodies
        .split("--- end annotate ---")
        .filter(|b| !b.trim().is_empty())
        .last()
        .unwrap_or_default()
        .to_owned();
    (output, last)
}

/// A refused config ends a task whose status surface is already open with
/// that surface concluded, not left running: the post-task hook
/// `phases.new` registers closes it as failed. `lint` opens its Setup phase
/// before resolving the rc; `delivery` refuses a typed release config just
/// after it.
#[test]
fn a_refused_config_concludes_the_status_surface() {
    let dir = workspace("");
    for args in [
        &["lint", "--config=nope", "//..."][..],
        &[
            "delivery",
            "--mode=always",
            "--dry-run",
            "--track-state=false",
            "--commit-sha=0000000000000000000000000000000000000000",
            "--release-bazel-flag=--config=release",
            "//...",
        ][..],
    ] {
        let (output, last) = last_annotation(dir.path(), args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {stderr}");
        assert!(
            last.contains("Failed") && !last.contains("Running"),
            "{args:?}: the last annotation concludes the run:\n{last}\n--- stderr ---\n{stderr}"
        );
    }
}

/// The configs a task checks and counts are those its final flags carry: a
/// `trait.flags` transform that renames a typed config to a defined one
/// leaves nothing to refuse, and one that drops a typed copy leaves no
/// repeat to warn about.
#[test]
fn a_flags_transform_decides_the_configs_checked() {
    let dir = workspace_with_config(
        "build:new --jobs=3\n",
        "ctx.traits[BazelTrait].flags = lambda flags: [(\"--config=new\" if f == \"--config=old\" else f) for f in flags]",
    );
    let output = aspect(dir.path(), "build", &["--config=old", "//..."]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "renamed: {stderr}");
    assert!(!stderr.contains("expanded more than once"), "{stderr}");

    let dir = workspace_with_config(
        "build:ci --jobs=3\nbuild --config=ci\n",
        "ctx.traits[BazelTrait].flags = lambda flags: [f for f in flags if f != \"--config=ci\"]",
    );
    let output = aspect(dir.path(), "build", &["--config=ci", "//..."]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "dropped: {stderr}");
    assert!(!stderr.contains("expanded more than once"), "{stderr}");
    let builds = invocations(dir.path(), "build");
    assert!(
        builds.len() == 1 && builds[0].matches("--jobs=3").count() == 1,
        "only the rc line's ci: {builds:?}"
    );
}

/// `release_bazel_flags` reach the release build unexpanded, so the rc it
/// merges them into expands each `--config`, and the platform config, once:
/// whether the release flags turn the platform config on themselves, beside a
/// `--config` or not, or a release config does.
#[test]
fn a_release_platform_config_expands_once() {
    let os = std::env::consts::OS;
    for (bazelrc, release) in [
        (
            format!("build:{os} --copt=-DFROM_PLATFORM\n"),
            "[\"--enable_platform_specific_config\"]",
        ),
        (
            format!("build:{os} --copt=-DFROM_PLATFORM\nbuild:rel --jobs=5\n"),
            "[\"--config=rel\", \"--enable_platform_specific_config\"]",
        ),
        (
            format!(
                "build:{os} --copt=-DFROM_PLATFORM\nbuild:rel --enable_platform_specific_config\n"
            ),
            "[\"--config=rel\"]",
        ),
    ] {
        let dir = workspace_with_config(
            &bazelrc,
            &format!("ctx.tasks[\"delivery\"].args.release_bazel_flags = {release}"),
        );
        let output = aspect(
            dir.path(),
            "delivery",
            &[
                "--mode=always",
                "--dry-run=build",
                "--track-state=false",
                "--commit-sha=0000000000000000000000000000000000000000",
                "//pkg:lib",
            ],
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        let builds = invocations(dir.path(), "build");
        let build = builds
            .iter()
            .find(|b| b.contains("--noremote_upload_local_results"))
            .unwrap_or_else(|| panic!("{release}: a release build: {builds:#?}\n{stderr}"));
        assert_eq!(
            build.matches("-DFROM_PLATFORM").count(),
            1,
            "{release}: the platform config once: {build}"
        );
    }
}

/// Bazel lists repeated configs in the order each reaches its second
/// expansion, and so does the warning.
#[test]
fn repeated_configs_are_listed_in_bazels_order() {
    let dir = workspace("build:a --config=b\nbuild:b --jobs=2\n");
    let output = aspect(
        dir.path(),
        "build",
        &[
            "--config=a",
            "--config=b",
            "--config=b",
            "--config=a",
            "//...",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_once(
        &stderr,
        "WARNING: The following configs were expanded more than once: [b, a].",
    );
}

/// `gazelle` and `format`, like `run`, check configs for `run` and build with
/// `bazel build`: a config with a `run:` section draws the warning that its
/// `run:` options miss the build, whether or not `build:` defines it too.
#[test]
fn run_like_tasks_warn_about_a_run_section() {
    // Requested by an rc line, and nested in another config.
    let dir = workspace(
        "common --config=r1\nrun:r1 --run_under=echo\nbuild --config=outer\nbuild:outer --config=r2\nbuild:r2 --jobs=2\nrun:r2 --run_under=echo\n",
    );
    let output = aspect(dir.path(), "run", &["//pkg:lib"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_ne!(output.status.code(), Some(2), "{stderr}");
    for name in ["r1", "r2"] {
        assert_once(
            &stderr,
            &format!(
                "WARNING: --config={name}: its run:{name} options are not applied to the `bazel build` this task runs"
            ),
        );
    }

    let dir =
        workspace("build:both --jobs=2\nrun:both --run_under=echo\nrun:ronly --run_under=echo\n");
    for (verb, args) in [
        ("gazelle", &["--config=both"][..]),
        ("format", &["--config=ronly", "--scope=all"][..]),
        ("run", &["--config=both", "//pkg:lib"][..]),
    ] {
        let output = aspect(dir.path(), verb, args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_ne!(output.status.code(), Some(2), "{verb}: {stderr}");
        let name = args[0].trim_start_matches("--config=");
        assert!(
            stderr.contains(&format!(
                "WARNING: --config={name}: its run:{name} options are not applied to the `bazel build` this task runs"
            )),
            "{verb}: {stderr}"
        );
    }
}

/// `cache diff` resolves its rc as every task does, so a typed config no rc
/// defines ends it before Bazel runs; it builds as well as tests, so does one
/// only `test:` defines.
#[test]
fn cache_diff_refuses_a_typed_config_no_rc_defines() {
    let dir = workspace("");
    let output = aspect(dir.path(), "cache diff", &["--config=nope", "--", "//..."]);
    assert_refused(
        dir.path(),
        "test",
        &output,
        "Config value 'nope' is not defined in any .rc file",
    );

    let dir = workspace("test:tonly --test_output=errors\n");
    let output = aspect(dir.path(), "cache diff", &["--config=tonly", "--", "//..."]);
    assert_refused(
        dir.path(),
        "test",
        &output,
        "Config value 'tonly' is not defined in any .rc file\n  defined for: test\n  requested by --config=tonly typed on the command line",
    );
}

/// A release config that requests another reaches the release build once,
/// options of the nested one included.
#[test]
fn a_nested_release_config_reaches_the_build_once() {
    let dir = workspace_with_config(
        "build:rel --config=inner\nbuild:inner --copt=-DNESTED\n",
        "ctx.tasks[\"delivery\"].args.release_bazel_flags = [\"--config=rel\"]",
    );
    let output = aspect(
        dir.path(),
        "delivery",
        &[
            "--mode=always",
            "--dry-run=build",
            "--track-state=false",
            "--commit-sha=0000000000000000000000000000000000000000",
            "//pkg:lib",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let builds = invocations(dir.path(), "build");
    let release = builds
        .iter()
        .find(|b| b.contains("--noremote_upload_local_results"))
        .unwrap_or_else(|| panic!("a release build: {builds:#?}\n{stderr}"));
    assert_eq!(release.matches("-DNESTED").count(), 1, "{release}");
}

/// Every place a `--config` can be requested, with the line that names it:
/// `(what, rc, config.axl body, args, origin lines)`.
fn origins() -> Vec<(
    &'static str,
    &'static str,
    &'static str,
    Vec<&'static str>,
    &'static str,
)> {
    vec![
        (
            "typed",
            "",
            "pass",
            vec!["--config=nope"],
            "  requested by --config=nope typed on the command line",
        ),
        (
            "--bazel-flag",
            "",
            "pass",
            vec!["--bazel-flag=--config=nope"],
            "  requested by --config=nope typed with --bazel-flag",
        ),
        (
            "an rc line",
            "# a comment\nbuild --config=nope\n",
            "pass",
            vec![],
            "  requested by --config=nope at .bazelrc:2 (build)",
        ),
        (
            "nested",
            "build:all --config=nope\n",
            "pass",
            vec!["--config=all"],
            "  requested by --config=nope at .bazelrc:1 (build:all)\n  expanded from --config=all typed on the command line",
        ),
        (
            "extra_flags",
            "",
            "ctx.traits[BazelTrait].extra_flags.append(\"--config=nope\")",
            vec![],
            "  requested by --config=nope set in BazelTrait.extra_flags",
        ),
        (
            "base_flags",
            "",
            "ctx.traits[BazelTrait].base_flags.append(\"--config=nope\")",
            vec![],
            "  requested by --config=nope set in BazelTrait.base_flags",
        ),
        (
            "a task_flags hook",
            "",
            "ctx.traits[BazelTrait].task_flags.append(lambda ctx: [\"--config=nope\"])",
            vec![],
            "  requested by --config=nope set by a BazelTrait.task_flags hook",
        ),
        (
            "an injected_flag_filters hook",
            "",
            "ctx.traits[BazelTrait].extra_flags.append(\"--keep_going\")\n    ctx.traits[BazelTrait].injected_flag_filters.append(lambda flags: flags + [\"--config=nope\"])",
            vec![],
            "  requested by --config=nope set by a BazelTrait.injected_flag_filters hook",
        ),
        (
            "a flags transform",
            "",
            "ctx.traits[BazelTrait].flags = lambda flags: flags + [\"--config=nope\"]",
            vec![],
            "  requested by --config=nope set by the BazelTrait.flags transform",
        ),
        (
            "bazel_flags",
            "",
            "ctx.tasks[\"build\"].args.bazel_flags = [\"--config=nope\"]",
            vec![],
            "  requested by --config=nope set for bazel_flags in config.axl",
        ),
    ]
}

/// By default an undefined config ends the task as Bazel would, wherever it
/// was requested, and the error says where.
#[test]
fn an_undefined_config_is_refused_naming_its_origin() {
    for (_, bazelrc, body, args, origin) in origins() {
        let dir = workspace_with_config(bazelrc, body);
        let mut args = args.clone();
        args.push("//...");
        let output = aspect(dir.path(), "build", &args);
        assert_refused(
            dir.path(),
            "build",
            &output,
            &format!("Config value 'nope' is not defined in any .rc file\n{origin}\n"),
        );
    }
}

/// Under `undefined_configs = "warn"` the same config is dropped wherever it
/// was requested, with a warning saying where, and the build runs without it.
#[test]
fn warn_drops_an_undefined_config_naming_its_origin() {
    for (what, bazelrc, body, args, origin) in origins() {
        let dir = workspace_with_config(
            bazelrc,
            &format!("{body}\n    ctx.traits[BazelTrait].undefined_configs = \"warn\""),
        );
        let mut args = args.clone();
        args.push("//...");
        let output = aspect(dir.path(), "build", &args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{what}: {stderr}");
        assert_once(
            &stderr,
            &format!(
                "WARNING: Config value 'nope' is not defined in any .rc file; ignored\n{origin}\n"
            ),
        );
        assert_eq!(
            invocations(dir.path(), "build").len(),
            1,
            "{what}: {stderr}"
        );
    }
}

/// `release_bazel_flags` are checked in delivery's setup as the task's own
/// flags are, and the error names where they came from: the config.axl arg,
/// or `--release-bazel-flag` typed, in either spelling of `--config`.
#[test]
fn delivery_refuses_an_undefined_release_config_naming_its_origin() {
    let delivery = [
        "--mode=always",
        "--dry-run",
        "--track-state=false",
        "--commit-sha=0000000000000000000000000000000000000000",
    ];
    for (body, extra, origin) in [
        (
            "ctx.tasks[\"delivery\"].args.release_bazel_flags = [\"--config=release\"]",
            &[][..],
            "set for release_bazel_flags in config.axl",
        ),
        (
            "ctx.tasks[\"delivery\"].args.release_bazel_flags = [\"--config\", \"release\"]",
            &[][..],
            "set for release_bazel_flags in config.axl",
        ),
        (
            "pass",
            &["--release-bazel-flag=--config=release"][..],
            "typed with --release-bazel-flag",
        ),
    ] {
        let dir = workspace_with_config("", body);
        let mut args = delivery.to_vec();
        args.extend(extra);
        args.push("//...");
        let output = aspect(dir.path(), "delivery", &args);
        assert_refused(
            dir.path(),
            "build",
            &output,
            &format!(
                "Config value 'release' is not defined in any .rc file\n  requested by --config=release {origin}\n"
            ),
        );
    }
}

/// A release config only other commands define fails as Bazel would; under
/// `"warn"` the release build runs without it and carries none of its
/// options.
#[test]
fn a_release_config_only_other_commands_define() {
    let delivery = [
        "--mode=always",
        "--dry-run=build",
        "--track-state=false",
        "--commit-sha=0000000000000000000000000000000000000000",
        "//pkg:lib",
    ];
    let release = "ctx.tasks[\"delivery\"].args.release_bazel_flags = [\"--config=tonly\"]";
    let dir = workspace_with_config("test:tonly --test_output=errors\n", release);
    let output = aspect(dir.path(), "delivery", &delivery);
    assert_refused(
        dir.path(),
        "build",
        &output,
        "Config value 'tonly' is not defined in any .rc file\n  defined for: test\n  requested by --config=tonly set for release_bazel_flags in config.axl",
    );

    let dir = workspace_with_config(
        "test:tonly --test_output=errors\n",
        &format!("{release}\n    ctx.traits[BazelTrait].undefined_configs = \"warn\""),
    );
    let output = aspect(dir.path(), "delivery", &delivery);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_once(
        &stderr,
        "WARNING: Config value 'tonly' is not defined in any .rc file; ignored for bazel build\n  defined for: test",
    );
    let builds = invocations(dir.path(), "build");
    let build = builds
        .iter()
        .find(|b| b.contains("--noremote_upload_local_results"))
        .unwrap_or_else(|| panic!("a release build: {builds:#?}\n{stderr}"));
    assert!(!build.contains("--test_output"), "{build}");
}

/// Under `"warn"`, delivery's release flags are settled on their own, and
/// warn only about what they request: an rc line's undefined config, which
/// setup warned about, is not warned about again.
#[test]
fn delivery_warns_about_an_rc_lines_config_once() {
    let dir = workspace_with_config(
        "build --config=nope\nbuild:rel --jobs=2\n",
        "ctx.tasks[\"delivery\"].args.release_bazel_flags = [\"--config=rel\", \"--config=rnope\"]\n    ctx.traits[BazelTrait].undefined_configs = \"warn\"",
    );
    let output = aspect(
        dir.path(),
        "delivery",
        &[
            "--mode=always",
            "--dry-run=build",
            "--track-state=false",
            "--commit-sha=0000000000000000000000000000000000000000",
            "//pkg:lib",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_once(
        &stderr,
        "WARNING: Config value 'nope' is not defined in any .rc file; ignored\n  requested by --config=nope at .bazelrc:1 (build)\n",
    );
    assert_once(
        &stderr,
        "WARNING: Config value 'rnope' is not defined in any .rc file; ignored\n  requested by --config=rnope set for release_bazel_flags in config.axl\n",
    );
}

/// A config section with no options defines nothing, as in Bazel.
#[test]
fn an_empty_config_section_is_no_definition() {
    let dir = workspace("build:ci # TODO\ncommon:x\n");
    let output = aspect(dir.path(), "build", &["--config=ci", "//..."]);
    assert_refused(
        dir.path(),
        "build",
        &output,
        "Config value 'ci' is not defined in any .rc file",
    );
}

/// Every copy of a config counts toward the repeat warning, as Bazel counts
/// each `--config` it is given, wherever it came from: a typed copy and an
/// injected one expand twice, and the injected copy, later, decides.
#[test]
fn a_config_typed_and_injected_expands_twice() {
    let dir = workspace_with_config(
        "test:ci --test_output=errors\n",
        "ctx.traits[BazelTrait].extra_test_flags.append(\"--config=ci\")\n    ctx.traits[BazelTrait].extra_flags.append(\"--test_output=all\")",
    );
    let output = aspect(dir.path(), "test", &["--config=ci", "//..."]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_once(
        &stderr,
        "WARNING: The following configs were expanded more than once: [ci].",
    );
    let tests = invocations(dir.path(), "test");
    let last = tests[0]
        .split_whitespace()
        .filter(|a| a.starts_with("--test_output="))
        .last();
    assert_eq!(last, Some("--test_output=errors"), "{tests:?}");
}

/// `aspect build //...` run in `cwd` as on GitHub Actions, with the checkout
/// at `checkout` (`GITHUB_WORKSPACE`), against basil.
fn aspect_build_on_github(cwd: &Path, checkout: &Path) -> Output {
    Command::new(aspect_cli())
        .args([
            "build",
            "--bazel-startup-flag=--nosystem_rc",
            "--bazel-startup-flag=--nohome_rc",
            "--github-status-checks:enabled=false",
            "--github-status-comments:enabled=false",
            "//...",
        ])
        .current_dir(cwd)
        .env_clear()
        .envs(base_env())
        .env("GITHUB_ACTIONS", "true")
        .env("GITHUB_WORKSPACE", checkout)
        .env("BAZEL_REAL", basil_bin())
        .env("ASPECT_HISTORY_DIR", checkout.join("history"))
        .env("ASPECT_CREDENTIALS_FILE", checkout.join("credentials.json"))
        .env("HOME", checkout.join("home"))
        .env("DO_NOT_TRACK", "1")
        .stdin(Stdio::null())
        .output()
        .expect("running aspect")
}

/// An rc line's annotation names its file relative to the checkout, so
/// GitHub places it in a workspace nested below the checkout's root too.
#[test]
fn an_rc_lines_annotation_is_placed_relative_to_the_checkout() {
    let checkout = tempfile::tempdir().expect("temp dir");
    let nested = checkout.path().join("examples/nested");
    std::fs::create_dir_all(nested.join(".aspect")).expect("nested workspace");
    std::fs::write(nested.join("MODULE.bazel"), "").expect("MODULE.bazel");
    std::fs::write(nested.join("MODULE.aspect"), "").expect("MODULE.aspect");
    std::fs::write(nested.join(".bazelrc"), "# first\nbuild --config=nope\n").expect(".bazelrc");
    std::fs::write(
        nested.join(".aspect/config.axl"),
        "load(\"@aspect//traits.axl\", \"BazelTrait\")\n\ndef config(ctx: ConfigContext):\n    ctx.traits[BazelTrait].undefined_configs = \"warn\"\n",
    )
    .expect("config.axl");
    let output = aspect_build_on_github(&nested, checkout.path());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("\n::warning file=examples/nested/.bazelrc,line=2::Config value 'nope' is not defined in any .rc file; ignored%0A"),
        "{stderr}"
    );
}

/// On GitHub Actions a warning is also a `::warning::` annotation, on a line
/// of its own, which goes to the CI log only: the task's recorded output
/// keeps the warning but not the annotation, so a history replayed in a later
/// step does not annotate again.
#[test]
fn the_annotation_stays_out_of_the_tasks_history() {
    let dir = workspace_with_config(
        "",
        "ctx.traits[BazelTrait].extra_flags.append(\"--config=nope\")\n    ctx.traits[BazelTrait].undefined_configs = \"warn\"",
    );
    let output = aspect_build_on_github(dir.path(), dir.path());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("\n::warning::Config value 'nope' is not defined in any .rc file; ignored%0A  requested by --config=nope set in BazelTrait.extra_flags\n"),
        "{stderr}"
    );
    let mut recorded = String::new();
    let mut read = 0;
    for run in common::history_entries(&dir.path().join("history")) {
        for name in ["output.log", "output.ansi"] {
            if let Ok(text) = std::fs::read_to_string(run.join(name)) {
                recorded.push_str(&text);
                read += 1;
            }
        }
    }
    assert_eq!(read, 2, "the run's output.log and output.ansi");
    assert!(
        recorded.contains("Config value 'nope' is not defined in any .rc file; ignored"),
        "{recorded}"
    );
    assert!(!recorded.contains("::warning::"), "{recorded}");

    // A config an rc line requests is annotated at that line.
    let dir = workspace_with_config(
        "# first\nbuild --config=nope\n",
        "ctx.traits[BazelTrait].undefined_configs = \"warn\"",
    );
    let output = aspect_build_on_github(dir.path(), dir.path());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("\n::warning file=.bazelrc,line=2::Config value 'nope' is not defined in any .rc file; ignored%0A"),
        "{stderr}"
    );
}

/// The tasks that build a target to run it check configs against `run`: a
/// config only `run:` defines passes `run`, `gazelle` and `format`, whether
/// typed or requested by an rc line, warning that its options miss the
/// build. One no rc file defines still fails each of them, as it fails
/// `warming`.
#[test]
fn run_like_tasks_check_configs_against_run() {
    let dir = workspace("common --config=r\nrun:r --run_under=echo\n");
    for (verb, args) in [
        ("gazelle", &[][..]),
        ("format", &["--scope=all"][..]),
        ("run", &["//pkg:lib"][..]),
    ] {
        let output = aspect(dir.path(), verb, args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_ne!(output.status.code(), Some(2), "{verb}: {stderr}");
        assert!(
            stderr.contains("WARNING: --config=r: its run:r options are not applied to the `bazel build` this task runs"),
            "{verb}: {stderr}"
        );
    }

    for (verb, args) in [
        ("gazelle", &["--config=nope"][..]),
        ("format", &["--config=nope", "--scope=all"][..]),
        ("ci warming", &["--config=nope"][..]),
    ] {
        let dir = workspace("");
        let output = aspect(dir.path(), verb, args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{verb}: {stderr}");
        assert!(
            stderr.contains("ERROR: Config value 'nope' is not defined in any .rc file\n  requested by --config=nope typed on the command line"),
            "{verb}: {stderr}"
        );
    }
}

/// A `run:`-only config that a `build` rc line requests, directly or nested
/// in another config, passes `run`, `gazelle` and `format`, under either
/// policy: the configs are checked against `run`, and the config is dropped
/// for the `bazel build` they spawn, with the warning that its options miss
/// it.
#[test]
fn run_like_tasks_drop_a_run_only_config_a_build_line_requests() {
    for bazelrc in [
        "build --config=ronly\nrun:ronly --run_under=echo\n",
        "build --config=outer\nbuild:outer --config=ronly\nbuild:outer --jobs=2\nrun:ronly --run_under=echo\n",
    ] {
        for policy in ["error", "warn"] {
            let dir = workspace_with_config(
                bazelrc,
                &format!("ctx.traits[BazelTrait].undefined_configs = \"{policy}\""),
            );
            for (verb, args) in [
                ("gazelle", &[][..]),
                ("format", &["--scope=all"][..]),
                ("run", &["//pkg:lib"][..]),
            ] {
                let output = aspect(dir.path(), verb, args);
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert_ne!(
                    output.status.code(),
                    Some(2),
                    "{verb} {policy} {bazelrc:?}: {stderr}"
                );
                assert!(
                    !stderr.contains("Config value"),
                    "{verb} {policy}: {stderr}"
                );
                assert_once(
                    &stderr,
                    "WARNING: --config=ronly: its run:ronly options are not applied to the `bazel build` this task runs",
                );
            }
            for build in invocations(dir.path(), "build") {
                assert!(!build.contains("--run_under"), "{build}");
            }
        }
    }
}

/// Dropping a config `run` expands but the `bazel build` cannot hides no
/// refusal: under `"error"`, a `build` rc line requesting a config no rc
/// file defines, one only `test:` defines, or a `run:` config that requests
/// an undefined one, still ends `run`, `gazelle` and `format`, naming the
/// chain.
#[test]
fn run_like_tasks_still_refuse_what_run_cannot_expand() {
    for (bazelrc, message) in [
        (
            "build --config=nope\n",
            "Config value 'nope' is not defined in any .rc file\n  requested by --config=nope at .bazelrc:1 (build)\n",
        ),
        (
            "build --config=tonly\ntest:tonly --test_output=errors\n",
            "Config value 'tonly' is not defined in any .rc file\n  defined for: test\n  requested by --config=tonly at .bazelrc:1 (build)\n",
        ),
        (
            "build --config=ronly\nrun:ronly --config=nope2\n",
            "Config value 'nope2' is not defined in any .rc file\n  requested by --config=nope2 at .bazelrc:2 (run:ronly)\n  expanded from --config=ronly at .bazelrc:1 (build)\n",
        ),
    ] {
        for (verb, args) in [
            ("gazelle", &[][..]),
            ("format", &["--scope=all"][..]),
            ("run", &["//pkg:lib"][..]),
        ] {
            let dir = workspace(bazelrc);
            let output = aspect(dir.path(), verb, args);
            assert_refused(dir.path(), "build", &output, message);
        }
    }
}

/// The platform config counts as a config `run` expands: its `run:<os>`
/// options draw the same warning.
#[test]
fn run_warns_about_a_platform_run_section() {
    let os = std::env::consts::OS;
    let dir = workspace(&format!(
        "common --enable_platform_specific_config\nrun:{os} --run_under=echo\n"
    ));
    let output = aspect(dir.path(), "run", &["//pkg:lib"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_ne!(output.status.code(), Some(2), "{stderr}");
    assert_once(
        &stderr,
        &format!(
            "WARNING: --config={os}: its run:{os} options are not applied to the `bazel build` this task runs"
        ),
    );
}

/// Release flags that only turn on the platform config are checked in setup
/// too: a `--config` the platform config requests that no rc file defines
/// fails delivery before any build.
#[test]
fn a_release_platform_config_is_checked_in_setup() {
    let os = std::env::consts::OS;
    let dir = workspace_with_config(
        &format!("build:{os} --config=nope\n"),
        "ctx.tasks[\"delivery\"].args.release_bazel_flags = [\"--enable_platform_specific_config\"]",
    );
    let output = aspect(
        dir.path(),
        "delivery",
        &[
            "--mode=always",
            "--dry-run",
            "--track-state=false",
            "--commit-sha=0000000000000000000000000000000000000000",
            "//...",
        ],
    );
    assert_refused(
        dir.path(),
        "build",
        &output,
        "Config value 'nope' is not defined in any .rc file\n  requested by --config=nope at .bazelrc:1 (build:",
    );
}

/// A config a feature injects names the trait field it set, as one a
/// `config.axl` sets does: the origin is the field, whoever wrote it.
#[test]
fn a_feature_set_config_names_its_field() {
    let dir = workspace("");
    std::fs::write(
        dir.path().join("MODULE.aspect"),
        "use_feature(\".aspect/injector.axl\", \"Injector\")\n",
    )
    .expect("MODULE.aspect");
    std::fs::create_dir_all(dir.path().join(".aspect")).expect(".aspect");
    std::fs::write(
        dir.path().join(".aspect").join("injector.axl"),
        "load(\"@aspect//traits.axl\", \"BazelTrait\")\n\ndef _impl(ctx):\n    ctx.traits[BazelTrait].extra_flags.append(\"--config=nope\")\n\nInjector = feature(implementation = _impl, summary = \"Injects a config.\")\n",
    )
    .expect("injector.axl");
    let output = aspect(dir.path(), "build", &["//..."]);
    assert_refused(
        dir.path(),
        "build",
        &output,
        "Config value 'nope' is not defined in any .rc file\n  requested by --config=nope set in BazelTrait.extra_flags",
    );
}

/// `"warn"` prints one warning, and one annotation, per distinct message:
/// the same undefined config requested the same way twice warns once.
#[test]
fn warn_says_each_dropped_config_once() {
    let dir = workspace_with_config(
        "",
        "ctx.traits[BazelTrait].extra_flags.extend([\"--config=nope\", \"--config=nope\"])\n    ctx.traits[BazelTrait].undefined_configs = \"warn\"",
    );
    let output = aspect(dir.path(), "build", &["//..."]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_once(
        &stderr,
        "WARNING: Config value 'nope' is not defined in any .rc file; ignored",
    );
}

/// An unknown `undefined_configs` value ends the task with the values it
/// takes, exit code 2, and no traceback.
#[test]
fn an_unknown_undefined_configs_value_is_refused() {
    let dir = workspace_with_config("", "ctx.traits[BazelTrait].undefined_configs = \"ignore\"");
    let output = aspect(dir.path(), "build", &["//..."]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains(
            "ERROR: BazelTrait.undefined_configs must be \"error\" or \"warn\", not \"ignore\""
        ) && !stderr.contains("Traceback"),
        "{stderr}"
    );
}
