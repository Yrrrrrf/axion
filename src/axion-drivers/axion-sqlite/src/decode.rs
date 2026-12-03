//! SQLite rows as JSON records.

use crate::error::sqlx_err;
use axion_db::{contract::Resource, engine::EngineError};
use base64::{Engine as _, engine::general_purpose::URL_SAFE};
use serde_json::{Map, Value, json};
use sqlx::{Row, TypeInfo, ValueRef, sqlite::SqliteRow};

pub(crate) fn decode(
    r: &Resource,
    row: &SqliteRow,
    alias: Option<&str>,
) -> Result<Value, EngineError> {
    let mut out = Map::with_capacity(r.columns.len());
    for (i, col) in r.columns.iter().enumerate() {
        let k = col.logical_type.kind.as_str();
        let decimal = |f: f64| {
            json!(format!(
                "{:.*}",
                col.logical_type.scale.unwrap_or(10).clamp(0, 64) as usize,
                f
            ))
        };
        let v = if let Some(a) = alias {
            let slot = format!("{a}{i}");
            let raw = row.try_get_raw(slot.as_str()).map_err(sqlx_err)?;
            if raw.is_null() {
                Value::Null
            } else {
                match raw.type_info().name() {
                    "INTEGER" | "INT" | "BOOLEAN" => {
                        let n: i64 = row.try_get_unchecked(slot.as_str()).map_err(sqlx_err)?;
                        if k == "boolean" {
                            json!(n != 0)
                        } else if k == "decimal" {
                            Value::String(n.to_string())
                        } else {
                            json!(n)
                        }
                    }
                    "REAL" | "FLOAT" => {
                        let f: f64 = row.try_get_unchecked(slot.as_str()).map_err(sqlx_err)?;
                        if k == "decimal" { decimal(f) } else { json!(f) }
                    }
                    "BLOB" => {
                        let bytes: Vec<u8> =
                            row.try_get_unchecked(slot.as_str()).map_err(sqlx_err)?;
                        json!(URL_SAFE.encode(bytes))
                    }
                    _ => {
                        let s: String = row.try_get_unchecked(slot.as_str()).map_err(sqlx_err)?;
                        if k == "json" {
                            serde_json::from_str(&s).map_err(|_| {
                                EngineError::InvalidRecord("Invalid JSON value".into())
                            })?
                        } else {
                            json!(s)
                        }
                    }
                }
            }
        } else {
            // Positional index access avoids 2 column-name hash lookups per cell.
            let raw = row.try_get_raw(i).map_err(sqlx_err)?;
            if raw.is_null() {
                Value::Null
            } else {
                match raw.type_info().name() {
                    "INTEGER" | "INT" | "BOOLEAN" => {
                        let n: i64 = row.try_get_unchecked(i).map_err(sqlx_err)?;
                        if k == "boolean" {
                            json!(n != 0)
                        } else if k == "decimal" {
                            Value::String(n.to_string())
                        } else {
                            json!(n)
                        }
                    }
                    "REAL" | "FLOAT" => {
                        let f: f64 = row.try_get_unchecked(i).map_err(sqlx_err)?;
                        if k == "decimal" { decimal(f) } else { json!(f) }
                    }
                    "BLOB" => {
                        let bytes: Vec<u8> = row.try_get_unchecked(i).map_err(sqlx_err)?;
                        json!(URL_SAFE.encode(bytes))
                    }
                    _ => {
                        let s: String = row.try_get_unchecked(i).map_err(sqlx_err)?;
                        if k == "json" {
                            serde_json::from_str(&s).map_err(|_| {
                                EngineError::InvalidRecord("Invalid JSON value".into())
                            })?
                        } else {
                            json!(s)
                        }
                    }
                }
            }
        };
        out.insert(col.name.clone(), v);
    }
    Ok(Value::Object(out))
}
