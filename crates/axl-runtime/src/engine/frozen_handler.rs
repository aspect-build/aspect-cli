//! The rule for a Starlark callable that Rust keeps past the call that
//! received it: gRPC service handlers and wasm host functions.
//!
//! Such a callable is held as a bare `FrozenValue`, so it has to be frozen
//! already. Freezing a live value here instead would move it off its heap,
//! leaving a forwarding pointer behind for every later use, and would bind a
//! `def` from a file that is still loading to the wrong module.
//!
//! A `FrozenValue` does not own its heap, and starlark offers no way to reach
//! the owner from it. The value lives on a heap the loader owns (a loaded
//! file's or its globals'), so every embedder must keep its `AxlLoader` alive
//! for as long as a server can dispatch or a wasm instance can call back. The
//! CLI never drops its loader; the test harness shuts its tokio runtime down,
//! which waits for running handlers, before dropping its loader.

use starlark::values::typing::StarlarkCallable;
use starlark::values::{FrozenValue, UnpackValue, Value};

/// `value` as a frozen callable, or an error naming it as `what` (such as
/// ``CapabilitiesService: `on_get_capabilities` ``) that says how to pass one.
///
/// Frozen means the callable comes from a `.axl` file that has finished
/// loading (a value bound at its top level, whatever made it: a def, a lambda,
/// a `partial`, or a function a top-level call returned), or is a native
/// global. Where the caller is does not matter: a task, `config`, a function
/// they call, or the top level of a file that loads the handler.
pub fn require_frozen_handler(what: &str, value: Value<'_>) -> anyhow::Result<FrozenValue> {
    if <StarlarkCallable as UnpackValue>::unpack_value_opt(value).is_none() {
        anyhow::bail!(
            "{what} must be a function, got a value of type `{}`",
            value.get_type()
        );
    }
    value.unpack_frozen().ok_or_else(|| {
        anyhow::anyhow!(
            "{what} must come from a .axl file that has finished loading (a value bound at \
             its top level), or be a native global. A def, lambda or partial made while a \
             task or `config` runs is refused, and so is any function of a file that is \
             still loading: build the service or instance inside a task or `config`, or \
             load the function from another file."
        )
    })
}
