//! A test output Bazel downloaded from a remote cache is found on disk
//! wherever in the workspace `aspect test` runs, and wherever Bazel's output
//! tree is.
//!
//! Bazel reports such an output by a `bytestream://` URI and its path in the
//! output tree (`path_prefix`, `bazel-out/...`), which is relative to the exec
//! root, not to the directory the CLI was started in. Each case runs the real
//! CLI under Buildkite, without a bb_clientd mount (declared absent, or
//! declared at a path nothing is mounted at), against basil, whose
//! `downloaded_test_log` scenario fails `//pkg:fails` with its `test.log` in
//! the workspace's `bazel-out`, and whose `downloaded_test_log_exec_root`
//! writes it under the exec root its `workspace_config` names, with no
//! `bazel-out` in the workspace (`--symlink_prefix=/`). Two surfaces read the
//! log: the Buildkite annotation quotes it, and Artifact Upload collects it
//! (its debug summary lists the test log entries). A fake `buildkite-agent`
//! on `PATH` records every annotation body.

#![cfg(unix)]

mod common;

use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

use common::{aspect_cli, base_env, basil_bin};

/// What basil writes in the downloaded `test.log`.
const LOG_TEXT: &str = "FAIL: the downloaded test.log";

/// The log's path in the output tree.
const LOG_PATH: &str = "bazel-out/k8-fastbuild/testlogs/pkg/fails/test.log";

/// Appends each `annotate` body to `$AGENT_LOG`; succeeds at anything else.
const FAKE_AGENT: &str = r#"#!/bin/sh
if [ "$1" = "annotate" ]; then
  cat >> "$AGENT_LOG"
fi
exit 0
"#;

/// How a case's runner declares bb_clientd.
#[derive(Clone, Copy)]
enum BbClientd {
    /// `ASPECT_WORKFLOWS_RUNNER_NO_BB_CLIENTD=1`.
    Absent,
    /// `ASPECT_WORKFLOWS_RUNNER_BB_CLIENTD_MOUNT` names a directory nothing
    /// is mounted at, so `bytestream://` URIs must not resolve through it.
    Unmounted,
}

/// Runs `aspect test //...` with basil's `scenario`, from `sub` under a fresh
/// workspace with `pkg/`, on a runner whose bb_clientd is `bb_clientd`, and
/// asserts both surfaces read the log at `LOG_PATH` under the exec root basil
/// names when `exec_root`, else under the workspace.
fn finds_the_log(scenario: &str, sub: &str, exec_root: bool, bb_clientd: BbClientd) {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path().canonicalize().expect("canonical temp dir");
    let ws = root.join("ws");
    let scratch = root.join("scratch");
    for d in ["ws/.aspect", "ws/pkg", "bin", "home", "scratch"] {
        std::fs::create_dir_all(root.join(d)).expect("mkdir");
    }
    std::fs::write(ws.join("MODULE.bazel"), "").expect("MODULE.bazel");
    std::fs::write(ws.join("MODULE.aspect"), "").expect("MODULE.aspect");
    std::fs::write(
        ws.join(".aspect/config.axl"),
        format!(
            r#"load("@aspect//feature/artifacts.axl", "ArtifactUpload")
load("@aspect//traits.axl", "BazelTrait")

def config(ctx: ConfigContext):
    ctx.traits[BazelTrait].extra_flags.extend(["--scenario={scenario}", "--basil-scratch={}"])
    ctx.features[ArtifactUpload].args.upload_test_logs = "failed"
"#,
            scratch.display()
        ),
    )
    .expect("config.axl");
    let agent = root.join("bin/buildkite-agent");
    std::fs::write(&agent, FAKE_AGENT).expect("fake agent");
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let agent_log = root.join("annotate.log");

    let env = base_env();
    let path = format!(
        "{}:{}",
        root.join("bin").display(),
        env.get("PATH").cloned().unwrap_or_default()
    );
    let (bb_var, bb_value) = match bb_clientd {
        BbClientd::Absent => ("ASPECT_WORKFLOWS_RUNNER_NO_BB_CLIENTD", "1".into()),
        BbClientd::Unmounted => (
            "ASPECT_WORKFLOWS_RUNNER_BB_CLIENTD_MOUNT",
            root.join("bb_clientd").into_os_string(),
        ),
    };
    let out = Command::new(aspect_cli())
        .args(["test", "//..."])
        .current_dir(ws.join(sub))
        .env_clear()
        .envs(env)
        .env("PATH", path)
        .env("BUILDKITE", "true")
        .env("BUILDKITE_AGENT_ACCESS_TOKEN", "fake")
        .env(bb_var, bb_value)
        .env("ASPECT_DEBUG", "1")
        .env("AGENT_LOG", &agent_log)
        .env("BAZEL_REAL", basil_bin())
        .env("ASPECT_CREDENTIALS_FILE", root.join("credentials.json"))
        .env("HOME", root.join("home"))
        .env("GIT_CEILING_DIRECTORIES", &root)
        .env("DO_NOT_TRACK", "1")
        .stdin(Stdio::null())
        .output()
        .expect("running aspect");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");

    let base = if exec_root {
        scratch.join("execroot/_main")
    } else {
        ws.clone()
    };
    let annotations = std::fs::read_to_string(&agent_log).unwrap_or_default();
    assert!(
        annotations.contains(LOG_TEXT),
        "no annotation quotes the log:\n{annotations}\n{stderr}"
    );
    let entry = format!(
        "//pkg:fails {} -> pkg/fails/test.log",
        base.join(LOG_PATH).display()
    );
    assert!(
        stderr.contains("testlogs entries: 1") && stderr.contains(&entry),
        "Artifact Upload did not collect {entry}:\n{stderr}"
    );
    assert!(!stderr.contains("skipped files:"), "{stderr}");
    if exec_root {
        assert!(
            !ws.join("bazel-out").exists(),
            "a bazel-out in the workspace"
        );
    }
}

#[test]
fn a_downloaded_log_is_found_from_the_workspace_root() {
    finds_the_log("downloaded_test_log", "", false, BbClientd::Absent);
}

#[test]
fn a_downloaded_log_is_found_from_a_subdirectory() {
    finds_the_log("downloaded_test_log", "pkg", false, BbClientd::Absent);
}

#[test]
fn a_downloaded_log_is_found_under_the_exec_root() {
    finds_the_log("downloaded_test_log_exec_root", "", true, BbClientd::Absent);
}

#[test]
fn a_downloaded_log_is_found_under_the_exec_root_from_a_subdirectory() {
    finds_the_log(
        "downloaded_test_log_exec_root",
        "pkg",
        true,
        BbClientd::Absent,
    );
}

#[test]
fn a_downloaded_log_is_found_with_bb_clientd_declared_but_not_mounted() {
    finds_the_log(
        "downloaded_test_log_exec_root",
        "pkg",
        true,
        BbClientd::Unmounted,
    );
}
