//! tiberius and pool errors as [`EngineError`]s, and the shorthands for building them.

use axion_db::engine::EngineError;

/// Map a [`tiberius::error::Error`] into [`EngineError`], classifying SQL Server constraint
/// violations (`2601`, `2627`, `547`) as [`EngineError::Conflict`] and deadlock/lock/throttling
/// errors (`1205`, `1222`, `4060`, `40197`, `40501`, `40613`, `49918`) as [`EngineError::Transient`].
pub(crate) fn tiberius_err(error: tiberius::error::Error) -> EngineError {
    if let tiberius::error::Error::Server(ref token) = error {
        let code = token.code();
        if matches!(code, 2601 | 2627 | 547) {
            return EngineError::Conflict;
        }
        if matches!(code, 1205 | 1222 | 4060 | 40197 | 40501 | 40613 | 49918) {
            return EngineError::transient(token.message());
        }
    }
    EngineError::backend(error)
}

pub(crate) fn pool_err(error: bb8::RunError<tiberius::error::Error>) -> EngineError {
    match error {
        bb8::RunError::TimedOut => EngineError::transient("SQL Server connection pool timed out"),
        bb8::RunError::User(err) => tiberius_err(err),
    }
}

pub(crate) type Result<T, E = EngineError> = std::result::Result<T, E>;

pub(crate) fn invalid(message: impl Into<String>) -> EngineError {
    EngineError::Invalid(message.into())
}

pub(crate) fn unsupported(message: impl Into<String>) -> EngineError {
    EngineError::Unsupported(message.into())
}

pub(crate) fn bad_row(message: impl Into<String>) -> EngineError {
    EngineError::InvalidRecord(message.into())
}
