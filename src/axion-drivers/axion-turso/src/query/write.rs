//! Creating, updating and deleting records.

use crate::{
    decode::RowDecoder,
    error::{bad, map_error},
    query::{
        builder::{SqlBuilder, bind_value},
        filter::{MAX_STATEMENT_PARAMS, check_bind_count, predicate},
        read::collect_rows,
    },
};
use axion_db::{
    contract::{Operation, Resource},
    engine::{BackendResult, EngineError},
    sql::{quote_ident, table},
};
use turso::Connection;

/// Create, update or delete one record.
pub(crate) async fn execute(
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
    let mut q = SqlBuilder::new(match op.kind.as_str() {
        "create" => format!("INSERT INTO {}", table(r)),
        "update" if !op.values.is_empty() => format!("UPDATE {} SET ", table(r)),
        "update" => format!("SELECT * FROM {}", table(r)),
        "delete" => format!("DELETE FROM {}", table(r)),
        _ => return Err(EngineError::Unsupported("Operation unsupported".into())),
    });
    match op.kind.as_str() {
        "create" if op.values.is_empty() => {
            q.push(" DEFAULT VALUES");
        }
        "create" => {
            q.push(" (")
                .push(
                    &op.values
                        .iter()
                        .map(|(n, _)| quote_ident(n))
                        .collect::<Vec<_>>()
                        .join(","),
                )
                .push(") VALUES (");
            for (i, (n, v)) in op.values.iter().enumerate() {
                if i > 0 {
                    q.push(",");
                }
                bind_value(&mut q, r, n, v)?;
            }
            q.push(")");
        }
        "update" => {
            for (i, (n, v)) in op.values.iter().enumerate() {
                if i > 0 {
                    q.push(",");
                }
                q.push(&quote_ident(n)).push("=");
                bind_value(&mut q, r, n, v)?;
            }
        }
        _ => (),
    }
    if op.kind != "create" {
        if op.identity.is_empty() {
            return Err(bad("Complete identity required"));
        }
        predicate(&mut q, r, &op.identity, &[], "", " WHERE ")?;
    }
    if op.kind == "delete" {
        let (sql, params) = q.into_parts();
        let count = conn.execute(&sql, params).await.map_err(map_error)?;
        return Ok(BackendResult::Count(count));
    }
    if op.kind == "create" || !op.values.is_empty() {
        q.push(" RETURNING *");
    }
    let (sql, params) = q.into_parts();
    let (col_names, rows) = collect_rows(conn, &sql, params).await?;
    let record = rows
        .first()
        .map(|row| RowDecoder::new(r, &col_names, None)?.decode(row))
        .transpose()?;
    Ok(BackendResult::Record(record))
}
