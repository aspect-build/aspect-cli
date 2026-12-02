use std::fmt;
use std::sync::Arc;

use allocative::Allocative;
use starlark::any::ProvidesStaticType;
use starlark::starlark_simple_value;
use starlark::values::{FrozenValue, NoSerialize, StarlarkValue, Value, starlark_value};
use tonic::service::Routes;

/// Implemented by macro-generated per-proto-service dispatch types.
///
/// The `service_server` proc-macro emits one impl per proto service. The
/// dispatch holds the Starlark callable for each RPC (see [`frozen_handler`]),
/// and `install` clones the dispatch into a fresh tonic-generated
/// `*Server<T>` and registers it on the given `Routes`.
pub trait ServiceHandle: Send + Sync + std::fmt::Debug {
    /// Canonical fully-qualified proto service path,
    /// e.g. `"build.bazel.remote.execution.v2.ActionCache"`.
    fn proto_service_name(&self) -> &'static str;

    /// Register this service on the given tonic `Routes`. Implementations
    /// clone their internal dispatch state and call `routes.add_service(...)`.
    fn install(&self, routes: Routes) -> Routes;
}

/// Starlark wrapper around an `Arc<dyn ServiceHandle>`. Service constructors
/// (`v2.ActionCacheService(on_get_action_result = ...)`, etc.) return this
/// type so `srv.add(...)` can downcast to a known Starlark type and access
/// the underlying handle via `inner()`.
#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub struct GrpcService {
    #[allocative(skip)]
    inner: Arc<dyn ServiceHandle>,
}

impl GrpcService {
    pub fn new(inner: Arc<dyn ServiceHandle>) -> Self {
        Self { inner }
    }
    pub fn inner(&self) -> &Arc<dyn ServiceHandle> {
        &self.inner
    }
}

impl fmt::Display for GrpcService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<grpc.Service {}>", self.inner.proto_service_name())
    }
}

starlark_simple_value!(GrpcService);

#[starlark_value(type = "grpc.Service")]
impl<'v> StarlarkValue<'v> for GrpcService {}

/// The handler a service constructor was given for `param`, which RPC
/// dispatch calls on tokio worker threads.
///
/// Only a frozen value can cross threads, and only one that is already frozen
/// can be taken as is: freezing a live value moves it off its heap, leaving a
/// forwarding pointer behind for every later use, and binds a `def` from a
/// file that is still loading to the wrong module. So the handler must be a
/// top-level function of a loaded `.axl` file, and the service is built
/// inside a task implementation or a function it calls. The dispatch does not
/// own the value's heap: a frozen value lives on its file's heap, which the
/// CLI's loader never drops.
pub fn frozen_handler(service: &str, param: &str, value: Value<'_>) -> anyhow::Result<FrozenValue> {
    value.unpack_frozen().ok_or_else(|| {
        anyhow::anyhow!(
            "{service}: `{param}` must be a function defined at the top level of a .axl \
             file, and the service must be built inside a task implementation or a \
             function it calls. A def or lambda created inside a function cannot be a \
             handler, and neither can any function while the file that defines it is \
             still loading."
        )
    })
}
