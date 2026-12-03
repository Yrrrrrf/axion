//! Collection and record reads, including the JSON-aggregated fast path.

use crate::{
    decode::decode,
    error::sqlx_err,
    query::builder::{parts, sql_str_literal},
};
use axion_db::{
    contract::{Column, Operation, Resource},
    driver::FlatReadPlan,
    engine::{BackendResult, EngineError},
    sql::{
        lite::{
            MAX_STATEMENT_PARAMS, SqlBuilder, check_bind_count, order, page, predicate, read_query,
            seek,
        },
        quote_ident, table,
    },
};

fn sqlite_json_safe_kind(kind: &str) -> bool {
    matches!(
        kind,
        "string"
            | "integer"
            | "number"
            | "uuid"
            | "date"
            | "time"
            | "datetime"
            | "duration"
            | "enum"
    )
}

/// Fast-path SQLite JSON aggregation (`json_group_array(json_object(...))`) returning a single
/// `RawJson` string across `sqlx-sqlite`'s worker channel instead of N individual `SqliteRow`s.
pub(crate) async fn try_read_raw_json(
    conn: &mut sqlx::SqliteConnection,
    r: &Resource,
    op: &Operation,
    plan: &FlatReadPlan<'_>,
) -> Option<Result<BackendResult, EngineError>> {
    let is_one = plan.is_single;
    if is_one && (op.query.offset != 0 || !op.query.sort.is_empty()) {
        return None;
    }

    // Resolve projected columns (or the full column list) and require each to be JSON-safe.
    let cols: Vec<&Column> = if plan.columns.is_empty() {
        r.columns.iter().collect()
    } else {
        plan.columns
            .iter()
            .map(|name| r.column(name))
            .collect::<Option<_>>()?
    };
    if cols.is_empty()
        || cols
            .iter()
            .any(|c| !sqlite_json_safe_kind(&c.logical_type.kind))
    {
        return None;
    }

    if let Err(err) = check_bind_count(
        op.identity
            .len()
            .saturating_add(op.values.len())
            .saturating_add(2),
        &[&op.query.filters],
        MAX_STATEMENT_PARAMS,
    ) {
        return Some(Err(err));
    }

    let select_cols = cols
        .iter()
        .map(|c| quote_ident(&c.name))
        .collect::<Vec<_>>()
        .join(", ");
    let json_obj_args = cols
        .iter()
        .map(|c| format!("{}, {}", sql_str_literal(&c.name), quote_ident(&c.name)))
        .collect::<Vec<_>>()
        .join(", ");

    if is_one {
        let mut q = SqlBuilder::new(format!(
            "SELECT json_object({json_obj_args}) FROM {}",
            table(r)
        ));
        if let Err(err) = predicate(&mut q, r, &op.identity, &op.query.filters, "", " WHERE ") {
            return Some(Err(err));
        }
        q.push(" LIMIT 1");
        let (sql, args) = match parts(q) {
            Ok(parts) => parts,
            Err(err) => return Some(Err(err)),
        };
        let row: Option<(String,)> =
            match sqlx::query_as_with(&sql, args).fetch_optional(conn).await {
                Ok(row) => row,
                Err(err) => return Some(Err(sqlx_err(err))),
            };
        return match row {
            Some((json_str,)) => Some(Ok(BackendResult::RawJson(json_str))),
            None => Some(Ok(BackendResult::Record(None))),
        };
    }

    let mut q = SqlBuilder::new(format!(
        "SELECT COALESCE(json_group_array(json_object({json_obj_args})), '[]') FROM (SELECT {select_cols} FROM {}",
        table(r)
    ));
    if let Err(err) = predicate(&mut q, r, &op.identity, &op.query.filters, "", " WHERE ") {
        return Some(Err(err));
    }
    if let Err(err) = seek(&mut q, r, op) {
        return Some(Err(err));
    }
    order(&mut q, r, None, &op.query, "");
    if let Err(err) = page(&mut q, &op.query) {
        return Some(Err(err));
    }
    q.push(")");

    let (sql, args) = match parts(q) {
        Ok(parts) => parts,
        Err(err) => return Some(Err(err)),
    };
    let (json_str,): (String,) = match sqlx::query_as_with(&sql, args).fetch_one(conn).await {
        Ok(row) => row,
        Err(err) => return Some(Err(sqlx_err(err))),
    };
    Some(Ok(BackendResult::RawJson(json_str)))
}

pub(crate) async fn read_rows(
    conn: &mut sqlx::SqliteConnection,
    r: &Resource,
    op: &Operation,
) -> Result<BackendResult, EngineError> {
    let q = read_query(r, op)?;
    let (sql, args) = parts(q)?;
    Ok(BackendResult::Rows(
        sqlx::query_with(&sql, args)
            .fetch_all(conn)
            .await
            .map_err(sqlx_err)?
            .iter()
            .map(|row| decode(r, row, None))
            .collect::<Result<_, _>>()?,
    ))
}
