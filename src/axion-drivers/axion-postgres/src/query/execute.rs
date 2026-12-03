//! Every resource operation (read, create, update, delete) and row locks.

use crate::{
    cache::{MetaCache, resolve_meta},
    decode::decode_record_if_needed,
    error::{Result, sqlx_err},
    query::{
        builder::{Fields, ROW, bind_col, identities, sql_value},
        filter::{check_bind_count, filters, seek, sort_page},
        read::{fetch_json, fetch_one, resolve_projection},
    },
};
use axion_db::{
    contract::{Operation, Resource},
    driver::complete_identity,
    engine::{BackendResult, EngineError},
    sql::quote_ident,
};
use sqlx::{PgConnection, QueryBuilder};

pub(crate) async fn execute_with_cache(
    conn: &mut PgConnection,
    resource: &Resource,
    op: &Operation,
    cache: &MetaCache,
    allow_raw: bool,
) -> Result<BackendResult> {
    let identity = &op.identity;
    let values = &op.values;
    check_bind_count(
        identity
            .len()
            .saturating_add(values.len())
            .saturating_add(2),
        &[&op.query.filters],
    )?;
    if !op.unset.is_empty() {
        return Err(EngineError::unsupported(
            "Field removal is unsupported in PostgreSQL",
        ));
    }
    if matches!(op.kind.as_str(), "update" | "delete") {
        complete_identity(resource, identity)?;
    }
    if !resource.supported_operations.contains(&op.kind) {
        return Err(EngineError::unsupported(
            "Operation unsupported on resource",
        ));
    }
    let meta = resolve_meta(conn, resource, cache).await?;
    for (name, _) in values {
        let field = meta
            .column_index
            .get(name)
            .and_then(|&idx| resource.columns.get(idx))
            .or_else(|| resource.column(name))
            .ok_or_else(|| EngineError::invalid("Unknown write field"))?;
        if field.read_only || (op.kind == "update" && resource.primary_key_columns.contains(name)) {
            return Err(EngineError::invalid("Field cannot be written"));
        }
    }
    let casts = &meta.casts;
    let quoted_table: &str = &meta.quoted_table;
    let (select_list, selected_needs_rust) =
        resolve_projection(resource, &meta, &op.query.projection)?;
    let has_projection = !op.query.projection.is_empty();
    let alias = quote_ident(ROW);
    let is_complete_pk = complete_identity(resource, identity).is_ok();
    let can_raw_one =
        op.query.result.cardinality == "one" && is_complete_pk && op.query.offset == 0;
    let can_raw = allow_raw
        && !selected_needs_rust
        && op.query.result.field.is_empty()
        && (op.query.result.cardinality == "many" || can_raw_one);

    // Canonical `.persistent(true)` single-PK raw-JSON lookup (full-row, offset == 0, no sort/filters)
    if can_raw
        && !has_projection
        && op.kind == "read"
        && op.query.result.cardinality == "one"
        && op.query.offset == 0
        && op.query.sort.is_empty()
        && op.query.filters.is_empty()
        && identity.len() == 1
        && let Some(sql) = &meta.pk_lookup_raw_sql
        && resource
            .primary_key_columns
            .first()
            .is_some_and(|pk| pk == &identity[0].0)
        && let Some(col) = meta
            .column_index
            .get(&identity[0].0)
            .and_then(|&idx| resource.columns.get(idx))
        && let Some((_, delim)) = casts.get(&identity[0].0)
        && let Some(bound) = sql_value(&identity[0].1, &col.logical_type, false, *delim)?
    {
        let raw: Option<String> = sqlx::query_scalar(sql.as_ref())
            .persistent(true)
            .bind(bound)
            .fetch_optional(conn)
            .await
            .map_err(sqlx_err)?;
        return Ok(match raw {
            Some(json_text) => BackendResult::RawJson(json_text),
            None => BackendResult::Record(None),
        });
    }

    // Canonical `.persistent(true)` default paginated raw-JSON collection read (full-row only)
    if can_raw
        && !has_projection
        && op.kind == "read"
        && op.query.result.cardinality == "many"
        && identity.is_empty()
        && op.query.filters.is_empty()
        && op.query.sort.is_empty()
        && let Some(sql) = &meta.default_list_raw_sql
    {
        let limit =
            i64::try_from(op.query.limit).map_err(|_| EngineError::invalid("Limit too large"))?;
        let offset =
            i64::try_from(op.query.offset).map_err(|_| EngineError::invalid("Offset too large"))?;
        let raw: String = sqlx::query_scalar(sql.as_ref())
            .persistent(true)
            .bind(limit)
            .bind(offset)
            .fetch_one(conn)
            .await
            .map_err(sqlx_err)?;
        return Ok(BackendResult::RawJson(raw));
    }

    // Canonical `.persistent(true)` single-PK delete
    if op.kind == "delete"
        && identity.len() == 1
        && let Some(sql) = &meta.pk_delete_sql
        && resource
            .primary_key_columns
            .first()
            .is_some_and(|pk| pk == &identity[0].0)
        && let Some(col) = meta
            .column_index
            .get(&identity[0].0)
            .and_then(|&idx| resource.columns.get(idx))
        && let Some((_, delim)) = casts.get(&identity[0].0)
        && let Some(bound) = sql_value(&identity[0].1, &col.logical_type, false, *delim)?
    {
        let affected = sqlx::query(sql.as_ref())
            .persistent(true)
            .bind(bound)
            .execute(conn)
            .await
            .map_err(sqlx_err)?
            .rows_affected();
        return Ok(BackendResult::Count(affected));
    }

    let mut q = QueryBuilder::new("");
    match op.kind.as_str() {
        "read" if can_raw => {
            // Guarded `.persistent(true)`: only cache low-cardinality dynamic shapes (<=2 filters,
            // no `in`/`notin` list expansion) so sqlx's per-connection LRU never thrashes.
            let persistent = op.query.filters.len() <= 2
                && !op
                    .query
                    .filters
                    .iter()
                    .any(|f| matches!(f.operator.as_str(), "in" | "notin"));
            if op.query.result.cardinality == "one" {
                q.push("SELECT pg_catalog.row_to_json(t)::text FROM (SELECT ")
                    .push(select_list.as_ref())
                    .push(" FROM ")
                    .push(quoted_table)
                    .push(" AS ")
                    .push(&alias)
                    .push(" WHERE TRUE");
                identities(&mut q, resource, casts, ROW, identity)?;
                filters(&mut q, resource, casts, ROW, &op.query.filters)?;
                q.push(" LIMIT 1) AS t");
                let raw: Option<String> = q
                    .build_query_scalar()
                    .persistent(persistent)
                    .fetch_optional(conn)
                    .await
                    .map_err(sqlx_err)?;
                Ok(match raw {
                    Some(json_text) => BackendResult::RawJson(json_text),
                    None => BackendResult::Record(None),
                })
            } else {
                q.push("SELECT coalesce(pg_catalog.json_agg(t), '[]'::json)::text FROM (SELECT ")
                    .push(select_list.as_ref())
                    .push(" FROM ")
                    .push(quoted_table)
                    .push(" AS ")
                    .push(&alias)
                    .push(" WHERE TRUE");
                identities(&mut q, resource, casts, ROW, identity)?;
                filters(&mut q, resource, casts, ROW, &op.query.filters)?;
                seek(&mut q, resource, casts, &op.query)?;
                sort_page(&mut q, resource, &op.query, vec![])?;
                q.push(") AS t");
                let raw: String = q
                    .build_query_scalar()
                    .persistent(persistent)
                    .fetch_one(conn)
                    .await
                    .map_err(sqlx_err)?;
                Ok(BackendResult::RawJson(raw))
            }
        }
        "read" | "update" if op.kind == "read" || values.is_empty() => {
            q.push("SELECT pg_catalog.to_jsonb(")
                .push(&alias)
                .push(".*) FROM ")
                .push(quoted_table)
                .push(" AS ")
                .push(&alias)
                .push(" WHERE TRUE");
            identities(&mut q, resource, casts, ROW, identity)?;
            if op.kind == "update" {
                q.push(" LIMIT 1");
                return Ok(BackendResult::Record(
                    fetch_one(&mut q, conn)
                        .await?
                        .map(|row| decode_record_if_needed(row, resource, meta.needs_value_decode))
                        .transpose()?,
                ));
            }
            filters(&mut q, resource, casts, ROW, &op.query.filters)?;
            seek(&mut q, resource, casts, &op.query)?;
            sort_page(&mut q, resource, &op.query, vec![])?;
            Ok(BackendResult::Rows(
                fetch_json(&mut q, conn)
                    .await?
                    .into_iter()
                    .map(|row| decode_record_if_needed(row, resource, meta.needs_value_decode))
                    .collect::<Result<_>>()?,
            ))
        }
        "create" => {
            q.push("INSERT INTO ")
                .push(quoted_table)
                .push(" AS ")
                .push(&alias);
            if values.is_empty() {
                q.push(" DEFAULT VALUES");
            } else {
                q.push(" (");
                for (i, (name, _)) in values.iter().enumerate() {
                    if i != 0 {
                        q.push(", ");
                    }
                    if let Some(qcol) = meta.quoted_columns.get(name) {
                        q.push(qcol.as_ref());
                    } else {
                        q.push(quote_ident(name));
                    }
                }
                q.push(") VALUES (");
                for (i, (field, value)) in values.iter().enumerate() {
                    if i != 0 {
                        q.push(", ");
                    }
                    bind_col(&mut q, resource, casts, field, value, true)?;
                }
                q.push(")");
            }
            q.push(" RETURNING pg_catalog.to_jsonb(")
                .push(&alias)
                .push(".*)");
            Ok(BackendResult::Record(
                fetch_one(&mut q, conn)
                    .await?
                    .map(|row| decode_record_if_needed(row, resource, meta.needs_value_decode))
                    .transpose()?,
            ))
        }
        "update" => {
            q.push("UPDATE ")
                .push(quoted_table)
                .push(" AS ")
                .push(&alias)
                .push(" SET ");
            for (i, (field, value)) in values.iter().enumerate() {
                if i != 0 {
                    q.push(", ");
                }
                if let Some(qcol) = meta.quoted_columns.get(field) {
                    q.push(qcol.as_ref());
                } else {
                    q.push(quote_ident(field));
                }
                q.push(" = ");
                bind_col(&mut q, resource, casts, field, value, true)?;
            }
            q.push(" WHERE TRUE");
            identities(&mut q, resource, casts, ROW, identity)?;
            q.push(" RETURNING pg_catalog.to_jsonb(")
                .push(&alias)
                .push(".*)");
            Ok(BackendResult::Record(
                fetch_one(&mut q, conn)
                    .await?
                    .map(|row| decode_record_if_needed(row, resource, meta.needs_value_decode))
                    .transpose()?,
            ))
        }
        "delete" => {
            q.push("DELETE FROM ")
                .push(quoted_table)
                .push(" AS ")
                .push(&alias)
                .push(" WHERE TRUE");
            identities(&mut q, resource, casts, ROW, identity)?;
            Ok(BackendResult::Count(
                q.build()
                    .persistent(false)
                    .execute(conn)
                    .await
                    .map_err(sqlx_err)?
                    .rows_affected(),
            ))
        }
        _ => Err(EngineError::unsupported("Unsupported relational operation")),
    }
}

/// `SELECT ... FOR UPDATE` on one record, held until the transaction ends.
pub(crate) async fn lock(
    conn: &mut PgConnection,
    resource: &Resource,
    identity: Fields<'_>,
    cache: &MetaCache,
) -> Result<()> {
    complete_identity(resource, identity)?;
    let meta = resolve_meta(conn, resource, cache).await?;
    let mut q = QueryBuilder::new("SELECT 1 FROM ");
    q.push(meta.quoted_table.as_ref())
        .push(" AS ")
        .push(quote_ident(ROW))
        .push(" WHERE TRUE");
    identities(&mut q, resource, &meta.casts, ROW, identity)?;
    q.push(" FOR UPDATE");
    q.build().fetch_optional(conn).await.map_err(sqlx_err)?;
    Ok(())
}
