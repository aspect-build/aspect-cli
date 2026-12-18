use allocative::Allocative;
use derive_more::Display;

use starlark::environment::Methods;
use starlark::environment::MethodsBuilder;
use starlark::environment::MethodsStatic;

use starlark::StarlarkResultExt;
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values;
use starlark::values::Freeze;
use starlark::values::FreezeError;
use starlark::values::Freezer;
use starlark::values::FrozenValue;
use starlark::values::NoSerialize;
use starlark::values::ProvidesStaticType;
use starlark::values::Trace;
use starlark::values::Tracer;
use starlark::values::ValueLike;
use starlark::values::starlark_value;

use std::sync::Arc;

use super::cancellation::{Cancellation, Signals};
use super::http::Http;
use super::std::Std;
use super::template;
use super::wasm::Wasm;
use crate::color::StreamColor;

use super::task_map::TaskMap;

/// Config context for evaluating config.axl files.
///
/// This context holds the task map, the trait map, and the feature map that
/// config functions can modify, plus the run's task hooks.
#[derive(Debug, Clone, ProvidesStaticType, Trace, Display, NoSerialize, Allocative)]
#[display("<ConfigContext>")]
pub struct ConfigContext<'v> {
    tasks: values::Value<'v>,
    trait_map: values::Value<'v>,
    feature_map: values::Value<'v>,
    telemetry: values::Value<'v>,
    hooks: values::Value<'v>,
    /// The run's cancellation state, behind `ctx.cancellation`.
    #[allocative(skip)]
    #[trace(static)]
    signals: Arc<Signals>,
    /// What `std.io.<stream>.color` reports.
    #[allocative(skip)]
    #[trace(static)]
    stream_color: StreamColor,
}

impl<'v> ConfigContext<'v> {
    /// Create a new ConfigContext from a pre-allocated `TaskMap` value plus the
    /// trait, feature, telemetry, and task-hooks values.
    pub fn new(
        tasks: values::Value<'v>,
        trait_map: values::Value<'v>,
        feature_map: values::Value<'v>,
        telemetry: values::Value<'v>,
        hooks: values::Value<'v>,
        signals: Arc<Signals>,
        stream_color: StreamColor,
    ) -> Self {
        Self {
            tasks,
            trait_map,
            feature_map,
            telemetry,
            hooks,
            signals,
            stream_color,
        }
    }

    /// Get task values for iteration (used during config evaluation).
    pub fn task_values(&self) -> Vec<values::Value<'v>> {
        self.tasks.downcast_ref::<TaskMap>().unwrap().values()
    }

    /// Get the trait map value.
    pub fn trait_map_value(&self) -> values::Value<'v> {
        self.trait_map
    }

    /// Get the feature map value.
    pub fn feature_map_value(&self) -> values::Value<'v> {
        self.feature_map
    }
}

#[starlark_value(type = "ConfigContext")]
impl<'v> values::StarlarkValue<'v> for ConfigContext<'v> {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic =
            MethodsStatic::new("config_context_methods", config_context_methods);
        Some(RES.methods())
    }
}

impl<'v> values::AllocValue<'v> for ConfigContext<'v> {
    fn alloc_value(self, heap: values::Heap<'v>) -> values::Value<'v> {
        heap.alloc_complex(self)
    }
}

impl<'v> Freeze for ConfigContext<'v> {
    type Frozen = FrozenConfigContext;

    fn freeze(self, freezer: &Freezer) -> Result<Self::Frozen, FreezeError> {
        Ok(FrozenConfigContext {
            tasks: self.tasks.freeze(freezer)?,
            trait_map: self.trait_map.freeze(freezer)?,
            feature_map: self.feature_map.freeze(freezer)?,
            telemetry: self.telemetry.freeze(freezer)?,
            hooks: self.hooks.freeze(freezer)?,
            signals: self.signals,
            stream_color: self.stream_color,
        })
    }
}

/// Frozen version of ConfigContext. Read-only after freezing.
#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative, Display)]
#[display("<ConfigContext>")]
pub struct FrozenConfigContext {
    #[allocative(skip)]
    tasks: FrozenValue,
    #[allocative(skip)]
    trait_map: FrozenValue,
    #[allocative(skip)]
    feature_map: FrozenValue,
    #[allocative(skip)]
    telemetry: FrozenValue,
    #[allocative(skip)]
    hooks: FrozenValue,
    #[allocative(skip)]
    signals: Arc<Signals>,
    /// What `std.io.<stream>.color` reports.
    #[allocative(skip)]
    stream_color: StreamColor,
}

unsafe impl<'v> Trace<'v> for FrozenConfigContext {
    fn trace(&mut self, _tracer: &Tracer<'v>) {}
}

starlark_simple_value!(FrozenConfigContext);

#[starlark_value(type = "ConfigContext")]
impl<'v> values::StarlarkValue<'v> for FrozenConfigContext {
    type Canonical = ConfigContext<'v>;
}

#[starlark_module]
pub(crate) fn config_context_methods(registry: &mut MethodsBuilder) {
    /// Standard library is the foundation of powerful AXL tasks.
    #[starlark(attribute)]
    fn std<'v>(this: values::Value<'v>) -> anyhow::Result<Std> {
        if let Some(c) = this.downcast_ref::<ConfigContext>() {
            return Ok(Std::new(c.signals.clone(), c.stream_color));
        }
        if let Some(c) = this.downcast_ref::<FrozenConfigContext>() {
            return Ok(Std::new(c.signals.clone(), c.stream_color));
        }
        Err(anyhow::anyhow!("expected ConfigContext"))
    }

    /// Cancellation tokens: `ctx.cancellation.root` is what Ctrl+C cancels
    /// and what every spawn is bound to by default; `new()` is a token of
    /// your own; `notify()` makes the task own the ending.
    #[starlark(attribute)]
    fn cancellation<'v>(this: values::Value<'v>) -> anyhow::Result<Cancellation> {
        if let Some(c) = this.downcast_ref::<ConfigContext>() {
            return Ok(Cancellation::new(c.signals.clone()));
        }
        if let Some(c) = this.downcast_ref::<FrozenConfigContext>() {
            return Ok(Cancellation::new(c.signals.clone()));
        }
        Err(anyhow::anyhow!("expected ConfigContext"))
    }

    /// The colour theme's settings for this config's layer: `select`,
    /// `roles` and `define`; see `ConfigTheme`.
    #[starlark(attribute)]
    fn theme<'v>(
        #[allow(unused)] this: values::Value<'v>,
    ) -> anyhow::Result<crate::engine::config_theme::ConfigTheme> {
        Ok(crate::engine::config_theme::ConfigTheme)
    }

    /// Expand template files.
    #[starlark(attribute)]
    fn template<'v>(
        #[allow(unused)] this: values::Value<'v>,
    ) -> anyhow::Result<template::Template> {
        Ok(template::Template::new())
    }

    /// EXPERIMENTAL! Run wasm programs within tasks.
    #[starlark(attribute)]
    fn wasm<'v>(#[allow(unused)] this: values::Value<'v>) -> anyhow::Result<Wasm> {
        Ok(Wasm::new())
    }

    /// The `http` attribute provides a programmatic interface for making HTTP requests.
    /// It is used to fetch data from remote servers and can be used in conjunction with
    /// other aspects to perform complex data processing tasks.
    ///
    /// **Example**
    ///
    /// ```starlark
    /// **Fetch** data from a remote server
    /// data = ctx.http().get("https://example.com/data.json").block()
    /// ```
    fn http<'v>(#[allow(unused)] this: values::Value<'v>) -> anyhow::Result<Http> {
        Ok(Http::new())
    }

    #[starlark(attribute)]
    fn tasks<'v>(this: values::Value<'v>) -> anyhow::Result<values::Value<'v>> {
        let ctx = this
            .downcast_ref_err::<ConfigContext>()
            .into_anyhow_result()?;
        Ok(ctx.tasks)
    }

    /// Access to the trait map for configuring trait instances. It is the
    /// run's one map, which features and the task read too; any trait type
    /// can be indexed, its instance created with its defaults on first access.
    ///
    /// Usage:
    /// ```starlark
    /// ctx.traits[BazelTrait].extra_flags = ["--config=ci"]
    /// ```
    #[starlark(attribute)]
    fn traits<'v>(this: values::Value<'v>) -> anyhow::Result<values::Value<'v>> {
        let ctx = this
            .downcast_ref_err::<ConfigContext>()
            .into_anyhow_result()?;
        Ok(ctx.trait_map)
    }

    /// Access to the feature map for configuring feature instances.
    ///
    /// Usage:
    /// ```starlark
    /// ctx.features[ArtifactUpload].enabled = False
    /// ```
    #[starlark(attribute)]
    fn features<'v>(this: values::Value<'v>) -> anyhow::Result<values::Value<'v>> {
        let ctx = this
            .downcast_ref_err::<ConfigContext>()
            .into_anyhow_result()?;
        Ok(ctx.feature_map)
    }

    /// Telemetry handle. Use `ctx.telemetry.exporters.add(url=..., ...)` to
    /// register OTLP exporters before any task runs.
    /// `ctx.telemetry.build_events` and `ctx.telemetry.execution_log` set when
    /// a Bazel build's stream becomes telemetry: `"auto"` (default), `"always"`
    /// or `"off"`; `ctx.telemetry.profile` when its profile summary does,
    /// once read: `"auto"` (default) or `"off"`.
    #[starlark(attribute)]
    fn telemetry<'v>(this: values::Value<'v>) -> anyhow::Result<values::Value<'v>> {
        if let Some(c) = this.downcast_ref::<ConfigContext>() {
            return Ok(c.telemetry);
        }
        if let Some(c) = this.downcast_ref::<FrozenConfigContext>() {
            return Ok(c.telemetry.to_value());
        }
        Err(anyhow::anyhow!("expected ConfigContext"))
    }

    /// Hooks around the task body, for every task this run may execute:
    /// `ctx.hooks.pre_task(fn)` runs `fn(ctx)` before it,
    /// `ctx.hooks.post_task(fn)` runs `fn(ctx, conclusion)` after it, however
    /// it ended.
    ///
    /// Usage:
    /// ```starlark
    /// def _announce(ctx, outcome):
    ///     print(ctx.task.friendly_name + " exited " + str(outcome.exit_code))
    ///
    /// def config(ctx):
    ///     ctx.hooks.post_task(_announce)
    /// ```
    #[starlark(attribute)]
    fn hooks<'v>(this: values::Value<'v>) -> anyhow::Result<values::Value<'v>> {
        if let Some(c) = this.downcast_ref::<ConfigContext>() {
            return Ok(c.hooks);
        }
        if let Some(c) = this.downcast_ref::<FrozenConfigContext>() {
            return Ok(c.hooks.to_value());
        }
        Err(anyhow::anyhow!("expected ConfigContext"))
    }
}
