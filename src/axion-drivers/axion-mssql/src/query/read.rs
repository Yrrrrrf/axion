//! Reads streamed straight to JSON, without building records.

use crate::{
    connection::MssqlClient,
    error::Result,
    query::{
        builder::{ROW, TsqlBuilder, push_identities, qualified, quote_ident},
        filter::{check_bind_count, push_filters, push_seek, push_sort_page},
    },
};
use axion_db::{
    contract::{Operation, Resource},
    engine::{BackendResult, EngineError},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE};
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use tiberius::{ColumnData, Row};
use uuid::Uuid;

struct DirectRow<'a>(&'a Row);

impl Serialize for DirectRow<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (idx, (col, cell)) in self.0.cells().enumerate() {
            let name = col.name();
            match cell {
                ColumnData::U8(Some(n)) => map.serialize_entry(name, n)?,
                ColumnData::I16(Some(n)) => map.serialize_entry(name, n)?,
                ColumnData::I32(Some(n)) => map.serialize_entry(name, n)?,
                ColumnData::I64(Some(n)) => map.serialize_entry(name, n)?,
                ColumnData::F32(Some(f)) if f.is_finite() => map.serialize_entry(name, f)?,
                ColumnData::F64(Some(f)) if f.is_finite() => map.serialize_entry(name, f)?,
                ColumnData::Bit(Some(b)) => map.serialize_entry(name, b)?,
                ColumnData::String(Some(s)) => map.serialize_entry(name, s.as_ref())?,
                ColumnData::Guid(Some(u)) => {
                    let mut buf = Uuid::encode_buffer();
                    map.serialize_entry(name, u.hyphenated().encode_lower(&mut buf))?;
                }
                ColumnData::Binary(Some(b)) => {
                    map.serialize_entry(name, &URL_SAFE.encode(b.as_ref()))?;
                }
                ColumnData::Numeric(Some(n)) => {
                    map.serialize_entry(name, &n.to_string())?;
                }
                ColumnData::Xml(Some(x)) => {
                    map.serialize_entry(name, &x.to_string())?;
                }
                ColumnData::Date(_) => {
                    let d: Option<chrono::NaiveDate> =
                        self.0.try_get(idx).map_err(serde::ser::Error::custom)?;
                    match d {
                        Some(v) => map.serialize_entry(name, &v.format("%Y-%m-%d").to_string())?,
                        None => map.serialize_entry(name, &None::<()>)?,
                    }
                }
                ColumnData::Time(_) => {
                    let t: Option<chrono::NaiveTime> =
                        self.0.try_get(idx).map_err(serde::ser::Error::custom)?;
                    match t {
                        Some(v) => {
                            map.serialize_entry(name, &v.format("%H:%M:%S%.f").to_string())?
                        }
                        None => map.serialize_entry(name, &None::<()>)?,
                    }
                }
                ColumnData::DateTime(_)
                | ColumnData::SmallDateTime(_)
                | ColumnData::DateTime2(_) => {
                    let dt: Option<chrono::NaiveDateTime> =
                        self.0.try_get(idx).map_err(serde::ser::Error::custom)?;
                    match dt {
                        Some(v) => map
                            .serialize_entry(name, &v.format("%Y-%m-%dT%H:%M:%S%.f").to_string())?,
                        None => map.serialize_entry(name, &None::<()>)?,
                    }
                }
                ColumnData::DateTimeOffset(_) => {
                    let dto: Option<chrono::DateTime<chrono::FixedOffset>> =
                        self.0.try_get(idx).map_err(serde::ser::Error::custom)?;
                    match dto {
                        Some(v) => map.serialize_entry(name, &v.to_rfc3339())?,
                        None => map.serialize_entry(name, &None::<()>)?,
                    }
                }
                _ => map.serialize_entry(name, &None::<()>)?,
            }
        }
        map.end()
    }
}

struct DirectRows<'a>(&'a [Row]);

impl Serialize for DirectRows<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for row in self.0 {
            seq.serialize_element(&DirectRow(row))?;
        }
        seq.end()
    }
}

/// Zero-`Map` flat read (`many` or complete-PK `one`) with SQL-side projection pushdown.
pub(crate) async fn execute_read_raw(
    client: &mut MssqlClient,
    resource: &Resource,
    op: &Operation,
) -> Result<BackendResult> {
    check_bind_count(
        op.identity
            .len()
            .saturating_add(op.values.len())
            .saturating_add(2),
        &[&op.query.filters],
    )?;
    if !resource.supported_operations.contains(&op.kind) {
        return Err(EngineError::unsupported(
            "Operation unsupported on resource",
        ));
    }
    let tbl = qualified(&resource.schema, &resource.name);
    let alias = quote_ident(ROW);
    let mut q = TsqlBuilder::new("SELECT ");
    if op.query.projection.is_empty() {
        q.push(&alias).push(".*");
    } else {
        let mut select_cols = Vec::with_capacity(op.query.projection.len());
        for path in &op.query.projection {
            let name = path
                .first()
                .ok_or_else(|| EngineError::invalid("Empty projection path"))?;
            if resource.column(name).is_none() {
                return Err(EngineError::invalid("Unknown projection field"));
            }
            select_cols.push(qualified(ROW, name));
        }
        q.push(&select_cols.join(", "));
    }
    q.push(" FROM ")
        .push(&tbl)
        .push(" AS ")
        .push(&alias)
        .push(" WHERE 1 = 1");
    push_identities(&mut q, resource, ROW, &op.identity)?;
    push_filters(&mut q, resource, ROW, &op.query.filters)?;
    push_seek(&mut q, resource, &op.query)?;
    push_sort_page(&mut q, resource, &op.query, Vec::new())?;
    let rows = q.fetch_rows(client).await?;
    if op.query.result.cardinality == "one" {
        return match rows.as_slice() {
            [] => Ok(BackendResult::Rows(Vec::new())),
            [single] => {
                let json_str = serde_json::to_string(&DirectRow(single))
                    .map_err(|_| EngineError::invalid_record("Failed to serialize row"))?;
                Ok(BackendResult::RawJson(json_str))
            }
            _ => Err(EngineError::invalid("Expected single record")),
        };
    }
    let json_str = serde_json::to_string(&DirectRows(&rows))
        .map_err(|_| EngineError::invalid_record("Failed to serialize rows"))?;
    Ok(BackendResult::RawJson(json_str))
}
