//! Relationship traversal, one parent or a batch of them.

use crate::{
    connection::MssqlClient,
    decode::{decode_cell, decode_row},
    error::{Result, bad_row, invalid, unsupported},
    query::{
        builder::{
            BoundParam, EDGE, ROW, SOURCE, TsqlBuilder, bind_value, complete_identity,
            push_identities, qualified, quote_ident,
        },
        filter::{check_bind_count, order_clause, push_filters, push_sort_page},
    },
};
use axion_db::contract::{Relationship, Resource, Traverse};
use serde_json::{Map, Value};
use tiberius::ColumnData;

fn join_predicate(
    left_alias: &str,
    left: &Resource,
    left_fields: &[String],
    right_alias: &str,
    right: &Resource,
    right_fields: &[String],
) -> Result<String> {
    if left_fields.is_empty() || left_fields.len() != right_fields.len() {
        return Err(invalid("Invalid relationship join fields"));
    }
    let mut parts = Vec::with_capacity(left_fields.len());
    for (lf, rf) in left_fields.iter().zip(right_fields) {
        if left.column(lf).is_none() || right.column(rf).is_none() {
            return Err(invalid("Unknown relationship field"));
        }
        parts.push(format!(
            "{} = {}",
            qualified(left_alias, lf),
            qualified(right_alias, rf)
        ));
    }
    Ok(parts.join(" AND "))
}

pub(crate) async fn traverse(
    client: &mut MssqlClient,
    source: &Resource,
    target: &Resource,
    backing: Option<&Resource>,
    relation: &Relationship,
    request: &Traverse,
) -> Result<Vec<Value>> {
    complete_identity(source, &request.identity)?;
    check_bind_count(
        request.identity.len().saturating_add(2),
        &[&request.query.filters, &request.edge_filters],
    )?;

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
    let target_col_count = target.columns.len();

    let mut q = TsqlBuilder::new("SELECT ");
    if request.with_edge && backing.is_some() {
        q.push(&row_alias).push(".*, ").push(&edge_alias).push(".*");
    } else {
        q.push(&row_alias).push(".*");
    }
    q.push(" FROM ")
        .push(&qualified(&source.schema, &source.name))
        .push(" AS ")
        .push(&source_alias);

    let edge_order = match (relation.kind.as_str(), backing) {
        ("foreign_key", None) => {
            if request.with_edge || !request.edge_filters.is_empty() {
                return Err(invalid("Relationship has no edge resource"));
            }
            q.push(" JOIN ")
                .push(&qualified(&target.schema, &target.name))
                .push(" AS ")
                .push(&row_alias)
                .push(" ON ")
                .push(&join_predicate(SOURCE, source, from, ROW, target, to)?)
                .push(" WHERE 1 = 1");
            Vec::new()
        }
        ("edge", Some(edge)) => {
            let fwd_source = join_predicate(SOURCE, source, from, EDGE, edge, edge_from)?;
            let fwd_target = join_predicate(ROW, target, to, EDGE, edge, edge_to)?;
            q.push(" JOIN ")
                .push(&qualified(&edge.schema, &edge.name))
                .push(" AS ")
                .push(&edge_alias)
                .push(" ON ");
            if !relation.directed && relation.source == relation.target {
                let rev_source = join_predicate(SOURCE, source, to, EDGE, edge, edge_to)?;
                let rev_target = join_predicate(ROW, target, from, EDGE, edge, edge_from)?;
                q.push(&format!("({fwd_source}) OR ({rev_source})"))
                    .push(" JOIN ")
                    .push(&qualified(&target.schema, &target.name))
                    .push(" AS ")
                    .push(&row_alias)
                    .push(" ON ")
                    .push(&format!(
                        "(({fwd_source}) AND ({fwd_target})) OR (({rev_source}) AND ({rev_target}))"
                    ));
            } else {
                q.push(&fwd_source)
                    .push(" JOIN ")
                    .push(&qualified(&target.schema, &target.name))
                    .push(" AS ")
                    .push(&row_alias)
                    .push(" ON ")
                    .push(&fwd_target);
            }
            q.push(" WHERE 1 = 1");
            push_filters(&mut q, edge, EDGE, &request.edge_filters)?;
            edge.primary_key_columns
                .iter()
                .map(|c| format!("{} ASC", qualified(EDGE, c)))
                .collect()
        }
        _ => return Err(unsupported("Relationship traversal unsupported")),
    };

    push_identities(&mut q, source, SOURCE, &request.identity)?;
    push_filters(&mut q, target, ROW, &request.query.filters)?;
    push_sort_page(&mut q, target, &request.query, edge_order)?;

    let rows = q.fetch_rows(client).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        if request.with_edge && backing.is_some() {
            if row.len() < target_col_count {
                return Err(bad_row("Traversal row shorter than target columns"));
            }
            let mut rec_map = Map::with_capacity(target_col_count);
            let mut edge_map = Map::with_capacity(row.len() - target_col_count);
            for (idx, (col, cell)) in row.cells().enumerate() {
                let val = decode_cell(row, idx, cell)?;
                if idx < target_col_count {
                    rec_map.insert(col.name().to_owned(), val);
                } else {
                    edge_map.insert(col.name().to_owned(), val);
                }
            }
            let mut wrapper = Map::with_capacity(2);
            wrapper.insert("record".into(), Value::Object(rec_map));
            wrapper.insert("edge".into(), Value::Object(edge_map));
            out.push(Value::Object(wrapper));
        } else {
            out.push(decode_row(row)?);
        }
    }
    Ok(out)
}

pub(crate) fn build_traverse_batch_query(
    source: &Resource,
    target: &Resource,
    backing: Option<&Resource>,
    relation: &Relationship,
    parent_keys: &[Vec<(String, Value)>],
    request: &Traverse,
) -> Result<Option<TsqlBuilder>> {
    if relation.kind != "foreign_key"
        || backing.is_some()
        || request.with_edge
        || !request.edge_filters.is_empty()
    {
        return Ok(None);
    }

    let (from, to) = match request.direction.as_str() {
        "out" => (&relation.source_fields, &relation.target_fields),
        "in" => (&relation.target_fields, &relation.source_fields),
        _ => return Err(invalid("Invalid traversal direction")),
    };
    if from.is_empty() || from.len() != to.len() {
        return Err(invalid("Invalid relationship join fields"));
    }
    for (lf, rf) in from.iter().zip(to) {
        if source.column(lf).is_none() || target.column(rf).is_none() {
            return Err(invalid("Unknown relationship field"));
        }
    }
    if source.primary_key_columns.is_empty() {
        return Ok(None);
    }
    for pk_entries in parent_keys {
        complete_identity(source, pk_entries)?;
    }

    // If every `from` join field is already part of `source`'s PK, correlate directly from VALUES
    // without touching the `source` table again; otherwise join `VALUES` -> `source` on PK.
    let direct_from_keys = from
        .iter()
        .all(|f| source.primary_key_columns.iter().any(|pk| pk == f));
    let value_cols: &[String] = if direct_from_keys {
        from
    } else {
        &source.primary_key_columns
    };

    let base_params = parent_keys
        .len()
        .saturating_mul(value_cols.len().saturating_add(1))
        .saturating_add(2);
    if check_bind_count(base_params, &[&request.query.filters]).is_err() {
        return Ok(None);
    }

    let parents_alias = quote_ident("axion_parents");
    let lat_alias = quote_ident("axion_lat");
    let row_alias = quote_ident(ROW);
    let source_alias = quote_ident(SOURCE);
    let parent_idx_col = quote_ident("__axion_parent_idx");
    let child_ord_col = quote_ident("__axion_child_ord");

    let order = order_clause(target, &request.query, Vec::new())?;
    let offset = i64::try_from(request.query.offset).map_err(|_| invalid("Offset too large"))?;
    let limit = i64::try_from(request.query.limit).map_err(|_| invalid("Limit too large"))?;

    let mut q = TsqlBuilder::new("SELECT ");
    q.push(&parents_alias)
        .push(".")
        .push(&parent_idx_col)
        .push(", ")
        .push(&lat_alias)
        .push(".* FROM (VALUES ");

    for (p_idx, pk_entries) in parent_keys.iter().enumerate() {
        if p_idx != 0 {
            q.push(", ");
        }
        let p_i64 = i64::try_from(p_idx).map_err(|_| invalid("Parent batch index overflow"))?;
        q.push("(").push_bind(BoundParam::I64(p_i64));
        for col_name in value_cols {
            let col = source
                .column(col_name)
                .ok_or_else(|| invalid("Unknown source key column"))?;
            let val = pk_entries
                .iter()
                .find(|(k, _)| k == col_name)
                .map(|(_, v)| v)
                .ok_or_else(|| invalid("Complete primary key identity required"))?;
            q.push(", ").push_bind(bind_value(val, &col.logical_type)?);
        }
        q.push(")");
    }

    q.push(") AS ")
        .push(&parents_alias)
        .push("(")
        .push(&parent_idx_col);
    for idx in 0..value_cols.len() {
        q.push(", ").push(&quote_ident(&format!("__axion_k_{idx}")));
    }
    q.push(")");

    if !direct_from_keys {
        q.push(" JOIN ")
            .push(&qualified(&source.schema, &source.name))
            .push(" AS ")
            .push(&source_alias)
            .push(" ON ");
        for (idx, pk_col) in value_cols.iter().enumerate() {
            if idx != 0 {
                q.push(" AND ");
            }
            q.push(&parents_alias)
                .push(".")
                .push(&quote_ident(&format!("__axion_k_{idx}")))
                .push(" = ")
                .push(&qualified(SOURCE, pk_col));
        }
    }

    q.push(" CROSS APPLY (SELECT ")
        .push(&row_alias)
        .push(".*, ROW_NUMBER() OVER (ORDER BY ")
        .push(&order)
        .push(") AS ")
        .push(&child_ord_col)
        .push(" FROM ")
        .push(&qualified(&target.schema, &target.name))
        .push(" AS ")
        .push(&row_alias)
        .push(" WHERE ");

    if direct_from_keys {
        for (idx, rf) in to.iter().enumerate() {
            if idx != 0 {
                q.push(" AND ");
            }
            q.push(&parents_alias)
                .push(".")
                .push(&quote_ident(&format!("__axion_k_{idx}")))
                .push(" = ")
                .push(&qualified(ROW, rf));
        }
    } else {
        q.push(&join_predicate(SOURCE, source, from, ROW, target, to)?);
    }

    push_filters(&mut q, target, ROW, &request.query.filters)?;
    q.push(" ORDER BY ")
        .push(&order)
        .push(" OFFSET ")
        .push_bind(BoundParam::I64(offset))
        .push(" ROWS FETCH NEXT ")
        .push_bind(BoundParam::I64(limit))
        .push(" ROWS ONLY) AS ")
        .push(&lat_alias)
        .push(" ORDER BY ")
        .push(&parents_alias)
        .push(".")
        .push(&parent_idx_col)
        .push(" ASC, ")
        .push(&lat_alias)
        .push(".")
        .push(&child_ord_col)
        .push(" ASC");

    Ok(Some(q))
}

/// Batched FK traversal via T-SQL `VALUES (...) CROSS APPLY (... OFFSET ... FETCH NEXT ...)`.
pub(crate) async fn traverse_batch(
    client: &mut MssqlClient,
    source: &Resource,
    target: &Resource,
    backing: Option<&Resource>,
    relation: &Relationship,
    parent_keys: &[Vec<(String, Value)>],
    request: &Traverse,
) -> Result<Option<Vec<Vec<Value>>>> {
    if parent_keys.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let Some(q) =
        build_traverse_batch_query(source, target, backing, relation, parent_keys, request)?
    else {
        return Ok(None);
    };

    let rows = q.fetch_rows(client).await?;
    let target_col_count = target.columns.len();
    let mut buckets: Vec<Vec<Value>> = (0..parent_keys.len()).map(|_| Vec::new()).collect();

    for row in &rows {
        if row.len() != target_col_count + 2 {
            return Err(bad_row("Batched traversal row column count mismatch"));
        }
        let mut cells = row.cells().enumerate();
        let parent_idx = match cells.next() {
            Some((_, (_, ColumnData::I64(Some(n))))) => {
                usize::try_from(*n).map_err(|_| bad_row("Invalid parent index in batch row"))?
            }
            Some((_, (_, ColumnData::I32(Some(n))))) => {
                usize::try_from(*n).map_err(|_| bad_row("Invalid parent index in batch row"))?
            }
            _ => return Err(bad_row("Missing parent index in batched traversal row")),
        };
        let bucket = buckets
            .get_mut(parent_idx)
            .ok_or_else(|| bad_row("Parent index out of range in batched traversal row"))?;
        let mut map = Map::with_capacity(target_col_count);
        for (idx, (col, cell)) in cells.take(target_col_count) {
            let val = decode_cell(row, idx, cell)?;
            map.insert(col.name().to_owned(), val);
        }
        bucket.push(Value::Object(map));
    }

    Ok(Some(buckets))
}
