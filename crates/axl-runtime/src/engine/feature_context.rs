use allocative::Allocative;
use derive_more::Display;

use starlark::environment::{Methods, MethodsBuilder, MethodsStatic};
use starlark::starlark_module;
use starlark::values::{
    AllocValue, Freeze, FreezeError, Freezer, FrozenValue, Heap, NoSerialize, ProvidesStaticType,
    StarlarkValue, Trace, Tracer, Value, ValueLike, starlark_value,
};

use super::aspect::Aspect;
use std::sync::Arc;

use super::cancellation::{Cancellation, Signals};
use super::http::Http;
use super::std::Std;
use crate::color::StreamColor;

/// Context passed to a feature's `implementation` function.
///
/// Runs after all config.axl files have been evaluated.
/// - `ctx.args` — the feature's resolved args (config values and CLI args merged)
/// - `ctx.traits` - the run's mutable trait map, shared with configs and the task
/// - `ctx.std` — standard library
/// - `ctx.http` — HTTP client
/// - `ctx.hooks` — pre-task and post-task hooks around the task body
/// - `ctx.task_paths` - the command path of every task the repo defines
#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative, Display)]
#[display("<FeatureContext>")]
pub struct FeatureContext<'v> {
    /// Resolved args: config-only args from the feature instance, plus CLI args.
    pub(crate) args: Value<'v>,
    /// The full mutable fragment map — inject hooks here.
    pub(crate) fragments: Value<'v>,
    /// Telemetry handle: `ctx.telemetry.exporters.add(...)` registers OTLP
    /// exporters that the runtime installs after phase 3 completes.
    pub(crate) telemetry: Value<'v>,
    /// The run's `TaskHooks`, shared with the task body's context.
    pub(crate) hooks: Value<'v>,
    /// The run's cancellation state, behind `ctx.cancellation`.
    #[allocative(skip)]
    pub(crate) signals: Arc<Signals>,
    /// What `std.io.<stream>.color` reports.
    #[allocative(skip)]
    pub(crate) stream_color: StreamColor,
    /// Behind `ctx.task_paths`.
    pub(crate) task_paths: Arc<Vec<String>>,
}

unsafe impl<'v> Trace<'v> for FeatureContext<'v> {
    fn trace(&mut self, tracer: &Tracer<'v>) {
        self.args.trace(tracer);
        self.fragments.trace(tracer);
        self.telemetry.trace(tracer);
        self.hooks.trace(tracer);
    }
}

impl<'v> FeatureContext<'v> {
    pub fn new(
        args: Value<'v>,
        fragments: Value<'v>,
        telemetry: Value<'v>,
        hooks: Value<'v>,
        signals: Arc<Signals>,
        stream_color: StreamColor,
        task_paths: Arc<Vec<String>>,
    ) -> Self {
        Self {
            args,
            fragments,
            telemetry,
            hooks,
            signals,
            stream_color,
            task_paths,
        }
    }
}

impl<'v> AllocValue<'v> for FeatureContext<'v> {
    fn alloc_value(self, heap: Heap<'v>) -> Value<'v> {
        heap.alloc_complex(self)
    }
}

impl<'v> Freeze for FeatureContext<'v> {
    type Frozen = FrozenFeatureContext;

    fn freeze(self, freezer: &Freezer) -> Result<Self::Frozen, FreezeError> {
        Ok(FrozenFeatureContext {
            args: self.args.freeze(freezer)?,
            fragments: self.fragments.freeze(freezer)?,
            telemetry: self.telemetry.freeze(freezer)?,
            hooks: self.hooks.freeze(freezer)?,
            signals: self.signals,
            stream_color: self.stream_color,
            task_paths: self.task_paths,
        })
    }
}

#[starlark_value(type = "FeatureContext")]
impl<'v> StarlarkValue<'v> for FeatureContext<'v> {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic =
            MethodsStatic::new("feature_context_methods", feature_context_methods);
        Some(RES.methods())
    }
}

#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative, Display)]
#[display("<FeatureContext>")]
pub struct FrozenFeatureContext {
    #[allocative(skip)]
    args: FrozenValue,
    #[allocative(skip)]
    fragments: FrozenValue,
    #[allocative(skip)]
    telemetry: FrozenValue,
    #[allocative(skip)]
    hooks: FrozenValue,
    #[allocative(skip)]
    signals: Arc<Signals>,
    /// What `std.io.<stream>.color` reports.
    #[allocative(skip)]
    stream_color: StreamColor,
    #[allocative(skip)]
    task_paths: Arc<Vec<String>>,
}

unsafe impl<'v> Trace<'v> for FrozenFeatureContext {
    fn trace(&mut self, _tracer: &Tracer<'v>) {}
}

#[starlark_value(type = "FeatureContext")]
impl<'v> StarlarkValue<'v> for FrozenFeatureContext {
    type Canonical = FeatureContext<'v>;

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic =
            MethodsStatic::new("feature_context_methods", feature_context_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn feature_context_methods(builder: &mut MethodsBuilder) {
    /// Resolved args for this feature: config-only values and CLI args merged.
    /// Access via `ctx.args.arg_name`.
    #[starlark(attribute)]
    fn args<'v>(this: Value<'v>) -> anyhow::Result<Value<'v>> {
        let ctx = this
            .downcast_ref_err::<FeatureContext>()
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        Ok(ctx.args)
    }

    /// The run's mutable trait map, the one configs wrote and the task reads.
    /// Inject into traits via `ctx.traits[TraitType].hook.append(...)`.
    #[starlark(attribute)]
    fn traits<'v>(this: Value<'v>) -> anyhow::Result<Value<'v>> {
        let ctx = this
            .downcast_ref_err::<FeatureContext>()
            .map_err(|e| anyhow::anyhow!("{}", e))?;
        Ok(ctx.fragments)
    }

    /// Standard library — same as `ctx.std` in config and task functions.
    #[starlark(attribute)]
    fn std<'v>(this: Value<'v>) -> anyhow::Result<Std> {
        if let Some(c) = this.downcast_ref::<FeatureContext>() {
            return Ok(Std::new(c.signals.clone(), c.stream_color));
        }
        if let Some(c) = this.downcast_ref::<FrozenFeatureContext>() {
            return Ok(Std::new(c.signals.clone(), c.stream_color));
        }
        Err(anyhow::anyhow!("expected FeatureContext"))
    }

    /// Cancellation tokens: `ctx.cancellation.root` is what Ctrl+C cancels
    /// and what every spawn is bound to by default; `new()` is a token of
    /// your own; `notify()` makes the task own the ending.
    #[starlark(attribute)]
    fn cancellation<'v>(this: Value<'v>) -> anyhow::Result<Cancellation> {
        if let Some(c) = this.downcast_ref::<FeatureContext>() {
            return Ok(Cancellation::new(c.signals.clone()));
        }
        if let Some(c) = this.downcast_ref::<FrozenFeatureContext>() {
            return Ok(Cancellation::new(c.signals.clone()));
        }
        Err(anyhow::anyhow!("expected FeatureContext"))
    }

    /// Aspect platform APIs (auth, etc.).
    #[starlark(attribute)]
    fn aspect<'v>(#[allow(unused)] this: Value<'v>) -> anyhow::Result<Aspect> {
        Ok(Aspect {})
    }

    /// HTTP client for making requests during feature initialization.
    fn http<'v>(#[allow(unused)] this: Value<'v>) -> anyhow::Result<Http> {
        Ok(Http::new())
    }

    /// Telemetry handle. Use `ctx.telemetry.exporters.add(url=..., ...)` to
    /// register OTLP exporters that the runtime installs after phase 3.
    /// Buffered spans/logs from earlier phases are replayed to them.
    /// `ctx.telemetry.build_events` and `ctx.telemetry.execution_log` set when
    /// a Bazel build's stream becomes telemetry: `"auto"` (default), `"always"`
    /// or `"off"`; `ctx.telemetry.profile` when its profile summary does,
    /// once read: `"auto"` (default) or `"off"`.
    #[starlark(attribute)]
    fn telemetry<'v>(this: Value<'v>) -> anyhow::Result<Value<'v>> {
        if let Some(c) = this.downcast_ref::<FeatureContext>() {
            return Ok(c.telemetry);
        }
        if let Some(c) = this.downcast_ref::<FrozenFeatureContext>() {
            return Ok(c.telemetry.to_value());
        }
        Err(anyhow::anyhow!("expected FeatureContext"))
    }

    /// The command path of every task the repo defines (`worktree add`; a
    /// top-level task's is its kind), sorted. The tasks a config added are
    /// included.
    #[starlark(attribute)]
    fn task_paths<'v>(this: Value<'v>) -> anyhow::Result<Vec<String>> {
        if let Some(c) = this.downcast_ref::<FeatureContext>() {
            return Ok(c.task_paths.to_vec());
        }
        if let Some(c) = this.downcast_ref::<FrozenFeatureContext>() {
            return Ok(c.task_paths.to_vec());
        }
        Err(anyhow::anyhow!("expected FeatureContext"))
    }

    /// Hooks around the task body: `ctx.hooks.pre_task(fn)` runs `fn(ctx)`
    /// before it, `ctx.hooks.post_task(fn)` runs `fn(ctx, conclusion)` after
    /// it, however it ended.
    #[starlark(attribute)]
    fn hooks<'v>(this: Value<'v>) -> anyhow::Result<Value<'v>> {
        if let Some(c) = this.downcast_ref::<FeatureContext>() {
            return Ok(c.hooks);
        }
        if let Some(c) = this.downcast_ref::<FrozenFeatureContext>() {
            return Ok(c.hooks.to_value());
        }
        Err(anyhow::anyhow!("expected FeatureContext"))
    }
}
