//! `aspect build` uploads `aspect-report.json` with the failures the
//! console's failure summary lists (`failures.target_failures` and the rest),
//! which the Console feature hands it through `BazelTrait.last_build_failures`,
//! whatever the console's display, and its Buildkite annotation lists them
//! too; with the Console feature off those fields are null, and the
//! annotation lists the failed targets the build events name.
//!
//! The build is basil's `bin_fails_itself` scenario: `//pkg:bin` fails with no
//! action of its own. The CI host is Buildkite, whose fake `buildkite-agent`
//! keeps a copy of each file it is asked to upload and of each annotation.

#![cfg(unix)]

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use common::{base_env, basil_bin};

/// A `buildkite-agent` that copies the file an `artifact upload` names into
/// `$UPLOADED`, appends each `annotate` body to `$UPLOADED/annotations` with
/// an end marker, and accepts every other call.
const FAKE_AGENT: &str = r#"#!/bin/sh
if [ "$1 $2" = "artifact upload" ]; then cp "$3" "$UPLOADED/"; fi
if [ "$1" = "annotate" ]; then
  cat >> "$UPLOADED/annotations"
  echo "--- end annotate ---" >> "$UPLOADED/annotations"
fi
cat >/dev/null
exit 0
"#;

/// The end of each annotation body the fake agent keeps.
const ANNOTATION_END: &str = "--- end annotate ---\n";

/// Runs `aspect build //... <args>` in a scratch workspace whose config.axl
/// adds `config` to the scenario flag, and returns the uploaded report.
fn report(config: &str, args: &[&str]) -> serde_json::Value {
    build(config, args).0
}

/// The last Buildkite annotation of `aspect build //... <args>`, as
/// `report` runs it.
fn last_annotation(args: &[&str]) -> String {
    let annotations = build("", args).1;
    annotations
        .split(ANNOTATION_END)
        .filter(|a| !a.trim().is_empty())
        .last()
        .unwrap_or_else(|| panic!("no annotation:\n{annotations}"))
        .to_string()
}

/// Runs `aspect build //... <args>` as `report` says, and returns the
/// uploaded report and the annotation bodies, each ending in
/// `ANNOTATION_END`.
fn build(config: &str, args: &[&str]) -> (serde_json::Value, String) {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    std::fs::write(root.join("MODULE.bazel"), "").expect("MODULE.bazel");
    std::fs::write(root.join("MODULE.aspect"), "").expect("MODULE.aspect");
    std::fs::create_dir(root.join(".aspect")).expect(".aspect");
    std::fs::write(
        root.join(".aspect").join("config.axl"),
        format!(
            "load(\"@aspect//traits.axl\", \"BazelTrait\")\n\ndef config(ctx: ConfigContext):\n    t = ctx.traits[BazelTrait]\n    t.extra_flags.append(\"--scenario=bin_fails_itself\")\n{config}"
        ),
    )
    .expect("config.axl");
    let bin = root.join("bin");
    std::fs::create_dir(&bin).expect("bin");
    let agent = bin.join("buildkite-agent");
    std::fs::write(&agent, FAKE_AGENT).expect("fake agent");
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let uploaded = root.join("uploaded");
    std::fs::create_dir(&uploaded).expect("uploaded");
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut argv = vec!["build", "//..."];
    argv.extend(args);
    let out = common::aspect_command()
        .args(&argv)
        .current_dir(root)
        .env_clear()
        .envs(base_env())
        .env("PATH", path)
        .env("CI", "true")
        .env("BUILDKITE", "true")
        .env("BUILDKITE_AGENT_ACCESS_TOKEN", "fake")
        .env("UPLOADED", &uploaded)
        .env("BAZEL_REAL", basil_bin())
        .env("ASPECT_HISTORY_DIR", root.join("history"))
        .env("ASPECT_CREDENTIALS_FILE", root.join("credentials.json"))
        .env("HOME", root.join("home"))
        .env("DO_NOT_TRACK", "1")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("running aspect");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let file =
        uploaded_report(&uploaded).unwrap_or_else(|| panic!("no report uploaded:\n{stderr}"));
    let annotations = std::fs::read_to_string(uploaded.join("annotations")).unwrap_or_default();
    (
        serde_json::from_str(&std::fs::read_to_string(file).expect("report")).expect("report JSON"),
        annotations,
    )
}

/// The report among the files the fake agent copied.
fn uploaded_report(dir: &Path) -> Option<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| p.to_string_lossy().ends_with("aspect-report.json"))
}

/// The entries basil's scenario makes, as the report carries them.
fn bin_entries() -> serde_json::Value {
    serde_json::json!([{
        "cause": "execution",
        "label": "//pkg:bin",
        "patterns": [],
        "location": "",
        "message": "missing input file '//pkg:bin.src'",
        "root_causes": [],
        "failure_code": "",
        "cycle_reported_under": "",
    }])
}

#[test]
fn the_report_lists_the_console_summary_failures() {
    let report = report("", &[]);
    let failures = &report["failures"];
    assert_eq!(failures["target_failures"], bin_entries(), "{failures:#}");
    assert_eq!(failures["bazel_failure"]["exit_code"], 1, "{failures:#}");
}

#[test]
fn the_report_lists_them_when_the_console_shows_nothing() {
    let report = report("    t.output_display = \"none\"\n", &[]);
    let failures = &report["failures"];
    assert_eq!(failures["target_failures"], bin_entries(), "{failures:#}");
}

#[test]
fn the_fields_are_null_without_the_console_feature() {
    let report = report("", &["--console=false"]);
    let failures = &report["failures"];
    for field in [
        "target_failures",
        "blocked_targets",
        "other_errors",
        "bazel_failure",
    ] {
        assert!(failures[field].is_null(), "{field}: {failures:#}");
    }
}

#[test]
fn the_annotation_lists_the_console_summary_failures() {
    let annotation = last_annotation(&[]);
    assert!(
        annotation.contains("**`//pkg:bin`**: failed to build"),
        "{annotation}"
    );
    assert!(
        annotation.contains("missing input file '//pkg:bin.src'"),
        "{annotation}"
    );
    assert!(!annotation.contains("blocked by"), "{annotation}");
}

#[test]
fn without_the_console_feature_the_annotation_lists_the_failed_targets() {
    let annotation = last_annotation(&["--console=false"]);
    assert!(annotation.contains("`//pkg:bin`"), "{annotation}");
    assert!(!annotation.contains("missing input file"), "{annotation}");
}
