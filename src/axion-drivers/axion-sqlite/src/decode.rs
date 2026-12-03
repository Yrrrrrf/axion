//! SQLite rows as JSON records.

use crate::error::sqlx_err;
use axion_db::{
    contract::{LogicalType, Resource},
    engine::EngineError,
    sql::lite::{Cell, decode_cell},
};
use serde_json::{Map, Value};
use sqlx::{ColumnIndex, Row, TypeInfo, ValueRef, sqlite::SqliteRow};

/// One record of `r` from `row`: by position, or from the columns aliased `{alias}0`, `{alias}1`, ….
pub(crate) fn decode(
    r: &Resource,
    row: &SqliteRow,
    alias: Option<&str>,
) -> Result<Value, EngineError> {
    let mut out = Map::with_capacity(r.columns.len());
    for (i, col) in r.columns.iter().enumerate() {
        let value = match alias {
            Some(a) => cell(row, format!("{a}{i}").as_str(), &col.logical_type)?,
            // Positional index access avoids 2 column-name hash lookups per cell.
            None => cell(row, i, &col.logical_type)?,
        };
        out.insert(col.name.clone(), value);
    }
    Ok(Value::Object(out))
}

fn cell<I: ColumnIndex<SqliteRow> + Copy>(
    row: &SqliteRow,
    i: I,
    ty: &LogicalType,
) -> Result<Value, EngineError> {
    let raw = row.try_get_raw(i).map_err(sqlx_err)?;
    if raw.is_null() {
        return decode_cell(Cell::Null, ty);
    }
    match raw.type_info().name() {
        "INTEGER" | "INT" | "BOOLEAN" => decode_cell(
            Cell::Integer(row.try_get_unchecked(i).map_err(sqlx_err)?),
            ty,
        ),
        "REAL" | "FLOAT" => {
            decode_cell(Cell::Real(row.try_get_unchecked(i).map_err(sqlx_err)?), ty)
        }
        "BLOB" => {
            let bytes: Vec<u8> = row.try_get_unchecked(i).map_err(sqlx_err)?;
            decode_cell(Cell::Blob(&bytes), ty)
        }
        _ => {
            let text: String = row.try_get_unchecked(i).map_err(sqlx_err)?;
            decode_cell(Cell::Text(&text), ty)
        }
    }
}
