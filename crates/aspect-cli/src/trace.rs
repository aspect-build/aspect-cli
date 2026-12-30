//! Process tracing setup.
//!
//! Initialization is deferred — at startup we install the tracing-subscriber
//! registry with an `OpenTelemetryLayer` / `OpenTelemetryTracingBridge` whose
//! exporters are `BufferingSpanExporter` / `BufferingLogExporter` (which
//! accumulate everything in memory), an `AxlEventLayer` that turns
//! `trace.event` into log-based events on the same logger provider, plus a
//! `FileSinksLayer` that buffers until a file exporter is registered. The
//! tracer provider is also installed as the global one, so spans built with
//! `global::tracer` (those that carry times from Bazel's events) share the
//! layer's pipeline and parentage.
//!
//! After phase 3 of the axl runtime, `install_late_exporters(specs)` is
//! called with the set of `ExporterSpec`s collected from
//! `ctx.telemetry.exporters.add(...)`. Each OTLP spec becomes a real OTLP
//! exporter; the buffer is replayed. Each file spec adds a sink (stderr, stdout
//! or a file path) to the file-sinks layer. A console spec adds a console span
//! exporter (`crate::console_exporter`) for traces, a console metric reader
//! for metrics, and a compact stderr sink that prints events under `traces`
//! or `logs` and log records only under `logs`. `ASPECT_DEBUG=1` and
//! `OTEL_<SIGNAL>_EXPORTER=console` register console specs from the Telemetry
//! feature's .axl; there's no env-var special-casing in this binary.
//!
//! At exit, `OtelGuard` reports any spans that never reached a collector (see
//! `trace_buffer::SpanLoss`) and any log records the batch queue dropped, with
//! the setting that would have kept them, and each signal's first export
//! error: for spans with the loss lines, for logs and metrics next to their
//! provider's shutdown error.

use axl_runtime::engine::telemetry::{
    ExporterSpec, FileDestination, FileSpec, OtlpProtocol, OtlpSpec,
};
use axl_runtime::errln;
use opentelemetry::{
    Key, KeyValue, global,
    logs::{AnyValue, LogRecord as _, Logger as _, LoggerProvider as _, Severity},
    trace::TracerProvider as _,
};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::{WithExportConfig, WithHttpConfig, WithTonicConfig};
use opentelemetry_sdk::{
    Resource,
    logs::{
        BatchConfigBuilder as LogBatchConfigBuilder, BatchLogProcessor, LogExporter as _,
        OTEL_BLRP_MAX_QUEUE_SIZE, SdkLogger, SdkLoggerProvider,
    },
    metrics::{MeterProviderBuilder, PeriodicReader, SdkMeterProvider, Temporality},
    trace::{
        BatchConfigBuilder, BatchSpanProcessor, OTEL_BSP_MAX_EXPORT_BATCH_SIZE,
        OTEL_BSP_MAX_QUEUE_SIZE, RandomIdGenerator, Sampler, SdkTracerProvider,
    },
};
use opentelemetry_semantic_conventions::{SCHEMA_URL, attribute::SERVICE_VERSION};
use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::sync::{Arc, Mutex, OnceLock};
use tonic::metadata::{MetadataKey, MetadataMap, MetadataValue};
use tracing_core::Level;
use tracing_opentelemetry::OpenTelemetryLayer;
use tracing_subscriber::{
    Layer,
    filter::{self, Targets},
    layer::SubscriberExt,
    util::SubscriberInitExt,
};

use crate::console_exporter::{ConsoleMetricExporter, ConsoleSpanExporter};
use crate::otlp_http::OtlpHttpClient;
use crate::trace_buffer::{
    BufferingLogExporter, BufferingSpanExporter, CountingLogProcessor, CountingSpanProcessor,
    FirstError, RecordingMetricExporter, SpanLoss, SpanTally,
};

use axl_runtime::engine::telemetry::{FileFormat, Signals};

/// One installed file/stderr/stdout sink. Each `ExporterSpec::File`
/// registered via `ctx.telemetry.exporters.add(file=..., format=..., signals=[...])`
/// becomes one entry here, as does a console exporter's stderr sink. The
/// layer walks this list per event and writes to whichever sinks accept the
/// event's target.
struct Sink {
    writer: SinkWriter,
    format: FileFormat,
    /// Takes `trace.log` records.
    logs: bool,
    /// Takes `trace.event` records.
    events: bool,
}

enum SinkWriter {
    Stderr,
    Stdout,
    File(std::sync::Mutex<std::fs::File>),
}

impl SinkWriter {
    fn write_line(&self, bytes: &[u8]) {
        use std::io::Write;
        // Best-effort: writes can fail (closed pipe, full disk, etc.).
        // We swallow errors rather than panic — telemetry must never
        // take down the process. A dropped record is the right failure
        // mode for a debug/observability sink.
        match self {
            SinkWriter::Stderr => {
                let mut out = std::io::stderr().lock();
                let _ = out.write_all(bytes);
                let _ = out.write_all(b"\n");
            }
            SinkWriter::Stdout => {
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(bytes);
                let _ = out.write_all(b"\n");
            }
            SinkWriter::File(m) => {
                if let Ok(mut f) = m.lock() {
                    let _ = f.write_all(bytes);
                    let _ = f.write_all(b"\n");
                }
            }
        }
    }
}

/// Append-only list of installed sinks. Populated by
/// `install_late_exporters(...)`. Held in a `Mutex` for interior
/// mutability; reads on the hot path are short and uncontended in
/// practice (one process-wide lock per emitted event, only when at
/// least one sink is installed).
static SINKS: std::sync::Mutex<Vec<Sink>> = std::sync::Mutex::new(Vec::new());

/// Cap for the pre-install event buffer. Matches the OTel buffer
/// (`trace_buffer.rs`) so file-sink replay has the same memory floor as
/// span/log replay. Drop-oldest semantics on overflow.
const FILE_SINK_BUFFER_CAP: usize = 50_000;

/// Pre-install event buffer for the file-sinks path. Mirrors
/// `BufferingSpanExporter` / `BufferingLogExporter` for the OTel side:
/// during phases 1-3 (and any time before `install_late_exporters` runs)
/// the file-sinks layer has nowhere to write, so we buffer here and
/// replay on first sink installation. After replay, `BUFFER_DRAINED` is
/// set and the buffer stays empty.
static EVENT_BUFFER: std::sync::Mutex<Vec<BufferedEvent>> = std::sync::Mutex::new(Vec::new());

static BUFFER_DRAINED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct BufferedEvent {
    kind: RecordKind,
    fields: VisitedFields,
}

/// Format `(kind, fields)` per `sink.format` and write to `sink`. Shared
/// between live emission (`FileSinksLayer::on_event`) and buffer replay
/// (`drain_buffer_to_sinks`) so the wire format stays consistent.
fn write_event_to_sink(sink: &Sink, kind: RecordKind, fields: &VisitedFields) {
    let accepts = match kind {
        RecordKind::Log => sink.logs,
        RecordKind::Event => sink.events,
    };
    if !accepts {
        return;
    }
    let line = match sink.format {
        FileFormat::Compact => format_compact(kind, fields),
        FileFormat::Jsonl => format_jsonl(kind, fields),
    };
    sink.writer.write_line(line.as_bytes());
}

/// Drain the pre-install event buffer into the freshly-installed sinks.
/// Called once from `install_late_exporters` after sinks are populated.
/// Idempotent — sets `BUFFER_DRAINED` so subsequent file-spec
/// activations (if any) skip the replay.
fn drain_buffer_to_sinks() {
    use std::sync::atomic::Ordering;
    if BUFFER_DRAINED.swap(true, Ordering::AcqRel) {
        return;
    }
    let buffered: Vec<BufferedEvent> = match EVENT_BUFFER.lock() {
        Ok(mut g) => std::mem::take(&mut *g),
        Err(_) => return,
    };
    if buffered.is_empty() {
        return;
    }
    let sinks = match SINKS.lock() {
        Ok(g) if !g.is_empty() => g,
        _ => return,
    };
    for ev in &buffered {
        for sink in sinks.iter() {
            write_event_to_sink(sink, ev.kind, &ev.fields);
        }
    }
}

/// Discard the pre-install event buffer and mark it drained. Called
/// when no file sink ever shows up, so the buffered events have no
/// destination — free the memory and stop accumulating.
fn discard_buffer() {
    use std::sync::atomic::Ordering;
    if BUFFER_DRAINED.swap(true, Ordering::AcqRel) {
        return;
    }
    if let Ok(mut g) = EVENT_BUFFER.lock() {
        g.clear();
        g.shrink_to_fit();
    }
}

/// Sink layer for `trace.log` / `trace.event`. Listens on the `axl.log`
/// and `axl.event` targets, formats per-sink, and writes to each sink's
/// destination. Filtering to those targets is done at the layer level so
/// the rest of the process's tracing doesn't pollute these sinks.
///
/// Activated by `ctx.telemetry.exporters.add(file=..., format=..., signals=...)`
/// and by a console spec's `traces` / `logs` (what `ASPECT_DEBUG=1` and
/// `OTEL_<SIGNAL>_EXPORTER=console` register in `aspect/feature/telemetry.axl`).
///
/// Pre-install events (anything fired before `install_late_exporters`
/// runs) are buffered into `EVENT_BUFFER` and replayed on first sink
/// installation, mirroring the OTel buffer-replay mechanism so file
/// sinks see the same history their OTLP counterparts do.
struct FileSinksLayer;

impl<S: tracing_core::Subscriber> Layer<S> for FileSinksLayer {
    fn on_event(
        &self,
        event: &tracing_core::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        use std::sync::atomic::Ordering;
        let target = event.metadata().target();
        let kind = match target {
            "axl.log" => RecordKind::Log,
            "axl.event" => RecordKind::Event,
            _ => return,
        };

        // Visit fields once. We always need them — either to write to a
        // sink immediately or to buffer for later replay.
        let mut visited = VisitedFields::default();
        event.record(&mut visited);
        visited.level = event.metadata().level().as_str().to_owned();

        // If sinks are installed, write directly. Otherwise (and only
        // before `install_late_exporters` has run), buffer for replay.
        let sinks_guard = SINKS.lock();
        let sinks_installed = matches!(&sinks_guard, Ok(g) if !g.is_empty());
        if sinks_installed {
            let sinks = sinks_guard.unwrap();
            for sink in sinks.iter() {
                write_event_to_sink(sink, kind, &visited);
            }
            return;
        }
        drop(sinks_guard);

        if BUFFER_DRAINED.load(Ordering::Relaxed) {
            return;
        }
        if let Ok(mut buf) = EVENT_BUFFER.lock() {
            // Drop-oldest on overflow — keeps memory bounded if no file
            // sink ever shows up but the buffer accumulates regardless.
            if buf.len() >= FILE_SINK_BUFFER_CAP {
                buf.remove(0);
            }
            buf.push(BufferedEvent {
                kind,
                fields: visited,
            });
        }
    }
}

/// Turns each `axl.event` (`trace.event`, the start-up event) into an
/// OpenTelemetry log-based event: a log record whose event name is the
/// event's name, severity its level and body its description, with each entry
/// of its `fields` JSON object as an attribute, `category` as
/// [`CATEGORY_KEY`] and `error` as [`ERROR_KEY`]. Nested maps and lists are
/// kept; a null is left out, inside a list too, since an attribute value can't
/// be null. Where a field has the name of an attribute set from another slot,
/// that slot's value wins. An event past the name cap keeps its name in
/// [`NAME_KEY`], and `fields` that aren't a JSON object go in [`FIELDS_KEY`]
/// as text. The SDK logger sets the trace and span IDs of the
/// span the event was emitted in. The `tracing` appender bridge can't do this:
/// it gives a record one attribute per `tracing` field, and those names are
/// fixed at compile time.
struct AxlEventLayer {
    logger: SdkLogger,
}

/// The attribute holding an event's `category`.
const CATEGORY_KEY: &str = "axl.category";

/// The attribute holding an event's `error`, by the OTel semantic convention.
const ERROR_KEY: &str = "exception.message";

/// The attribute holding an event's name when the record's event name is
/// [`OVERFLOW_EVENT_NAME`].
const NAME_KEY: &str = "axl.event.name";

/// The attribute holding `fields` as text when it isn't a JSON object.
const FIELDS_KEY: &str = "axl.fields";

impl<S: tracing_core::Subscriber> Layer<S> for AxlEventLayer {
    fn on_event(
        &self,
        event: &tracing_core::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut v = VisitedFields::default();
        event.record(&mut v);
        let level = *event.metadata().level();
        let now = std::time::SystemTime::now();

        let name = event_name(&v.message);
        let mut record = self.logger.create_log_record();
        record.set_event_name(name);
        record.set_timestamp(now);
        record.set_observed_timestamp(now);
        record.set_severity_number(severity(level));
        record.set_severity_text(level.as_str());
        if !v.description.is_empty() {
            record.set_body(AnyValue::from(v.description.clone()));
        }
        for (key, value) in event_attributes(&v, name) {
            record.add_attribute(key, value);
        }
        self.logger.emit(record);
    }
}

/// The attributes of the log record for an event visited into `v` and named
/// `name` (its [`event_name`]); see [`AxlEventLayer`].
fn event_attributes(v: &VisitedFields, name: &str) -> Vec<(Key, AnyValue)> {
    let mut slots: Vec<(&'static str, String)> = Vec::new();
    if !v.category.is_empty() {
        slots.push((CATEGORY_KEY, v.category.clone()));
    }
    if !v.error.is_empty() {
        slots.push((ERROR_KEY, v.error.clone()));
    }
    if name != v.message {
        slots.push((NAME_KEY, v.message.clone()));
    }
    let mut attributes = Vec::new();
    match serde_json::from_str(&v.fields) {
        Ok(serde_json::Value::Object(fields)) => {
            for (key, value) in fields {
                if slots.iter().any(|(slot, _)| *slot == key) {
                    continue;
                }
                if let Some(value) = any_value(value) {
                    attributes.push((Key::from(key), value));
                }
            }
        }
        _ if v.fields.is_empty() => {}
        _ => slots.push((FIELDS_KEY, v.fields.clone())),
    }
    attributes.extend(
        slots
            .into_iter()
            .map(|(key, value)| (Key::from_static_str(key), AnyValue::from(value))),
    );
    attributes
}

/// Distinct event names kept before further ones share [`OVERFLOW_EVENT_NAME`].
const EVENT_NAME_CAP: usize = 1024;

/// The event name of a record whose name is past [`EVENT_NAME_CAP`].
const OVERFLOW_EVENT_NAME: &str = "axl.event";

/// `name` as the `&'static str` an OTel event name must be. Each distinct name
/// is leaked once; `trace.event` asks for fixed names, and past
/// [`EVENT_NAME_CAP`] of them every new one maps to [`OVERFLOW_EVENT_NAME`],
/// so a script that builds names at run time can't grow memory without bound.
fn event_name(name: &str) -> &'static str {
    static NAMES: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());
    match NAMES.lock() {
        Ok(mut names) => intern_event_name(&mut names, name, EVENT_NAME_CAP),
        Err(_) => OVERFLOW_EVENT_NAME,
    }
}

/// [`event_name`] over `names`, keeping at most `cap` of them.
fn intern_event_name(names: &mut BTreeSet<&'static str>, name: &str, cap: usize) -> &'static str {
    if let Some(known) = names.get(name) {
        return known;
    }
    if names.len() >= cap {
        return OVERFLOW_EVENT_NAME;
    }
    let leaked: &'static str = Box::leak(name.to_owned().into_boxed_str());
    names.insert(leaked);
    leaked
}

fn severity(level: Level) -> Severity {
    match level {
        Level::TRACE => Severity::Trace,
        Level::DEBUG => Severity::Debug,
        Level::INFO => Severity::Info,
        Level::WARN => Severity::Warn,
        Level::ERROR => Severity::Error,
    }
}

/// `value` as an OTel attribute value, or None for a JSON null.
fn any_value(value: serde_json::Value) -> Option<AnyValue> {
    use serde_json::Value;
    Some(match value {
        Value::Null => return None,
        Value::Bool(b) => AnyValue::Boolean(b),
        Value::Number(n) => match n.as_i64() {
            Some(i) => AnyValue::Int(i),
            None => AnyValue::Double(n.as_f64()?),
        },
        Value::String(s) => AnyValue::from(s),
        Value::Array(items) => {
            AnyValue::ListAny(Box::new(items.into_iter().filter_map(any_value).collect()))
        }
        Value::Object(entries) => AnyValue::Map(Box::new(
            entries
                .into_iter()
                .filter_map(|(k, v)| Some((Key::from(k), any_value(v)?)))
                .collect(),
        )),
    })
}

#[derive(Copy, Clone)]
enum RecordKind {
    Log,
    Event,
}

#[derive(Default)]
struct VisitedFields {
    /// For `axl.log`: the formatted log message body. For `axl.event`:
    /// the event name.
    message: String,
    description: String,
    category: String,
    error: String,
    /// A JSON object, or empty.
    fields: String,
    /// The `tracing` level, as `TRACE` .. `ERROR`.
    level: String,
}

impl tracing_core::field::Visit for VisitedFields {
    fn record_str(&mut self, f: &tracing_core::field::Field, v: &str) {
        match f.name() {
            "message" => self.message = v.to_owned(),
            "description" => self.description = v.to_owned(),
            "category" => self.category = v.to_owned(),
            "error" => self.error = v.to_owned(),
            "fields" => self.fields = v.to_owned(),
            _ => {}
        }
    }
    fn record_debug(&mut self, f: &tracing_core::field::Field, v: &dyn std::fmt::Debug) {
        // `%expr` Display values arrive as a Debug-impl that delegates to
        // Display, so `format!("{:?}", v)` returns the Display output.
        let s = format!("{:?}", v);
        match f.name() {
            "message" => self.message = s,
            "description" => self.description = s,
            "category" => self.category = s,
            "error" => self.error = s,
            "fields" => self.fields = s,
            _ => {}
        }
    }
}

/// Compact one-line format:
/// - `axl.log`: `<message>`
/// - `axl.event`: `<LEVEL> <name> [<category>] "<description>" error="<error>" fields=<fields>`
///   (empty slots elided, and the level too when it is INFO)
fn format_compact(kind: RecordKind, v: &VisitedFields) -> String {
    match kind {
        RecordKind::Log => v.message.clone(),
        RecordKind::Event => {
            let mut buf = String::with_capacity(v.message.len() + 8);
            if !v.level.is_empty() && v.level != "INFO" {
                buf.push_str(&v.level);
                buf.push(' ');
            }
            buf.push_str(&v.message);
            if !v.category.is_empty() {
                buf.push_str(" [");
                buf.push_str(&v.category);
                buf.push(']');
            }
            if !v.description.is_empty() {
                buf.push(' ');
                buf.push('"');
                buf.push_str(&v.description);
                buf.push('"');
            }
            if !v.error.is_empty() {
                buf.push_str(" error=\"");
                buf.push_str(&v.error);
                buf.push('"');
            }
            if !v.fields.is_empty() {
                buf.push_str(" fields=");
                buf.push_str(&v.fields);
            }
            buf
        }
    }
}

/// JSONL: one JSON object per line. Keys consistent across records so
/// downstream consumers can expect a stable schema.
fn format_jsonl(kind: RecordKind, v: &VisitedFields) -> String {
    use serde_json::{Map, Value};
    let mut obj = Map::new();
    obj.insert(
        "ts".to_string(),
        Value::String(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)),
    );
    if !v.level.is_empty() {
        obj.insert("level".to_string(), Value::String(v.level.clone()));
    }
    match kind {
        RecordKind::Log => {
            obj.insert("kind".to_string(), Value::String("log".to_string()));
            obj.insert("message".to_string(), Value::String(v.message.clone()));
        }
        RecordKind::Event => {
            obj.insert("kind".to_string(), Value::String("event".to_string()));
            obj.insert("name".to_string(), Value::String(v.message.clone()));
            if !v.description.is_empty() {
                obj.insert(
                    "description".to_string(),
                    Value::String(v.description.clone()),
                );
            }
            if !v.category.is_empty() {
                obj.insert("category".to_string(), Value::String(v.category.clone()));
            }
            if !v.error.is_empty() {
                obj.insert("error".to_string(), Value::String(v.error.clone()));
            }
            if !v.fields.is_empty() {
                let fields = serde_json::from_str(&v.fields)
                    .unwrap_or_else(|_| Value::String(v.fields.clone()));
                obj.insert("fields".to_string(), fields);
            }
        }
    }
    Value::Object(obj).to_string()
}

fn base_resource_builder() -> opentelemetry_sdk::resource::ResourceBuilder {
    Resource::builder()
        .with_service_name("aspect-cli")
        .with_schema_url(
            [KeyValue::new(
                SERVICE_VERSION,
                aspect_telemetry::cargo_pkg_version(),
            )],
            SCHEMA_URL,
        )
}

fn base_resource() -> Resource {
    base_resource_builder().build()
}

/// The `resource_attributes` of every metric exporter, merged for the one
/// meter provider they share. Where two exporters set a key to different
/// values, the first registered wins and the key is listed in the returned
/// conflicts.
fn metric_resource_attributes(specs: &[OtlpSpec]) -> (BTreeMap<String, String>, BTreeSet<String>) {
    let mut merged = BTreeMap::new();
    let mut conflicts = BTreeSet::new();
    for (key, value) in specs.iter().flat_map(|spec| &spec.resource_attributes) {
        match merged.entry(key.clone()) {
            Entry::Vacant(slot) => {
                slot.insert(value.clone());
            }
            Entry::Occupied(first) if first.get() != value => {
                conflicts.insert(key.clone());
            }
            Entry::Occupied(_) => {}
        }
    }
    (merged, conflicts)
}

fn merged_resource(extra: &BTreeMap<String, String>) -> Resource {
    if extra.is_empty() {
        return base_resource();
    }
    let mut b = base_resource_builder();
    for (k, v) in extra {
        b = b.with_attribute(KeyValue::new(k.clone(), v.clone()));
    }
    b.build()
}

/// A span exporter installed after phase 3: OTLP, or the console.
#[derive(Debug)]
enum LateSpanExporter {
    Otlp(opentelemetry_otlp::SpanExporter),
    Console(ConsoleSpanExporter),
}

impl opentelemetry_sdk::trace::SpanExporter for LateSpanExporter {
    async fn export(
        &self,
        batch: Vec<opentelemetry_sdk::trace::SpanData>,
    ) -> opentelemetry_sdk::error::OTelSdkResult {
        match self {
            LateSpanExporter::Otlp(e) => e.export(batch).await,
            LateSpanExporter::Console(e) => e.export(batch).await,
        }
    }

    fn shutdown_with_timeout(
        &self,
        timeout: std::time::Duration,
    ) -> opentelemetry_sdk::error::OTelSdkResult {
        match self {
            LateSpanExporter::Otlp(e) => e.shutdown_with_timeout(timeout),
            LateSpanExporter::Console(e) => e.shutdown_with_timeout(timeout),
        }
    }

    fn force_flush(&self) -> opentelemetry_sdk::error::OTelSdkResult {
        match self {
            LateSpanExporter::Otlp(e) => e.force_flush(),
            LateSpanExporter::Console(e) => e.force_flush(),
        }
    }

    fn set_resource(&mut self, resource: &Resource) {
        match self {
            LateSpanExporter::Otlp(e) => e.set_resource(resource),
            LateSpanExporter::Console(e) => e.set_resource(resource),
        }
    }
}

type SpanBuffer = BufferingSpanExporter<LateSpanExporter>;

/// Process-wide handles to the buffering exporters so phase-3 → late-init
/// can reach them. Set in `init()`; read in `install_late_exporters()`.
static SPAN_BUFFER: OnceLock<SpanBuffer> = OnceLock::new();
static LOG_BUFFER: OnceLock<BufferingLogExporter> = OnceLock::new();
/// Set by `install_late_exporters` when at least one endpoint requested
/// `metrics`, with the first error its exporters returned. Read by
/// `OtelGuard::drop` to flush at shutdown and report that error.
static LATE_METER_PROVIDER: Mutex<Option<(SdkMeterProvider, Arc<FirstError>)>> = Mutex::new(None);

/// True once `install_late_exporters` has activated at least one exporter
/// (OTLP, file, or stderr). Drives whether `OtelGuard::drop` emits flush
/// progress to stderr — for fast no-telemetry paths (`--help`, `version`,
/// or any run with all exporters disabled), shutdown is silent.
static ANY_LATE_EXPORTER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Initialize the tracing subscriber with the file-sinks layer and OTel layers
/// backed by the buffering exporters, and install the tracer provider
/// globally. Returns the guard that flushes/shuts down providers on drop.
pub fn init() -> OtelGuard {
    let span_buffer = SpanBuffer::new(Arc::new(SpanTally::default()));
    let log_buffer = BufferingLogExporter::new();

    let queue_size = env_usize(env_var, OTEL_BSP_MAX_QUEUE_SIZE, SPAN_QUEUE_SIZE);
    let batch = BatchSpanProcessor::builder(span_buffer.clone())
        .with_batch_config(
            BatchConfigBuilder::default()
                .with_max_queue_size(queue_size)
                .with_max_export_batch_size(env_usize(
                    env_var,
                    OTEL_BSP_MAX_EXPORT_BATCH_SIZE,
                    SPAN_EXPORT_BATCH_SIZE,
                ))
                .build(),
        )
        .build();
    let tracer_provider = SdkTracerProvider::builder()
        .with_sampler(Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(
            1.0,
        ))))
        .with_id_generator(RandomIdGenerator::default())
        .with_resource(base_resource())
        .with_span_processor(CountingSpanProcessor::new(batch, span_buffer.tally()))
        .build();

    let log_queue_size = env_usize(env_var, OTEL_BLRP_MAX_QUEUE_SIZE, LOG_QUEUE_SIZE);
    let log_batch = BatchLogProcessor::builder(log_buffer.clone())
        .with_batch_config(
            LogBatchConfigBuilder::default()
                .with_max_queue_size(log_queue_size)
                .build(),
        )
        .build();
    let logger_provider = SdkLoggerProvider::builder()
        .with_resource(base_resource())
        .with_log_processor(CountingLogProcessor::new(log_batch, log_buffer.tally()))
        .build();

    SPAN_BUFFER
        .set(span_buffer.clone())
        .ok()
        .expect("trace::init called twice");
    LOG_BUFFER
        .set(log_buffer)
        .ok()
        .expect("trace::init called twice");

    // Shared with spans built through `global::tracer` (see module docs).
    global::set_tracer_provider(tracer_provider.clone());
    let tracer = tracer_provider.tracer("tracing-otel-subscriber");

    // The trace builtin (axl-runtime) emits via the tracing macros on two
    // targets, both routed to OTel logs and kept out of the span pipeline:
    // - `axl.log`  → free-form log lines, LogRecords via the appender bridge.
    // - `axl.event` → log-based events, built by `AxlEventLayer`.
    let otel_layer = OpenTelemetryLayer::new(tracer).with_filter(filter::filter_fn(|m| {
        m.target() != "axl.log" && m.target() != "axl.event"
    }));
    let log_bridge = OpenTelemetryTracingBridge::new(&logger_provider)
        .with_filter(filter::filter_fn(|m| m.target() != "axl.event"));
    let event_layer = AxlEventLayer {
        logger: logger_provider.logger("axl"),
    }
    .with_filter(filter::filter_fn(|m| m.target() == "axl.event"));

    // `axl.log` emits at TRACE and `axl.event` at the level its caller
    // chose, so their floors are lowered explicitly.
    let level_targets = Targets::new()
        .with_default(Level::INFO)
        .with_target("axl.log", Level::TRACE)
        .with_target("axl.event", Level::TRACE);

    // The file-sinks layer is always wired into the subscriber but
    // stays a no-op until `install_late_exporters` populates `SINKS`
    // in response to user `exporters.add(file=..., ...)` calls.
    let file_sinks_layer = FileSinksLayer.with_filter(filter::filter_fn(|m| {
        let t = m.target();
        t == "axl.log" || t == "axl.event"
    }));

    tracing_subscriber::registry()
        .with(level_targets)
        .with(otel_layer)
        .with(log_bridge)
        .with(event_layer)
        .with(file_sinks_layer)
        .init();

    OtelGuard {
        tracer_provider,
        logger_provider,
        span_buffer,
        queue_size,
        log_queue_size,
    }
}

/// Spans the batch processor queues for export, unless
/// `OTEL_BSP_MAX_QUEUE_SIZE` sets it; a span that ends while the queue is full
/// is dropped. The SDK's 2048 overflows in a burst of spawn spans. The queue
/// is allocated in full at start-up, about 350 bytes a span, so it is not
/// sized for the largest build: one that outruns it is reported at exit.
const SPAN_QUEUE_SIZE: usize = 8_192;

/// Spans sent per export, unless `OTEL_BSP_MAX_EXPORT_BATCH_SIZE` sets it.
/// Exports run one at a time, so the batch size is what bounds throughput to
/// a distant collector; the SDK's 512 is a quarter of this.
const SPAN_EXPORT_BATCH_SIZE: usize = 2_048;

const _: () = assert!(SPAN_EXPORT_BATCH_SIZE <= SPAN_QUEUE_SIZE);

/// Log records the batch processor queues for export, unless
/// `OTEL_BLRP_MAX_QUEUE_SIZE` sets it; a record emitted while the queue is full
/// is dropped. The SDK's 2048 overflows when `aspect delivery` emits one event
/// per target over a large set of targets. Dropped records are reported at exit.
const LOG_QUEUE_SIZE: usize = 8_192;

/// The exit report for log records the batch queue dropped, if any were.
fn log_loss_report(dropped: u64, queue_size: usize) -> Option<String> {
    (dropped > 0).then(|| {
        format!(
            "{dropped} log record(s) were dropped: the export queue of {queue_size} was full, \
             or did not drain before shutdown. Raise OTEL_BLRP_MAX_QUEUE_SIZE or \
             ASPECT_TELEMETRY_SHUTDOWN_TIMEOUT_MS to keep them."
        )
    })
}

/// `name` parsed as a count, or `default` when it is unset or not a number.
/// The SDK reads the `OTEL_BSP_*` and `OTEL_BLRP_*` settings too, but an
/// explicit value wins, so `init` resolves them here to set its own defaults
/// and name the queue size in the loss reports.
fn env_usize(env: impl Fn(&str) -> Option<String>, name: &str, default: usize) -> usize {
    env(name).and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// One line per way spans were lost, saying which setting keeps them, and the
/// first export error when exports failed.
fn span_loss_report(loss: SpanLoss, first_error: Option<&str>, queue_size: usize) -> Vec<String> {
    let mut lines = Vec::new();
    if loss.queued > 0 {
        lines.push(format!(
            "{} span(s) were dropped: the export queue of {queue_size} was full, or did not \
             drain before shutdown. Raise OTEL_BSP_MAX_QUEUE_SIZE or \
             ASPECT_TELEMETRY_SHUTDOWN_TIMEOUT_MS to keep them.",
            loss.queued
        ));
    }
    if loss.evicted > 0 {
        lines.push(format!(
            "{} span(s) recorded before the exporters were installed were dropped from the \
             full start-up buffer.",
            loss.evicted
        ));
    }
    if loss.failed > 0 {
        lines.push(format!(
            "{} span(s) failed to export, counted once per exporter that failed; check the \
             collector's endpoint and credentials.",
            loss.failed
        ));
        if let Some(err) = first_error {
            lines.push(format!("first span export error: {err}"));
        }
    }
    lines
}

fn build_otlp_span_exporter(spec: &OtlpSpec) -> anyhow::Result<opentelemetry_otlp::SpanExporter> {
    let builder = opentelemetry_otlp::SpanExporter::builder();
    Ok(match spec.protocol {
        OtlpProtocol::Grpc => grpc_config(builder.with_tonic(), spec)?.build()?,
        OtlpProtocol::HttpProtobuf => http_config(builder.with_http(), spec)?.build()?,
    })
}

fn build_otlp_log_exporter(spec: &OtlpSpec) -> anyhow::Result<opentelemetry_otlp::LogExporter> {
    let builder = opentelemetry_otlp::LogExporter::builder();
    Ok(match spec.protocol {
        OtlpProtocol::Grpc => grpc_config(builder.with_tonic(), spec)?.build()?,
        OtlpProtocol::HttpProtobuf => http_config(builder.with_http(), spec)?.build()?,
    })
}

fn build_otlp_metric_exporter(
    spec: &OtlpSpec,
) -> anyhow::Result<opentelemetry_otlp::MetricExporter> {
    let builder = match metric_temporality(env_var) {
        Some(temporality) => {
            opentelemetry_otlp::MetricExporter::builder().with_temporality(temporality)
        }
        None => opentelemetry_otlp::MetricExporter::builder(),
    };
    Ok(match spec.protocol {
        OtlpProtocol::Grpc => grpc_config(builder.with_tonic(), spec)?.build()?,
        OtlpProtocol::HttpProtobuf => http_config(builder.with_http(), spec)?.build()?,
    })
}

/// Export interval used unless `OTEL_METRIC_EXPORT_INTERVAL` is set: half the
/// SDK default, so a long build reports during the run.
const METRIC_EXPORT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Delta temporality unless `OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE`
/// is set, in which case the exporter reads it. Every CLI run is a new
/// process, so cumulative series would restart at zero each run instead of
/// adding up across runs.
fn metric_temporality(env: impl Fn(&str) -> Option<String>) -> Option<Temporality> {
    env(opentelemetry_otlp::OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE)
        .is_none()
        .then_some(Temporality::Delta)
}

/// [`METRIC_EXPORT_INTERVAL`] unless `OTEL_METRIC_EXPORT_INTERVAL` is set, in
/// which case the reader reads it.
fn metric_export_interval(env: impl Fn(&str) -> Option<String>) -> Option<std::time::Duration> {
    env(opentelemetry_sdk::metrics::OTEL_METRIC_EXPORT_INTERVAL)
        .is_none()
        .then_some(METRIC_EXPORT_INTERVAL)
}

/// A set, non-empty environment variable.
fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Endpoint, native-root TLS and headers (as gRPC metadata) for a gRPC
/// exporter of any signal.
fn grpc_config<B: WithExportConfig + WithTonicConfig>(
    builder: B,
    spec: &OtlpSpec,
) -> anyhow::Result<B> {
    let builder = builder.with_endpoint(&spec.url).with_tls_config(
        opentelemetry_otlp::tonic_types::transport::ClientTlsConfig::new().with_native_roots(),
    );
    Ok(if spec.headers.is_empty() {
        builder
    } else {
        builder.with_metadata(metadata_from(&spec.headers)?)
    })
}

/// Endpoint, client and headers for an `http/protobuf` exporter of any signal.
fn http_config<B: WithExportConfig + WithHttpConfig>(
    builder: B,
    spec: &OtlpSpec,
) -> anyhow::Result<B> {
    let builder = builder
        .with_endpoint(&spec.url)
        .with_shared_http_client(OtlpHttpClient::shared()?);
    Ok(if spec.headers.is_empty() {
        builder
    } else {
        builder.with_headers(spec.headers.clone().into_iter().collect())
    })
}

fn metadata_from(headers: &BTreeMap<String, String>) -> anyhow::Result<MetadataMap> {
    let mut m = MetadataMap::new();
    for (k, v) in headers {
        let key: MetadataKey<_> = k
            .parse()
            .map_err(|e| anyhow::anyhow!("invalid OTLP header name {:?}: {}", k, e))?;
        let value: MetadataValue<_> = v
            .parse()
            .map_err(|e| anyhow::anyhow!("invalid OTLP header value for {:?}: {}", k, e))?;
        m.insert(key, value);
    }
    Ok(m)
}

/// Register `sink` with the `FileSinksLayer`.
fn install_sink(sink: Sink) {
    if let Ok(mut sinks) = SINKS.lock() {
        sinks.push(sink);
    }
}

/// The compact stderr sink of a console exporter for `signals`, if it takes
/// any. Events print as they happen under `traces` or `logs`, so
/// `ASPECT_DEBUG=1` (traces and metrics) shows them; log records only under
/// `logs`.
fn console_sink(signals: Signals) -> Option<Sink> {
    (signals.traces || signals.logs).then_some(Sink {
        writer: SinkWriter::Stderr,
        format: FileFormat::Compact,
        logs: signals.logs,
        events: true,
    })
}

/// `stderr`, `stdout`, or the path, for messages about a file exporter.
fn destination_name(destination: &FileDestination) -> String {
    match destination {
        FileDestination::Stderr => "stderr".to_owned(),
        FileDestination::Stdout => "stdout".to_owned(),
        FileDestination::Path(p) => p.display().to_string(),
    }
}

/// Activate a file exporter spec: open its destination (stderr, stdout, or a
/// file path appended to) and install a sink in its format (`compact` or
/// `jsonl`) that takes log records and events when its signals include `logs`.
fn activate_file_spec(spec: &FileSpec) -> anyhow::Result<()> {
    let writer = match &spec.destination {
        FileDestination::Stderr => SinkWriter::Stderr,
        FileDestination::Stdout => SinkWriter::Stdout,
        FileDestination::Path(p) => {
            // Append, create-if-missing — never truncate; multiple
            // invocations against the same path should accumulate.
            let f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .map_err(|e| {
                    anyhow::anyhow!("telemetry exporter file={:?}: open failed: {}", p, e)
                })?;
            SinkWriter::File(std::sync::Mutex::new(f))
        }
    };
    install_sink(Sink {
        writer,
        format: spec.format,
        logs: spec.signals.logs,
        events: spec.signals.logs,
    });
    Ok(())
}

/// Take the exporter specs collected during phase 1-3 evaluation and turn
/// them into real exporters. OTLP specs become `opentelemetry_otlp` exporters
/// that the span and log buffers replay into and then forward to. File specs
/// add sinks to the file-sinks layer. Metric-enabled OTLP specs share one
/// fresh metrics provider (no replay; phases 1-3 record no metrics) whose
/// resource merges their `resource_attributes`, stored in a process-wide
/// static so `OtelGuard` can flush it on drop.
///
/// Buffering always ends here, so a run without an OTLP exporter for a signal
/// stops holding that signal's records.
///
/// The replay exports from this thread, and the HTTP exporter's blocking
/// reqwest client must not run inside a tokio `block_on` (reqwest asserts
/// that in debug builds). So it runs on a scoped thread that only enters the
/// caller's runtime, which still gives the gRPC exporter its reactor. Must be
/// called from within a tokio runtime context.
pub fn install_late_exporters(specs: Vec<ExporterSpec>) -> anyhow::Result<()> {
    let handle = tokio::runtime::Handle::current();
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let _runtime = handle.enter();
                futures::executor::block_on(install_late_exporters_async(specs))
            })
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

async fn install_late_exporters_async(specs: Vec<ExporterSpec>) -> anyhow::Result<()> {
    let span_buf = SPAN_BUFFER
        .get()
        .ok_or_else(|| anyhow::anyhow!("trace::init not called"))?;
    let log_buf = LOG_BUFFER
        .get()
        .ok_or_else(|| anyhow::anyhow!("trace::init not called"))?;

    if specs.is_empty() {
        // Trace builtins early-return for the rest of the run.
        axl_runtime::trace::disable();
        discard_buffer();
        span_buf.install_late(Vec::new()).await;
        log_buf.install_late(Vec::new()).await;
        return Ok(());
    }

    let mut span_exporters = Vec::new();
    let mut log_exporters = Vec::new();
    let mut metric_exporters = Vec::new();
    let mut any_file = false;
    let mut console_metrics = false;

    for spec in &specs {
        match spec {
            ExporterSpec::Otlp(otlp) => {
                let resource = merged_resource(&otlp.resource_attributes);
                if otlp.signals.traces {
                    let mut ex = LateSpanExporter::Otlp(build_otlp_span_exporter(otlp)?);
                    opentelemetry_sdk::trace::SpanExporter::set_resource(&mut ex, &resource);
                    span_exporters.push(ex);
                }
                if otlp.signals.logs {
                    let mut ex = build_otlp_log_exporter(otlp)?;
                    ex.set_resource(&resource);
                    log_exporters.push(ex);
                }
                if otlp.signals.metrics {
                    metric_exporters.push(otlp.clone());
                }
            }
            ExporterSpec::File(file) => {
                if !file.signals.logs {
                    errln!(
                        "telemetry: the file exporter for {} writes nothing: it takes \
                         log records and events, which are under `logs`, and its \
                         signals leave `logs` out",
                        destination_name(&file.destination)
                    );
                    continue;
                }
                activate_file_spec(file)?;
                any_file = true;
            }
            ExporterSpec::Console(console) => {
                let signals = console.signals;
                if signals.traces {
                    span_exporters.push(LateSpanExporter::Console(ConsoleSpanExporter));
                }
                if signals.metrics {
                    console_metrics = true;
                }
                if let Some(sink) = console_sink(signals) {
                    install_sink(sink);
                    any_file = true;
                }
            }
        }
    }

    if any_file {
        drain_buffer_to_sinks();
    } else {
        discard_buffer();
    }

    // OTel stays enabled even without an OTLP spec: file- and console-only
    // configurations (such as `ASPECT_DEBUG=1`'s) still need the trace macros.
    span_buf.install_late(span_exporters).await;
    log_buf.install_late(log_exporters).await;

    if !metric_exporters.is_empty() || console_metrics {
        let (attributes, conflicts) = metric_resource_attributes(&metric_exporters);
        for key in conflicts {
            errln!(
                "telemetry: metric exporters set resource attribute `{key}` to \
                 different values; metrics carry the first registered exporter's"
            );
        }
        let export_error = Arc::new(FirstError::default());
        let mut builder =
            MeterProviderBuilder::default().with_resource(merged_resource(&attributes));
        for spec in metric_exporters {
            let exporter = RecordingMetricExporter::new(
                build_otlp_metric_exporter(&spec)?,
                Arc::clone(&export_error),
            );
            let mut reader = PeriodicReader::builder(exporter);
            if let Some(interval) = metric_export_interval(env_var) {
                reader = reader.with_interval(interval);
            }
            let reader = reader.build();
            builder = builder.with_reader(reader);
        }
        if console_metrics {
            let mut reader = PeriodicReader::builder(ConsoleMetricExporter);
            if let Some(interval) = metric_export_interval(env_var) {
                reader = reader.with_interval(interval);
            }
            builder = builder.with_reader(reader.build());
        }
        let provider = builder.build();
        global::set_meter_provider(provider.clone());
        if let Ok(mut slot) = LATE_METER_PROVIDER.lock() {
            *slot = Some((provider, export_error));
        }
    }

    if !specs.is_empty() {
        ANY_LATE_EXPORTER.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    Ok(())
}

/// Per-provider shutdown timeout. Override with the
/// `ASPECT_TELEMETRY_SHUTDOWN_TIMEOUT_MS` env var (e.g. `=15000` for 15s).
fn shutdown_timeout() -> std::time::Duration {
    let ms = std::env::var("ASPECT_TELEMETRY_SHUTDOWN_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(5000);
    std::time::Duration::from_millis(ms)
}

/// A provider's failed shutdown and its first failed export, each on its own
/// line: the periodic reader's "Failed to shutdown" does not say why, and an
/// export that failed mid-run leaves a later shutdown clean. A final export
/// still in flight when the shutdown times out has not failed yet, so only
/// the timeout speaks for it.
fn shutdown_report(
    signal: &str,
    shutdown: opentelemetry_sdk::error::OTelSdkResult,
    export_error: Option<&str>,
) -> Vec<String> {
    let mut lines = Vec::new();
    if let Err(err) = shutdown {
        lines.push(format!("{signal}: {err}"));
    }
    if let Some(err) = export_error {
        lines.push(format!("{signal}: first export error: {err}"));
    }
    lines
}

pub(crate) struct OtelGuard {
    tracer_provider: SdkTracerProvider,
    logger_provider: SdkLoggerProvider,
    span_buffer: SpanBuffer,
    queue_size: usize,
    log_queue_size: usize,
}

impl Drop for OtelGuard {
    fn drop(&mut self) {
        // Fast paths (no telemetry installed: `--help`, `version`, or runs
        // with the Telemetry feature disabled) shut down silently.
        let any_otel = ANY_LATE_EXPORTER.load(std::sync::atomic::Ordering::Relaxed);
        let debug = std::env::var_os("ASPECT_DEBUG")
            .map(|v| !v.is_empty())
            .unwrap_or(false);
        let timeout = shutdown_timeout();
        if any_otel && debug {
            errln!(
                "telemetry: flushing exporters (per-provider timeout {}ms; \
                 set ASPECT_TELEMETRY_SHUTDOWN_TIMEOUT_MS to override)",
                timeout.as_millis()
            );
        }
        let start = std::time::Instant::now();

        let mut errors = shutdown_report(
            "tracer",
            self.tracer_provider.shutdown_with_timeout(timeout),
            None,
        );
        if let Some(loss) = self.span_buffer.loss() {
            let tally = self.span_buffer.tally();
            for line in span_loss_report(loss, tally.first_error(), self.queue_size) {
                errln!("telemetry: {line}");
            }
        }
        if let Ok(mut slot) = LATE_METER_PROVIDER.lock() {
            if let Some((mp, export_error)) = slot.take() {
                let shutdown = mp.shutdown_with_timeout(timeout);
                errors.extend(shutdown_report("meter", shutdown, export_error.get()));
            }
        }
        let shutdown = self.logger_provider.shutdown_with_timeout(timeout);
        let log_error = LOG_BUFFER.get().and_then(BufferingLogExporter::first_error);
        errors.extend(shutdown_report("logger", shutdown, log_error));
        let log_dropped = LOG_BUFFER.get().and_then(BufferingLogExporter::dropped);
        if let Some(line) = log_loss_report(log_dropped.unwrap_or(0), self.log_queue_size) {
            errln!("telemetry: {line}");
        }

        if any_otel {
            let elapsed_ms = start.elapsed().as_millis();
            if errors.is_empty() {
                if debug {
                    errln!("telemetry: flush complete in {}ms", elapsed_ms);
                }
            } else {
                // Always surface errors — visibility gap, not a build failure.
                errln!(
                    "telemetry: exporting or flushing failed (flush took {}ms); \
                     some records may have been dropped (this does not affect \
                     the task exit code)",
                    elapsed_ms
                );
                for err in errors {
                    errln!("  {}", err);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axl_runtime::engine::telemetry::{FileFormat, Signals};
    use opentelemetry::trace::TraceContextExt as _;
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;

    /// Process-wide lock serializing tests that touch shared globals
    /// (`SINKS`, `EVENT_BUFFER`, `BUFFER_DRAINED`). Cargo runs unit tests
    /// in parallel by default; concurrent mutation of these statics
    /// produces flaky failures that don't reproduce in single-threaded
    /// runs.
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_test() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn env_with(var: &'static str, value: &'static str) -> impl Fn(&str) -> Option<String> {
        move |name| (name == var).then(|| value.to_owned())
    }

    fn otlp_spec(attributes: &[(&str, &str)]) -> OtlpSpec {
        OtlpSpec {
            url: "https://collector.example:4317".to_owned(),
            protocol: OtlpProtocol::Grpc,
            headers: Default::default(),
            signals: Signals::all(),
            resource_attributes: attributes
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    #[test]
    fn metrics_carry_a_metric_exporters_resource_attributes() {
        let (attributes, conflicts) =
            metric_resource_attributes(&[otlp_spec(&[("deployment.environment", "ci")])]);
        assert!(conflicts.is_empty());
        let resource = merged_resource(&attributes);
        assert_eq!(
            resource.get(&opentelemetry::Key::new("deployment.environment")),
            Some(opentelemetry::Value::from("ci"))
        );
        assert_eq!(
            resource.get(&opentelemetry::Key::new("service.name")),
            Some(opentelemetry::Value::from("aspect-cli"))
        );
    }

    #[test]
    fn metric_resource_attributes_merge_across_exporters() {
        let (attributes, conflicts) = metric_resource_attributes(&[
            otlp_spec(&[("team", "build"), ("region", "us")]),
            otlp_spec(&[("team", "build"), ("tenant", "acme")]),
        ]);
        assert!(conflicts.is_empty());
        assert_eq!(
            attributes.into_iter().collect::<Vec<_>>(),
            [("region", "us"), ("team", "build"), ("tenant", "acme")]
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
        );
    }

    #[test]
    fn the_first_metric_exporter_wins_a_conflicting_attribute() {
        let (attributes, conflicts) = metric_resource_attributes(&[
            otlp_spec(&[("deployment.environment", "ci")]),
            otlp_spec(&[("deployment.environment", "prod")]),
        ]);
        assert_eq!(attributes["deployment.environment"], "ci");
        assert_eq!(
            conflicts.into_iter().collect::<Vec<_>>(),
            ["deployment.environment"]
        );
    }

    #[test]
    fn metrics_default_to_delta_unless_preference_set() {
        assert_eq!(metric_temporality(|_| None), Some(Temporality::Delta));
        let env = env_with(
            opentelemetry_otlp::OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE,
            "cumulative",
        );
        assert_eq!(metric_temporality(env), None);
    }

    #[test]
    fn span_batch_settings_default_unless_env_sets_a_number() {
        let q = OTEL_BSP_MAX_QUEUE_SIZE;
        assert_eq!(env_usize(|_| None, q, SPAN_QUEUE_SIZE), SPAN_QUEUE_SIZE);
        assert_eq!(env_usize(env_with(q, "100"), q, SPAN_QUEUE_SIZE), 100);
        assert_eq!(
            env_usize(env_with(q, "lots"), q, SPAN_QUEUE_SIZE),
            SPAN_QUEUE_SIZE
        );
    }

    #[test]
    fn span_loss_report_names_the_setting_for_each_loss() {
        assert!(span_loss_report(SpanLoss::default(), None, 10).is_empty());
        let lines = span_loss_report(
            SpanLoss {
                queued: 3,
                evicted: 0,
                failed: 2,
            },
            Some("Unauthenticated"),
            10,
        );
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("3 span(s)") && lines[0].contains("OTEL_BSP_MAX_QUEUE_SIZE"));
        assert!(lines[1].starts_with("2 span(s) failed"));
        assert_eq!(lines[2], "first span export error: Unauthenticated");
    }

    #[test]
    fn shutdown_report_keeps_the_shutdown_and_export_errors_apart() {
        use opentelemetry_sdk::error::OTelSdkError;
        assert!(shutdown_report("meter", Ok(()), None).is_empty());
        assert_eq!(
            shutdown_report("meter", Ok(()), Some("Unauthenticated")),
            ["meter: first export error: Unauthenticated"],
            "an export that failed mid-run is reported after a clean shutdown"
        );
        assert_eq!(
            shutdown_report(
                "logger",
                Err(OTelSdkError::InternalFailure("Failed to shutdown".into())),
                Some("Unavailable")
            ),
            [
                "logger: Operation failed: Failed to shutdown",
                "logger: first export error: Unavailable",
            ]
        );
    }

    #[test]
    fn metric_interval_defaults_unless_env_set() {
        assert_eq!(
            metric_export_interval(|_| None),
            Some(METRIC_EXPORT_INTERVAL)
        );
        let env = env_with(
            opentelemetry_sdk::metrics::OTEL_METRIC_EXPORT_INTERVAL,
            "5000",
        );
        assert_eq!(metric_export_interval(env), None);
    }

    fn sample_event_fields() -> VisitedFields {
        VisitedFields {
            message: "build.cancel".to_string(),
            description: "user requested cancel".to_string(),
            category: "bazel.runner".to_string(),
            error: "ctrl-c".to_string(),
            fields: r#"{"cancelling":true}"#.to_string(),
            level: "WARN".to_string(),
        }
    }

    fn sample_log_fields() -> VisitedFields {
        VisitedFields {
            message: "loaded module foo".to_string(),
            ..VisitedFields::default()
        }
    }

    #[test]
    fn compact_log_renders_message_only() {
        let v = sample_log_fields();
        let s = format_compact(RecordKind::Log, &v);
        assert_eq!(s, "loaded module foo");
    }

    #[test]
    fn compact_event_renders_full_line() {
        let v = sample_event_fields();
        let s = format_compact(RecordKind::Event, &v);
        // `LEVEL name [category] "description" error="…" fields=…`
        assert_eq!(
            s,
            r#"WARN build.cancel [bazel.runner] "user requested cancel" error="ctrl-c" fields={"cancelling":true}"#
        );
    }

    #[test]
    fn compact_event_leaves_out_the_info_level() {
        let v = VisitedFields {
            message: "boot".to_string(),
            level: "INFO".to_string(),
            ..VisitedFields::default()
        };
        assert_eq!(format_compact(RecordKind::Event, &v), "boot");
    }

    #[test]
    fn compact_event_elides_empty_slots() {
        let v = VisitedFields {
            message: "boot".to_string(),
            ..VisitedFields::default()
        };
        let s = format_compact(RecordKind::Event, &v);
        assert_eq!(s, "boot");
    }

    #[test]
    fn jsonl_log_has_expected_keys() {
        let v = sample_log_fields();
        let s = format_jsonl(RecordKind::Log, &v);
        let parsed: serde_json::Value = serde_json::from_str(&s).unwrap();
        let obj = parsed.as_object().unwrap();
        assert_eq!(obj["kind"], "log");
        assert_eq!(obj["message"], "loaded module foo");
        // RFC3339 timestamp present and well-formed.
        let ts = obj["ts"].as_str().unwrap();
        assert!(ts.contains('T'), "ts not RFC3339: {}", ts);
    }

    #[test]
    fn jsonl_event_has_expected_keys() {
        let v = sample_event_fields();
        let s = format_jsonl(RecordKind::Event, &v);
        let parsed: serde_json::Value = serde_json::from_str(&s).unwrap();
        let obj = parsed.as_object().unwrap();
        assert_eq!(obj["kind"], "event");
        assert_eq!(obj["name"], "build.cancel");
        assert_eq!(obj["description"], "user requested cancel");
        assert_eq!(obj["category"], "bazel.runner");
        assert_eq!(obj["error"], "ctrl-c");
        assert_eq!(obj["fields"], serde_json::json!({"cancelling": true}));
        assert_eq!(obj["level"], "WARN");
    }

    #[test]
    fn jsonl_event_omits_empty_optional_slots() {
        let v = VisitedFields {
            message: "minimal".to_string(),
            ..VisitedFields::default()
        };
        let s = format_jsonl(RecordKind::Event, &v);
        let parsed: serde_json::Value = serde_json::from_str(&s).unwrap();
        let obj = parsed.as_object().unwrap();
        assert_eq!(obj["name"], "minimal");
        assert!(!obj.contains_key("description"));
        assert!(!obj.contains_key("category"));
        assert!(!obj.contains_key("error"));
        assert!(!obj.contains_key("fields"));
    }

    #[test]
    fn a_sink_writes_only_the_kinds_it_takes() {
        let dir = tempfile::tempdir().unwrap();
        let sink = |name: &str, logs: bool, events: bool| {
            let path = dir.path().join(name);
            let f = std::fs::File::create(&path).unwrap();
            let sink = Sink {
                writer: SinkWriter::File(std::sync::Mutex::new(f)),
                format: FileFormat::Compact,
                logs,
                events,
            };
            write_event_to_sink(&sink, RecordKind::Log, &sample_log_fields());
            write_event_to_sink(&sink, RecordKind::Event, &sample_event_fields());
            std::fs::read_to_string(path).unwrap()
        };
        let both = sink("both", true, true);
        assert!(both.contains("loaded module foo") && both.contains("build.cancel"));
        let logs = sink("logs", true, false);
        assert!(logs.contains("loaded module foo") && !logs.contains("build.cancel"));
        let events = sink("events", false, true);
        assert!(!events.contains("loaded module foo") && events.contains("build.cancel"));
    }

    #[test]
    fn a_console_sink_prints_events_under_traces_or_logs() {
        let signals = |traces, logs, metrics| Signals {
            traces,
            logs,
            metrics,
        };
        let traces = console_sink(signals(true, false, true)).expect("a sink for traces");
        assert!(traces.events && !traces.logs);
        let logs = console_sink(signals(false, true, false)).expect("a sink for logs");
        assert!(logs.events && logs.logs);
        assert!(console_sink(signals(false, false, true)).is_none());
    }

    #[test]
    fn log_loss_report_names_the_setting() {
        assert_eq!(log_loss_report(0, 10), None);
        let line = log_loss_report(3, 10).expect("a report");
        assert!(line.starts_with("3 log record(s)") && line.contains("OTEL_BLRP_MAX_QUEUE_SIZE"));
    }

    /// Emit `f`'s `axl.event`s through an `AxlEventLayer` inside a span, and
    /// return the records an in-memory exporter received and the span's
    /// trace and span IDs.
    fn emit_axl_events(
        f: impl FnOnce(),
    ) -> (
        Vec<opentelemetry_sdk::logs::in_memory_exporter::LogDataWithResource>,
        opentelemetry::trace::SpanContext,
    ) {
        use opentelemetry_sdk::logs::InMemoryLogExporter;
        let exporter = InMemoryLogExporter::default();
        let logger_provider = SdkLoggerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let tracer_provider = SdkTracerProvider::builder().build();
        let subscriber = tracing_subscriber::registry()
            .with(
                OpenTelemetryLayer::new(tracer_provider.tracer("test"))
                    .with_filter(filter::filter_fn(|m| m.target() != "axl.event")),
            )
            .with(AxlEventLayer {
                logger: logger_provider.logger("axl"),
            });
        let span_context = tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("task");
            let _entered = span.enter();
            f();
            span.context().span().span_context().clone()
        });
        (exporter.get_emitted_logs().unwrap(), span_context)
    }

    #[test]
    fn an_axl_event_becomes_a_log_based_event() {
        let (logs, span) = emit_axl_events(|| {
            tracing::warn!(
                target: "axl.event",
                message = "deploy.finished",
                description = %"deployed api",
                category = %"deploy",
                error = %"one region lagged",
                fields = %r#"{"service":"api","retries":2,"ratio":0.5,"skip":null,"tags":["a",null,"b"],"jobs":[{"name":"lint","ok":true}]}"#,
            );
        });
        assert_eq!(logs.len(), 1);
        let record = &logs[0].record;
        assert_eq!(record.event_name(), Some("deploy.finished"));
        assert_eq!(record.severity_number(), Some(Severity::Warn));
        assert_eq!(record.severity_text(), Some("WARN"));
        assert_eq!(record.body(), Some(&AnyValue::from("deployed api")));
        let attributes: BTreeMap<String, AnyValue> = record
            .attributes_iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        assert_eq!(attributes["service"], AnyValue::from("api"));
        assert_eq!(attributes["retries"], AnyValue::Int(2));
        assert_eq!(attributes["ratio"], AnyValue::Double(0.5));
        assert!(!attributes.contains_key("skip"));
        assert_eq!(
            attributes["tags"],
            AnyValue::ListAny(Box::new(vec![AnyValue::from("a"), AnyValue::from("b")])),
            "a null in a list is left out"
        );
        assert_eq!(attributes["axl.category"], AnyValue::from("deploy"));
        assert_eq!(
            attributes["exception.message"],
            AnyValue::from("one region lagged")
        );
        let AnyValue::ListAny(jobs) = &attributes["jobs"] else {
            panic!("jobs: {:?}", attributes["jobs"]);
        };
        let AnyValue::Map(job) = &jobs[0] else {
            panic!("job: {:?}", jobs[0]);
        };
        assert_eq!(job[&Key::from("name")], AnyValue::from("lint"));
        assert_eq!(job[&Key::from("ok")], AnyValue::Boolean(true));
        let trace = record.trace_context().expect("trace context");
        assert!(span.is_valid());
        assert_eq!(trace.trace_id, span.trace_id());
        assert_eq!(trace.span_id, span.span_id());
    }

    #[test]
    fn an_axl_event_without_optional_slots_has_no_body_or_attributes() {
        let (logs, _) = emit_axl_events(|| {
            tracing::info!(
                target: "axl.event",
                message = "boot",
                description = %"",
                category = %"",
                error = %"",
                fields = %"",
            );
        });
        let record = &logs[0].record;
        assert_eq!(record.event_name(), Some("boot"));
        assert_eq!(record.severity_number(), Some(Severity::Info));
        assert_eq!(record.body(), None);
        assert_eq!(record.attributes_iter().count(), 0);
    }

    fn attributes_of(v: &VisitedFields, name: &str) -> BTreeMap<String, AnyValue> {
        let attributes = event_attributes(v, name);
        let map: BTreeMap<String, AnyValue> = attributes
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        assert_eq!(
            map.len(),
            attributes.len(),
            "duplicate keys: {attributes:?}"
        );
        map
    }

    #[test]
    fn a_slot_wins_over_a_field_of_the_same_name() {
        let v = VisitedFields {
            message: "deploy".to_string(),
            category: "deploy".to_string(),
            fields: r#"{"axl.category":"mine","exception.message":"kept","n":1}"#.to_string(),
            ..VisitedFields::default()
        };
        let attributes = attributes_of(&v, "deploy");
        assert_eq!(attributes["axl.category"], AnyValue::from("deploy"));
        assert_eq!(
            attributes["exception.message"],
            AnyValue::from("kept"),
            "a field keeps a slot's name when that slot is empty"
        );
        assert_eq!(attributes["n"], AnyValue::Int(1));
    }

    #[test]
    fn an_overflowed_event_keeps_its_name_as_an_attribute() {
        let v = VisitedFields {
            message: "deploy.api".to_string(),
            fields: r#"{"axl.event.name":"mine"}"#.to_string(),
            ..VisitedFields::default()
        };
        let attributes = attributes_of(&v, OVERFLOW_EVENT_NAME);
        assert_eq!(attributes["axl.event.name"], AnyValue::from("deploy.api"));
        assert_eq!(
            attributes_of(&v, "deploy.api")["axl.event.name"],
            AnyValue::from("mine"),
            "a field keeps the name when the event's own name fits"
        );
    }

    #[test]
    fn fields_that_are_not_a_json_object_are_kept_as_text() {
        let v = VisitedFields {
            message: "deploy".to_string(),
            fields: "[1,2]".to_string(),
            ..VisitedFields::default()
        };
        let attributes = attributes_of(&v, "deploy");
        assert_eq!(attributes["axl.fields"], AnyValue::from("[1,2]"));
        assert_eq!(attributes.len(), 1);
    }

    #[test]
    fn event_names_are_interned_up_to_the_cap() {
        let mut names = BTreeSet::new();
        let a = intern_event_name(&mut names, "a", 2);
        assert!(std::ptr::eq(a, intern_event_name(&mut names, "a", 2)));
        assert_eq!(intern_event_name(&mut names, "b", 2), "b");
        assert_eq!(intern_event_name(&mut names, "c", 2), OVERFLOW_EVENT_NAME);
        assert_eq!(intern_event_name(&mut names, "a", 2), "a");
        assert_eq!(names.len(), 2);
    }

    #[test]
    fn json_numbers_past_i64_become_doubles() {
        let big = serde_json::json!(u64::MAX);
        assert_eq!(any_value(big), Some(AnyValue::Double(u64::MAX as f64)));
        assert_eq!(any_value(serde_json::Value::Null), None);
    }

    #[test]
    fn activate_file_spec_with_path_creates_file() {
        let _g = lock_test();
        // Path destination opens the file in append+create mode. We call
        // `activate_file_spec` directly to avoid touching the global
        // SINKS list (which would leak across tests). Verify the file
        // exists and the SinkWriter is the File variant.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trace.jsonl");
        let spec = axl_runtime::engine::telemetry::FileSpec {
            destination: axl_runtime::engine::telemetry::FileDestination::Path(path.clone()),
            format: FileFormat::Jsonl,
            signals: Signals::all(),
            resource_attributes: Default::default(),
        };
        // `activate_file_spec` pushes into SINKS — we drain after to
        // avoid leaking into other tests.
        activate_file_spec(&spec).unwrap();
        assert!(path.exists(), "expected file at {:?}", path);
        // Verify the freshly-pushed sink writes through.
        if let Ok(mut sinks) = SINKS.lock() {
            let sink = sinks.last().expect("sink was pushed");
            sink.writer.write_line(b"hello-from-test");
            // Drop our entry so subsequent tests start clean.
            sinks.pop();
        }
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("hello-from-test"), "got: {:?}", contents);
    }

    #[test]
    fn buffered_event_replays_into_late_installed_sink() {
        let _g = lock_test();
        use std::sync::atomic::Ordering;

        // Reset shared state before driving the scenario.
        BUFFER_DRAINED.store(false, Ordering::Relaxed);
        if let Ok(mut g) = SINKS.lock() {
            g.clear();
        }
        if let Ok(mut g) = EVENT_BUFFER.lock() {
            g.clear();
        }

        // Simulate a phase-1-3 event landing before any sink is
        // registered: push directly into the buffer.
        if let Ok(mut buf) = EVENT_BUFFER.lock() {
            buf.push(BufferedEvent {
                kind: RecordKind::Event,
                fields: VisitedFields {
                    message: "phase1.event".to_string(),
                    description: "buffered".to_string(),
                    ..VisitedFields::default()
                },
            });
        }

        // Now register a file sink (mirrors `install_late_exporters`'s
        // `activate_file_spec` step) and drain. The buffered event
        // should appear in the file.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("buffered.txt");
        let spec = axl_runtime::engine::telemetry::FileSpec {
            destination: axl_runtime::engine::telemetry::FileDestination::Path(path.clone()),
            format: FileFormat::Compact,
            signals: Signals::all(),
            resource_attributes: Default::default(),
        };
        activate_file_spec(&spec).unwrap();
        drain_buffer_to_sinks();

        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(
            contents.contains("phase1.event"),
            "expected buffered event in file, got: {:?}",
            contents
        );
        assert!(
            contents.contains("\"buffered\""),
            "expected description rendered, got: {:?}",
            contents
        );

        // Subsequent drain calls must be idempotent.
        drain_buffer_to_sinks();

        // Cleanup so other tests start clean.
        if let Ok(mut g) = SINKS.lock() {
            g.clear();
        }
        BUFFER_DRAINED.store(false, Ordering::Relaxed);
    }

    #[test]
    fn discard_buffer_drops_pending_events_and_blocks_further_buffering() {
        let _g = lock_test();
        use std::sync::atomic::Ordering;

        // Reset state.
        BUFFER_DRAINED.store(false, Ordering::Relaxed);
        if let Ok(mut g) = EVENT_BUFFER.lock() {
            g.clear();
        }

        // Push something to the buffer.
        if let Ok(mut buf) = EVENT_BUFFER.lock() {
            buf.push(BufferedEvent {
                kind: RecordKind::Log,
                fields: VisitedFields {
                    message: "to-be-dropped".to_string(),
                    ..VisitedFields::default()
                },
            });
        }

        discard_buffer();

        // Buffer is empty, drained flag is set.
        let buf_len = EVENT_BUFFER.lock().map(|g| g.len()).unwrap_or(usize::MAX);
        assert_eq!(buf_len, 0, "discard_buffer should clear the buffer");
        assert!(
            BUFFER_DRAINED.load(Ordering::Relaxed),
            "discard_buffer should set BUFFER_DRAINED"
        );

        // Cleanup.
        BUFFER_DRAINED.store(false, Ordering::Relaxed);
    }

    #[test]
    fn activate_file_spec_with_missing_dir_fails() {
        let spec = axl_runtime::engine::telemetry::FileSpec {
            destination: axl_runtime::engine::telemetry::FileDestination::Path(
                "/nonexistent/dir/that/should/not/exist/trace.jsonl".into(),
            ),
            format: FileFormat::Compact,
            signals: Signals::all(),
            resource_attributes: Default::default(),
        };
        let res = activate_file_spec(&spec);
        assert!(
            res.is_err(),
            "expected error for missing dir, got: {:?}",
            res
        );
    }
}
