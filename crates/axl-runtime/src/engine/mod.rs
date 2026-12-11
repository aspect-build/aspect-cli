use axl_proto::build::bazel::remote::execution as remote_execution;
use starlark::{
    environment::GlobalsBuilder, starlark_module,
    values::starlark_value_as_type::StarlarkValueAsType,
};

mod aspect;
mod r#async;
mod hash;
mod http;
mod std;
mod template;
mod wasm;

pub use self::bazel::flush_build_events_each;
pub use self::std::bridge;
pub use self::std::process::finish_forwarders;
#[cfg(unix)]
pub use self::std::process::note_inherited_dispositions;
pub(crate) use self::std::term::terminal_background;
pub(crate) use self::std::term::width::width as cell_width;
pub use self::std::term::{
    reader_wait, release_all as release_terminal, restore_terminal_after_crash, route_cli_output,
    set_tui_can_open, terminal_size,
};
pub use ::bazel::console::capture::set_screen_size;
pub use axl_types::stream::{stderr_is_terminal, stdout_is_terminal};

/// Re-exported for the credential helper: resolve the effective credentials
/// profile, resolve the current Aspect access token (JWT) for a profile,
/// auto-refreshing if needed, and word the error when there is none.
pub use aspect::auth::{
    UriProfile, not_logged_in_message, profile_for_uri, resolve_access_token, resolve_profile,
};

pub mod error;
pub mod feature;
pub mod generated_vars;
pub mod grpc;
pub mod names;
pub mod passthrough;
pub mod r#trait;

pub mod arg;
pub mod arguments;
pub(crate) mod bazel;
pub(crate) mod builtins;
pub mod cancellation;
pub mod category;
pub mod children;
pub mod config_context;
pub mod config_theme;
pub mod console;
pub mod feature_context;
pub mod feature_map;
pub mod frozen_handler;
pub mod history;
pub(crate) mod module_values;
pub mod option_origins;
pub mod store;
pub mod task;
pub mod task_context;
pub mod task_group;
pub mod task_hooks;
pub mod task_info;
pub mod task_map;
pub mod task_record;
pub mod telemetry;
pub mod temp_console;
pub mod trait_map;

/// Wind a run's children down once its task has ended:
///
/// 1. a process spawned on the default binding after the root was cancelled
///    and still running, cleanup the task left behind, gets its stop
///    sequence ([`cancellation::Signals::cancel_late_spawns`]);
/// 2. after a stop, a Bazel client its cancel never reached gets its Ctrl+C
///    sequence ([`cancellation::Signals::cancel_unstopped_bazel`]);
/// 3. the stop sequences in flight get `timeout` to finish
///    ([`cancellation::Signals::drain`]).
///
/// Whether they all finished.
pub async fn wind_down(signals: &cancellation::Signals, timeout: ::std::time::Duration) -> bool {
    signals.cancel_late_spawns();
    signals.cancel_unstopped_bazel();
    signals.drain(timeout).await
}

#[starlark_module]
fn register_types(globals: &mut GlobalsBuilder) {
    const ConfigContext: StarlarkValueAsType<config_context::ConfigContext> =
        StarlarkValueAsType::new();
    const ConfigTheme: StarlarkValueAsType<config_theme::ConfigTheme> = StarlarkValueAsType::new();
    const FeatureContext: StarlarkValueAsType<feature_context::FeatureContext> =
        StarlarkValueAsType::new();
    const Http: StarlarkValueAsType<http::Http> = StarlarkValueAsType::new();
    const HttpResponse: StarlarkValueAsType<http::HttpResponse> = StarlarkValueAsType::new();
    const Task: StarlarkValueAsType<task::Task> = StarlarkValueAsType::new();
    const PinnedPreset: StarlarkValueAsType<task::PinnedPreset> = StarlarkValueAsType::new();
    const TaskGroup: StarlarkValueAsType<task_group::TaskGroup> = StarlarkValueAsType::new();
    const Arg: StarlarkValueAsType<arg::Arg> = StarlarkValueAsType::new();
    const Arguments: StarlarkValueAsType<arguments::Arguments> = StarlarkValueAsType::new();
    const TaskContext: StarlarkValueAsType<task_context::TaskContext> = StarlarkValueAsType::new();
    const TaskHooks: StarlarkValueAsType<task_hooks::TaskHooks> = StarlarkValueAsType::new();
    const TaskInfo: StarlarkValueAsType<task_info::TaskInfo> = StarlarkValueAsType::new();
    const Template: StarlarkValueAsType<template::Template> = StarlarkValueAsType::new();
    const Telemetry: StarlarkValueAsType<telemetry::Telemetry> = StarlarkValueAsType::new();
    const Exporters: StarlarkValueAsType<telemetry::Exporters> = StarlarkValueAsType::new();
    const ExporterSpec: StarlarkValueAsType<telemetry::ExporterSpec> = StarlarkValueAsType::new();
}

pub fn register_globals(globals: &mut GlobalsBuilder) {
    register_types(globals);

    r#async::register_globals(globals);
    cancellation::register_globals(globals);
    // After the Starlark stdlib, so its `fail` replaces the builtin.
    error::register_globals(globals);
    r#trait::register_globals(globals);
    task::register_globals(globals);
    task_group::register_globals(globals);
    task_info::register_globals(globals);
    feature::register_globals(globals);
    grpc::register_globals(globals);

    globals.namespace("args", arg::register_globals);
    globals.namespace("bazel", bazel::register_globals);
    // Proto-derived types live under a hidden `_proto.<package>` global
    // namespace. `@bazel//proto/<path>.axl` shims re-export them under
    // canonical names (e.g. `v2`, `bytestream`). User code should use the
    // shims; the `_proto` prefix is an implementation detail.
    globals.namespace("_proto", |g| {
        g.namespace("v2", |g| {
            remote_execution::action_cache_client_module(g);
            remote_execution::capabilities_client_module(g);
            remote_execution::execution_client_module(g);
            remote_execution::content_addressable_storage_client_module(g);
            remote_execution::v2_toplevels(g);
            grpc::services::register_v2_services(g);
        });
        g.namespace("bytestream", |g| {
            // `*_toplevels` functions are emitted as siblings of the
            // mod they wrap (not children), so `bytestream_toplevels`
            // lives at `axl_proto::google::bytestream_toplevels`, not
            // `axl_proto::google::bytestream::bytestream_toplevels`.
            axl_proto::google::bytestream_toplevels(g);
            axl_proto::google::byte_stream_client_module(g);
            grpc::services::register_bytestream_services(g);
        });
        g.namespace("longrunning", axl_proto::google::longrunning_toplevels);
        g.namespace("rpc", axl_proto::google::rpc_toplevels);
        g.namespace("semver", axl_proto::build::bazel::semver_toplevels);
        g.namespace("remote_logging", axl_proto::remote_logging_toplevels);
    });
    globals.namespace("aspect", aspect::register_globals);
    globals.namespace("std", std::register_globals);
    globals.namespace("wasm", wasm::register_wasm_types);
    builtins::register_globals(globals);
}
