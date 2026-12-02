//! A build a remote cache eviction fails is retried by the CLI, as an
//! invocation of its own, with Bazel's own eviction retries turned off.
//!
//! Each case runs an `aspect` task in a fresh workspace against the `basil`
//! fake, whose `cache_evicted_once` scenario exits 39 on the first invocation
//! and succeeds on every later one. `BASIL_ARGV_LOG` records the command line
//! of each, which is what says how often Bazel ran and with what.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use common::{aspect_cli, base_env, basil_bin};

const EVICTION_RETRIES: &str = "--experimental_remote_cache_eviction_retries";

/// A workspace whose builds run the `cache_evicted_once` scenario, with the
/// hooks reporting each attempt's exit code and the final one.
fn workspace(bazelrc: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    std::fs::write(root.join("MODULE.bazel"), "").expect("MODULE.bazel");
    std::fs::write(root.join("MODULE.aspect"), "").expect("MODULE.aspect");
    std::fs::write(root.join(".bazelrc"), bazelrc).expect(".bazelrc");
    std::fs::create_dir(root.join(".aspect")).expect(".aspect");
    std::fs::write(
        root.join(".aspect").join("config.axl"),
        r#"load("@aspect//traits.axl", "BazelTrait")

def config(ctx: ConfigContext):
    t = ctx.traits[BazelTrait]
    t.extra_flags.append("--scenario=cache_evicted_once")
    t.bazel_attempt_end.append(lambda ctx, code: print("attempt_end=%d" % code))
    t.build_end.append(lambda ctx, code: print("build_end=%d" % code))
"#,
    )
    .expect("config.axl");
    dir
}

/// The flag that turns Bazel's own eviction retries off.
fn retries_off() -> String {
    format!("{EVICTION_RETRIES}=0")
}

/// Runs `aspect <verb> //... <args>` in `root` with `env` on top, returning its
/// output and the command lines of the Bazel `<verb>` invocations it ran.
fn run(root: &Path, verb: &str, args: &[&str], env: &[(&str, &str)]) -> (Output, Vec<String>) {
    let mut argv = vec![verb, "//..."];
    argv.extend(args);
    (aspect(root, &argv, env), invocations(root, verb))
}

/// Runs `aspect <args>` in `root` against basil, with `env` on top.
fn aspect(root: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    Command::new(aspect_cli())
        .args(args)
        .current_dir(root)
        .env_clear()
        .envs(base_env())
        .env("BAZEL_REAL", basil_bin())
        .env("BASIL_ARGV_LOG", root.join("argv.log"))
        .env("BASIL_EVICTED_ONCE", root.join("evicted"))
        .env("ASPECT_HISTORY_DIR", root.join("history"))
        .env("ASPECT_CREDENTIALS_FILE", root.join("credentials.json"))
        .env("HOME", root.join("home"))
        .env("DO_NOT_TRACK", "1")
        .envs(env.iter().copied())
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

/// The `bazel/<n>` folders of the one task invocation in the history.
fn bazel_folders(history: &Path) -> Vec<PathBuf> {
    let invocations = common::history_entries(history);
    assert_eq!(invocations.len(), 1, "one task invocation: {invocations:?}");
    let mut folders: Vec<PathBuf> = std::fs::read_dir(invocations[0].join("bazel"))
        .expect("its bazel folder")
        .map(|e| e.expect("entry").path())
        .collect();
    folders.sort();
    folders
}

/// An eviction is retried as a second Bazel invocation, both with Bazel's own
/// eviction retries off, each in a history folder of its own.
#[test]
fn an_eviction_is_retried_as_an_invocation_of_its_own() {
    let dir = workspace("");
    let (output, builds) = run(dir.path(), "build", &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(builds.len(), 2, "one retry:\n{stderr}");
    let off = retries_off();
    for line in &builds {
        assert!(line.contains(&off), "Bazel's retries off: {line}");
    }
    let attempts: Vec<&str> = stderr
        .lines()
        .filter(|l| l.contains("attempt_end="))
        .collect();
    assert!(
        attempts.len() == 2 && attempts[0].contains("=39") && attempts[1].contains("=0"),
        "{stderr}"
    );
    assert!(stderr.contains("build_end=0"), "{stderr}");
    assert_eq!(
        stderr
            .matches("INFO: Full logs and results: aspect history show ")
            .count(),
        1,
        "where the whole run is kept, once for both attempts:\n{stderr}"
    );
    assert_eq!(
        bazel_folders(&dir.path().join("history")).len(),
        2,
        "a history folder per attempt"
    );
}

/// The startup flags of a logged command line: everything before `verb`.
fn startup_of<'a>(line: &'a str, verb: &str) -> Vec<&'a str> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let at = words.iter().position(|w| *w == verb).expect(verb);
    words[..at].to_vec()
}

/// The version that gates the flag is the Bazel binary's, which the client
/// answers alone (`bazel --version`), once per task, on a release and on a
/// non-release Bazel. No other `bazel info` runs than each attempt's own, under
/// the build's startup flags (a task's, an rc file's and a version-gated rc
/// file's alike), so nothing starts a server the build does not use.
#[test]
fn no_probe_starts_a_server_the_build_does_not_use() {
    for release in ["9.0.0", "8.0.0rc1", "development version"] {
        let dir = workspace(
            "startup --host_jvm_args=-Dfrom_rc=1\n\
             try-import-if-bazel-version >=7 %workspace%/gated.bazelrc\n",
        );
        std::fs::write(
            dir.path().join("gated.bazelrc"),
            "startup --host_jvm_args=-Dgated=1\n",
        )
        .expect("gated.bazelrc");
        let output_base = format!(
            "--bazel-startup-flag=--output_base={}",
            dir.path().join("ob").display()
        );
        let (output, builds) = run(
            dir.path(),
            "build",
            &[&output_base],
            &[("BASIL_RELEASE", release)],
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{release}: {stderr}");
        assert_eq!(builds.len(), 2, "{release}: {stderr}");
        let build = startup_of(&builds[0], "build");
        assert!(
            build.contains(&"--host_jvm_args=-Dgated=1"),
            "{release}: {build:?}"
        );
        assert!(
            builds.iter().all(|l| l.contains(&retries_off())),
            "{release}: the gate holds, a non-release Bazel counting as the latest"
        );
        let infos = invocations(dir.path(), "info");
        assert_eq!(infos.len(), 2, "one per attempt: {release}: {infos:#?}");
        for info in &infos {
            assert_eq!(startup_of(info, "info"), build, "{release}: {info}");
        }
        assert_eq!(
            invocations(dir.path(), "--version").len(),
            1,
            "{release}: the version is asked once"
        );
    }
}

/// `aspect test` retries an eviction the same way.
#[test]
fn a_test_eviction_is_retried_too() {
    let dir = workspace("");
    let (output, tests) = run(dir.path(), "test", &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(tests.len(), 2, "one retry:\n{stderr}");
    let off = retries_off();
    assert!(tests.iter().all(|l| l.contains(&off)), "{tests:?}");
}

/// A value the user passes is theirs, and `--bazel-flags:omit` drops the
/// CLI's: either way the CLI adds no `=0`.
#[test]
fn the_users_flags_decide_over_the_clis() {
    let off = retries_off();
    let passed = format!("--bazel-flag={EVICTION_RETRIES}=1");
    let omitted = format!("--bazel-flags:omit={EVICTION_RETRIES}");
    for args in [[passed.as_str()], [omitted.as_str()]] {
        let dir = workspace("");
        let (output, builds) = run(dir.path(), "build", &args, &[]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{args:?}: {stderr}");
        assert_eq!(builds.len(), 2, "{args:?}: {stderr}");
        assert!(
            builds.iter().all(|l| !l.contains(&off)),
            "{args:?}: {builds:?}"
        );
        if args[0] == passed {
            let theirs = format!("{EVICTION_RETRIES}=1");
            assert!(
                builds.iter().all(|l| l.contains(&theirs)),
                "theirs reaches Bazel: {builds:?}"
            );
        }
    }
}

/// With no retry to hand them to, Bazel's own eviction retries are left as
/// they are, and the eviction is the task's exit.
#[test]
fn one_attempt_leaves_bazels_retries_alone() {
    let dir = workspace("");
    let (output, builds) = run(dir.path(), "build", &["--bazel-retry-attempts=1"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(39), "{stderr}");
    assert_eq!(builds.len(), 1, "{stderr}");
    assert!(!builds[0].contains(EVICTION_RETRIES), "{}", builds[0]);
}

/// A setting the user's rc makes is theirs: the CLI adds none of its own, and
/// still retries what Bazel gives up on.
#[test]
fn an_rc_setting_is_kept() {
    let dir = workspace(&format!("build {EVICTION_RETRIES}=2\n"));
    let (output, builds) = run(dir.path(), "build", &[], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(builds.len(), 2, "{stderr}");
    let off = retries_off();
    for line in &builds {
        assert!(!line.contains(&off), "the rc's setting stands: {line}");
    }
}

/// Before Bazel 8 its own eviction retries default off, so the CLI adds no
/// flag, and still retries the eviction.
#[test]
fn before_bazel_8_no_flag_is_added() {
    let dir = workspace("");
    let (output, builds) = run(dir.path(), "build", &[], &[("BASIL_RELEASE", "7.6.0")]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(builds.len(), 2, "still retried:\n{stderr}");
    assert!(
        builds.iter().all(|l| !l.contains(EVICTION_RETRIES)),
        "{builds:?}"
    );
}

/// Delivery's first phase retries an eviction with Bazel's retries off; its
/// change-detection build, which has no retry loop, keeps them. The task
/// fails after that phase for want of a gRPC log, which is not this case's.
#[test]
fn deliverys_first_phase_retries_an_eviction() {
    let dir = workspace("build --remote_cache=grpc://127.0.0.1:1\n");
    aspect(
        dir.path(),
        &[
            "delivery",
            "--mode=always",
            "--dry-run",
            "--track-state=false",
            "--commit-sha=0000000000000000000000000000000000000000",
            "//...",
        ],
        &[],
    );
    let builds = invocations(dir.path(), "build");
    assert!(
        builds.len() >= 3,
        "phase 1, its retry and the change-detection build: {builds:?}"
    );
    let off = retries_off();
    assert!(
        builds[0].contains(&off) && builds[1].contains(&off),
        "{builds:?}"
    );
    assert!(!builds[2].contains(EVICTION_RETRIES), "{}", builds[2]);
}

/// A wrapper that adds a startup flag of its own fails `bazel --version`,
/// which Bazel takes only alone, so the version is asked of the server instead:
/// Bazel 7 behind one still gets no flag, is still retried, and keeps the rc's
/// startup entry gated to it. Every `bazel info` is under the build's startup
/// flags, but the rc's parse's one question, asked before the version decides
/// that entry, without it.
#[cfg(unix)]
#[test]
fn a_wrapper_adding_startup_flags_still_tells_the_version() {
    use std::os::unix::fs::PermissionsExt;
    let dir = workspace("try-import-if-bazel-version <8 %workspace%/old.bazelrc\n");
    std::fs::write(
        dir.path().join("old.bazelrc"),
        "startup --host_jvm_args=-Dold=1\n",
    )
    .expect("old.bazelrc");
    let wrapper = dir.path().join("wrapper.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexec {} --host_jvm_args=-Dwrapper=1 \"$@\"\n",
            basil_bin()
        ),
    )
    .expect("wrapper");
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let wrapper = wrapper.to_string_lossy().into_owned();
    let (output, builds) = run(
        dir.path(),
        "build",
        &[],
        &[("BAZEL_REAL", wrapper.as_str()), ("BASIL_RELEASE", "7.6.0")],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(builds.len(), 2, "still retried:\n{stderr}");
    assert!(
        builds.iter().all(|l| !l.contains(EVICTION_RETRIES)),
        "{builds:?}"
    );
    let build = startup_of(&builds[0], "build");
    assert!(build.contains(&"--host_jvm_args=-Dold=1"), "{build:?}");
    let ungated: Vec<&str> = build
        .iter()
        .copied()
        .filter(|w| *w != "--host_jvm_args=-Dold=1")
        .collect();
    let infos = invocations(dir.path(), "info");
    let before_the_version: Vec<&String> = infos
        .iter()
        .filter(|l| startup_of(l, "info") != build)
        .collect();
    assert!(
        before_the_version.len() == 1 && startup_of(before_the_version[0], "info") == ungated,
        "the build's {build:?}, probes {infos:#?}"
    );
}
