//! sqlx errors as [`EngineError`]s.

use axion_db::engine::EngineError;

/// Map a [`sqlx::Error`] into [`EngineError`] (detecting SQLite constraint violations and
/// retryable busy/locked/pool failures).
pub(crate) fn sqlx_err(error: sqlx::Error) -> EngineError {
    if matches!(error, sqlx::Error::PoolTimedOut) {
        return EngineError::transient("Connection pool timed out");
    }
    if let Some(db_err) = error.as_database_error() {
        if db_err.is_unique_violation()
            || db_err.is_foreign_key_violation()
            || db_err.is_check_violation()
            || db_err
                .code()
                .is_some_and(|c| c.starts_with("23") || c == "1299")
        {
            return EngineError::Conflict;
        }
        let msg = db_err.message().to_ascii_lowercase();
        if db_err
            .code()
            .is_some_and(|c| matches!(c.as_ref(), "5" | "6" | "517"))
            || msg.contains("database is locked")
            || msg.contains("database is busy")
        {
            return EngineError::transient(db_err.message());
        }
    }
    EngineError::backend(error)
}

pub(crate) fn bad(s: impl Into<String>) -> EngineError {
    EngineError::Invalid(s.into())
}
