//! Creating, updating and deleting records.

use crate::{
    decode::decode,
    error::{bad, sqlx_err},
    query::{
        builder::bind,
        filter::{MAX_STATEMENT_PARAMS, check_bind_count, predicate},
    },
};
use axion_db::{
    contract::{Operation, Resource},
    engine::{BackendResult, EngineError},
    sql::{quote_ident, table},
};
use sqlx::{QueryBuilder, SqliteConnection};

/// Create, update or delete one record.
pub(crate) async fn execute(
    conn: &mut SqliteConnection,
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
    let mut q = QueryBuilder::new(match op.kind.as_str() {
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
                    op.values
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
                bind(&mut q, r, n, v)?;
            }
            q.push(")");
        }
        "update" => {
            for (i, (n, v)) in op.values.iter().enumerate() {
                if i > 0 {
                    q.push(",");
                }
                q.push(quote_ident(n)).push("=");
                bind(&mut q, r, n, v)?;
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
        return Ok(BackendResult::Count(
            q.build()
                .execute(&mut *conn)
                .await
                .map_err(sqlx_err)?
                .rows_affected(),
        ));
    }
    if op.kind == "create" || !op.values.is_empty() {
        q.push(" RETURNING *");
    }
    Ok(BackendResult::Record(
        q.build()
            .fetch_optional(&mut *conn)
            .await
            .map_err(sqlx_err)?
            .map(|row| decode(r, &row, None))
            .transpose()?,
    ))
}
