//! Turso errors as [`EngineError`]s.

use axion_db::engine::EngineError;

pub(crate) fn map_error(err: turso::Error) -> EngineError {
    match &err {
        turso::Error::Constraint(_) => EngineError::Conflict,
        turso::Error::BusySnapshot(msg) | turso::Error::Busy(msg) => {
            EngineError::Transient(msg.clone())
        }
        turso::Error::Error(msg) => {
            let lower = msg.to_ascii_lowercase();
            if lower.contains("constraint failed")
                || lower.contains("unique constraint")
                || lower.contains("foreign key constraint")
                || lower.contains("check constraint")
                || lower.contains("not null constraint")
                || lower.contains("primary key")
            {
                EngineError::Conflict
            } else if lower.contains("write-write conflict")
                || lower.contains("snapshot is stale")
                || lower.contains("database is locked")
                || lower.contains("database is busy")
            {
                EngineError::Transient(msg.clone())
            } else {
                EngineError::backend(err)
            }
        }
        _ => EngineError::backend(err),
    }
}

pub(crate) fn bad(s: impl Into<String>) -> EngineError {
    EngineError::Invalid(s.into())
}
