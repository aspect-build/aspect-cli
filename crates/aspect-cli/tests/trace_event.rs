//! `trace.event` is an OpenTelemetry log-based event: an exporter of `logs`
//! receives it, with its level and its `fields` as structured data, and a
//! file exporter of only `traces` writes nothing and is warned about.
//!
//! Spawns the real CLI in a scratch workspace whose `config.axl` registers two
//! JSONL file exporters, one per signal, and whose task emits one event.

mod common;

use common::base_env;

const TASK: &str = r#"
def _impl(ctx: TaskContext) -> int:
    trace.event(
        "probe.finished",
        message = "probe ran",
        level = "warn",
        category = "probe",
        fields = {
            "service": "api",
            "retries": 2,
            "jobs": [{"name": "lint", "ok": True}],
            "skipped": None,
        },
    )
    return 0

probe = task(summary = "Emit one trace.event.", implementation = _impl)
"#;

/// The JSONL records a file exporter wrote, parsed.
fn records(path: &std::path::Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).expect("a JSON line"))
        .collect()
}

#[test]
fn an_event_reaches_exporters_of_logs_with_structured_fields() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    let logs = root.join("logs.jsonl");
    let traces = root.join("traces.jsonl");
    std::fs::write(root.join("MODULE.aspect"), "").expect("MODULE.aspect");
    std::fs::create_dir(root.join(".aspect")).expect(".aspect");
    std::fs::write(root.join(".aspect").join("probe.axl"), TASK).expect("probe.axl");
    std::fs::write(
        root.join(".aspect").join("config.axl"),
        format!(
            r#"def config(ctx: ConfigContext):
    ctx.telemetry.exporters.add(file = "{logs}", format = "jsonl", signals = ["logs"])
    ctx.telemetry.exporters.add(file = "{traces}", format = "jsonl", signals = ["traces"])
"#,
            logs = logs.display(),
            traces = traces.display(),
        ),
    )
    .expect("config.axl");

    let output = common::aspect_command()
        .arg("probe")
        .current_dir(root)
        .env_clear()
        .envs(base_env())
        .env("ASPECT_CLI_CACHE", root.join("cache"))
        .env("ASPECT_HISTORY_DIR", root.join("history"))
        .env("HOME", root.join("home"))
        .env("DO_NOT_TRACK", "1")
        .output()
        .expect("running the CLI");
    assert!(output.status.success(), "aspect probe failed: {output:?}");

    let events: Vec<serde_json::Value> = records(&logs)
        .into_iter()
        .filter(|r| r["kind"] == "event" && r["name"] == "probe.finished")
        .collect();
    assert_eq!(events.len(), 1, "one probe event: {:?}", records(&logs));
    let event = &events[0];
    assert_eq!(event["level"], "WARN");
    assert_eq!(event["description"], "probe ran");
    assert_eq!(event["category"], "probe");
    assert_eq!(event["fields"]["service"], "api");
    assert_eq!(event["fields"]["retries"], 2);
    assert_eq!(event["fields"]["jobs"][0]["name"], "lint");
    assert_eq!(event["fields"]["jobs"][0]["ok"], true);
    assert!(event["fields"]["skipped"].is_null());

    assert!(
        records(&traces).is_empty(),
        "nothing for a file exporter of traces: {:?}",
        records(&traces)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!(
            "the file exporter for {} writes nothing",
            traces.display()
        )),
        "a warning about the exporter of traces: {stderr}"
    );
}
