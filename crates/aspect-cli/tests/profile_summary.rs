//! A build's profile summary, for real, with basil writing a golden profile
//! (`BASIL_PROFILE_FIXTURE`) where the CLI asks Bazel for one.
//!
//! * `ctx.bazel.build(profile = True)` and `build.profile()`: the summary of
//!   the profile the build wrote, the same as `bazel.profile.read` gives for
//!   the file, read once, and refused before the client exits.
//! * `to_dict()` and `bazel.profile.Summary.from_dict()` round-trip, and the
//!   type annotates a parameter.
//! * A profile whose `build_id` is not the build's `BuildStarted.uuid` is
//!   another build's, and `build.profile()` is None.

#![cfg(unix)]

mod common;

use common::{base_env, basil_bin};
use std::path::Path;
use std::process::{Command, Stdio};

/// A real profile: Bazel 9.3.3, target labels on, built with `--jobs=4`.
const FIXTURE: &[u8] =
    include_bytes!("../../bazel/src/profile/testdata/bazel_9_3_labels.profile.gz");

/// The `bazel_version` and `build_id` [`FIXTURE`] carries.
const FIXTURE_VERSION: &str = "9.3.3";

/// A task that drives one build with `profile = True` and reports, as JSON,
/// what its summary and the `bazel.profile` API gave.
const PROBE: &str = r#"
def _typed(s: bazel.profile.Summary) -> str:
    return s.bazel_version

def _impl(ctx):
    rc = ctx.bazel.parse_rc(startup_flags = ["--ignore_all_rc_files"], flags = [])
    build = ctx.bazel.build(rc = rc, build_events = True, profile = True, flags = ["--jobs=4"], stderr = None)
    early, _ = catch(lambda: build.profile())
    if not build.wait().success:
        return 1
    s = build.profile()
    report = {"early": str(early), "none": s == None}
    if s != None:
        d = s.to_dict()
        bad, _ = catch(lambda: bazel.profile.read(ctx.args.bad))
        report.update({
            "type": type(s),
            "bazel_version": s.bazel_version,
            "typed": _typed(s),
            "build_id": s.build_id,
            "capacity": s.parallelism.capacity,
            "capacity_from": s.parallelism.capacity_from,
            "link": s.critical_path.steps[-1].mnemonic,
            "label": s.critical_path.steps[-1].label,
            "once": build.profile().to_dict() == d,
            "round_trip": bazel.profile.Summary.from_dict(d).to_dict() == d,
            "read": bazel.profile.read(ctx.args.fixture, jobs = 4).to_dict() == d,
            "bad": str(bad),
        })
    ctx.std.fs.create(ctx.args.report).write(json.encode(report))
    return 0

probe = task(implementation = _impl, summary = "x", args = {
    "fixture": args.string(default = ""),
    "bad": args.string(default = ""),
    "report": args.string(default = ""),
})
"#;

/// A scratch workspace holding [`PROBE`] and the fixture.
fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    std::fs::write(root.join("MODULE.bazel"), "").unwrap();
    std::fs::write(root.join("MODULE.aspect"), "").unwrap();
    std::fs::create_dir(root.join(".aspect")).unwrap();
    std::fs::write(root.join(".aspect/profile_probe.axl"), PROBE).unwrap();
    std::fs::write(root.join("fixture.profile.gz"), FIXTURE).unwrap();
    std::fs::write(root.join("not-a-profile.txt"), "hello").unwrap();
    dir
}

/// `aspect <args>` in `root`, with basil as Bazel writing the fixture.
fn aspect(root: &Path, args: &[&str]) -> Command {
    let mut cmd = common::aspect_command();
    cmd.args(args)
        .current_dir(root)
        .env_clear()
        .envs(base_env())
        .env("BAZEL_REAL", basil_bin())
        .env("BASIL_PROFILE_FIXTURE", root.join("fixture.profile.gz"))
        .env("ASPECT_CREDENTIALS_FILE", root.join("credentials.json"))
        .env("ASPECT_HISTORY_DIR", root.join("history"))
        .env("HOME", root.join("home"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

/// Run the probe and return its report.
fn probe(root: &Path, foreign: bool) -> serde_json::Value {
    let report = root.join("report.json");
    let fixture = root.join("fixture.profile.gz");
    let bad = root.join("not-a-profile.txt");
    let mut cmd = aspect(
        root,
        &[
            "probe",
            "--fixture",
            fixture.to_str().unwrap(),
            "--bad",
            bad.to_str().unwrap(),
            "--report",
            report.to_str().unwrap(),
        ],
    );
    if foreign {
        cmd.env("BASIL_PROFILE_FOREIGN", "1");
    }
    let out = cmd.output().expect("running aspect");
    let text = std::fs::read_to_string(&report).unwrap_or_else(|_| {
        panic!(
            "no report; exit {:?}\n--- stderr ---\n{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    serde_json::from_str(&text).unwrap()
}

#[test]
fn a_build_asked_for_its_profile_summarizes_the_one_it_wrote() {
    let dir = workspace();
    let r = probe(dir.path(), false);
    assert_eq!(r["none"], false, "{r}");
    assert_eq!(r["type"], "bazel.profile.Summary");
    assert_eq!(r["bazel_version"], FIXTURE_VERSION);
    assert_eq!(
        r["typed"], FIXTURE_VERSION,
        "the type annotates a parameter"
    );
    assert_eq!(
        (r["capacity"].as_u64(), r["capacity_from"].as_str()),
        (Some(4), Some("jobs")),
        "the build's own --jobs is the capacity"
    );
    assert_eq!(r["link"], "FakeLink");
    assert_eq!(r["label"], "//:link_9");
    for key in ["once", "round_trip", "read"] {
        assert_eq!(r[key], true, "{key}: {r}");
    }
    let early = r["early"].as_str().unwrap();
    assert!(early.contains("call wait() first"), "{early}");
    let bad = r["bad"].as_str().unwrap();
    assert!(
        bad.contains("not-a-profile.txt") && bad.contains("not a Bazel JSON trace profile"),
        "{bad}"
    );
}

#[test]
fn another_builds_profile_is_no_summary() {
    let dir = workspace();
    let r = probe(dir.path(), true);
    assert_eq!(r["none"], true, "{r}");
}
