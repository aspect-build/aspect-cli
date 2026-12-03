//! Conversions between the `grpc.Status` value ([`GrpcStatus`], defined in
//! `axl-types` so generated client streams can return it too) and tonic.

use starlark::values::{Value, ValueLike};

pub use axl_types::grpc_status::GrpcStatus;

/// Extract a tonic `Status` from a `grpc.Status` Starlark value. Used by
/// `rpc.abort(status=...)` and `stream.complete(status=...)`.
pub fn into_tonic_status(value: Value<'_>) -> anyhow::Result<tonic::Status> {
    let s = value
        .downcast_ref::<GrpcStatus>()
        .ok_or_else(|| anyhow::anyhow!("expected grpc.Status value, got {}", value.get_type()))?;
    Ok(tonic::Status::new(code_from_i32(s.code), s.message.clone()))
}

pub fn code_from_i32(c: i32) -> tonic::Code {
    match c {
        0 => tonic::Code::Ok,
        1 => tonic::Code::Cancelled,
        2 => tonic::Code::Unknown,
        3 => tonic::Code::InvalidArgument,
        4 => tonic::Code::DeadlineExceeded,
        5 => tonic::Code::NotFound,
        6 => tonic::Code::AlreadyExists,
        7 => tonic::Code::PermissionDenied,
        8 => tonic::Code::ResourceExhausted,
        9 => tonic::Code::FailedPrecondition,
        10 => tonic::Code::Aborted,
        11 => tonic::Code::OutOfRange,
        12 => tonic::Code::Unimplemented,
        13 => tonic::Code::Internal,
        14 => tonic::Code::Unavailable,
        15 => tonic::Code::DataLoss,
        16 => tonic::Code::Unauthenticated,
        _ => tonic::Code::Unknown,
    }
}

/// `grpc.Status(code = ..., message = ...)` constructor.
pub fn status_ctor(code: i32, message: String) -> GrpcStatus {
    GrpcStatus::new(code, message)
}
