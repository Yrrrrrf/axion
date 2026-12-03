//! The statement builder, quoting and binding values.

use crate::error::bad;
use axion_db::{contract::Resource, engine::EngineError};
use serde_json::Value;
use std::{borrow::Cow, fmt::Write};
use turso::{Value as TursoValue, params::Params};

pub(crate) struct SqlBuilder {
    sql: String,
    params: Vec<TursoValue>,
}

impl SqlBuilder {
    pub(crate) fn new(initial: impl Into<String>) -> Self {
        Self {
            sql: initial.into(),
            params: Vec::new(),
        }
    }

    pub(crate) fn push(&mut self, fragment: &str) -> &mut Self {
        self.sql.push_str(fragment);
        self
    }

    pub(crate) fn push_bind(&mut self, val: TursoValue) -> &mut Self {
        self.params.push(val);
        let _ = write!(self.sql, "?{}", self.params.len());
        self
    }

    pub(crate) fn into_parts(self) -> (String, Params) {
        let params = if self.params.is_empty() {
            Params::None
        } else {
            Params::Positional(self.params)
        };
        (self.sql, params)
    }
}

pub(crate) fn bind_value(
    q: &mut SqlBuilder,
    r: &Resource,
    name: &str,
    v: &Value,
) -> Result<(), EngineError> {
    let kind = r
        .column(name)
        .ok_or_else(|| bad("Unknown column"))?
        .logical_type
        .kind
        .as_str();
    let tv = match (kind, v) {
        ("json", _) => TursoValue::Text(v.to_string()),
        (_, Value::Null) => TursoValue::Null,
        ("binary", Value::String(s)) => TursoValue::Blob(
            axion_db::validation::decode_binary(s).ok_or_else(|| bad("Invalid binary value"))?,
        ),
        (_, Value::String(s)) => TursoValue::Text(s.clone()),
        (_, Value::Bool(b)) => TursoValue::Integer(i64::from(*b)),
        (_, Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                TursoValue::Integer(i)
            } else if let Some(f) = n.as_f64() {
                TursoValue::Real(f)
            } else {
                return Err(bad("Number outside SQLite range"));
            }
        }
        (_, other) => TursoValue::Text(other.to_string()),
    };
    q.push_bind(tv);
    Ok(())
}

fn json_to_turso_value(v: Value) -> Result<TursoValue, EngineError> {
    match v {
        Value::Null => Ok(TursoValue::Null),
        Value::Bool(b) => Ok(TursoValue::Integer(i64::from(b))),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(TursoValue::Integer(i))
            } else if let Some(f) = n.as_f64() {
                Ok(TursoValue::Real(f))
            } else {
                Err(bad("Number outside SQLite range"))
            }
        }
        Value::String(s) => Ok(TursoValue::Text(s)),
        other => Ok(TursoValue::Text(other.to_string())),
    }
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
        _ => Err(bad(
            "Raw query parameters must be null, an array, or an object",
        )),
    }
}
