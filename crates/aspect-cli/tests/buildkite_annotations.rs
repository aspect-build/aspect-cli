//! The Buildkite annotation surface, driven end to end: a fixture task emits
//! `phases.update`s under `BUILDKITE=true` with a fake `buildkite-agent` on
//! `PATH` that records every `annotate` body and `annotation remove` it
//! receives.
//!
//! An update with no `kind` is the lifecycle's "no template" case and must be
//! skipped without a trace; an update that carries the surface's kind must
//! re-render the annotation with its progress text. Once a
//! `status_surface_update` hook removes the annotation, no later update may
//! post it again. The feature docstring's
//! recipe, which copies `full`'s summary and build details out of
//! `STATUS_TEMPLATE_PRESETS`, must render them inside the `default` layout.

#![cfg(unix)]

mod common;

use std::os::unix::fs::PermissionsExt;

use common::base_env;

const FIXTURE: &str = r#"
load("@aspect//private/lib/bazel_results.axl", "init_data")
load("@aspect//private/lib/lifecycle.axl", "phases")

def _impl(ctx):
    ph = phases.new(ctx, init_data())
    ph.setup_surface("//probe", "bazel_results")
    ph.update("running", phases.ProgressStyles(body = "Untemplated marker"))
    ph.update(
        "running",
        phases.ProgressStyles(body = "Running //probe..."),
        kind = "bazel_results",
        phase = phases.Phase(name = "run", description = "Run target", emoji = "🚀"),
    )
    return ph.update("passed", "Done", kind = "bazel_results", final = True, conclusion = "Done")

probe = task(summary = "Test fixture.", implementation = _impl)

# A `build` task, so `task_templates["build"]` reaches it.
fixture_build = task(kind = "build", group = ["fixture"], summary = "Test fixture.", implementation = _impl)
"#;

/// The recipe in `feature/buildkite_annotations.axl`'s "Templates and
/// metadata" section, verbatim.
const RECIPE: &str = r#"
load("@aspect//feature/buildkite_annotations.axl", "BuildkiteAnnotations", "STATUS_TEMPLATE_PRESETS")

def config(ctx):
    full = STATUS_TEMPLATE_PRESETS["full"]
    ctx.features[BuildkiteAnnotations].args.templates = {"summary": full["summary"]}
    ctx.features[BuildkiteAnnotations].args.task_templates = {
        "build": {"details": full["bazel_results"]["details"]},
        "test": {"details": full["bazel_results"]["details"]},
    }
"#;

/// Removes the annotation on the run-phase update, before the terminal one.
const REMOVE_ON_RUN: &str = r#"
load("@aspect//traits.axl", "Phases", "SURFACE_PUBLISH", "SURFACE_REMOVE")

def _remove_on_run(ctx, info):
    if "Running //probe..." in info.body:
        return SURFACE_REMOVE
    return SURFACE_PUBLISH

def config(ctx):
    ctx.traits[Phases].status_surface_update.append(_remove_on_run)
"#;

/// Logs `=== annotate` plus the body, or `=== remove`, to `$AGENT_LOG`.
const FAKE_AGENT: &str = r#"#!/bin/sh
case "$1 $2" in
  "annotate "*) { echo "=== annotate"; cat; } >> "$AGENT_LOG" ;;
  "annotation remove") echo "=== remove" >> "$AGENT_LOG" ;;
esac
exit 0
"#;

/// One `buildkite-agent` call the fake recorded.
#[derive(Debug)]
enum AgentCall {
    Annotate(String),
    Remove,
}

/// The `annotate` bodies among `calls`, in order.
fn bodies(calls: &[AgentCall]) -> Vec<&str> {
    calls
        .iter()
        .filter_map(|c| match c {
            AgentCall::Annotate(body) => Some(body.as_str()),
            AgentCall::Remove => None,
        })
        .collect()
}

/// Runs `probe` with trace logging and, when given, `config` as its
/// `config.axl`; returns (stderr, agent calls).
fn run_probe(config: Option<&str>) -> (String, Vec<AgentCall>) {
    run_fixture(&["probe"], config)
}

/// Runs `aspect <args>` in a workspace holding the fixture tasks and, when
/// given, `config` as its `config.axl`; returns (stderr, agent calls).
fn run_fixture(args: &[&str], config: Option<&str>) -> (String, Vec<AgentCall>) {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    std::fs::write(root.join("MODULE.bazel"), "").expect("MODULE.bazel");
    std::fs::create_dir(root.join(".aspect")).expect(".aspect");
    std::fs::write(root.join(".aspect/fixture.axl"), FIXTURE).expect("fixture");
    if let Some(config) = config {
        std::fs::write(root.join(".aspect/config.axl"), config).expect("config.axl");
    }

    let bin = root.join("bin");
    std::fs::create_dir(&bin).expect("bin");
    let agent = bin.join("buildkite-agent");
    std::fs::write(&agent, FAKE_AGENT).expect("fake agent");
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let log = root.join("agent.log");

    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = common::aspect_command()
        .args(args)
        .current_dir(root)
        .env_clear()
        .envs(base_env())
        .env("PATH", path)
        .env("AGENT_LOG", &log)
        .env("BUILDKITE", "true")
        .env("ASPECT_DEBUG", "1")
        .env("ASPECT_CREDENTIALS_FILE", root.join("credentials.json"))
        .env("DO_NOT_TRACK", "1")
        .output()
        .expect("spawn aspect-cli");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "probe failed:\n{stderr}");

    let calls = std::fs::read_to_string(&log)
        .unwrap_or_default()
        .split("=== ")
        .filter(|c| !c.is_empty())
        .map(|c| match c.split_once('\n') {
            Some(("annotate", body)) => AgentCall::Annotate(body.to_owned()),
            Some(("remove", _)) => AgentCall::Remove,
            _ => panic!("unexpected agent log entry: {c:?}"),
        })
        .collect();
    (stderr, calls)
}

#[test]
fn an_update_without_a_kind_is_skipped_quietly() {
    let (stderr, calls) = run_probe(None);
    assert!(
        stderr.contains("Buildkite annotations: buildkite-agent probe ok"),
        "feature traces are off, so their absence proves nothing:\n{stderr}"
    );
    assert!(!stderr.contains("no renderer for kind"), "{stderr}");
    assert!(!stderr.contains("no context_id"), "{stderr}");
    assert!(
        !bodies(&calls).is_empty(),
        "no annotation was written:\n{stderr}"
    );
}

#[test]
fn an_update_with_the_surface_kind_renders_its_progress() {
    let (stderr, calls) = run_probe(None);
    assert!(
        bodies(&calls)
            .iter()
            .any(|b| b.contains("Running //probe...")),
        "no annotation carried the run-phase progress:\n{calls:#?}\n{stderr}"
    );
}

#[test]
fn a_removed_annotation_is_never_posted_again() {
    let (stderr, calls) = run_probe(Some(REMOVE_ON_RUN));
    let removed_at = calls
        .iter()
        .position(|c| matches!(c, AgentCall::Remove))
        .unwrap_or_else(|| {
            panic!("the hook's remove never reached the agent:\n{calls:#?}\n{stderr}")
        });
    assert!(
        calls[removed_at + 1..].is_empty(),
        "the annotation was posted again after its removal:\n{calls:#?}"
    );
}

/// A line of `default`'s summary, `full`'s summary and `full`'s build
/// details, each found in no other.
const DEFAULT_SUMMARY: &str = "✅ **Succeeded**";
const FULL_SUMMARY: &str = "💬 **Last update:**";
const FULL_DETAILS: &str = "### 🎯 Bazel targets";

#[test]
fn the_recipe_copies_fulls_summary_and_details_into_the_default_layout() {
    let (stderr, calls) = run_fixture(&["fixture", "build"], None);
    let last = bodies(&calls)
        .pop()
        .unwrap_or_else(|| panic!("no annotation:\n{stderr}"));
    assert!(
        last.contains(DEFAULT_SUMMARY),
        "not default's summary:\n{last}"
    );
    assert!(
        !last.contains(FULL_SUMMARY),
        "full's summary without the recipe:\n{last}"
    );
    assert!(
        !last.contains(FULL_DETAILS),
        "full's details without the recipe:\n{last}"
    );

    let (stderr, calls) = run_fixture(&["fixture", "build"], Some(RECIPE));
    let last = bodies(&calls)
        .pop()
        .unwrap_or_else(|| panic!("no annotation:\n{stderr}"));
    assert!(last.contains(FULL_SUMMARY), "no full summary:\n{last}");
    assert!(last.contains(FULL_DETAILS), "no full details:\n{last}");
    assert!(
        !last.contains(DEFAULT_SUMMARY),
        "default's summary kept:\n{last}"
    );
}
