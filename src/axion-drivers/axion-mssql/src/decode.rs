//! SQL Server rows as JSON records.

use crate::error::{Result, tiberius_err};
use base64::{Engine as _, engine::general_purpose::URL_SAFE};
use serde_json::{Map, Number, Value};
use tiberius::{ColumnData, Row};

pub(crate) fn decode_row(row: &Row) -> Result<Value> {
    let mut map = Map::with_capacity(row.len());
    for (idx, (col, cell)) in row.cells().enumerate() {
        let val = decode_cell(row, idx, cell)?;
        map.insert(col.name().to_owned(), val);
    }
    Ok(Value::Object(map))
}

pub(crate) fn decode_cell(row: &Row, idx: usize, cell: &ColumnData<'static>) -> Result<Value> {
    match cell {
        ColumnData::U8(v) => Ok(v.map_or(Value::Null, |n| Value::Number(Number::from(n)))),
        ColumnData::I16(v) => Ok(v.map_or(Value::Null, |n| Value::Number(Number::from(n)))),
        ColumnData::I32(v) => Ok(v.map_or(Value::Null, |n| Value::Number(Number::from(n)))),
        ColumnData::I64(v) => Ok(v.map_or(Value::Null, |n| Value::Number(Number::from(n)))),
        ColumnData::F32(v) => Ok(v
            .and_then(|f| Number::from_f64(f64::from(f)))
            .map_or(Value::Null, Value::Number)),
        ColumnData::F64(v) => Ok(v
            .and_then(Number::from_f64)
            .map_or(Value::Null, Value::Number)),
        ColumnData::Bit(v) => Ok(v.map_or(Value::Null, Value::Bool)),
        ColumnData::String(v) => Ok(v
            .as_deref()
            .map_or(Value::Null, |s| Value::String(s.to_owned()))),
        ColumnData::Guid(v) => Ok(v.map_or(Value::Null, |u| Value::String(u.to_string()))),
        ColumnData::Binary(v) => Ok(v
            .as_deref()
            .map_or(Value::Null, |b| Value::String(URL_SAFE.encode(b)))),
        ColumnData::Numeric(v) => Ok(v.map_or(Value::Null, |n| Value::String(n.to_string()))),
        ColumnData::Xml(v) => Ok(v
            .as_deref()
            .map_or(Value::Null, |x| Value::String(x.to_string()))),
        ColumnData::Date(_) => {
            let d: Option<chrono::NaiveDate> = row.try_get(idx).map_err(tiberius_err)?;
            Ok(d.map_or(Value::Null, |v| {
                Value::String(v.format("%Y-%m-%d").to_string())
            }))
        }
        ColumnData::Time(_) => {
            let t: Option<chrono::NaiveTime> = row.try_get(idx).map_err(tiberius_err)?;
            Ok(t.map_or(Value::Null, |v| {
                Value::String(v.format("%H:%M:%S%.f").to_string())
            }))
        }
        ColumnData::DateTime(_) | ColumnData::SmallDateTime(_) | ColumnData::DateTime2(_) => {
            let dt: Option<chrono::NaiveDateTime> = row.try_get(idx).map_err(tiberius_err)?;
            Ok(dt.map_or(Value::Null, |v| {
                Value::String(v.format("%Y-%m-%dT%H:%M:%S%.f").to_string())
            }))
        }
        ColumnData::DateTimeOffset(_) => {
            let dto: Option<chrono::DateTime<chrono::FixedOffset>> =
                row.try_get(idx).map_err(tiberius_err)?;
            Ok(dto.map_or(Value::Null, |v| Value::String(v.to_rfc3339())))
        }
    }
}
