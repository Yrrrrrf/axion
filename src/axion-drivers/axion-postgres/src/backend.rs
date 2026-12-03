//! PostgreSQL implementation of the engine's portable operations.
use base64::{
    Engine as _,
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
};
use serde_json::{Map, Value};
use sqlx::{PgConnection, Postgres, QueryBuilder, Row, ValueRef, postgres::PgRow, types::Json};
use std::collections::HashMap;

use super::catalog::{qualified, quote_ident, routine_arg_casts};
use crate::{MetaCache, ResourceMeta, RoutineCache, sqlx_err};
use axion_db::{
    contract::{
        Filter, LogicalType, Operation, QuerySpec, Relationship, Resource, Routine, Traverse,
    },
    engine::{BackendResult, EngineError},
};
use std::sync::Arc;

type Result<T> = std::result::Result<T, EngineError>;
type Fields<'a> = &'a [(String, Value)];
type Casts = HashMap<String, (String, char)>;
const ROW: &str = "axion_row";
const SOURCE: &str = "axion_source";
const EDGE: &str = "axion_edge";

fn invalid(message: impl Into<String>) -> EngineError {
    EngineError::Invalid(message.into())
}
fn bad_row(message: impl Into<String>) -> EngineError {
    EngineError::InvalidRecord(message.into())
}
fn unsupported(message: impl Into<String>) -> EngineError {
    EngineError::Unsupported(message.into())
}

fn type_needs_value_decode(tp: &LogicalType) -> bool {
    match tp.kind.as_str() {
        "decimal" | "binary" | "duration" => true,
        "array" | "set" => tp.element.as_deref().is_some_and(type_needs_value_decode),
        "object" => {
            tp.fields.iter().any(|(_, t)| type_needs_value_decode(t))
                || tp
                    .additional_type
                    .as_deref()
                    .is_some_and(type_needs_value_decode)
        }
        "tuple" => tp.items.iter().any(type_needs_value_decode),
        "union" => tp.variants.iter().any(type_needs_value_decode),
        _ => false,
    }
}

/// True when Rust-side `decode_record` is required for `RawJson` reads (`decimal` needs exact
/// Contract 1.1 `NaN` rejection & exponent normalization, `duration` needs interval decoding, and
/// nested types may contain `decimal`/`binary`/`duration`). Top-level `binary` columns are
/// decoded in SQL via `ResourceMeta::select_list` (byte-identical to `base64::URL_SAFE`).
pub(crate) fn resource_needs_rust_decode(resource: &Resource) -> bool {
    resource
        .columns
        .iter()
        .any(|c| match c.logical_type.kind.as_str() {
            "binary" => false,
            "decimal" | "duration" => true,
            _ => type_needs_value_decode(&c.logical_type),
        })
}

/// True when `to_jsonb` row outputs (used by `create`/`update` RETURNING or embedded reads) need
/// Rust-side `decode_record`.
pub(crate) fn resource_needs_value_decode(resource: &Resource) -> bool {
    resource
        .columns
        .iter()
        .any(|c| type_needs_value_decode(&c.logical_type))
}

/// Build a SQL `SELECT` list for `RawJson` passthrough (either the full cached `meta.select_list`
/// or a pushed-down top-level `op.query.projection`), along with whether any *selected* column
/// still requires Rust-side `decode_record`.
pub(crate) fn resolve_projection<'a>(
    resource: &Resource,
    meta: &'a ResourceMeta,
    projection: &[Vec<String>],
) -> Result<(std::borrow::Cow<'a, str>, bool)> {
    if projection.is_empty() {
        return Ok((
            std::borrow::Cow::Borrowed(&meta.select_list),
            meta.needs_rust_decode,
        ));
    }
    if !projection.iter().all(|p| p.len() == 1) {
        return Ok((std::borrow::Cow::Borrowed(&meta.select_list), true));
    }
    let mut parts = Vec::with_capacity(projection.len());
    let mut needs_rust = false;
    for path in projection {
        let name = &path[0];
        let col = meta
            .column_index
            .get(name)
            .and_then(|&idx| resource.columns.get(idx))
            .or_else(|| resource.column(name))
            .ok_or_else(|| invalid("Unknown projection field"))?;
        let col_needs_rust = match col.logical_type.kind.as_str() {
            "binary" => false,
            "decimal" | "duration" => true,
            _ => type_needs_value_decode(&col.logical_type),
        };
        if col_needs_rust {
            needs_rust = true;
        }
        let qcol = meta
            .quoted_columns
            .get(name)
            .map(Box::as_ref)
            .map(std::borrow::Cow::Borrowed)
            .unwrap_or_else(|| std::borrow::Cow::Owned(quote_ident(name)));
        match col.logical_type.kind.as_str() {
            "decimal" => parts.push(format!("{qcol}::text AS {qcol}")),
            "binary" => parts.push(format!(
                "translate(replace(encode({qcol}, 'base64'), E'\\n', ''), '+/', '-_') AS {qcol}"
            )),
            _ => parts.push(qcol.into_owned()),
        }
    }
    Ok((std::borrow::Cow::Owned(parts.join(", ")), needs_rust))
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

async fn resolve_meta(
    conn: &mut PgConnection,
    resource: &Resource,
    cache: &MetaCache,
) -> Result<Arc<ResourceMeta>> {
    if let Some(meta) = cache
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(resource.schema.as_str())
        .and_then(|tables| tables.get(resource.name.as_str()))
        .cloned()
    {
        return Ok(meta);
    }
    let fresh_casts = casts(conn, resource).await?;
    let meta = Arc::new(ResourceMeta::build(resource, fresh_casts));
    cache
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .entry(resource.schema.clone())
        .or_default()
        .insert(resource.name.clone(), meta.clone());
    Ok(meta)
}

async fn casts(conn: &mut PgConnection, resource: &Resource) -> Result<Casts> {
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT a.attname::text, pn.nspname::text, pt.typname::text, pt.typdelim::text
         FROM pg_catalog.pg_attribute a
         JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
         JOIN pg_catalog.pg_type pt ON pt.oid = a.atttypid
         JOIN pg_catalog.pg_namespace pn ON pn.oid = pt.typnamespace
         WHERE n.nspname = $1 AND c.relname = $2 AND a.attnum > 0 AND NOT a.attisdropped",
    )
    .bind(&resource.schema)
    .bind(&resource.name)
    .fetch_all(conn)
    .await
    .map_err(sqlx_err)?;
    Ok(rows
        .into_iter()
        .map(|(field, namespace, name, delimiter)| {
            (
                field,
                (
                    qualified(&namespace, &name),
                    delimiter.chars().next().unwrap_or(','),
                ),
            )
        })
        .collect())
}

fn sql_value(
    value: &Value,
    tp: &LogicalType,
    json_null: bool,
    delim: char,
) -> Result<Option<String>> {
    if value.is_null() {
        return Ok((json_null && tp.kind == "json").then(|| "null".into()));
    }
    Ok(Some(match tp.kind.as_str() {
        "binary" => {
            let encoded = value
                .as_str()
                .ok_or_else(|| invalid("Expected base64 bytes"))?;
            let data = URL_SAFE
                .decode(encoded)
                .or_else(|_| URL_SAFE_NO_PAD.decode(encoded))
                .map_err(|_| invalid("Invalid base64 bytes"))?;
            let mut hex = String::from("\\x");
            use std::fmt::Write;
            for byte in data {
                write!(hex, "{byte:02x}").expect("writing to String cannot fail");
            }
            hex
        }
        "array" => array_literal(value, tp, json_null, delim)?,
        "duration" => {
            let micros = axion_db::validation::duration_to_micros(value)
                .ok_or_else(|| invalid("Invalid interval value"))?;
            format!(
                "{} days {} microseconds",
                micros / 86_400_000_000,
                micros % 86_400_000_000
            )
        }
        "json" | "object" => value.to_string(),
        _ => value
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| value.to_string()),
    }))
}

fn array_literal(value: &Value, tp: &LogicalType, json_null: bool, delim: char) -> Result<String> {
    let items = value.as_array().ok_or_else(|| invalid("Expected array"))?;
    let element = tp
        .element
        .as_deref()
        .ok_or_else(|| invalid("Missing array element type"))?;
    let mut out = String::from("{");
    for (i, value) in items.iter().enumerate() {
        if i != 0 {
            out.push(delim);
        }
        if element.kind == "array" {
            out.push_str(&array_literal(value, element, json_null, delim)?);
        } else if let Some(value) = sql_value(value, element, json_null, delim)? {
            out.push('"');
            for c in value.chars() {
                if c == '\\' || c == '"' {
                    out.push('\\');
                }
                out.push(c);
            }
            out.push('"');
        } else {
            out.push_str("NULL");
        }
    }
    out.push('}');
    Ok(out)
}

fn bind_typed(q: &mut QueryBuilder<'_, Postgres>, native: &str, value: Option<String>) {
    q.push("CAST(")
        .push_bind(value)
        .push(" AS ")
        .push(native)
        .push(")");
}
fn bind_col(
    q: &mut QueryBuilder<'_, Postgres>,
    resource: &Resource,
    casts: &Casts,
    field: &str,
    value: &Value,
    json_null: bool,
) -> Result<()> {
    let tp = &resource
        .column(field)
        .ok_or_else(|| invalid("Unknown field"))?
        .logical_type;
    let (cast, delimiter) = casts
        .get(field)
        .ok_or_else(|| invalid("Unknown PostgreSQL field"))?;
    bind_typed(q, cast, sql_value(value, tp, json_null, *delimiter)?);
    Ok(())
}

fn identities(
    q: &mut QueryBuilder<'_, Postgres>,
    resource: &Resource,
    casts: &Casts,
    alias: &str,
    identity: Fields<'_>,
) -> Result<()> {
    for (field, value) in identity {
        q.push(" AND ").push(qualified(alias, field)).push(" = ");
        bind_col(q, resource, casts, field, value, false)?;
    }
    Ok(())
}
fn complete_identity(resource: &Resource, identity: Fields<'_>) -> Result<()> {
    if identity.is_empty()
        || identity.len() != resource.primary_key_columns.len()
        || resource
            .primary_key_columns
            .iter()
            .any(|k| !identity.iter().any(|(name, v)| name == k && !v.is_null()))
    {
        return Err(invalid("Complete identity required"));
    }
    Ok(())
}

fn filters(
    q: &mut QueryBuilder<'_, Postgres>,
    resource: &Resource,
    casts: &Casts,
    alias: &str,
    filters: &[Filter],
) -> Result<()> {
    for f in filters {
        if resource.column(&f.field).is_none() {
            return Err(invalid("Unknown filter field"));
        }
        let selected = qualified(alias, &f.field);
        q.push(" AND ");
        match f.operator.as_str() {
            "isnull" => {
                q.push(selected).push(match f.value.as_bool() {
                    Some(true) => " IS NULL",
                    Some(false) => " IS NOT NULL",
                    None => return Err(invalid("isnull requires a boolean")),
                });
            }
            "eq" | "ne" | "neq" if f.value.is_null() => {
                q.push(selected).push(if f.operator == "eq" {
                    " IS NULL"
                } else {
                    " IS NOT NULL"
                });
            }
            "in" | "notin" => {
                let values = f
                    .value
                    .as_array()
                    .ok_or_else(|| invalid("Expected membership list"))?;
                let positive = f.operator == "in";
                if values.is_empty() {
                    q.push(if positive { "FALSE" } else { "TRUE" });
                    continue;
                }
                q.push(selected)
                    .push(if positive { " IN (" } else { " NOT IN (" });
                for (i, value) in values.iter().enumerate() {
                    if i != 0 {
                        q.push(", ");
                    }
                    bind_col(q, resource, casts, &f.field, value, false)?;
                }
                q.push(")");
            }
            "like" | "ilike" => {
                let pattern = f
                    .value
                    .as_str()
                    .ok_or_else(|| invalid("Expected pattern string"))?;
                q.push(selected)
                    .push(if f.operator == "like" {
                        " LIKE "
                    } else {
                        " ILIKE "
                    })
                    .push_bind(pattern.to_owned());
            }
            operator => {
                let sql = match operator {
                    "eq" => " = ",
                    "ne" | "neq" => " <> ",
                    "gt" => " > ",
                    "gte" => " >= ",
                    "lt" => " < ",
                    "lte" => " <= ",
                    _ => return Err(invalid("Unknown filter operator")),
                };
                q.push(selected).push(sql);
                bind_col(q, resource, casts, &f.field, &f.value, false)?;
            }
        }
    }
    Ok(())
}
fn sort_page(
    q: &mut QueryBuilder<'_, Postgres>,
    resource: &Resource,
    query: &QuerySpec,
    mut cols: Vec<String>,
) -> Result<()> {
    if query.sort.is_empty() {
        cols.extend(
            resource
                .primary_key_columns
                .iter()
                .map(|name| qualified(ROW, name)),
        );
    } else {
        for sort in &query.sort {
            if resource.column(&sort.field).is_none() {
                return Err(invalid("Unknown sort field"));
            }
            let direction = if sort.descending { "DESC" } else { "ASC" };
            cols.push(format!("{} {direction}", qualified(ROW, &sort.field)));
        }
    }
    if !cols.is_empty() {
        q.push(" ORDER BY ").push(cols.join(", "));
    }
    let limit = i64::try_from(query.limit).map_err(|_| invalid("Limit too large"))?;
    let offset = i64::try_from(query.offset).map_err(|_| invalid("Offset too large"))?;
    q.push(" LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind(offset);
    Ok(())
}
/// Restrict a collection read to the rows after its keyset cursor.
fn seek(
    q: &mut QueryBuilder<'_, Postgres>,
    resource: &Resource,
    casts: &Casts,
    query: &QuerySpec,
) -> Result<()> {
    let groups = query.keyset();
    if groups.is_empty() {
        return Ok(());
    }
    q.push(" AND (FALSE");
    for group in &groups {
        q.push(" OR (TRUE");
        filters(q, resource, casts, ROW, group)?;
        q.push(")");
    }
    q.push(")");
    Ok(())
}

fn check_bind_count(base: usize, filter_sets: &[&[Filter]]) -> Result<()> {
    let count = filter_sets
        .iter()
        .flat_map(|set| set.iter())
        .map(|f| match f.operator.as_str() {
            "in" | "notin" => f.value.as_array().map_or(0, Vec::len),
            "isnull" => 0,
            "eq" | "ne" | "neq" if f.value.is_null() => 0,
            _ => 1,
        })
        .fold(base, usize::saturating_add);
    if count > usize::from(u16::MAX) {
        return Err(invalid("PostgreSQL parameter limit exceeded"));
    }
    Ok(())
}

async fn fetch_json(
    q: &mut QueryBuilder<'_, Postgres>,
    conn: &mut PgConnection,
) -> Result<Vec<Value>> {
    Ok(q.build_query_scalar::<Json<Value>>()
        .persistent(false)
        .fetch_all(conn)
        .await
        .map_err(sqlx_err)?
        .into_iter()
        .map(|Json(v)| v)
        .collect())
}
async fn fetch_one(
    q: &mut QueryBuilder<'_, Postgres>,
    conn: &mut PgConnection,
) -> Result<Option<Value>> {
    Ok(q.build_query_scalar::<Json<Value>>()
        .persistent(false)
        .fetch_optional(conn)
        .await
        .map_err(sqlx_err)?
        .map(|Json(v)| v))
}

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
        return Err(unsupported("Field removal is unsupported in PostgreSQL"));
    }
    if matches!(op.kind.as_str(), "update" | "delete") {
        complete_identity(resource, identity)?;
    }
    if !resource.supported_operations.contains(&op.kind) {
        return Err(unsupported("Operation unsupported on resource"));
    }
    let meta = resolve_meta(conn, resource, cache).await?;
    for (name, _) in values {
        let field = meta
            .column_index
            .get(name)
            .and_then(|&idx| resource.columns.get(idx))
            .or_else(|| resource.column(name))
            .ok_or_else(|| invalid("Unknown write field"))?;
        if field.read_only || (op.kind == "update" && resource.primary_key_columns.contains(name)) {
            return Err(invalid("Field cannot be written"));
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
        let limit = i64::try_from(op.query.limit).map_err(|_| invalid("Limit too large"))?;
        let offset = i64::try_from(op.query.offset).map_err(|_| invalid("Offset too large"))?;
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
        _ => Err(unsupported("Unsupported relational operation")),
    }
}

fn decode_record_if_needed(
    value: Value,
    resource: &Resource,
    needs_post_decode: bool,
) -> Result<Value> {
    if !needs_post_decode {
        return Ok(value);
    }
    decode_record(value, resource)
}

fn decode_record(value: Value, resource: &Resource) -> Result<Value> {
    let Value::Object(mut record) = value else {
        return Err(bad_row("Expected PostgreSQL record"));
    };
    for c in &resource.columns {
        if let Some(v) = record.get_mut(&c.name) {
            *v = decode_column(std::mem::take(v), &c.logical_type)?;
        }
    }
    Ok(Value::Object(record))
}

fn decode_column(value: Value, tp: &LogicalType) -> Result<Value> {
    match (tp.kind.as_str(), value) {
        ("decimal", Value::Number(n)) => Ok(Value::String(n.to_string())),
        ("binary", Value::String(s)) => Ok(Value::String(URL_SAFE.encode(decode_bytea(&s)?))),
        ("duration", Value::String(s)) => decode_interval(&s),
        ("array", Value::Array(items)) => {
            let tp = tp
                .element
                .as_deref()
                .ok_or_else(|| bad_row("Missing array element type"))?;
            Ok(Value::Array(
                items
                    .into_iter()
                    .map(|v| decode_column(v, tp))
                    .collect::<Result<_>>()?,
            ))
        }
        ("object", Value::Object(mut fields)) => {
            for (name, tp) in &tp.fields {
                if let Some(v) = fields.get_mut(name) {
                    *v = decode_column(std::mem::take(v), tp)?;
                }
            }
            Ok(Value::Object(fields))
        }
        (_, value) => Ok(value),
    }
}

fn decode_bytea(value: &str) -> Result<Vec<u8>> {
    let err = || bad_row("Invalid PostgreSQL bytea value");
    if let Some(hex) = value.strip_prefix("\\x") {
        let bytes = hex.as_bytes();
        let (chunks, remainder) = bytes.as_chunks::<2>();
        if !remainder.is_empty() {
            return Err(err());
        }
        return chunks
            .iter()
            .map(|pair| {
                let a = (pair[0] as char).to_digit(16).ok_or_else(err)?;
                let b = (pair[1] as char).to_digit(16).ok_or_else(err)?;
                Ok((a * 16 + b) as u8)
            })
            .collect();
    }
    let mut bytes = value.bytes();
    let mut out = Vec::new();
    while let Some(b) = bytes.next() {
        if b != b'\\' {
            out.push(b);
            continue;
        }
        match bytes.next() {
            Some(b'\\') => out.push(b'\\'),
            Some(a @ b'0'..=b'3') => {
                let b = bytes
                    .next()
                    .filter(|b| matches!(b, b'0'..=b'7'))
                    .ok_or_else(err)?;
                let c = bytes
                    .next()
                    .filter(|b| matches!(b, b'0'..=b'7'))
                    .ok_or_else(err)?;
                out.push((a - b'0') * 64 + (b - b'0') * 8 + (c - b'0'));
            }
            _ => return Err(err()),
        }
    }
    Ok(out)
}

#[tracing::instrument(skip_all, fields(routine = %routine.name))]
pub(crate) async fn invoke_with_cache(
    conn: &mut PgConnection,
    routine: &Routine,
    arguments: Value,
    cache: &RoutineCache,
) -> Result<Value> {
    if !routine.supported || routine.object_type == "trigger" {
        return Err(unsupported("Routine invocation unsupported"));
    }
    let id = routine
        .native_id
        .ok_or_else(|| invalid("Routine has no PostgreSQL identity"))?;
    let casts = if let Some(cached) = cache
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .cloned()
    {
        cached
    } else {
        let fresh = Arc::new(routine_arg_casts(conn, id, &routine.schema, &routine.name).await?);
        cache
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, fresh.clone());
        fresh
    };
    if casts.len() != routine.parameters.len() {
        return Err(bad_row("PostgreSQL routine signature changed"));
    }
    let args = arguments
        .as_object()
        .ok_or_else(|| invalid("Expected routine arguments object"))?;
    if args.keys().any(|arg| {
        !routine
            .parameters
            .iter()
            .any(|p| p.name == *arg && matches!(p.mode.as_str(), "IN" | "INOUT"))
    }) {
        return Err(invalid("Unknown routine argument"));
    }
    let proc = routine.object_type == "procedure";
    let many = routine.returns_set;
    let result = if many {
        routine
            .result_type
            .element
            .as_deref()
            .ok_or_else(|| bad_row("Missing set result type"))?
    } else {
        &routine.result_type
    };
    let object = result.kind == "object";
    let void = routine.return_type.as_deref() == Some("void") && !object;
    let mut q = QueryBuilder::new(if proc {
        "CALL "
    } else if void {
        "SELECT "
    } else if object {
        "SELECT pg_catalog.to_jsonb(axion_result.*) FROM "
    } else if many {
        "SELECT COALESCE(pg_catalog.to_jsonb(axion_result.value), 'null'::jsonb) FROM "
    } else {
        "SELECT COALESCE(pg_catalog.to_jsonb("
    });
    q.push(qualified(&routine.schema, &routine.name)).push("(");
    let mut omitted = false;
    let mut first = true;
    for (p, native) in routine.parameters.iter().zip(casts.iter()) {
        let value = match p.mode.as_str() {
            "OUT" | "TABLE" if proc => None,
            "OUT" | "TABLE" => continue,
            "IN" | "INOUT" => match args.get(&p.name) {
                Some(value) => Some(value),
                None if p.has_default => {
                    omitted = true;
                    continue;
                }
                None => return Err(invalid(format!("Missing argument {}", p.name))),
            },
            _ => return Err(unsupported("Routine parameter mode unsupported")),
        };
        if !first {
            q.push(", ");
        }
        first = false;
        if omitted {
            let name = p
                .native_name
                .as_deref()
                .filter(|name| !name.is_empty())
                .ok_or_else(|| invalid("Cannot skip an unnamed positional argument"))?;
            q.push(quote_ident(name)).push(" => ");
        }
        let mut leaf = &p.logical_type;
        while let Some(tp) = leaf.element.as_deref().filter(|_| leaf.kind == "array") {
            leaf = tp
        }
        let delim = if leaf.native.as_deref() == Some("box") {
            ';'
        } else {
            ','
        };
        let value = value
            .map(|v| sql_value(v, &p.logical_type, false, delim))
            .transpose()?
            .flatten();
        bind_typed(&mut q, native, value);
    }
    q.push(")");

    if proc {
        let row = q
            .build()
            .persistent(false)
            .fetch_optional(conn)
            .await
            .map_err(sqlx_err)?;
        if routine.output_fields.is_empty() {
            return Ok(Value::Null);
        }
        let row = row.ok_or_else(|| bad_row("Missing procedure result"))?;
        return proc_result(&row, result);
    }
    if void {
        q.build()
            .persistent(false)
            .execute(conn)
            .await
            .map_err(sqlx_err)?;
        return Ok(Value::Null);
    }
    if object {
        q.push(" AS axion_result");
    } else if many {
        q.push(" AS axion_result(value)");
    } else {
        q.push("), 'null'::jsonb)");
    }
    if many {
        Ok(Value::Array(
            fetch_json(&mut q, conn)
                .await?
                .into_iter()
                .map(|row| decode_column(row, result))
                .collect::<Result<_>>()?,
        ))
    } else {
        decode_column(
            fetch_one(&mut q, conn).await?.unwrap_or(Value::Null),
            result,
        )
    }
}

fn proc_result(row: &PgRow, result: &LogicalType) -> Result<Value> {
    let mut values = Map::new();
    for (index, (name, tp)) in result.fields.iter().enumerate() {
        values.insert(name.clone(), proc_cell(row, index, tp)?);
    }
    Ok(Value::Object(values))
}

fn proc_cell(row: &PgRow, index: usize, tp: &LogicalType) -> Result<Value> {
    let raw = row.try_get_raw(index).map_err(sqlx_err)?;
    if raw.is_null() {
        return Ok(Value::Null);
    }
    let bytes = raw
        .as_bytes()
        .map_err(|_| bad_row("Invalid procedure result"))?;
    macro_rules! get {
        ($t:ty) => {
            row.try_get_unchecked::<$t, _>(index).map_err(sqlx_err)?
        };
    }
    Ok(match tp.kind.as_str() {
        "boolean" => Value::from(get!(bool)),
        "integer" => match bytes.len() {
            2 => Value::from(get!(i16)),
            4 => Value::from(get!(i32)),
            8 => Value::from(get!(i64)),
            _ => return Err(bad_row("Unexpected PostgreSQL integer width")),
        },
        "number" => match bytes.len() {
            4 => Value::from(f64::from(get!(f32))),
            8 => Value::from(get!(f64)),
            _ => return Err(bad_row("Unexpected PostgreSQL float width")),
        },
        "decimal" => Value::String(get!(sqlx::types::BigDecimal).to_string()),
        "uuid" => Value::String(get!(uuid::Uuid).to_string()),
        "date" => Value::String(get!(chrono::NaiveDate).to_string()),
        "time" => Value::String(get!(chrono::NaiveTime).format("%H:%M:%S%.6f").to_string()),
        "datetime" => {
            if tp
                .native
                .as_deref()
                .is_some_and(|native| native == "timestamptz" || native.contains("with time zone"))
            {
                Value::String(get!(chrono::DateTime<chrono::Utc>).to_rfc3339())
            } else {
                Value::String(
                    get!(chrono::NaiveDateTime)
                        .format("%Y-%m-%dT%H:%M:%S%.6f")
                        .to_string(),
                )
            }
        }
        "binary" => Value::String(URL_SAFE.encode(get!(Vec<u8>))),
        "json" => get!(Json<Value>).0,
        "duration" => {
            let i = get!(sqlx::postgres::types::PgInterval);
            duration_json(i64::from(i.months), i64::from(i.days), i.microseconds)?
        }
        "array" => Value::Array(proc_array(row, index, tp)?),
        "object" => {
            return Err(unsupported(
                "Composite procedure output requires a PostgreSQL codec",
            ));
        }
        _ => Value::String(get!(String)),
    })
}
fn proc_array(row: &PgRow, index: usize, tp: &LogicalType) -> Result<Vec<Value>> {
    let element = tp
        .element
        .as_deref()
        .ok_or_else(|| bad_row("Missing array element type"))?;
    let native = element.native.as_deref().unwrap_or_default();
    macro_rules! get {
        ($t:ty, $f:expr) => {
            row.try_get_unchecked::<Vec<Option<$t>>, _>(index)
                .map_err(sqlx_err)?
                .into_iter()
                .map(|v| v.map($f).unwrap_or(Value::Null))
                .collect()
        };
    }
    Ok(match element.kind.as_str() {
        "boolean" => get!(bool, Value::from),
        "integer" if matches!(native, "smallint" | "int2") => get!(i16, Value::from),
        "integer" if matches!(native, "bigint" | "int8") => get!(i64, Value::from),
        "integer" => get!(i32, Value::from),
        "number" if matches!(native, "real" | "float4") => get!(f32, |v| Value::from(f64::from(v))),
        "number" => get!(f64, Value::from),
        "decimal" => get!(sqlx::types::BigDecimal, |v| Value::String(v.to_string())),
        "json" => get!(Json<Value>, |v| v.0),
        "uuid" => get!(uuid::Uuid, |v| Value::String(v.to_string())),
        "binary" => get!(Vec<u8>, |v| Value::String(URL_SAFE.encode(v))),
        "string" => get!(String, Value::from),
        _ => return Err(unsupported("Unsupported procedure output array element")),
    })
}

fn duration_json(months: i64, days: i64, micros: i64) -> Result<Value> {
    let days = i128::from(days) + i128::from(months / 12) * 365 + i128::from(months % 12) * 30;
    let total = days * 86_400_000_000 + i128::from(micros);
    let abs = total.abs();
    let days = abs / 86_400_000_000;
    let seconds = abs / 1_000_000 % 86_400;
    let remainder = abs % 1_000_000;
    let mut iso = if total < 0 {
        "-P".into()
    } else {
        "P".to_owned()
    };
    if days != 0 {
        iso.push_str(&format!("{days}D"));
    }
    if seconds != 0 || remainder != 0 || days == 0 {
        iso.push('T');
        if seconds / 3600 != 0 {
            iso.push_str(&format!("{}H", seconds / 3600));
        }
        if seconds % 3600 / 60 != 0 {
            iso.push_str(&format!("{}M", seconds % 3600 / 60));
        }
        if remainder != 0 {
            iso.push_str(&format!("{}.{remainder:06}S", seconds % 60));
        } else if seconds % 60 != 0 || seconds == 0 {
            iso.push_str(&format!("{}S", seconds % 60));
        }
    }
    Ok(Value::String(iso))
}

fn decode_interval(text: &str) -> Result<Value> {
    let mut parts = text.split_ascii_whitespace().peekable();
    let mut months = 0i64;
    let mut days = 0i64;
    let mut micros = 0i64;
    let err = || bad_row("Invalid PostgreSQL interval output");
    if text.starts_with('P') || text.starts_with("-P") {
        return axion_db::validation::duration_to_micros(&Value::String(text.into()))
            .map(|_| Value::String(text.into()))
            .ok_or_else(err);
    }
    if parts.peek() == Some(&"@") {
        parts.next();
    }
    while let Some(part) = parts.next() {
        if part == "ago" {
            months = months.checked_neg().ok_or_else(err)?;
            days = days.checked_neg().ok_or_else(err)?;
            micros = micros.checked_neg().ok_or_else(err)?;
        } else if part.contains(':') {
            let negative = part.starts_with('-');
            let mut clock = part.trim_start_matches(['-', '+']).split(':');
            let h = clock
                .next()
                .and_then(|n| n.parse::<i64>().ok())
                .ok_or_else(err)?;
            let m = clock
                .next()
                .and_then(|n| n.parse::<i64>().ok())
                .ok_or_else(err)?;
            let sec = clock.next().ok_or_else(err)?;
            let (sec, fract) = sec.split_once('.').unwrap_or((sec, ""));
            let s = sec.parse::<i64>().map_err(|_| err())?;
            if clock.next().is_some()
                || !(0..60).contains(&m)
                || !(0..60).contains(&s)
                || fract.len() > 6
                || !fract.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(err());
            }
            let fraction = fract
                .bytes()
                .chain(std::iter::repeat(b'0'))
                .take(6)
                .fold(0i64, |n, b| n * 10 + i64::from(b - b'0'));
            let us = h
                .checked_mul(3_600_000_000)
                .and_then(|n| n.checked_add((m * 60 + s) * 1_000_000 + fraction))
                .ok_or_else(err)?;
            micros = micros
                .checked_add(if negative { -us } else { us })
                .ok_or_else(err)?;
        } else {
            let unit = parts.next().ok_or_else(err)?;
            let as_int = || part.parse::<i64>().map_err(|_| err());
            match unit {
                "year" | "years" => {
                    months = months
                        .checked_add(as_int()?.checked_mul(12).ok_or_else(err)?)
                        .ok_or_else(err)?;
                }
                "mon" | "mons" => {
                    months = months.checked_add(as_int()?).ok_or_else(err)?;
                }
                "day" | "days" => {
                    days = days.checked_add(as_int()?).ok_or_else(err)?;
                }
                "hour" | "hours" | "min" | "mins" | "sec" | "secs" => {
                    let value = part.parse::<f64>().map_err(|_| err())?;
                    let factor = match unit {
                        "hour" | "hours" => 3_600_000_000.0,
                        "min" | "mins" => 60_000_000.0,
                        _ => 1_000_000.0,
                    };
                    micros = micros
                        .checked_add((value * factor).round() as i64)
                        .ok_or_else(err)?;
                }
                _ => return Err(err()),
            }
        }
    }
    duration_json(months, days, micros)
}

fn join_predicate(
    left_alias: &str,
    left: &Resource,
    left_fields: &[String],
    right_alias: &str,
    right: &Resource,
    right_fields: &[String],
) -> Result<String> {
    if left_fields.is_empty() || left_fields.len() != right_fields.len() {
        return Err(invalid("Invalid relationship field pairing"));
    }
    left_fields
        .iter()
        .zip(right_fields)
        .map(|(lhs, rhs)| {
            if left.column(lhs).is_none() || right.column(rhs).is_none() {
                return Err(invalid("Unknown relationship field"));
            }
            Ok(format!(
                "{} = {}",
                qualified(left_alias, lhs),
                qualified(right_alias, rhs)
            ))
        })
        .collect::<Result<Vec<_>>>()
        .map(|parts| parts.join(" AND "))
}

/// Keep relationship equality and pagination on the database. A join preserves
/// multiple edges that refer to the same pair of records.
#[tracing::instrument(skip_all, fields(relationship = %relation.id))]
pub(crate) async fn traverse_with_cache(
    conn: &mut PgConnection,
    source: &Resource,
    target: &Resource,
    backing: Option<&Resource>,
    relation: &Relationship,
    request: &Traverse,
    cache: &MetaCache,
) -> Result<Vec<Value>> {
    complete_identity(source, &request.identity)?;
    check_bind_count(
        request.identity.len().saturating_add(2),
        &[&request.query.filters, &request.edge_filters],
    )?;
    let source_meta = resolve_meta(conn, source, cache).await?;
    let target_meta = resolve_meta(conn, target, cache).await?;
    let source_casts = &source_meta.casts;
    let target_casts = &target_meta.casts;
    let (from, to, edge_from, edge_to) = match request.direction.as_str() {
        "out" => (
            &relation.source_fields,
            &relation.target_fields,
            &relation.backing_source_fields,
            &relation.backing_target_fields,
        ),
        "in" => (
            &relation.target_fields,
            &relation.source_fields,
            &relation.backing_target_fields,
            &relation.backing_source_fields,
        ),
        _ => return Err(invalid("Invalid traversal direction")),
    };
    let source_alias = quote_ident(SOURCE);
    let row_alias = quote_ident(ROW);
    let edge_alias = quote_ident(EDGE);
    let mut q = QueryBuilder::new("SELECT ");
    if request.with_edge && backing.is_some() {
        q.push("pg_catalog.jsonb_build_object('record', pg_catalog.to_jsonb(")
            .push(&row_alias)
            .push(".*), 'edge', pg_catalog.to_jsonb(")
            .push(&edge_alias)
            .push(".*))");
    } else {
        q.push("pg_catalog.to_jsonb(").push(&row_alias).push(".*)");
    }
    q.push(" FROM ")
        .push(source_meta.quoted_table.as_ref())
        .push(" AS ")
        .push(&source_alias);

    let mut edge_needs_decode = false;
    let edge_keys = match (relation.kind.as_str(), backing) {
        ("foreign_key", None) => {
            if request.with_edge || !request.edge_filters.is_empty() {
                return Err(invalid("Relationship has no edge resource"));
            }
            q.push(" JOIN ")
                .push(target_meta.quoted_table.as_ref())
                .push(" AS ")
                .push(&row_alias)
                .push(" ON ")
                .push(join_predicate(SOURCE, source, from, ROW, target, to)?)
                .push(" WHERE TRUE");
            Vec::new()
        }
        ("edge", Some(edge)) => {
            let edge_meta = resolve_meta(conn, edge, cache).await?;
            edge_needs_decode = edge_meta.needs_value_decode;
            let fwd_source = join_predicate(SOURCE, source, from, EDGE, edge, edge_from)?;
            let fwd_target = join_predicate(ROW, target, to, EDGE, edge, edge_to)?;
            q.push(" JOIN ")
                .push(edge_meta.quoted_table.as_ref())
                .push(" AS ")
                .push(&edge_alias)
                .push(" ON ");
            if !relation.directed && relation.source == relation.target {
                let rev_source = join_predicate(SOURCE, source, to, EDGE, edge, edge_to)?;
                let rev_target = join_predicate(ROW, target, from, EDGE, edge, edge_from)?;
                q.push(format!("({fwd_source}) OR ({rev_source})"))
                    .push(" JOIN ")
                    .push(target_meta.quoted_table.as_ref())
                    .push(" AS ")
                    .push(&row_alias)
                    .push(" ON ")
                    .push(format!(
                        "(({fwd_source}) AND ({fwd_target})) OR (({rev_source}) AND ({rev_target}))"
                    ));
            } else {
                q.push(fwd_source)
                    .push(" JOIN ")
                    .push(target_meta.quoted_table.as_ref())
                    .push(" AS ")
                    .push(&row_alias)
                    .push(" ON ")
                    .push(fwd_target);
            }
            q.push(" WHERE TRUE");
            filters(&mut q, edge, &edge_meta.casts, EDGE, &request.edge_filters)?;
            edge.primary_key_columns
                .iter()
                .map(|name| qualified(EDGE, name))
                .collect()
        }
        _ => return Err(unsupported("Relationship traversal unsupported")),
    };
    identities(&mut q, source, source_casts, SOURCE, &request.identity)?;
    filters(&mut q, target, target_casts, ROW, &request.query.filters)?;
    sort_page(&mut q, target, &request.query, edge_keys)?;

    fetch_json(&mut q, conn)
        .await?
        .into_iter()
        .map(|row| {
            if let Some(edge) = backing.filter(|_| request.with_edge) {
                let Value::Object(mut row) = row else {
                    return Err(bad_row("Expected traversal record"));
                };
                for (name, resource, needs) in [
                    ("record", target, target_meta.needs_value_decode),
                    ("edge", edge, edge_needs_decode),
                ] {
                    let value = row
                        .get_mut(name)
                        .ok_or_else(|| bad_row("Missing traversal record"))?;
                    *value = decode_record_if_needed(std::mem::take(value), resource, needs)?;
                }
                Ok(Value::Object(row))
            } else {
                decode_record_if_needed(row, target, target_meta.needs_value_decode)
            }
        })
        .collect()
}

pub(crate) struct TraverseEndpoints<'a> {
    pub(crate) source: &'a Resource,
    pub(crate) target: &'a Resource,
    pub(crate) backing: Option<&'a Resource>,
    pub(crate) relation: &'a Relationship,
}

/// Single-query batched traversal using PostgreSQL `VALUES (...) JOIN LATERAL (...)` so each
/// parent gets exact per-parent `ORDER BY`, `LIMIT`, and `OFFSET` in 1 SQL statement.
pub(crate) async fn traverse_batch_with_cache(
    conn: &mut PgConnection,
    endpoints: TraverseEndpoints<'_>,
    parent_keys: &[Vec<(String, Value)>],
    request: &Traverse,
    cache: &MetaCache,
) -> Result<Option<Vec<Vec<Value>>>> {
    let TraverseEndpoints {
        source,
        target,
        backing,
        relation,
    } = endpoints;
    if parent_keys.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let pk_cols = &source.primary_key_columns;
    if pk_cols.is_empty() {
        return Ok(None);
    }
    for key in parent_keys {
        complete_identity(source, key)?;
    }
    let base_binds = parent_keys
        .len()
        .saturating_mul(pk_cols.len().saturating_add(1))
        .saturating_add(2);
    if check_bind_count(base_binds, &[&request.query.filters, &request.edge_filters]).is_err() {
        return Ok(None);
    }

    let source_meta = resolve_meta(conn, source, cache).await?;
    let target_meta = resolve_meta(conn, target, cache).await?;
    let source_casts = &source_meta.casts;
    let target_casts = &target_meta.casts;

    let (from, to, edge_from, edge_to) = match request.direction.as_str() {
        "out" => (
            &relation.source_fields,
            &relation.target_fields,
            &relation.backing_source_fields,
            &relation.backing_target_fields,
        ),
        "in" => (
            &relation.target_fields,
            &relation.source_fields,
            &relation.backing_target_fields,
            &relation.backing_source_fields,
        ),
        _ => return Err(invalid("Invalid traversal direction")),
    };

    const PARENTS: &str = "axion_parents";
    const PARENT_IDX: &str = "axion_parent_idx";
    const CHILD_ORD: &str = "axion_child_ord";
    const LATERAL: &str = "axion_lat";
    const PAYLOAD: &str = "axion_payload";

    let source_alias = quote_ident(SOURCE);
    let row_alias = quote_ident(ROW);
    let edge_alias = quote_ident(EDGE);
    let parents_alias = quote_ident(PARENTS);
    let lateral_alias = quote_ident(LATERAL);

    // Internal aliases (`axion_pk_0`, ...) prevent any collision with real column names.
    let pk_aliases: Vec<String> = (0..pk_cols.len())
        .map(|i| format!("axion_pk_{i}"))
        .collect();

    let mut q = QueryBuilder::new("SELECT ");
    q.push(qualified(PARENTS, PARENT_IDX))
        .push(", ")
        .push(qualified(LATERAL, PAYLOAD))
        .push(" FROM (VALUES ");

    for (idx, key) in parent_keys.iter().enumerate() {
        if idx != 0 {
            q.push(", ");
        }
        let idx_i32 = i32::try_from(idx).map_err(|_| invalid("Too many parent keys"))?;
        q.push("(").push_bind(idx_i32).push("::int4");
        for pk_name in pk_cols {
            let (_, val) = key
                .iter()
                .find(|(k, _)| k == pk_name)
                .ok_or_else(|| invalid("Complete primary key identity required"))?;
            q.push(", ");
            bind_col(&mut q, source, source_casts, pk_name, val, false)?;
        }
        q.push(")");
    }

    q.push(") AS ")
        .push(&parents_alias)
        .push("(")
        .push(quote_ident(PARENT_IDX));
    for pk_alias in &pk_aliases {
        q.push(", ").push(quote_ident(pk_alias));
    }
    q.push(") JOIN LATERAL (SELECT row_number() OVER () AS ")
        .push(quote_ident(CHILD_ORD))
        .push(", ")
        .push(quote_ident(PAYLOAD))
        .push(" FROM (SELECT ");

    if request.with_edge && backing.is_some() {
        q.push("pg_catalog.jsonb_build_object('record', pg_catalog.to_jsonb(")
            .push(&row_alias)
            .push(".*), 'edge', pg_catalog.to_jsonb(")
            .push(&edge_alias)
            .push(".*)) AS ")
            .push(quote_ident(PAYLOAD));
    } else {
        q.push("pg_catalog.to_jsonb(")
            .push(&row_alias)
            .push(".*) AS ")
            .push(quote_ident(PAYLOAD));
    }

    q.push(" FROM ")
        .push(source_meta.quoted_table.as_ref())
        .push(" AS ")
        .push(&source_alias);

    let mut edge_needs_decode = false;
    let edge_keys = match (relation.kind.as_str(), backing) {
        ("foreign_key", None) => {
            if request.with_edge || !request.edge_filters.is_empty() {
                return Err(invalid("Relationship has no edge resource"));
            }
            q.push(" JOIN ")
                .push(target_meta.quoted_table.as_ref())
                .push(" AS ")
                .push(&row_alias)
                .push(" ON ")
                .push(join_predicate(SOURCE, source, from, ROW, target, to)?)
                .push(" WHERE TRUE");
            Vec::new()
        }
        ("edge", Some(edge)) => {
            let edge_meta = resolve_meta(conn, edge, cache).await?;
            edge_needs_decode = edge_meta.needs_value_decode;
            let fwd_source = join_predicate(SOURCE, source, from, EDGE, edge, edge_from)?;
            let fwd_target = join_predicate(ROW, target, to, EDGE, edge, edge_to)?;
            q.push(" JOIN ")
                .push(edge_meta.quoted_table.as_ref())
                .push(" AS ")
                .push(&edge_alias)
                .push(" ON ");
            if !relation.directed && relation.source == relation.target {
                let rev_source = join_predicate(SOURCE, source, to, EDGE, edge, edge_to)?;
                let rev_target = join_predicate(ROW, target, from, EDGE, edge, edge_from)?;
                q.push(format!("({fwd_source}) OR ({rev_source})"))
                    .push(" JOIN ")
                    .push(target_meta.quoted_table.as_ref())
                    .push(" AS ")
                    .push(&row_alias)
                    .push(" ON ")
                    .push(format!(
                        "(({fwd_source}) AND ({fwd_target})) OR (({rev_source}) AND ({rev_target}))"
                    ));
            } else {
                q.push(fwd_source)
                    .push(" JOIN ")
                    .push(target_meta.quoted_table.as_ref())
                    .push(" AS ")
                    .push(&row_alias)
                    .push(" ON ")
                    .push(fwd_target);
            }
            q.push(" WHERE TRUE");
            filters(&mut q, edge, &edge_meta.casts, EDGE, &request.edge_filters)?;
            edge.primary_key_columns
                .iter()
                .map(|name| qualified(EDGE, name))
                .collect()
        }
        _ => return Err(unsupported("Relationship traversal unsupported")),
    };

    for (pk_name, pk_alias) in pk_cols.iter().zip(&pk_aliases) {
        q.push(" AND ")
            .push(qualified(SOURCE, pk_name))
            .push(" = ")
            .push(qualified(PARENTS, pk_alias));
    }
    filters(&mut q, target, target_casts, ROW, &request.query.filters)?;
    sort_page(&mut q, target, &request.query, edge_keys)?;
    q.push(") AS ")
        .push(quote_ident("axion_ordered"))
        .push(") AS ")
        .push(&lateral_alias)
        .push(" ON TRUE ORDER BY ")
        .push(qualified(PARENTS, PARENT_IDX))
        .push(", ")
        .push(qualified(LATERAL, CHILD_ORD));

    let pairs: Vec<(i32, Json<Value>)> = q
        .build_query_as()
        .persistent(false)
        .fetch_all(conn)
        .await
        .map_err(sqlx_err)?;

    let mut grouped: Vec<Vec<Value>> = vec![Vec::new(); parent_keys.len()];
    for (idx, Json(row)) in pairs {
        let slot = usize::try_from(idx)
            .ok()
            .and_then(|i| grouped.get_mut(i))
            .ok_or_else(|| bad_row("Invalid batch parent index"))?;
        let decoded = if let Some(edge) = backing.filter(|_| request.with_edge) {
            let Value::Object(mut row) = row else {
                return Err(bad_row("Expected traversal record"));
            };
            for (name, resource, needs) in [
                ("record", target, target_meta.needs_value_decode),
                ("edge", edge, edge_needs_decode),
            ] {
                let value = row
                    .get_mut(name)
                    .ok_or_else(|| bad_row("Missing traversal record"))?;
                *value = decode_record_if_needed(std::mem::take(value), resource, needs)?;
            }
            Value::Object(row)
        } else {
            decode_record_if_needed(row, target, target_meta.needs_value_decode)?
        };
        slot.push(decoded);
    }
    Ok(Some(grouped))
}

#[cfg(test)]
async fn execute(
    conn: &mut PgConnection,
    resource: &Resource,
    op: &Operation,
) -> Result<BackendResult> {
    let cache = MetaCache::default();
    execute_with_cache(conn, resource, op, &cache, false).await
}

#[cfg(test)]
async fn traverse(
    conn: &mut PgConnection,
    source: &Resource,
    target: &Resource,
    backing: Option<&Resource>,
    relation: &Relationship,
    request: &Traverse,
) -> Result<Vec<Value>> {
    let cache = MetaCache::default();
    traverse_with_cache(conn, source, target, backing, relation, request, &cache).await
}

#[cfg(test)]
async fn invoke(conn: &mut PgConnection, routine: &Routine, arguments: Value) -> Result<Value> {
    let cache = RoutineCache::default();
    invoke_with_cache(conn, routine, arguments, &cache).await
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
