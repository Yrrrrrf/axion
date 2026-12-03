//! Quoting and binding values.

use crate::error::bad;
use axion_db::{contract::Resource, engine::EngineError};
use serde_json::Value;
use sqlx::{QueryBuilder, Sqlite};

pub(crate) fn sql_str_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

pub(crate) fn bind(
    q: &mut QueryBuilder<'_, Sqlite>,
    r: &Resource,
    n: &str,
    v: &Value,
) -> Result<(), EngineError> {
    let kind = r
        .column(n)
        .ok_or_else(|| bad("Unknown column"))?
        .logical_type
        .kind
        .as_str();
    match (kind, v) {
        ("json", _) => {
            q.push_bind(v.to_string());
        }
        (_, Value::Null) => {
            q.push_bind(Option::<String>::None);
        }
        ("binary", Value::String(v)) => {
            q.push_bind(
                axion_db::validation::decode_binary(v)
                    .ok_or_else(|| bad("Invalid binary value"))?,
            );
        }
        (_, Value::String(v)) => {
            q.push_bind(v.clone());
        }
        (_, Value::Bool(v)) => {
            q.push_bind(*v);
        }
        (_, Value::Number(v)) => {
            if let Some(i) = v.as_i64() {
                q.push_bind(i);
            } else if let Some(f) = v.as_f64() {
                q.push_bind(f);
            } else {
                return Err(bad("Number outside SQLite range"));
            }
        }
        (_, v) => {
            q.push_bind(v.to_string());
        }
    }
    Ok(())
}
