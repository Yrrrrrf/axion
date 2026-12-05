//! Canonical mapping from [`ErrorCode`] and [`EngineError`] to [`tonic::Status`].
//!
//! Every error carries an `axion-error-code` metadata header with the snake_case [`ErrorCode`]
//! so clients can handle REST and gRPC errors with the exact same taxonomy.

use axion_db::{contract::ErrorCode, engine::EngineError};
use tonic::{Code, Status, metadata::MetadataValue};

/// Metadata header attached to every Axion gRPC error response.
pub const ERROR_CODE_HEADER: &str = "axion-error-code";

/// Map an [`ErrorCode`] to its canonical [`tonic::Code`].
pub const fn grpc_code(code: ErrorCode) -> Code {
    match code {
        ErrorCode::InvalidArgument => Code::InvalidArgument,
        ErrorCode::Unauthenticated => Code::Unauthenticated,
        ErrorCode::PermissionDenied => Code::PermissionDenied,
        ErrorCode::NotFound => Code::NotFound,
        ErrorCode::MethodNotAllowed | ErrorCode::Unsupported => Code::Unimplemented,
        ErrorCode::Conflict => Code::AlreadyExists,
        ErrorCode::PreconditionFailed => Code::FailedPrecondition,
        ErrorCode::PayloadTooLarge => Code::ResourceExhausted,
        ErrorCode::Unavailable => Code::Unavailable,
        ErrorCode::Internal => Code::Internal,
    }
}

/// Build a [`tonic::Status`] from a canonical [`ErrorCode`] and message, attaching
/// `axion-error-code` metadata.
pub fn status_from_code(code: ErrorCode, message: impl Into<String>) -> Status {
    let mut status = Status::new(grpc_code(code), message);
    if let Ok(val) = MetadataValue::try_from(code.as_str()) {
        status.metadata_mut().insert(ERROR_CODE_HEADER, val);
    }
    status
}

/// Convert an [`EngineError`] into a [`tonic::Status`] without leaking opaque backend internals.
pub fn status_from_error(error: EngineError) -> Status {
    let code = error.code();
    let message = match &error {
        EngineError::Invalid(msg) => msg.clone(),
        EngineError::Missing => "Record not found".into(),
        EngineError::Conflict => "Database constraint conflict".into(),
        EngineError::Transient(_) => "Transient database conflict; please retry".into(),
        EngineError::Unsupported(msg) => msg.clone(),
        EngineError::InvalidRecord(_) => "Adapter returned an invalid record".into(),
        EngineError::Backend(_) => {
            tracing::warn!("Database operation failed: {error}");
            "Database operation failed".into()
        }
    };
    status_from_code(code, message)
}
