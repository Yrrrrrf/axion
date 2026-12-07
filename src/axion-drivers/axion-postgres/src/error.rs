//! sqlx errors as [`EngineError`]s, and the shorthands for building them.

use axion_db::engine::EngineError;
use std::io::ErrorKind;

/// Map a [`sqlx::Error`] into [`EngineError`] (detecting SQLSTATE constraint violations and
/// transient concurrency, pool, and connection failures).
pub(crate) fn sqlx_err(error: sqlx::Error) -> EngineError {
    if matches!(error, sqlx::Error::PoolTimedOut) {
        return EngineError::transient("Connection pool timed out");
    }
    // SQLx reports socket and resolver failures as I/O errors. Resolver failures can arrive
    // without a portable error kind, so preserve local input and permissions errors separately.
    if let sqlx::Error::Io(ref io) = error
        && !matches!(
            io.kind(),
            ErrorKind::InvalidData
                | ErrorKind::InvalidInput
                | ErrorKind::PermissionDenied
                | ErrorKind::NotFound
                | ErrorKind::Unsupported
        )
    {
        return EngineError::transient("PostgreSQL connection unavailable");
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
            .is_some_and(|code| is_transient_sqlstate(&code))
        {
            return EngineError::transient(db_err.message());
        }
    }
    EngineError::backend(error)
}

fn is_transient_sqlstate(code: &str) -> bool {
    matches!(
        code,
        "40001"
            | "40P01"
            | "55P03"
            | "08000"
            | "08001"
            | "08003"
            | "08006"
            | "08007"
            | "57P01"
            | "57P02"
            | "57P03"
    )
}

pub(crate) type Result<T, E = EngineError> = std::result::Result<T, E>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_loss_maps_to_transient() {
        for kind in [
            ErrorKind::UnexpectedEof,
            ErrorKind::ConnectionReset,
            ErrorKind::BrokenPipe,
            ErrorKind::Other,
        ] {
            assert!(matches!(
                sqlx_err(std::io::Error::from(kind).into()),
                EngineError::Transient(_)
            ));
        }
        assert!(matches!(
            sqlx_err(std::io::Error::from(ErrorKind::InvalidData).into()),
            EngineError::Backend(_)
        ));
    }

    #[test]
    fn shutdown_and_connection_failure_sqlstates_are_transient() {
        for code in ["08006", "08007", "57P01", "57P02", "57P03"] {
            assert!(is_transient_sqlstate(code));
        }
        for code in ["08004", "08P01", "28P01", "42501"] {
            assert!(!is_transient_sqlstate(code));
        }
    }
}
