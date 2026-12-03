//! Relationship traversal, one parent or a batch of them.

use crate::{
    cache::{MetaCache, resolve_meta},
    decode::decode_record_if_needed,
    error::{Result, bad_row, invalid, sqlx_err, unsupported},
    query::{
        builder::{EDGE, ROW, SOURCE, bind_col, complete_identity, identities},
        filter::{check_bind_count, filters, sort_page},
        read::fetch_json,
    },
};
use axion_db::{
    contract::{Relationship, Resource, Traverse},
    sql::{qualified, quote_ident},
};
use serde_json::Value;
use sqlx::{PgConnection, QueryBuilder, types::Json};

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
