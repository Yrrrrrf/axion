//! sqlx errors as [`EngineError`]s, and the shorthands for building them.

use axion_db::engine::EngineError;

/// Map a [`sqlx::Error`] into [`EngineError`] (detecting SQLSTATE constraint violations and
/// retryable concurrency/pool failures).
pub(crate) fn sqlx_err(error: sqlx::Error) -> EngineError {
    if matches!(error, sqlx::Error::PoolTimedOut) {
        return EngineError::transient("Connection pool timed out");
    }
    if let Some(db_err) = error.as_database_error() {
        if db_err.is_unique_violation()
            || db_err.is_foreign_key_violation()
            || db_err.is_check_violation()
            || db_err.code().is_some_and(|c| c.starts_with("23"))
        {
            return EngineError::Conflict;
        }
        if db_err
            .code()
            .is_some_and(|c| matches!(c.as_ref(), "40001" | "40P01" | "55P03"))
        {
            return EngineError::transient(db_err.message());
        }
    }
    EngineError::backend(error)
}

pub(crate) type Result<T, E = EngineError> = std::result::Result<T, E>;

pub(crate) fn invalid(message: impl Into<String>) -> EngineError {
    EngineError::Invalid(message.into())
}

pub(crate) fn bad_row(message: impl Into<String>) -> EngineError {
    EngineError::InvalidRecord(message.into())
}

pub(crate) fn unsupported(message: impl Into<String>) -> EngineError {
    EngineError::Unsupported(message.into())
}
