//! SurrealDB errors as [`EngineError`]s.

use axion_db::engine::EngineError;
use surrealdb::types::{ErrorDetails, QueryError};

/// Map a [`surrealdb::Error`] into the appropriate [`EngineError`] variant.
pub(crate) fn map_surreal_error(err: surrealdb::Error) -> EngineError {
    match err.details() {
        ErrorDetails::AlreadyExists(_) => return EngineError::Conflict,
        ErrorDetails::Query(Some(QueryError::TransactionConflict)) => {
            return EngineError::transient(err.message().to_owned());
        }
        _ => {}
    }

    let msg = err.message().to_ascii_lowercase();
    if msg.contains("already exists")
        || msg.contains("already contains")
        || msg.contains("unique index")
        || msg.contains("check constraint failed:")
    {
        return EngineError::Conflict;
    }
    if msg.contains("transaction conflict")
        || msg.contains("read or write conflict")
        || msg.contains("can be retried")
    {
        return EngineError::transient(err.message().to_owned());
    }
    EngineError::backend(err)
}
