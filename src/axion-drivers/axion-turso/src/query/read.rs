//! Collection and record reads, including the projected raw path.

use crate::{
    decode::{RowDecoder, decode_value},
    error::{bad, map_error},
    query::{
        builder::SqlBuilder,
        filter::{MAX_STATEMENT_PARAMS, check_bind_count, order, page, predicate, seek},
    },
};
use axion_db::{
    contract::{Operation, Resource},
    engine::{BackendResult, EngineError},
    sql::{quote_ident, table},
};
use serde_json::{Map, Value};
use turso::{Connection, Value as TursoValue, params::Params};

pub(crate) async fn read_projected_raw(
    conn: &Connection,
    r: &Resource,
    op: &Operation,
) -> Result<BackendResult, EngineError> {
    check_bind_count(
        op.identity
            .len()
            .saturating_add(op.values.len())
            .saturating_add(2),
        &[&op.query.filters],
        MAX_STATEMENT_PARAMS,
    )?;
    let mut projected_cols = Vec::with_capacity(op.query.projection.len());
    for path in &op.query.projection {
        let col = r
            .column(&path[0])
            .ok_or_else(|| bad("Unknown projection column"))?;
        projected_cols.push(col);
    }
    let select_list = projected_cols
        .iter()
        .map(|c| quote_ident(&c.name))
        .collect::<Vec<_>>()
        .join(", ");
    let mut q = SqlBuilder::new(format!("SELECT {select_list} FROM {}", table(r)));
    predicate(&mut q, r, &op.identity, &op.query.filters, "", " WHERE ")?;
    seek(&mut q, r, op)?;
    order(&mut q, r, None, &op.query, "");
    page(&mut q, &op.query)?;
    let (sql, params) = q.into_parts();
    let (_, rows) = collect_rows(conn, &sql, params).await?;
    let mut decoded = Vec::with_capacity(rows.len());
    for row in &rows {
        let mut out = Map::with_capacity(projected_cols.len());
        for (idx, col) in projected_cols.iter().enumerate() {
            let val = row
                .get(idx)
                .map(|cell| decode_value(cell, &col.logical_type))
                .transpose()?
                .unwrap_or(Value::Null);
            out.insert(col.name.clone(), val);
        }
        decoded.push(Value::Object(out));
    }
    let json_str = serde_json::to_string(&decoded)
        .map_err(|_| EngineError::InvalidRecord("Failed to serialize projected rows".into()))?;
    Ok(BackendResult::RawJson(json_str))
}

pub(crate) async fn read_rows(
    conn: &Connection,
    r: &Resource,
    op: &Operation,
) -> Result<BackendResult, EngineError> {
    check_bind_count(
        op.identity
            .len()
            .saturating_add(op.values.len())
            .saturating_add(2),
        &[&op.query.filters],
        MAX_STATEMENT_PARAMS,
    )?;
    let mut q = SqlBuilder::new(format!("SELECT * FROM {}", table(r)));
    predicate(&mut q, r, &op.identity, &op.query.filters, "", " WHERE ")?;
    seek(&mut q, r, op)?;
    order(&mut q, r, None, &op.query, "");
    page(&mut q, &op.query)?;
    let (sql, params) = q.into_parts();
    let (col_names, rows) = collect_rows(conn, &sql, params).await?;
    let decoder = RowDecoder::new(r, &col_names, None)?;
    let decoded = rows
        .iter()
        .map(|row| decoder.decode(row))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(BackendResult::Rows(decoded))
}

/// Execute a query and fully exhaust + drop the [`turso::Rows`] handle before returning.
///
/// Turso forbids committing a transaction or starting another statement while a `Rows`
/// stream is still active on the connection.
pub(crate) async fn collect_rows(
    conn: &Connection,
    sql: &str,
    params: Params,
) -> Result<(Vec<String>, Vec<Vec<TursoValue>>), EngineError> {
    let mut rows = conn.query(sql, params).await.map_err(map_error)?;
    let col_names = rows.column_names();
    let col_count = col_names.len();
    let mut out = Vec::new();
    while let Some(row) = rows.next().await.map_err(map_error)? {
        let mut values = Vec::with_capacity(col_count);
        for i in 0..col_count {
            values.push(row.get_value(i).map_err(map_error)?);
        }
        out.push(values);
    }
    drop(rows);
    Ok((col_names, out))
}
