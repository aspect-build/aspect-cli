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
//! * `aspect build` and `aspect test` fire `BazelTrait.profile_summary`
//!   hooks (the `ProfileInsights` feature registers one), keep the summary in
//!   the history, where `aspect history info` shows its line and
//!   `--output=json` its dict, and ask Bazel for target labels unless the
//!   user set that flag either way.
//! * The `ProfileInsights` recap line follows the build's counts in the
//!   `full` and `emoji` layouts and is hidden in the others.
//! * A Buildkite annotation of `aspect build` carries the profile's
//!   collapsed section.
//! * A build is compared with the newest earlier run of the same task, Bazel
//!   command and patterns that ended ok: after the recap, and by `aspect
//!   history info --compare`, bare or naming the run.
//! * A value the build's flags hide is scrubbed from its summary before any
//!   reader: the hooks and the task's record.
//! * Two runs on one commit: the console names the earlier by its run.
//! * A profile tip rule (`on_profile`) reaches the terminal after the recap,
//!   once a repository opens its size gate in `TipsTrait.thresholds`; it is
//!   quiet on the small fixture as shipped, and `--tips:silence=<id>`
//!   silences it. A CI-only rule fires on CI (`CI` set) and not off it. A
//!   rule's check returning a key its template hides is a warning, once.
//! * With an OTLP exporter, the summary becomes a `critical_path` span with a
//!   `step` per step and the profile metrics, seen through the console
//!   exporters beside it; `--telemetry:profile=off` turns them off.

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
            "read": bazel.profile.read(ctx.args.fixture, jobs = 4, host_cores = d["parallelism"]["host_cores"]).to_dict() == d,
            "host_cores": d["parallelism"]["host_cores"],
            "read_host_cores": bazel.profile.read(ctx.args.fixture, jobs = 4).to_dict()["parallelism"].get("host_cores"),
            "read_whole": bazel.profile.read(ctx.args.fixture, jobs = 4, host_cores = d["parallelism"]["host_cores"], deadline = False).to_dict() == d,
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

/// The `config.axl` of [`hooked`]: a `profile_summary` hook that records,
/// per call, the task, its phase and what the summary it was given says.
const HOOK_CONFIG: &str = r#"
load("@aspect//traits.axl", "BazelTrait")

def config(ctx: ConfigContext):
    seen = []

    def _on_profile(task_ctx, s):
        phase = task_ctx.task.current_phase()
        seen.append({
            "task": task_ctx.task.kind,
            "phase": phase.name if phase else None,
            "version": s.bazel_version,
            "links": len([step for step in s.critical_path.steps if step.mnemonic == "FakeLink"]),
        })
        ctx.std.fs.create(ctx.std.env.var("HOOK_REPORT")).write(json.encode(seen))

    ctx.traits[BazelTrait].profile_summary.append(_on_profile)
"#;

/// A scratch workspace whose `config.axl` is [`HOOK_CONFIG`].
fn hooked() -> tempfile::TempDir {
    let dir = workspace();
    std::fs::write(dir.path().join(".aspect/config.axl"), HOOK_CONFIG).unwrap();
    dir
}

/// Run `aspect <args>` to its end, with the hook's report at
/// `report.json` and basil's argv at `argv.log`.
fn run(root: &Path, args: &[&str]) -> std::process::Output {
    let out = aspect(root, args)
        .env("HOOK_REPORT", root.join("report.json"))
        .env("BASIL_ARGV_LOG", root.join("argv.log"))
        .output()
        .expect("running aspect");
    assert!(
        out.status.success(),
        "`aspect {}` exited {:?}\n--- stderr ---\n{}",
        args.join(" "),
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// The one run the history at `root` keeps: `aspect history info` of it as
/// text, and as JSON.
fn history_info(root: &Path) -> (String, serde_json::Value) {
    let entries = common::history_entries(&root.join("history"));
    assert_eq!(entries.len(), 1, "{entries:?}");
    let record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(entries[0].join("task.json")).unwrap())
            .unwrap();
    let id = record["task"]["id"].as_str().unwrap().to_string();
    let text = run(root, &["history", "info", &id]);
    let json = run(root, &["history", "info", &id, "--output=json"]);
    (
        String::from_utf8_lossy(&text.stdout).into_owned(),
        serde_json::from_slice(&json.stdout).unwrap(),
    )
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
    for key in ["once", "round_trip", "read", "read_whole"] {
        assert_eq!(r[key], true, "{key}: {r}");
    }
    assert_eq!(
        (r["host_cores"].as_u64(), r["read_host_cores"].is_null()),
        (
            Some(std::thread::available_parallelism().unwrap().get() as u64),
            true
        ),
        "a build the CLI ran has its host's cores; a profile read has none unless the caller passes them"
    );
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

#[test]
fn build_and_test_hand_each_hook_the_summary_and_keep_it() {
    for task in ["build", "test"] {
        let dir = hooked();
        let root = dir.path();
        run(root, &[task, "//..."]);
        let seen: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(root.join("report.json")).unwrap())
                .unwrap();
        assert_eq!(
            seen,
            serde_json::json!([{"task": task, "phase": task, "version": FIXTURE_VERSION, "links": 10}]),
            "{task}"
        );
        let (text, json) = history_info(root);
        assert!(
            text.contains("          profile: critical path "),
            "{task}: no profile line in:\n{text}"
        );
        let profile = &json["bazel"][0]["profile"];
        assert_eq!(profile["bazel_version"], FIXTURE_VERSION, "{task}: {json}");
        assert_eq!(profile["has_labels"], true, "{task}");
        let argv = std::fs::read_to_string(root.join("argv.log")).unwrap();
        assert!(
            argv.contains("--experimental_profile_include_target_label"),
            "{task}: the label flag is added:\n{argv}"
        );
    }
}

#[test]
fn a_label_flag_the_user_set_either_way_is_theirs() {
    for given in [
        "--noexperimental_profile_include_target_label",
        "--experimental_profile_include_target_label",
    ] {
        let dir = hooked();
        let root = dir.path();
        run(root, &["build", "//...", &format!("--bazel-flag={given}")]);
        let argv = std::fs::read_to_string(root.join("argv.log")).unwrap();
        let build = argv
            .lines()
            .find(|l| l.split_whitespace().any(|w| w == "build"))
            .unwrap_or_else(|| panic!("no build in:\n{argv}"));
        assert_eq!(
            build.matches("profile_include_target_label").count(),
            1,
            "{given}: only the user's own:\n{build}"
        );
    }
}

#[test]
fn turned_off_the_feature_adds_no_flag_and_keeps_no_summary() {
    let dir = workspace();
    let root = dir.path();
    run(root, &["build", "//...", "--profile-insights=false"]);
    let argv = std::fs::read_to_string(root.join("argv.log")).unwrap();
    assert!(!argv.contains("profile_include_target_label"), "{argv}");
    let (text, json) = history_info(root);
    assert!(!text.contains("profile:"), "{text}");
    assert!(json["bazel"][0].get("profile").is_none(), "{json}");
    let id = json["task"]["id"].as_str().unwrap();
    let compared = run(root, &["history", "info", id, "--compare"]);
    assert!(
        String::from_utf8_lossy(&compared.stdout)
            .contains("          not compared: this build kept no profile"),
        "{}",
        String::from_utf8_lossy(&compared.stdout)
    );

    // The next run, with the feature, has only that earlier one to compare
    // with, and says why it does not.
    run(root, &["build", "//..."]);
    let newest = common::history_entries(&root.join("history"))
        .iter()
        .map(|d| {
            let record: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(d.join("task.json")).unwrap())
                    .unwrap();
            record["task"]["id"].as_str().unwrap().to_owned()
        })
        .find(|i| i != id)
        .unwrap();
    let compared = run(root, &["history", "info", &newest, "--compare"]);
    assert!(
        String::from_utf8_lossy(&compared.stdout).contains(&format!(
            "          not compared with {}, the newest earlier run with them: its build of the same command and patterns kept no profile",
            &id[..8]
        )),
        "{}",
        String::from_utf8_lossy(&compared.stdout)
    );
    let json = run(
        root,
        &["history", "info", &newest, "--compare", "--output=json"],
    );
    let json: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(
        json["bazel"][0]["compare"],
        serde_json::json!({"not_compared": "no_profile", "run": id})
    );
}

#[test]
fn the_recap_follows_the_counts_in_full_and_emoji_only() {
    for (preset, shown) in [
        ("full", true),
        ("emoji", true),
        ("compact", false),
        ("agent", false),
        ("answer", false),
        ("bare", false),
    ] {
        let dir = workspace();
        let root = dir.path();
        let out = run(
            root,
            &[
                "build",
                "//...",
                &format!("--console:template-preset={preset}"),
                "--bazel-flag=--jobs=4",
            ],
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        let lines: Vec<&str> = stderr.lines().collect();
        let recap = lines.iter().position(|l| {
            *l == "INFO: Critical path 3.9s of 11.0s (36%) · 2.5 of 4 jobs busy · sandbox overhead 1% of process time"
        });
        assert_eq!(recap.is_some(), shown, "{preset}:\n{stderr}");
        if let Some(at) = recap {
            assert!(
                at > 0 && lines[at - 1].starts_with("0 built, 0 failed"),
                "{preset}: the recap follows the counts:\n{stderr}"
            );
        }
    }
}

/// Appends each `annotate` body to `$AGENT_LOG`, separated by a marker line.
const FAKE_AGENT: &str = r#"#!/bin/sh
if [ "$1" = "annotate" ]; then
  cat >> "$AGENT_LOG"
  echo "--- end annotate ---" >> "$AGENT_LOG"
fi
exit 0
"#;

#[test]
fn the_buildkite_annotation_carries_the_profile_section() {
    use std::os::unix::fs::PermissionsExt;
    let dir = workspace();
    let root = dir.path();
    let bin = root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let agent = bin.join("buildkite-agent");
    std::fs::write(&agent, FAKE_AGENT).unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
    let log = root.join("annotate.log");
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = aspect(root, &["build", "//...", "--bazel-flag=--jobs=4"])
        .env("PATH", path)
        .env("AGENT_LOG", &log)
        .env("BUILDKITE", "true")
        .env("DO_NOT_TRACK", "1")
        .output()
        .expect("running aspect");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let bodies = std::fs::read_to_string(&log).unwrap_or_default();
    let last = bodies
        .split("--- end annotate ---\n")
        .filter(|b| !b.is_empty())
        .last()
        .unwrap_or_else(|| panic!("no annotation:\n{stderr}"));
    for want in [
        "<details><summary>⏱ Critical path 3.9s of 11.0s · 2.5 of 4 jobs busy</summary>",
        "| 3 | FakeLink | `//:link_0` | 395ms |",
        "Phases: launch 703ms · init 1.7s",
    ] {
        assert!(last.contains(want), "{want:?} not in:\n{last}");
    }
}

#[test]
fn the_profile_becomes_spans_and_metrics_unless_turned_off() {
    for (policy, on) in [("auto", true), ("off", false)] {
        let dir = workspace();
        let root = dir.path();
        // The OTLP endpoint takes nothing; the console exporters show what
        // went to every exporter.
        let out = aspect(
            root,
            &[
                "build",
                "//...",
                "--bazel-flag=--jobs=4",
                &format!("--telemetry:profile={policy}"),
            ],
        )
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:9")
        .env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf")
        .env("OTEL_TRACES_EXPORTER", "otlp,console")
        .env("OTEL_METRICS_EXPORTER", "otlp,console")
        .output()
        .expect("running aspect");
        let exported = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{policy}: {exported}");
        let steps = exported
            .lines()
            .filter(|l| l.starts_with("span step "))
            .count();
        let shown = [
            exported.contains("span critical_path "),
            exported.contains(
                "metric bazel.critical_path.duration count=1 sum=3.961 command=build success=true",
            ),
            exported.contains("metric bazel.jobs.utilization count=1 sum=0.628 command=build"),
            exported.lines().any(|l| {
                l.starts_with("metric bazel.action.time 19.155 ")
                    && l.contains("category=local")
                    && l.contains("command=build")
            }),
        ];
        assert_eq!(shown, [on; 4], "{policy}: {exported}");
        assert_eq!(steps, if on { 12 } else { 0 }, "{policy}: {exported}");
        if on {
            assert!(
                exported.contains(
                    "span step 395.0ms description=FakeLink //:link_0 label=//:link_0 mnemonic=FakeLink"
                ),
                "{exported}"
            );
        }
    }
}

/// The same build from Bazel 8.9.0, 1157 ms slower in all than [`FIXTURE`].
const OLDER_FIXTURE: &[u8] =
    include_bytes!("../../bazel/src/profile/testdata/bazel_8_9_labels.profile.gz");

#[test]
fn a_build_is_compared_with_the_last_run_of_its_command() {
    let dir = workspace();
    let root = dir.path();
    let recap = |args: &[&str]| -> Vec<String> {
        let out = run(root, args);
        String::from_utf8_lossy(&out.stderr)
            .lines()
            .filter(|l| {
                l.starts_with("INFO: ") && (l.contains(" than ") || l.contains("As fast as"))
            })
            .map(str::to_owned)
            .collect()
    };
    std::fs::write(root.join("fixture.profile.gz"), OLDER_FIXTURE).unwrap();
    assert_eq!(
        recap(&["build", "//..."]),
        Vec::<String>::new(),
        "nothing to compare with yet"
    );
    std::fs::write(root.join("fixture.profile.gz"), FIXTURE).unwrap();
    assert_eq!(
        recap(&["build", "//pkg/..."]),
        Vec::<String>::new(),
        "other patterns"
    );

    let entries = common::history_entries(&root.join("history"));
    let id = |dir: &Path| -> String {
        let record: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("task.json")).unwrap()).unwrap();
        record["task"]["id"].as_str().unwrap().to_owned()
    };
    let first = entries.iter().map(|d| id(d)).find(|i| {
        let out = run(root, &["history", "info", i, "--output=json"]);
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        json["bazel"][0]["patterns"] == serde_json::json!(["//..."])
    });
    let first = first.unwrap();
    let short = &first[..8];
    let lines = recap(&["build", "//..."]);
    assert_eq!(
        lines,
        [format!("INFO: 1.1s faster than run {short} (same command)")],
    );

    let newest = common::history_entries(&root.join("history"))
        .iter()
        .map(|d| id(d))
        .find(|i| {
            *i != first && {
                let out = run(root, &["history", "info", i, "--output=json"]);
                let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
                json["bazel"][0]["patterns"] == serde_json::json!(["//..."])
            }
        })
        .unwrap();
    for compare in ["--compare", &format!("--compare={first}")] {
        let text = run(root, &["history", "info", &newest, compare]);
        let text = String::from_utf8_lossy(&text.stdout);
        assert!(
            text.contains(&format!(
                "          compared: 1.1s faster than run {short} (same command, its build 1)"
            )),
            "{compare}: {text}"
        );
        let json = run(
            root,
            &["history", "info", &newest, compare, "--output=json"],
        );
        let json: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
        let delta = &json["bazel"][0]["compare"];
        assert_eq!(delta["baseline_id"], first.as_str(), "{compare}: {json}");
        assert_eq!(delta["wall_ms"], -1157, "{compare}: {delta}");
    }
    let own = aspect(
        root,
        &["history", "info", &newest, &format!("--compare={newest}")],
    )
    .output()
    .unwrap();
    let said = String::from_utf8_lossy(&own.stderr);
    assert_eq!(own.status.code(), Some(1), "{said}");
    assert!(
        said.contains("a run is never compared with itself"),
        "{said}"
    );
    // A build that failed is not compared, and a run named whose build
    // failed says so.
    std::fs::write(root.join("fixture.profile.gz"), FIXTURE).unwrap();
    let failed = aspect(
        root,
        &["build", "//...", "--bazel-flag=--scenario=nonzero_exit"],
    )
    .output()
    .unwrap();
    assert_eq!(failed.status.code(), Some(2));
    let failed = common::history_entries(&root.join("history"))
        .iter()
        .map(|d| id(d))
        .find(|i| {
            let out = run(root, &["history", "info", i, "--output=json"]);
            let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            json["bazel"][0]["exit_code"] == 2
        })
        .unwrap();
    let text = run(root, &["history", "info", &failed, "--compare"]);
    assert!(
        String::from_utf8_lossy(&text.stdout)
            .contains("          not compared: this build did not pass"),
        "{}",
        String::from_utf8_lossy(&text.stdout)
    );
    let text = run(
        root,
        &["history", "info", &newest, &format!("--compare={failed}")],
    );
    assert!(
        String::from_utf8_lossy(&text.stdout).contains(&format!(
            "          not compared with {failed}: its build of the same command and patterns did not pass"
        )),
        "{}",
        String::from_utf8_lossy(&text.stdout)
    );
    let json = run(
        root,
        &[
            "history",
            "info",
            &newest,
            &format!("--compare={failed}"),
            "--output=json",
        ],
    );
    let json: serde_json::Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(
        json["bazel"][0]["compare"],
        serde_json::json!({"not_compared": "not_passed", "run": failed.as_str()})
    );
    let text = run(root, &["history", "info", &first, "--compare"]);
    assert!(
        String::from_utf8_lossy(&text.stdout).contains(
            "          not compared: no earlier run of this task, command and patterns in this Bazel workspace passed (among its newest 50 that passed)"
        ),
        "{}",
        String::from_utf8_lossy(&text.stdout)
    );
}

/// A task of another group (`aspect fixture build`) that builds the same
/// patterns, for the recap to leave alone.
const GROUP_TASK: &str = r#"
def _impl(ctx):
    rc = ctx.bazel.parse_rc(startup_flags = ["--ignore_all_rc_files"], flags = [])
    build = ctx.bazel.build("//...", rc = rc, build_events = True, profile = True, flags = ["--jobs=4"], stderr = None)
    if not build.wait().success:
        return 1
    build.profile()
    return 0

fixture_build = task(kind = "build", group = ["fixture"], summary = "x", implementation = _impl)
"#;

/// The recap compares a build only with a run of the same task as typed,
/// never of another group's task of the same kind, nor one in another Bazel
/// workspace the history files with it (a sub-workspace's), and only a
/// build that exited 0.
#[test]
fn a_build_is_compared_only_with_its_own_task_and_only_when_it_passed() {
    let dir = workspace();
    let root = dir.path();
    std::fs::write(root.join(".aspect/group_task.axl"), GROUP_TASK).unwrap();
    let e2e = root.join("e2e");
    std::fs::create_dir(&e2e).unwrap();
    std::fs::write(e2e.join("MODULE.bazel"), "").unwrap();
    let compared_in = |cwd: &Path, args: &[&str]| -> Vec<String> {
        let out = aspect(root, args)
            .current_dir(cwd)
            .output()
            .expect("running aspect");
        String::from_utf8_lossy(&out.stderr)
            .lines()
            .filter(|l| {
                l.starts_with("INFO: ") && (l.contains(" than ") || l.contains("As fast as"))
            })
            .map(str::to_owned)
            .collect()
    };
    let compared = |args: &[&str]| compared_in(root, args);
    run(root, &["fixture", "build"]);
    assert_eq!(
        compared(&["build", "//..."]),
        Vec::<String>::new(),
        "another group's task"
    );
    assert_eq!(
        compared(&["build", "//...", "--bazel-flag=--scenario=nonzero_exit"]),
        Vec::<String>::new(),
        "a build that failed"
    );
    assert_eq!(
        compared(&["build", "//..."]).len(),
        1,
        "the passing run before"
    );
    assert_eq!(
        compared_in(&e2e, &["build", "//..."]),
        Vec::<String>::new(),
        "a sub-workspace's"
    );
    assert_eq!(
        compared_in(&e2e, &["build", "//..."]).len(),
        1,
        "its own run before"
    );
}

/// A value the build's flags hide (a `--remote_header`'s) that shows up in
/// its profile is in neither the task's record nor what the hooks see, not
/// even in part where a long description is cut through it.
#[test]
fn a_flag_hidden_secret_never_reaches_the_record() {
    let dir = workspace();
    std::fs::write(
        dir.path().join(".aspect/config.axl"),
        r#"
load("@aspect//traits.axl", "BazelTrait")

def config(ctx: ConfigContext):
    def _on_profile(task_ctx, s):
        ctx.std.fs.create(ctx.std.env.var("HOOK_REPORT")).write(json.encode(s.to_dict()))

    ctx.traits[BazelTrait].profile_summary.append(_on_profile)
"#,
    )
    .unwrap();
    let root = dir.path();
    let json = Command::new("gunzip")
        .arg("-c")
        .arg(root.join("fixture.profile.gz"))
        .output()
        .expect("gunzip");
    let json = String::from_utf8(json.stdout)
        .unwrap()
        .replace("//:link_0", "//:otHdr7654321")
        // A description the summary cuts through the secret at 512 characters.
        .replace("//:link_1", &format!("//:{}otHdr7654321", "a".repeat(494)));
    std::fs::write(root.join("fixture.profile.gz"), json).unwrap();
    run(
        root,
        &[
            "build",
            "//...",
            "--bazel-flag=--remote_header=x-api-key=otHdr7654321",
        ],
    );
    let entries = common::history_entries(&root.join("history"));
    let record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(entries[0].join("task.json")).unwrap())
            .unwrap();
    let profile = record["bazel"][0]["profile"].to_string();
    assert!(profile.contains("//:<REDACTED>"), "{profile}");
    assert!(!profile.contains("otHdr7"), "{profile}");
    let hooked = std::fs::read_to_string(root.join("report.json")).unwrap();
    assert!(hooked.contains("//:<REDACTED>"), "{hooked}");
    assert!(!hooked.contains("otHdr7"), "the hooks' summary: {hooked}");
}

/// Two runs at one commit: the console names the earlier by its run, as
/// the running record has its git details before it ends.
#[test]
fn a_baseline_on_this_runs_commit_is_named_by_its_run() {
    let dir = workspace();
    let root = dir.path();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q", "-b", "main"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "x",
    ]);
    let lines = |out: std::process::Output| -> Vec<String> {
        String::from_utf8_lossy(&out.stderr)
            .lines()
            .filter(|l| {
                l.starts_with("INFO: ") && (l.contains(" than ") || l.contains("As fast as"))
            })
            .map(str::to_owned)
            .collect()
    };
    assert_eq!(lines(run(root, &["build", "//..."])), Vec::<String>::new());
    let first = common::history_entries(&root.join("history"));
    let record: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(first[0].join("task.json")).unwrap())
            .unwrap();
    assert!(
        record["git"]["commit"].is_string(),
        "the run is in a checkout: {record}"
    );
    let short = &record["task"]["id"].as_str().unwrap()[..8];
    assert_eq!(
        lines(run(root, &["build", "//..."])),
        [format!("INFO: As fast as run {short} (same command, main)")]
    );
}

/// A `config.axl` opening the `unusual-phase` rule's size gates, so the
/// small fixture's launch and init phases fire it.
const OPEN_GATE_CONFIG: &str = r#"
load("@aspect//tips.axl", "TipsTrait")

def config(ctx: ConfigContext):
    ctx.traits[TipsTrait].thresholds["unusual-phase"] = {"min_wall_ms": 0, "min_phase_ms": 0}
"#;

#[test]
fn a_profile_tip_follows_the_recap_unless_silenced() {
    const HEAD: &str =
        "TIP[unusual-phase] suggestion: The launch phase took 703ms of the build's 11.0s";
    const BODY: &str = "  A slow launch most often means Bazel started a new server, without the caches of the last one: give every command, script and IDE the same startup flags, so they share one.";
    let build = [
        "build",
        "//...",
        "--console:template-preset=full",
        "--bazel-flag=--jobs=4",
    ];

    let dir = workspace();
    let out = run(dir.path(), &build);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("TIP[unusual-phase]"),
        "quiet on a small build:\n{stderr}"
    );

    std::fs::write(dir.path().join(".aspect/config.axl"), OPEN_GATE_CONFIG).unwrap();
    let out = run(dir.path(), &build);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let lines: Vec<&str> = stderr.lines().collect();
    let recap = lines
        .iter()
        .position(|l| l.starts_with("INFO: Critical path 3.9s of 11.0s"));
    let tip = lines.iter().position(|l| *l == HEAD);
    assert!(
        matches!((recap, tip), (Some(r), Some(t)) if t > r && lines[t + 1] == BODY),
        "the tip, after the recap:\n{stderr}"
    );

    let mut silenced = build.to_vec();
    silenced.push("--tips:silence=unusual-phase");
    let out = run(dir.path(), &silenced);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("INFO: Critical path 3.9s of 11.0s"),
        "the recap stays:\n{stderr}"
    );
    assert!(!stderr.contains("unusual-phase"), "silenced:\n{stderr}");
}

/// A `config.axl` opening the `slow-repository-fetch` rule's size gate, so
/// the small fixture's download fires it where the rule runs: on CI.
const CI_RULE_CONFIG: &str = r#"
load("@aspect//tips.axl", "TipsTrait")

def config(ctx: ConfigContext):
    ctx.traits[TipsTrait].thresholds["slow-repository-fetch"] = {"min_download_ms": 0}
"#;

#[test]
fn a_ci_only_profile_tip_fires_on_ci_alone() {
    const HEAD: &str =
        "TIP[slow-repository-fetch] suggestion: Downloading external repositories took 437ms";
    let build = [
        "build",
        "//...",
        "--console:template-preset=full",
        "--bazel-flag=--jobs=4",
    ];
    let dir = workspace();
    std::fs::write(dir.path().join(".aspect/config.axl"), CI_RULE_CONFIG).unwrap();

    let out = run(dir.path(), &build);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("TIP[slow-repository-fetch]"),
        "off CI: quiet:\n{stderr}"
    );

    let out = aspect(dir.path(), &build)
        .env("CI", "true")
        .output()
        .expect("running aspect");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "on CI:\n{stderr}");
    assert!(
        stderr.lines().any(|l| l == HEAD),
        "on CI: the tip:\n{stderr}"
    );
}

/// A `config.axl` with a profile tip rule whose check returns `count`,
/// which the template's own `count` hides, for each of two attempts: basil
/// evicts the cache once, so the build retries.
const HIDING_RULE_CONFIG: &str = r#"
load("@aspect//tips.axl", "TipsTrait", "on_profile", "tip_rule")
load("@aspect//traits.axl", "BazelTrait")

def config(ctx: ConfigContext):
    ctx.traits[BazelTrait].extra_flags.append("--scenario=cache_evicted_once")
    ctx.traits[TipsTrait].rules.append(tip_rule(
        id = "hiding",
        when = on_profile(lambda _ctx, _summary, _build, _t: {"count": 7, "what": "it"}, failed_builds = True),
        severity = "note",
        title = "{{ what }}",
        body = "",
    ))
"#;

#[test]
fn a_check_key_the_template_hides_is_a_warning_once_per_task() {
    let dir = workspace();
    std::fs::write(dir.path().join(".aspect/config.axl"), HIDING_RULE_CONFIG).unwrap();
    let out = aspect(dir.path(), &["build", "//...", "--bazel-flag=--jobs=4"])
        .env("BASIL_EVICTED_ONCE", dir.path().join("evicted"))
        .output()
        .expect("running aspect");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "the retry passes:\n{stderr}");
    assert!(dir.path().join("evicted").exists(), "two attempts");
    let warning = "tip rule \"hiding\": its check returns count, which the template's own variable of that name hides; rename it";
    assert_eq!(
        stderr.matches(warning).count(),
        1,
        "the warning, once for both attempts:\n{stderr}"
    );
    assert!(
        stderr.contains("TIP[hiding]"),
        "the tip still shows:\n{stderr}"
    );
}
