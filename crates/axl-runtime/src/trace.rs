use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};

use allocative::Allocative;
use starlark::any::ProvidesStaticType;
use starlark::environment::GlobalsBuilder;
use starlark::environment::Methods;
use starlark::environment::MethodsBuilder;
use starlark::environment::MethodsStatic;
use starlark::eval::Arguments;
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values::Heap;
use starlark::values::NoSerialize;
use starlark::values::StarlarkValue;
use starlark::values::StringValue;
use starlark::values::Value;
use starlark::values::ValueLike;
use starlark::values::dict::UnpackDictEntries;
use starlark::values::none::NoneOr;
use starlark::values::starlark_value;
use starlark::values::tuple::UnpackTuple;

/// True while telemetry routing is potentially live: `true` from process
/// start so the trace builtins emit during phases 1-3 (the buffering layer
/// captures them for replay), and either kept `true` after phase 3 if any
/// exporter was registered (OTLP or file/stderr) or flipped to `false` if
/// none were. Drives the cheap-skip fast-path for `trace.log` / `trace.event`
/// after late init.
static ACTIVE: AtomicBool = AtomicBool::new(true);

/// Mark telemetry as active. Called by `ctx.telemetry.exporters.add(...)`.
/// Idempotent.
pub fn enable() {
    ACTIVE.store(true, Ordering::Relaxed);
}

/// Mark telemetry as permanently inactive for the rest of the run. Called
/// by the runtime after phase 3 if no exporter was registered.
pub fn disable() {
    ACTIVE.store(false, Ordering::Relaxed);
}

/// True when telemetry routing is live. The host's subscriber chain
/// decides what to do with emitted events (stderr, OTel pipeline, both,
/// neither — but if neither, this returns `false`).
pub fn enabled() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// Rust-side debug line, the counterpart of AXL's `debug()`: a log record on
/// the `axl.log` target for the registered exporters, and a `DEBUG:` line
/// ([`crate::diag::debug`]) at the `debug` verbose level. Takes `format!`
/// arguments.
#[macro_export]
macro_rules! trace {
    ($($arg:tt)*) => {{
        if $crate::trace::enabled() {
            ::tracing::trace!(target: "axl.log", $($arg)*);
        }
        if $crate::diag::debugging() {
            $crate::diag::debug(&format!($($arg)*));
        }
    }};
}

/// `Display` adapter that renders `Some(s)` as `s` and `None` as the empty
/// string. Used to keep optional `tracing` event fields free of the literal
/// `"None"` debug output when not set by the caller.
struct OptStr<'a>(Option<&'a str>);

impl fmt::Display for OptStr<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(s) => f.write_str(s),
            None => Ok(()),
        }
    }
}

/// The `fields` of `trace.event` as a JSON object: each value as JSON, or as
/// its `repr()` string where JSON cannot encode it (a function, say). Empty
/// when there are no fields.
fn fields_json<'v>(fields: Option<UnpackDictEntries<StringValue<'v>, Value<'v>>>) -> String {
    let Some(fields) = fields else {
        return String::new();
    };
    let mut obj = serde_json::Map::new();
    for (key, value) in fields.entries {
        let json = value.to_json_value().unwrap_or_else(|_| {
            let mut repr = String::new();
            value.collect_repr(&mut repr);
            serde_json::Value::String(repr)
        });
        obj.insert(key.as_str().to_owned(), json);
    }
    serde_json::Value::Object(obj).to_string()
}

/// The severity a `trace.event` `level` names.
fn parse_level(level: &str) -> anyhow::Result<tracing::Level> {
    Ok(match level {
        "trace" => tracing::Level::TRACE,
        "debug" => tracing::Level::DEBUG,
        "info" => tracing::Level::INFO,
        "warn" => tracing::Level::WARN,
        "error" => tracing::Level::ERROR,
        other => anyhow::bail!(
            "trace.event: level must be one of \"trace\", \"debug\", \"info\", \"warn\", \"error\"; got {other:?}"
        ),
    })
}

/// Emit one `axl.event` record at `level`. The host turns it into an OTel log
/// record (see `crates/aspect-cli/src/trace.rs`); the field names are that
/// contract: `message` is the event name, `description` the human-readable
/// message, `fields` a JSON object (or empty).
fn emit_event(
    name: &str,
    level: tracing::Level,
    message: Option<&str>,
    category: Option<&str>,
    error: Option<&str>,
    fields: &str,
) {
    let descr = OptStr(message);
    let cat = OptStr(category);
    let err = OptStr(error);
    macro_rules! emit {
        ($macro:ident) => {
            tracing::$macro!(
                target: "axl.event",
                message = name,
                description = %descr,
                category = %cat,
                error = %err,
                fields = %fields,
            )
        };
    }
    match level {
        tracing::Level::TRACE => emit!(trace),
        tracing::Level::DEBUG => emit!(debug),
        tracing::Level::INFO => emit!(info),
        tracing::Level::WARN => emit!(warn),
        tracing::Level::ERROR => emit!(error),
    }
}

/// `trace` namespace.
///
/// Entry points:
///
/// * `trace(*args)` / `trace.log(*args)`: a free-form log line. The bare
///   call is an alias for `trace.log`. Prints nothing itself: a file or
///   console exporter of `logs` (`OTEL_LOGS_EXPORTER=console`) prints it,
///   and with OTLP active (any endpoint registered via
///   `ctx.telemetry.exporters.add(...)`) it emits as a `Severity::Trace`
///   LogRecord. `debug()` in `lib/environment.axl` adds a `DEBUG:` line.
///   Keyword arguments are not accepted on the log path; route structured
///   data through `trace.event`.
/// * `trace.event(name, *, message=None, level="info", category=None, error=None, fields=None)`:
///   a structured event, an OpenTelemetry log-based event (`axl.event`
///   target), which is a log record named `name` at `level`, with `message`
///   as its body and each `fields` entry as an attribute. An OTLP exporter of
///   `logs` sends it, tied to the active span; a file exporter of `logs`
///   writes it; a console exporter of `traces` or `logs` (`ASPECT_DEBUG=1`,
///   `OTEL_LOGS_EXPORTER=console`) prints a compact line to stderr.
/// * `trace.enabled`: `True` when either sink is active.
#[derive(Debug, Clone, Copy, ProvidesStaticType, NoSerialize, Allocative)]
pub struct Trace;

impl fmt::Display for Trace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<trace>")
    }
}

starlark_simple_value!(Trace);

#[starlark_value(type = "trace")]
impl<'v> StarlarkValue<'v> for Trace {
    fn invoke(
        &self,
        _me: Value<'v>,
        args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        // Bare `trace(...)` is an alias for `trace.log(...)`. Reject
        // kwargs so callers don't accidentally produce log records when
        // they meant `trace.event(...)`.
        if !args.names_map()?.is_empty() {
            return Err(starlark::Error::new_kind(starlark::ErrorKind::Function(
                anyhow::anyhow!(
                    "trace(...) takes no keyword arguments; use trace.event(name, ...) for structured events"
                ),
            )));
        }
        if !enabled() {
            return Ok(Value::new_none());
        }
        let heap = eval.heap();
        let mut buf = String::new();
        for (i, v) in args.positions(heap)?.enumerate() {
            if i > 0 {
                buf.push(' ');
            }
            v.collect_str(&mut buf);
        }
        tracing::trace!(target: "axl.log", "{}", buf);
        Ok(Value::new_none())
    }

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("trace_methods", trace_methods);
        Some(RES.methods())
    }

    fn get_attr(&self, attr: &str, _heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "enabled" => Some(Value::new_bool(enabled())),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        vec!["enabled".to_owned(), "log".to_owned(), "event".to_owned()]
    }
}

#[starlark_module]
fn trace_methods(registry: &mut MethodsBuilder) {
    /// Emit a free-form log line. Positional args are stringified and
    /// joined by spaces. Routed through `tracing` on the `axl.log` target;
    /// the host's subscriber chain decides where it lands (a file or
    /// console sink of `logs`, the OTel logs bridge when an OTLP endpoint
    /// is registered). Prints nothing itself; see `debug()` in
    /// `lib/environment.axl`.
    fn log<'v>(
        this: Value<'v>,
        #[starlark(args)] args: UnpackTuple<Value<'v>>,
    ) -> anyhow::Result<starlark::values::none::NoneType> {
        let _ = this;
        if !enabled() {
            return Ok(starlark::values::none::NoneType);
        }
        let mut buf = String::new();
        for (i, v) in args.items.iter().enumerate() {
            if i > 0 {
                buf.push(' ');
            }
            v.collect_str(&mut buf);
        }
        tracing::trace!(target: "axl.log", "{}", buf);
        Ok(starlark::values::none::NoneType)
    }

    /// Emit a structured event: an OpenTelemetry log-based event, which an
    /// exporter of `logs` receives as a log record tied to the active span.
    ///
    /// `name` identifies what happened (machine-readable, a fixed string such
    /// as `"deploy.finished"`), and becomes the record's event name.
    /// `message` is an optional human-readable string, the record's body.
    /// `level` is its severity: `"trace"`, `"debug"`, `"info"` (default),
    /// `"warn"` or `"error"`. `category` records who emitted it (a feature,
    /// plugin or hook) and `error` describes a failure; they become the
    /// `axl.category` and `exception.message` attributes, and win over a
    /// `fields` entry of the same name. `fields` is a dict of everything
    /// else: each entry becomes an attribute, nested dicts and lists
    /// included, and a value JSON cannot encode is sent as its `repr()`
    /// string. A `None`, at any depth, is left out of the record, since an
    /// attribute can't be null; a `jsonl` file exporter keeps it.
    ///
    /// ```starlark
    /// trace.event("deploy.finished", level = "warn", fields = {
    ///     "service": "api",
    ///     "retries": 2,
    ///     "regions": ["us-east-1", "eu-west-1"],
    /// })
    /// ```
    fn event<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] name: &str,
        #[starlark(require = named, default = NoneOr::None)] message: NoneOr<&'v str>,
        #[starlark(require = named, default = "info")] level: &str,
        #[starlark(require = named, default = NoneOr::None)] category: NoneOr<&'v str>,
        #[starlark(require = named, default = NoneOr::None)] error: NoneOr<&'v str>,
        #[starlark(require = named, default = NoneOr::None)] fields: NoneOr<
            UnpackDictEntries<StringValue<'v>, Value<'v>>,
        >,
    ) -> anyhow::Result<starlark::values::none::NoneType> {
        let _ = this;
        let level = parse_level(level)?;
        if !enabled() {
            return Ok(starlark::values::none::NoneType);
        }
        emit_event(
            name,
            level,
            message.into_option(),
            category.into_option(),
            error.into_option(),
            &fields_json(fields.into_option()),
        );
        Ok(starlark::values::none::NoneType)
    }
}

#[starlark_module]
pub fn register_globals(globals: &mut GlobalsBuilder) {
    const trace: Trace = Trace;
}

/// Process-wide lock serializing all trace-touching tests: they share the
/// global `ACTIVE` flag and the `tracing` crate's per-callsite interest
/// cache. A test that hits a callsite without taking the lock can still race
/// the cache; `telemetry_tests::install_interest_floor` keeps that from
/// silencing a recorder.
#[cfg(test)]
static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::TEST_LOCK;
    use crate::axl_eval;

    fn lock_test() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn trace_log_returns_none() {
        let _g = lock_test();
        let result = axl_eval!(r#"trace.log("hello", 1)"#).unwrap();
        assert_eq!(result, "None");
    }

    #[test]
    fn trace_event_minimal_returns_none() {
        let _g = lock_test();
        let result = axl_eval!(r#"trace.event("evt.name")"#).unwrap();
        assert_eq!(result, "None");
    }

    #[test]
    fn trace_event_full_returns_none() {
        let _g = lock_test();
        let result = axl_eval!(
            r#"trace.event(
                "evt.name",
                message = "human readable",
                category = "axl.test",
                error = None,
                fields = {"k": 1, "v": [1, 2]},
            )"#,
        )
        .unwrap();
        assert_eq!(result, "None");
    }

    #[test]
    fn trace_event_requires_string_name() {
        let _g = lock_test();
        let err = axl_eval!(r#"trace.event(42)"#);
        assert!(err.is_err());
    }

    #[test]
    fn trace_event_rejects_unknown_kwarg() {
        let _g = lock_test();
        let err = axl_eval!(r#"trace.event("foo", severity = "warn")"#);
        assert!(err.is_err());
    }

    #[test]
    fn trace_event_rejects_unknown_level() {
        let _g = lock_test();
        let err = axl_eval!(r#"trace.event("foo", level = "fatal")"#).unwrap_err();
        assert!(
            err.to_string().contains("level must be one of"),
            "got: {err}"
        );
    }

    #[test]
    fn trace_event_rejects_non_dict_fields() {
        let _g = lock_test();
        assert!(axl_eval!(r#"trace.event("foo", fields = [1, 2])"#).is_err());
        assert!(axl_eval!(r#"trace.event("foo", fields = {1: "a"})"#).is_err());
    }

    #[test]
    fn trace_event_does_not_accept_bare_kwargs() {
        // Old API: `trace.event("name", k = v)` no longer works — kwargs
        // must go through the `fields = {...}` slot under the new shape.
        let _g = lock_test();
        let err = axl_eval!(r#"trace.event("name", random_key = 1)"#);
        assert!(err.is_err());
    }

    #[test]
    fn trace_bare_call_aliases_log() {
        let _g = lock_test();
        let result = axl_eval!(r#"trace("hello", 1)"#).unwrap();
        assert_eq!(result, "None");
    }

    #[test]
    fn trace_bare_call_rejects_kwargs() {
        let _g = lock_test();
        let err = axl_eval!(r#"trace("name", k = 1)"#);
        assert!(err.is_err());
    }
}

/// Telemetry-emission tests: install a minimal recording `tracing::Subscriber`
/// for the duration of each test and assert on what `trace.event` / `trace.log`
/// actually push into the tracing pipeline (target, level, fields). This
/// exercises the same path the OTel logs bridge consumes downstream.
#[cfg(test)]
pub(crate) mod telemetry_tests {
    use std::collections::BTreeMap;
    use std::fmt;
    use std::sync::{Arc, Mutex};

    use tracing::dispatcher::Dispatch;
    use tracing::field::{Field, Visit};
    use tracing::span;
    use tracing::{Event, Metadata, Subscriber};

    use crate::axl_eval;

    /// One `tracing` event as a recording subscriber saw it.
    #[derive(Debug, Clone)]
    pub(crate) struct Recorded {
        pub(crate) target: String,
        pub(crate) level: String,
        pub(crate) fields: BTreeMap<String, String>,
    }

    /// Captures every `Event` into a shared `Vec` so the test can assert
    /// after the eval. Spans are no-ops; we don't emit them from `trace.*`.
    struct Recorder {
        events: Arc<Mutex<Vec<Recorded>>>,
    }

    impl Subscriber for Recorder {
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            true
        }
        fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
            // Default `unwrap_or(LevelFilter::OFF)` would cause the
            // `level_enabled!` short-circuit in tracing's emit macros to
            // drop all our events before they reach this subscriber.
            Some(tracing::level_filters::LevelFilter::TRACE)
        }
        fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }
        fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
        fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
        fn event(&self, event: &Event<'_>) {
            let mut visitor = Collector::default();
            event.record(&mut visitor);
            self.events.lock().unwrap().push(Recorded {
                target: event.metadata().target().to_owned(),
                level: event.metadata().level().to_string(),
                fields: visitor.fields,
            });
        }
        fn enter(&self, _: &span::Id) {}
        fn exit(&self, _: &span::Id) {}
    }

    #[derive(Default)]
    struct Collector {
        fields: BTreeMap<String, String>,
    }

    impl Visit for Collector {
        fn record_str(&mut self, f: &Field, v: &str) {
            self.fields.insert(f.name().to_owned(), v.to_owned());
        }
        fn record_debug(&mut self, f: &Field, v: &dyn fmt::Debug) {
            self.fields.insert(f.name().to_owned(), format!("{:?}", v));
        }
        fn record_i64(&mut self, f: &Field, v: i64) {
            self.fields.insert(f.name().to_owned(), v.to_string());
        }
        fn record_u64(&mut self, f: &Field, v: u64) {
            self.fields.insert(f.name().to_owned(), v.to_string());
        }
        fn record_f64(&mut self, f: &Field, v: f64) {
            self.fields.insert(f.name().to_owned(), v.to_string());
        }
        fn record_bool(&mut self, f: &Field, v: bool) {
            self.fields.insert(f.name().to_owned(), v.to_string());
        }
    }

    /// A subscriber that wants every callsite `sometimes` and enables nothing.
    struct InterestFloor;

    impl Subscriber for InterestFloor {
        fn register_callsite(
            &self,
            _: &'static Metadata<'static>,
        ) -> tracing::subscriber::Interest {
            tracing::subscriber::Interest::sometimes()
        }
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            false
        }
        fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }
        fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
        fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
        fn event(&self, _: &Event<'_>) {}
        fn enter(&self, _: &span::Id) {}
        fn exit(&self, _: &span::Id) {}
    }

    /// Register [`InterestFloor`] for the rest of the test process. Idempotent.
    ///
    /// `tracing` caches a callsite's interest the first time any thread hits
    /// it, from a snapshot of the subscribers registered at that moment. A
    /// thread that first hits a callsite while [`capture_events`] registers its
    /// recorder can store `never` over the recorder's rebuild, and the recorder
    /// then misses that callsite's events. With this subscriber in every
    /// snapshot no callsite is cached as `never`, so each event asks the
    /// thread's current subscriber. `capture_events` and [`crate::test::eval`]
    /// both install it, so a thread reaching a callsite through either has
    /// installed it first.
    pub(crate) fn install_interest_floor() {
        static FLOOR: std::sync::OnceLock<Dispatch> = std::sync::OnceLock::new();
        FLOOR.get_or_init(|| Dispatch::new(InterestFloor));
    }

    use super::TEST_LOCK;

    /// Run `expr` with a recording subscriber installed. Returns whatever
    /// `tracing` events fired during the eval.
    ///
    /// Rebuilds the callsite-interest cache before running — without that,
    /// any callsite hit by a previous test under the no-op default
    /// subscriber stays cached as `Interest::never()` for the rest of the
    /// process and our recorder never gets asked.
    fn capture(expr: &str) -> Vec<Recorded> {
        capture_events(|| {
            axl_eval!(expr).unwrap();
        })
    }

    /// Run `f` with a recording subscriber installed, holding `TEST_LOCK`,
    /// and return the events it fired. For tests anywhere in the crate.
    pub(crate) fn capture_events(f: impl FnOnce()) -> Vec<Recorded> {
        install_interest_floor();
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        tracing::callsite::rebuild_interest_cache();
        let events = Arc::new(Mutex::new(Vec::new()));
        let recorder = Recorder {
            events: events.clone(),
        };
        let dispatch = Dispatch::new(recorder);
        tracing::dispatcher::with_default(&dispatch, f);
        let captured = events.lock().unwrap().clone();
        captured
    }

    #[test]
    fn event_minimal_lands_on_axl_event_at_info() {
        let evs = capture(r#"trace.event("evt.name")"#);
        assert_eq!(evs.len(), 1);
        let e = &evs[0];
        assert_eq!(e.target, "axl.event");
        assert_eq!(e.level, "INFO");
        // The event name rides on tracing's `message` field.
        assert_eq!(
            e.fields.get("message").map(|s| s.as_str()),
            Some("evt.name")
        );
        // Optional slots default to empty when not provided.
        assert_eq!(e.fields.get("description").map(|s| s.as_str()), Some(""));
        assert_eq!(e.fields.get("category").map(|s| s.as_str()), Some(""));
        assert_eq!(e.fields.get("error").map(|s| s.as_str()), Some(""));
        assert_eq!(e.fields.get("fields").map(|s| s.as_str()), Some(""));
    }

    #[test]
    fn event_carries_all_top_level_slots() {
        let evs = capture(
            r#"trace.event(
                "build.cancel",
                message = "user requested cancel",
                category = "bazel.runner",
                error = "ctrl-c",
                fields = {"cancelling": True, "n": 3},
            )"#,
        );
        assert_eq!(evs.len(), 1);
        let e = &evs[0];
        assert_eq!(e.target, "axl.event");
        assert_eq!(e.level, "INFO");
        // `name` lands on tracing's `message` field (the record's event
        // name); the user-facing `message` slot lands on `description` (its
        // body).
        assert_eq!(e.fields.get("message").unwrap(), "build.cancel");
        assert_eq!(
            e.fields.get("description").unwrap(),
            "user requested cancel"
        );
        assert_eq!(e.fields.get("category").unwrap(), "bazel.runner");
        assert_eq!(e.fields.get("error").unwrap(), "ctrl-c");
        assert_eq!(
            e.fields.get("fields").unwrap(),
            r#"{"cancelling":true,"n":3}"#
        );
    }

    #[test]
    fn event_level_sets_the_tracing_level() {
        for (level, want) in [
            ("trace", "TRACE"),
            ("debug", "DEBUG"),
            ("info", "INFO"),
            ("warn", "WARN"),
            ("error", "ERROR"),
        ] {
            let evs = capture(&format!(r#"trace.event("evt", level = "{level}")"#));
            assert_eq!(evs.len(), 1, "{level}");
            assert_eq!(evs[0].level, want);
        }
    }

    #[test]
    fn event_fields_keep_nesting_and_repr_what_json_cannot_encode() {
        let evs = capture(
            r#"trace.event("evt", fields = {
                "jobs": [{"name": "lint", "ok": True}],
                "none": None,
                "fn": len,
            })"#,
        );
        let f: serde_json::Value =
            serde_json::from_str(evs[0].fields.get("fields").unwrap()).unwrap();
        assert_eq!(f["jobs"][0]["name"], "lint");
        assert_eq!(f["jobs"][0]["ok"], true);
        assert!(f["none"].is_null());
        assert_eq!(f["fn"], "len");
    }

    #[test]
    fn log_lands_on_axl_log_at_trace_level() {
        let evs = capture(r#"trace.log("hello", "world", 42)"#);
        assert_eq!(evs.len(), 1);
        let e = &evs[0];
        assert_eq!(e.target, "axl.log");
        assert_eq!(e.level, "TRACE");
        // The log path uses the `tracing::trace!("{}", buf)` shape; the
        // formatted body lands on the `message` field.
        assert_eq!(
            e.fields.get("message").map(|s| s.as_str()),
            Some("hello world 42")
        );
    }

    #[test]
    fn bare_trace_call_emits_to_axl_log() {
        let evs = capture(r#"trace("alias", "for", "log")"#);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].target, "axl.log");
        assert_eq!(evs[0].level, "TRACE");
        assert_eq!(
            evs[0].fields.get("message").map(|s| s.as_str()),
            Some("alias for log")
        );
    }

    #[test]
    fn sanity_recorder_captures_direct_tracing_emit() {
        // Sanity: install the recorder and emit via `tracing::info!`
        // directly. If this fails, the issue is the subscriber wiring,
        // not axl_eval!.
        tracing::callsite::rebuild_interest_cache();
        let events = Arc::new(Mutex::new(Vec::new()));
        let recorder = Recorder {
            events: events.clone(),
        };
        let dispatch = Dispatch::new(recorder);
        tracing::dispatcher::with_default(&dispatch, || {
            tracing::info!(target: "test.direct", name = "hi");
        });
        let captured = events.lock().unwrap().clone();
        assert_eq!(captured.len(), 1, "got: {:?}", captured);
        assert_eq!(captured[0].target, "test.direct");
    }

    #[test]
    fn sanity_recorder_captures_emit_through_eval_runtime() {
        // Same sanity as above but the closure first creates a Tokio
        // runtime (matching `axl_eval!`) before emitting. Isolates whether
        // the tokio runtime creation displaces our dispatcher.
        tracing::callsite::rebuild_interest_cache();
        let events = Arc::new(Mutex::new(Vec::new()));
        let recorder = Recorder {
            events: events.clone(),
        };
        let dispatch = Dispatch::new(recorder);
        tracing::dispatcher::with_default(&dispatch, || {
            let rt = tokio::runtime::Runtime::new().unwrap();
            let _g = rt.enter();
            tracing::info!(target: "test.direct", name = "hi");
        });
        let captured = events.lock().unwrap().clone();
        assert_eq!(captured.len(), 1, "got: {:?}", captured);
    }

    #[test]
    fn no_event_when_otel_inactive() {
        // Take the lock manually so the disable/restore window can't race
        // with other capture-based tests touching the same global flag.
        install_interest_floor();
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        super::disable();
        // Inline the capture body to avoid re-entering TEST_LOCK.
        tracing::callsite::rebuild_interest_cache();
        let events = Arc::new(Mutex::new(Vec::new()));
        let recorder = Recorder {
            events: events.clone(),
        };
        let dispatch = Dispatch::new(recorder);
        tracing::dispatcher::with_default(&dispatch, || {
            axl_eval!(r#"trace.event("should.not.emit")"#).unwrap();
        });
        let captured = events.lock().unwrap().clone();
        super::enable();
        assert!(
            captured.is_empty(),
            "expected no events, got {:?}",
            captured
        );
    }
}
