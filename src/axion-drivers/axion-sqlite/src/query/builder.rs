//! Statements from `axion_db::sql::lite` as sqlx arguments, and quoting.

use axion_db::{
    engine::EngineError,
    sql::lite::{SqlBuilder, SqlValue},
};
use sqlx::{Arguments, sqlite::SqliteArguments};

pub(crate) fn sql_str_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// A built statement's SQL and its arguments, for `sqlx::query_with`.
pub(crate) fn parts(q: SqlBuilder) -> Result<(String, SqliteArguments<'static>), EngineError> {
    let (sql, values) = q.into_parts();
    let mut args = SqliteArguments::default();
    for value in values {
        match value {
            SqlValue::Null => args.add(Option::<String>::None),
            SqlValue::Integer(i) => args.add(i),
            SqlValue::Real(f) => args.add(f),
            SqlValue::Text(s) => args.add(s),
            SqlValue::Blob(b) => args.add(b),
        }
        .map_err(EngineError::Backend)?;
    }
    Ok((sql, args))
}
