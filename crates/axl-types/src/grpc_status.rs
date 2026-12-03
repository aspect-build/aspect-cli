//! The `grpc.Status` value: a gRPC status code and message.
//!
//! It lives here rather than next to the gRPC server in `axl-runtime` because
//! both sides of a call hand it to `.axl`: a server handler builds one with
//! `grpc.Status(...)` for `rpc.abort` or `stream.complete`, and a stream
//! generated in `axl-proto` returns one from `stream.error()` when the stream
//! ended on an error.

use std::fmt;

use allocative::Allocative;
use starlark::any::ProvidesStaticType;
use starlark::starlark_simple_value;
use starlark::values::{Heap, NoSerialize, StarlarkValue, Value, ValueLike, starlark_value};

/// gRPC `Status` value with `code` and `message` attributes, equal to
/// another status with the same code and message.
///
/// `details` (proto Any payloads for typed error metadata) is deliberately
/// omitted; the slot stays open in the constructor signature and gets wired
/// through when needed.
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize, Allocative)]
pub struct GrpcStatus {
    pub code: i32,
    pub message: String,
}

impl GrpcStatus {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for GrpcStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Status(code={}, message={:?})", self.code, self.message)
    }
}

starlark_simple_value!(GrpcStatus);

#[starlark_value(type = "grpc.Status")]
impl<'v> StarlarkValue<'v> for GrpcStatus {
    fn get_attr(&self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "code" => Some(heap.alloc(self.code)),
            "message" => Some(heap.alloc(self.message.clone())),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        vec!["code".to_owned(), "message".to_owned()]
    }

    /// Two statuses are equal when their code and message are, so a status
    /// read twice from a stream's `error()` compares equal to itself.
    fn equals(&self, other: Value<'v>) -> starlark::Result<bool> {
        Ok(other
            .downcast_ref::<Self>()
            .is_some_and(|o| o.code == self.code && o.message == self.message))
    }
}
