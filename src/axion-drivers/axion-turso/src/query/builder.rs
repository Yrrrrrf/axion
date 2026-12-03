//! Statements from `axion_db::sql::lite` as Turso values and parameters.

use axion_db::{
    engine::EngineError,
    sql::lite::{SqlBuilder, SqlValue},
};
use serde_json::Value;
use std::borrow::Cow;
use turso::{Value as TursoValue, params::Params};

fn turso_value(value: SqlValue) -> TursoValue {
    match value {
        SqlValue::Null => TursoValue::Null,
        SqlValue::Integer(i) => TursoValue::Integer(i),
        SqlValue::Real(f) => TursoValue::Real(f),
        SqlValue::Text(s) => TursoValue::Text(s),
        SqlValue::Blob(b) => TursoValue::Blob(b),
    }
}

/// A built statement's SQL and its positional parameters.
pub(crate) fn parts(q: SqlBuilder) -> (String, Params) {
    let (sql, values) = q.into_parts();
    let params = if values.is_empty() {
        Params::None
    } else {
        Params::Positional(values.into_iter().map(turso_value).collect())
    };
    (sql, params)
}

fn json_to_turso_value(v: Value) -> Result<TursoValue, EngineError> {
    SqlValue::from_json(v).map(turso_value)
}

pub(crate) fn json_to_params(params: Value) -> Result<Params, EngineError> {
    match params {
        Value::Null => Ok(Params::None),
        Value::Array(items) => {
            let values = items
                .into_iter()
                .map(json_to_turso_value)
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Params::Positional(values))
        }
        Value::Object(map) => {
            let named = map
                .into_iter()
                .map(|(k, v)| Ok((Cow::Owned(k), json_to_turso_value(v)?)))
                .collect::<Result<Vec<_>, EngineError>>()?;
            Ok(Params::Named(named))
        }
        _ => Err(EngineError::invalid(
            "Raw query parameters must be null, an array, or an object",
        )),
    }
}
