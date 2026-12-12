//! A build's profile summary → OpenTelemetry: a `critical_path` span with a
//! child per step, and the profile metrics.
//!
//! | Instrument | Type | Unit | Attributes |
//! |---|---|---|---|
//! | `bazel.critical_path.duration` | histogram | `s` | `command`, `success` |
//! | `bazel.profile.phase.duration` | histogram | `s` | `command`, `phase` |
//! | `bazel.gc.pause.duration` | histogram | `s` | `command`, `kind` (`major`, `minor`) |
//! | `bazel.action.time` | counter | `s` | `command`, `category` |
//! | `bazel.jobs.utilization` | histogram | `1` | `command` |
//!
//! No metric attribute carries a target label, so the number of series stays
//! bounded however large the build. `bazel.action.time` adds up thread time
//! per category, so it can pass the build's wall time; its categories are
//! [`ACTION_TIME`]'s. A GC pause is the build's total of that kind. Each
//! build is one point of each histogram, so the builds of one task all
//! count.
//!
//! The spans carry labels, as the build event stream's do, scrubbed of the
//! run's secrets as those are. The summary is read once the client exits,
//! after the build's span has ended, so a [`Recorder`] made while the
//! build's span is current keeps its context: the `critical_path` span is
//! that span's child. Times are placed by the profile's own clock
//! (`Summary::start_epoch_ms`), else from when the recorder was made, at the
//! client's spawn. `critical_path` reaches from its first step's start to
//! its last step's end, the waits between steps included; its `ms` is the
//! critical path's length, its steps' added up. Each step is a `step` span
//! carrying `label`, `mnemonic`, `description` and its breakdown's non-zero
//! `*_ms`.

use std::time::{Duration, SystemTime};

use opentelemetry::{
    Context, KeyValue, global,
    metrics::{Counter, Histogram, Meter},
    trace::{Span as _, TraceContextExt as _, Tracer},
};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

use super::summary::{Breakdown, Step, Summary};

/// Instrumentation scope of the profile's spans and metrics.
const TELEMETRY_SCOPE: &str = "aspect-cli.profile";

/// Bucket boundaries in seconds for the duration histograms, from a no-op
/// build's critical path to a long CI build's.
const DURATION_BOUNDARIES: &[f64] = &[
    0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1200.0, 3600.0,
];

/// Bucket boundaries for `bazel.jobs.utilization`, a share of the capacity.
const UTILIZATION_BOUNDARIES: &[f64] = &[0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9, 1.0];

/// Reads one category's thread time from a summary's `time`.
type Category = fn(&super::summary::ActionTime) -> u64;

/// `bazel.action.time`'s categories.
const ACTION_TIME: &[(&str, Category)] = &[
    ("local", |t| t.local_ms),
    ("remote_execute", |t| t.remote_execute_ms),
    ("cache_check", |t| t.cache_check_ms),
    ("download", |t| t.download_ms),
    ("upload", |t| t.upload_ms),
    ("queue", |t| t.queue_ms),
    ("sandbox_setup", |t| t.sandbox_setup_ms),
    ("resource_wait", |t| t.resource_wait_ms),
];

/// Bazel's phase markers by the short names `phase` takes; another is
/// named as Bazel wrote it.
fn phase_name(name: &str) -> &str {
    match name {
        "Launch Blaze" => "launch",
        "Initialize command" => "init",
        "Evaluate target patterns" => "target patterns",
        "Load and analyze dependencies" => "analyze",
        "Load, analyze dependencies and build artifacts" => "analyze + build",
        "Prepare for build" => "prepare",
        "Build artifacts" => "build",
        "Complete build" => "finish",
        other => other,
    }
}

fn seconds(ms: u64) -> f64 {
    ms as f64 / 1000.0
}

pub(crate) struct ProfileInstruments {
    critical_path: Histogram<f64>,
    phase: Histogram<f64>,
    gc: Histogram<f64>,
    action_time: Counter<f64>,
    utilization: Histogram<f64>,
}

impl ProfileInstruments {
    pub(crate) fn new(meter: &Meter) -> Self {
        let histogram = |name: &'static str, description: &'static str| {
            meter
                .f64_histogram(name)
                .with_unit("s")
                .with_description(description)
                .with_boundaries(DURATION_BOUNDARIES.to_vec())
                .build()
        };
        Self {
            critical_path: histogram(
                "bazel.critical_path.duration",
                "A build's critical path, by command and outcome",
            ),
            phase: histogram("bazel.profile.phase.duration", "A build's phases"),
            gc: histogram(
                "bazel.gc.pause.duration",
                "The time garbage collection stopped Bazel in a build, by kind",
            ),
            action_time: meter
                .f64_counter("bazel.action.time")
                .with_unit("s")
                .with_description("Thread time inside actions, by category")
                .build(),
            utilization: meter
                .f64_histogram("bazel.jobs.utilization")
                .with_unit("1")
                .with_boundaries(UTILIZATION_BOUNDARIES.to_vec())
                .with_description(
                    "The jobs busy on average over a build's execution, against its capacity",
                )
                .build(),
        }
    }

    /// Record `summary`'s metrics, for a build of `command` that ended as
    /// `success` says.
    pub(crate) fn record(&self, summary: &Summary, command: &str, success: bool) {
        let command = KeyValue::new("command", command.to_owned());
        if let Some(cp) = &summary.critical_path {
            self.critical_path.record(
                seconds(cp.ms),
                &[command.clone(), KeyValue::new("success", success)],
            );
        }
        for phase in &summary.phases {
            if let Some(ms) = phase.ms {
                self.phase.record(
                    seconds(ms),
                    &[
                        command.clone(),
                        KeyValue::new("phase", phase_name(&phase.name).to_owned()),
                    ],
                );
            }
        }
        if let Some(gc) = &summary.gc {
            for (kind, count, ms) in [
                ("major", gc.major_count, gc.major_ms),
                ("minor", gc.minor_count, gc.minor_ms),
            ] {
                if count > 0 {
                    self.gc
                        .record(seconds(ms), &[command.clone(), KeyValue::new("kind", kind)]);
                }
            }
        }
        if let Some(time) = &summary.time {
            for (category, read) in ACTION_TIME {
                let ms = read(time);
                if ms > 0 {
                    self.action_time.add(
                        seconds(ms),
                        &[command.clone(), KeyValue::new("category", *category)],
                    );
                }
            }
        }
        if let Some(p) = &summary.parallelism {
            self.utilization.record(p.utilization, &[command]);
        }
    }
}

/// Where a build's profile telemetry goes: made while the build's span is
/// current, at the client's spawn, and given the summary once it is read.
#[derive(Debug)]
pub struct Recorder {
    parent: Context,
    spawned: SystemTime,
    command: String,
    secrets: Vec<String>,
}

impl Recorder {
    /// A recorder of the build of `command` whose span is current, its
    /// client spawned now; what it exports is scrubbed of `secrets`, the
    /// run's.
    pub fn new(command: &str, secrets: Vec<String>) -> Self {
        Self {
            parent: tracing::Span::current().context(),
            spawned: SystemTime::now(),
            command: command.to_owned(),
            secrets,
        }
    }

    /// Export `summary`, scrubbed of the run's secrets: its metrics, and its
    /// critical path as spans, for a build that ended as `success` says.
    /// Nothing when it does not read back once scrubbed.
    pub fn record(&self, summary: &Summary, success: bool) {
        self.record_to(
            summary,
            success,
            &global::meter(TELEMETRY_SCOPE),
            &global::tracer(TELEMETRY_SCOPE),
        );
    }

    fn record_to<T: Tracer>(&self, summary: &Summary, success: bool, meter: &Meter, tracer: &T)
    where
        T::Span: Send + Sync + 'static,
    {
        let Some(summary) = scrubbed(summary, &self.secrets) else {
            return;
        };
        ProfileInstruments::new(meter).record(&summary, &self.command, success);
        let origin = summary
            .start_epoch_ms
            .and_then(|ms| u64::try_from(ms).ok())
            .map_or(self.spawned, |ms| {
                SystemTime::UNIX_EPOCH + Duration::from_millis(ms)
            });
        export_critical_path(&summary, tracer, &self.parent, origin);
    }
}

/// `summary` with each of `secrets` replaced in every string it holds
/// (`crate::bes::redact::redact_bytes`, as the build event stream's spans
/// are scrubbed); None when it does not read back so.
fn scrubbed(summary: &Summary, secrets: &[String]) -> Option<Summary> {
    fn walk(v: &mut serde_json::Value, secrets: &[String]) {
        match v {
            serde_json::Value::String(s) => {
                if let Some(out) = crate::bes::redact::redact_bytes(s.as_bytes(), secrets) {
                    *s = String::from_utf8_lossy(&out).into_owned();
                }
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(|v| walk(v, secrets)),
            serde_json::Value::Object(map) => map.values_mut().for_each(|v| walk(v, secrets)),
            _ => {}
        }
    }
    if secrets.iter().all(String::is_empty) {
        return Some(summary.clone());
    }
    let mut json = serde_json::to_value(summary).ok()?;
    walk(&mut json, secrets);
    serde_json::from_value(json).ok()
}

/// When a summary's `start_ms` falls, counted from `origin`.
fn at(origin: SystemTime, ms: i64) -> SystemTime {
    if ms >= 0 {
        origin + Duration::from_millis(ms as u64)
    } else {
        origin - Duration::from_millis(ms.unsigned_abs())
    }
}

fn breakdown_attributes(b: &Breakdown) -> impl Iterator<Item = KeyValue> {
    [
        ("queue_ms", b.queue_ms),
        ("cache_check_ms", b.cache_check_ms),
        ("download_ms", b.download_ms),
        ("upload_ms", b.upload_ms),
        ("remote_execute_ms", b.remote_execute_ms),
        ("local_ms", b.local_ms),
        ("sandbox_ms", b.sandbox_ms),
    ]
    .into_iter()
    .filter(|(_, ms)| *ms > 0)
    .map(|(key, ms)| KeyValue::new(key, i64::from(ms)))
}

fn step_attributes(step: &Step) -> Vec<KeyValue> {
    let mut attributes = vec![KeyValue::new("description", step.description.clone())];
    if let Some(label) = &step.label {
        attributes.push(KeyValue::new("label", label.clone()));
    }
    if let Some(mnemonic) = &step.mnemonic {
        attributes.push(KeyValue::new("mnemonic", mnemonic.clone()));
    }
    attributes.extend(step.breakdown.iter().flat_map(breakdown_attributes));
    attributes
}

/// The `critical_path` span under `parent`, from its first step's start to
/// its last step's end, with a `step` span per step it kept (at most
/// [`super::summary::MAX_STEPS`]); none without a critical path.
fn export_critical_path<T: Tracer>(
    summary: &Summary,
    tracer: &T,
    parent: &Context,
    origin: SystemTime,
) where
    T::Span: Send + Sync + 'static,
{
    let Some(cp) = &summary.critical_path else {
        return;
    };
    let start = cp.steps.iter().map(|s| s.start_ms).min().unwrap_or(0);
    let end = cp
        .steps
        .iter()
        .map(|s| s.start_ms + s.ms as i64)
        .max()
        .unwrap_or(start + cp.ms as i64);
    let mut attributes = vec![
        KeyValue::new("ms", cp.ms as i64),
        KeyValue::new("steps", (cp.steps.len() as u64 + cp.steps_omitted) as i64),
    ];
    if let Some(share) = cp.share_of_execution {
        attributes.push(KeyValue::new("share_of_execution", share));
    }
    let span = tracer
        .span_builder("critical_path")
        .with_start_time(at(origin, start))
        .with_attributes(attributes)
        .start_with_context(tracer, parent);
    let path = parent.with_span(span);
    for step in &cp.steps {
        let begun = at(origin, step.start_ms);
        let mut s = tracer
            .span_builder("step")
            .with_start_time(begun)
            .with_attributes(step_attributes(step))
            .start_with_context(tracer, &path);
        s.end_with_timestamp(begun + Duration::from_millis(step.ms));
    }
    path.span()
        .end_with_timestamp(at(origin, end).max(at(origin, start)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::otel::test_support::{point, recorded};
    use crate::profile::summary::{CriticalPath, Gc, Parallelism, Phase};
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};

    /// A real summary: Bazel 9.3.3 building the fixture workspace.
    fn fixture() -> Summary {
        serde_json::from_str(include_str!("testdata/bazel_9_3_labels.summary.json")).unwrap()
    }

    #[test]
    fn a_summary_records_each_metric_without_a_label() {
        let mut summary = fixture();
        summary.gc = Some(Gc {
            major_count: 1,
            major_ms: 300,
            minor_count: 7,
            minor_ms: 20,
            major_share: None,
        });
        let points = recorded(|meter| {
            ProfileInstruments::new(meter).record(&summary, "build", true);
        });
        let named =
            |name: &str| -> Vec<_> { points.iter().filter(|p| p.0 == name).cloned().collect() };
        assert_eq!(
            named("bazel.critical_path.duration"),
            [point(
                "bazel.critical_path.duration",
                &["command=build", "success=true"],
                3.961
            )]
        );
        assert_eq!(
            named("bazel.gc.pause.duration"),
            [
                point(
                    "bazel.gc.pause.duration",
                    &["command=build", "kind=major"],
                    0.3
                ),
                point(
                    "bazel.gc.pause.duration",
                    &["command=build", "kind=minor"],
                    0.02
                ),
            ]
        );
        assert_eq!(
            named("bazel.action.time"),
            [
                point(
                    "bazel.action.time",
                    &["category=local", "command=build"],
                    19.155
                ),
                point(
                    "bazel.action.time",
                    &["category=sandbox_setup", "command=build"],
                    0.163
                ),
            ],
            "the categories with time, none without"
        );
        let phases: Vec<String> = named("bazel.profile.phase.duration")
            .into_iter()
            .map(|p| p.1.join(","))
            .collect();
        assert_eq!(
            phases,
            [
                "command=build,phase=analyze + build",
                "command=build,phase=finish",
                "command=build,phase=init",
                "command=build,phase=launch",
                "command=build,phase=target patterns"
            ]
        );
        assert_eq!(
            named("bazel.jobs.utilization"),
            [point("bazel.jobs.utilization", &["command=build"], 0.628)],
            "a histogram: each build of a task counts"
        );
        for p in &points {
            assert!(
                !p.1.iter().any(|a| a.contains("//")),
                "no label in a metric: {p:?}"
            );
        }
    }

    #[test]
    fn an_empty_summary_records_nothing() {
        let points = recorded(|meter| {
            ProfileInstruments::new(meter).record(
                &Summary {
                    phases: vec![Phase {
                        name: "Launch Blaze".into(),
                        start_ms: 0,
                        ms: None,
                    }],
                    parallelism: None::<Parallelism>,
                    ..Default::default()
                },
                "build",
                false,
            );
        });
        assert_eq!(points, []);
    }

    #[test]
    fn the_critical_path_is_a_span_with_a_child_per_step_under_the_build() {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let tracer = provider.tracer("test");
        let build = tracer.start("ctx.bazel.build");
        let parent = Context::current_with_span(build);
        let origin = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);

        let mut summary = fixture();
        let cp = summary.critical_path.as_mut().unwrap();
        cp.steps.truncate(3);
        export_critical_path(&summary, &tracer, &parent, origin);
        parent.span().end();

        let spans = exporter.get_finished_spans().unwrap();
        let names: Vec<&str> = spans.iter().map(|s| s.name.as_ref()).collect();
        assert_eq!(
            names,
            ["step", "step", "step", "critical_path", "ctx.bazel.build"]
        );
        let (path, build) = (&spans[3], &spans[4]);
        assert_eq!(path.parent_span_id, build.span_context.span_id());
        for step in &spans[..3] {
            assert_eq!(step.parent_span_id, path.span_context.span_id());
        }
        let first = &summary.critical_path.as_ref().unwrap().steps[0];
        assert_eq!(spans[0].start_time, at(origin, first.start_ms));
        assert_eq!(
            spans[0].end_time,
            at(origin, first.start_ms) + Duration::from_millis(first.ms)
        );
        assert_eq!(path.start_time, spans[0].start_time);
        let attribute = |key: &str| {
            spans[0]
                .attributes
                .iter()
                .find(|kv| kv.key.as_str() == key)
                .map(|kv| kv.value.to_string())
        };
        assert_eq!(attribute("label").as_deref(), Some("//:lib_86"));
        assert_eq!(attribute("mnemonic").as_deref(), Some("FakeCompile"));
        assert_eq!(attribute("local_ms").as_deref(), Some("255"));
        assert_eq!(attribute("queue_ms"), None, "zero breakdowns are left out");
    }

    /// A recorder made inside the build's span parents the critical path to
    /// it, once that span has ended; places its steps by the profile's own
    /// clock, else from when it was made; and exports no secret of the run.
    #[test]
    fn a_recorder_parents_places_and_scrubs_the_critical_path() {
        use crate::otel::test_support::provider;
        use tracing_subscriber::layer::SubscriberExt as _;

        for clock in [true, false] {
            let exporter = InMemorySpanExporter::default();
            let tracer_provider = SdkTracerProvider::builder()
                .with_simple_exporter(exporter.clone())
                .build();
            let subscriber = tracing_subscriber::registry()
                .with(tracing_opentelemetry::layer().with_tracer(tracer_provider.tracer("layer")));
            let (recorder, made) = tracing::subscriber::with_default(subscriber, || {
                let _build = tracing::info_span!("ctx.bazel.build").entered();
                let made = SystemTime::now();
                (Recorder::new("build", vec!["hunter22".into()]), made)
            });
            let mut summary = fixture();
            if !clock {
                summary.start_epoch_ms = None;
            }
            let cp = summary.critical_path.as_mut().unwrap();
            cp.steps.truncate(1);
            cp.steps[0].label = Some("//secret:hunter22".into());
            let (meter_provider, _) = provider();
            recorder.record_to(
                &summary,
                true,
                &opentelemetry::metrics::MeterProvider::meter(&meter_provider, "test"),
                &tracer_provider.tracer("test"),
            );

            let spans = exporter.get_finished_spans().unwrap();
            let names: Vec<&str> = spans.iter().map(|s| s.name.as_ref()).collect();
            assert_eq!(names, ["ctx.bazel.build", "step", "critical_path"]);
            let (build, step, path) = (&spans[0], &spans[1], &spans[2]);
            assert_eq!(path.parent_span_id, build.span_context.span_id());
            assert_eq!(step.parent_span_id, path.span_context.span_id());
            let first = &summary.critical_path.as_ref().unwrap().steps[0];
            let origin = if clock {
                SystemTime::UNIX_EPOCH
                    + Duration::from_millis(summary.start_epoch_ms.unwrap() as u64)
            } else {
                recorder.spawned
            };
            assert!(!clock || recorder.spawned >= made, "made at the spawn");
            assert_eq!(step.start_time, at(origin, first.start_ms), "clock {clock}");
            let label = step
                .attributes
                .iter()
                .find(|kv| kv.key.as_str() == "label")
                .map(|kv| kv.value.to_string());
            assert_eq!(label.as_deref(), Some("//secret:<REDACTED>"));
            assert!(
                !format!("{spans:?}").contains("hunter22"),
                "no secret exported"
            );
        }
    }

    #[test]
    fn no_critical_path_is_no_span() {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        export_critical_path(
            &Summary {
                critical_path: None::<CriticalPath>,
                ..Default::default()
            },
            &provider.tracer("test"),
            &Context::new(),
            SystemTime::UNIX_EPOCH,
        );
        assert_eq!(exporter.get_finished_spans().unwrap().len(), 0);
    }
}
