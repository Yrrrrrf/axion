//! Turso rows as JSON records.

use axion_db::{contract::Resource, engine::EngineError};
use base64::{Engine as _, engine::general_purpose::URL_SAFE};
use serde_json::{Map, Value, json};
use std::borrow::Cow;
use turso::Value as TursoValue;

pub(crate) fn decode_value(
    raw: &TursoValue,
    ty: &axion_db::contract::LogicalType,
) -> Result<Value, EngineError> {
    let k = ty.kind.as_str();
    let v = match raw {
        TursoValue::Null => Value::Null,
        TursoValue::Integer(n) => {
            if k == "boolean" {
                json!(*n != 0)
            } else if k == "decimal" {
                Value::String(n.to_string())
            } else {
                json!(n)
            }
        }
        TursoValue::Real(f) => {
            if k == "decimal" {
                json!(format!(
                    "{:.*}",
                    ty.scale.unwrap_or(10).clamp(0, 64) as usize,
                    f
                ))
            } else {
                json!(f)
            }
        }
        TursoValue::Blob(bytes) => json!(URL_SAFE.encode(bytes)),
        TursoValue::Text(s) => {
            if k == "json" {
                serde_json::from_str(s)
                    .map_err(|_| EngineError::InvalidRecord("Invalid JSON value".into()))?
            } else {
                json!(s)
            }
        }
    };
    Ok(v)
}

/// Turns result rows into records of `resource`. Column positions are resolved once per
/// result set, not once per cell.
pub(crate) struct RowDecoder<'a> {
    resource: &'a Resource,
    /// Result-set position of each resource column, in column order.
    slots: Vec<usize>,
}

impl<'a> RowDecoder<'a> {
    /// With `alias`, column `i` of the resource is selected as `{alias}{i}`.
    pub(crate) fn new(
        resource: &'a Resource,
        col_names: &[String],
        alias: Option<&str>,
    ) -> Result<Self, EngineError> {
        let slots = resource
            .columns
            .iter()
            .enumerate()
            .map(|(i, col)| {
                let name = alias.map_or_else(
                    || Cow::Borrowed(col.name.as_str()),
                    |a| Cow::Owned(format!("{a}{i}")),
                );
                col_names
                    .iter()
                    .position(|c| *c == name)
                    .or_else(|| col_names.iter().position(|c| c.eq_ignore_ascii_case(&name)))
                    .ok_or_else(|| {
                        EngineError::InvalidRecord(format!("Missing column '{name}' in result row"))
                    })
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { resource, slots })
    }

    pub(crate) fn decode(&self, row: &[TursoValue]) -> Result<Value, EngineError> {
        let mut out = Map::with_capacity(self.slots.len());
        for (col, &idx) in self.resource.columns.iter().zip(&self.slots) {
            let raw = row.get(idx).ok_or_else(|| {
                EngineError::InvalidRecord(format!("Row missing value at index {idx}"))
            })?;
            out.insert(col.name.clone(), decode_value(raw, &col.logical_type)?);
        }
        Ok(Value::Object(out))
    }
}
