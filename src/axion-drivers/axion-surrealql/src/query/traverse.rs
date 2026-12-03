//! Relationship traversal through record links and graph edges, one parent or a batch.

use crate::{
    error::map_surreal_error,
    query::{
        builder::{QueryRunner, escape_ident},
        filter::{append_filters, append_order_by, append_pagination},
    },
    value::{extract_identity_record_id, surreal_record_to_json},
};
use axion_db::{
    contract::{Relationship, Resource, Traverse},
    engine::EngineError,
};
use serde_json::{Value as JsonValue, json};
use surrealdb::types::{
    Array as SurrealArray, Object as SurrealObject, ToSql, Value as SurrealValue,
};

/// Traverse either a `foreign_key` link or a SurrealDB `edge` (`TYPE RELATION`) relationship.
pub(crate) async fn execute_traverse(
    runner: &QueryRunner<'_>,
    source: &Resource,
    target: &Resource,
    backing: Option<&Resource>,
    relationship: &Relationship,
    operation: &Traverse,
) -> Result<Vec<JsonValue>, EngineError> {
    match relationship.kind.as_str() {
        "foreign_key" => {
            traverse_foreign_key(runner, source, target, relationship, operation).await
        }
        "edge" => {
            let edge_res = backing
                .ok_or_else(|| EngineError::Invalid("Relationship has no edge resource".into()))?;
            traverse_edge(runner, source, target, edge_res, operation).await
        }
        _ => Err(EngineError::Unsupported(
            "Relationship traversal unsupported".into(),
        )),
    }
}

/// Batched `foreign_key` traversal for level-order (BFS) relationship expansion.
///
/// Replaces `N` sequential per-parent `SELECT` round-trips with 1 batched `WHERE fk INSIDE $src_ids`
/// query (`direction == "in"`) or 2 batched queries (`direction == "out"`), grouping and slicing
/// per-parent `offset`/`limit` in Rust while preserving `ORDER BY` order.
pub(crate) async fn execute_traverse_batch(
    runner: &QueryRunner<'_>,
    source: &Resource,
    target: &Resource,
    backing: Option<&Resource>,
    relationship: &Relationship,
    parent_keys: &[Vec<(String, JsonValue)>],
    operation: &Traverse,
) -> Result<Option<Vec<Vec<JsonValue>>>, EngineError> {
    if relationship.kind != "foreign_key" || backing.is_some() || operation.with_edge {
        return Ok(None);
    }
    if parent_keys.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let Some(fk_field) = relationship.source_fields.first() else {
        return Ok(None);
    };

    let mut parent_rids = Vec::with_capacity(parent_keys.len());
    let mut parent_sql_keys = Vec::with_capacity(parent_keys.len());
    for key in parent_keys {
        let rid = extract_identity_record_id(source, key)?;
        parent_sql_keys.push(rid.to_sql());
        parent_rids.push(SurrealValue::RecordId(rid));
    }

    let offset = usize::try_from(operation.query.offset).unwrap_or(usize::MAX);
    let limit = usize::try_from(operation.query.limit).unwrap_or(usize::MAX);

    if operation.direction == "in" {
        // `target.<fk_field>` points to `source.id`.
        // Use explicit equality disjunction (`fk = $s0 OR fk = $s1 ...`) for small batches
        // so SurrealDB's query planner can use B-tree indexes on `<fk_field>` instead of
        // falling back to an unindexed `INSIDE` scan.
        let mut params = SurrealObject::new();
        let mut next_param = 0usize;
        let fk_escaped = escape_ident(fk_field);
        let fk_clause = if parent_rids.len() <= 64 {
            let mut ors = Vec::with_capacity(parent_rids.len());
            for (idx, rid) in parent_rids.into_iter().enumerate() {
                let pname = format!("s{idx}");
                params.insert(pname.clone(), rid);
                ors.push(format!("{fk_escaped} = ${pname}"));
            }
            format!("({})", ors.join(" OR "))
        } else {
            params.insert(
                "src_ids",
                SurrealValue::Array(SurrealArray::from(parent_rids)),
            );
            format!("{fk_escaped} INSIDE $src_ids")
        };

        let mut clauses = vec![fk_clause];
        append_filters(
            &mut clauses,
            &mut params,
            &mut next_param,
            target,
            &operation.query.filters,
            "",
        )?;

        let mut sql = format!(
            "SELECT * FROM {} WHERE {}",
            escape_ident(&target.name),
            clauses.join(" AND ")
        );
        append_order_by(&mut sql, &operation.query, "");
        sql.push(';');

        let mut response = runner.query_checked(&sql, params).await?;
        let rows: Vec<SurrealValue> = response.take(0).map_err(map_surreal_error)?;

        let mut by_parent: std::collections::HashMap<String, Vec<JsonValue>> =
            std::collections::HashMap::with_capacity(parent_sql_keys.len());
        for raw in rows {
            let json = surreal_record_to_json(raw, Some(target))?;
            if let Some(fk_val) = json.get(fk_field).and_then(JsonValue::as_str) {
                by_parent.entry(fk_val.to_owned()).or_default().push(json);
            }
        }

        let grouped = parent_sql_keys
            .iter()
            .map(|pk| match by_parent.get(pk) {
                Some(list) => list.iter().skip(offset).take(limit).cloned().collect(),
                None => Vec::new(),
            })
            .collect();
        return Ok(Some(grouped));
    }

    if operation.direction == "out" {
        // `source.<fk_field>` points to `target.id`.
        // Direct record-ID selection (`SELECT ... FROM $src_ids` / `SELECT * FROM $tgt_ids`)
        // performs O(K) KV lookups instead of scanning the table with `WHERE id INSIDE`.
        let mut link_params = SurrealObject::new();
        link_params.insert(
            "src_ids",
            SurrealValue::Array(SurrealArray::from(parent_rids)),
        );
        let link_sql = format!("SELECT id, {} FROM $src_ids;", escape_ident(fk_field));
        let mut link_resp = runner.query_checked(&link_sql, link_params).await?;
        let link_rows: Vec<SurrealValue> = link_resp.take(0).map_err(map_surreal_error)?;

        let mut parent_to_target: std::collections::HashMap<String, String> =
            std::collections::HashMap::with_capacity(link_rows.len());
        let mut target_rids = Vec::new();
        let mut seen_targets = std::collections::HashSet::new();

        for raw in link_rows {
            if let SurrealValue::Object(obj) = raw {
                let pid = obj.get("id").and_then(|v| match v {
                    SurrealValue::RecordId(r) => Some(r.to_sql()),
                    _ => None,
                });
                let tid = obj.get(fk_field).and_then(|v| match v {
                    SurrealValue::RecordId(r) => Some(r.clone()),
                    _ => None,
                });
                if let (Some(pid_str), Some(tid_rid)) = (pid, tid) {
                    let tid_str = tid_rid.to_sql();
                    parent_to_target.insert(pid_str, tid_str.clone());
                    if seen_targets.insert(tid_str) {
                        target_rids.push(SurrealValue::RecordId(tid_rid));
                    }
                }
            }
        }

        if target_rids.is_empty() {
            return Ok(Some(vec![Vec::new(); parent_sql_keys.len()]));
        }

        let mut params = SurrealObject::new();
        let mut next_param = 0usize;
        params.insert(
            "tgt_ids",
            SurrealValue::Array(SurrealArray::from(target_rids)),
        );
        let mut clauses = Vec::new();
        append_filters(
            &mut clauses,
            &mut params,
            &mut next_param,
            target,
            &operation.query.filters,
            "",
        )?;

        let mut sql = "SELECT * FROM $tgt_ids".to_owned();
        if !clauses.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&clauses.join(" AND "));
        }
        append_order_by(&mut sql, &operation.query, "");
        sql.push(';');

        let mut response = runner.query_checked(&sql, params).await?;
        let rows: Vec<SurrealValue> = response.take(0).map_err(map_surreal_error)?;
        let mut by_target: std::collections::HashMap<String, JsonValue> =
            std::collections::HashMap::with_capacity(rows.len());
        for raw in rows {
            let json = surreal_record_to_json(raw, Some(target))?;
            if let Some(id_str) = json.get("id").and_then(JsonValue::as_str) {
                by_target.insert(id_str.to_owned(), json);
            }
        }

        let grouped = parent_sql_keys
            .iter()
            .map(|pk| {
                if offset > 0 || limit == 0 {
                    return Vec::new();
                }
                parent_to_target
                    .get(pk)
                    .and_then(|tid| by_target.get(tid))
                    .cloned()
                    .into_iter()
                    .collect()
            })
            .collect();
        return Ok(Some(grouped));
    }

    Ok(None)
}

async fn traverse_foreign_key(
    runner: &QueryRunner<'_>,
    source: &Resource,
    target: &Resource,
    relationship: &Relationship,
    operation: &Traverse,
) -> Result<Vec<JsonValue>, EngineError> {
    let src_rid = extract_identity_record_id(source, &operation.identity)?;
    let mut params = SurrealObject::new();
    let mut next_param = 0usize;
    params.insert("src_id", SurrealValue::RecordId(src_rid));

    let mut clauses = Vec::new();
    if operation.direction == "out" {
        // `source.<fk_col>` points to `target.id`
        let fk_field = relationship
            .source_fields
            .first()
            .ok_or_else(|| EngineError::Invalid("Missing foreign-key source field".into()))?;
        clauses.push(format!(
            "id = (SELECT VALUE {} FROM ONLY $src_id)",
            escape_ident(fk_field)
        ));
    } else {
        // `target.<fk_col>` points to `source.id`
        let fk_field = relationship
            .source_fields
            .first()
            .ok_or_else(|| EngineError::Invalid("Missing foreign-key source field".into()))?;
        clauses.push(format!("{} = $src_id", escape_ident(fk_field)));
    }

    append_filters(
        &mut clauses,
        &mut params,
        &mut next_param,
        target,
        &operation.query.filters,
        "",
    )?;

    let mut sql = format!(
        "SELECT * FROM {} WHERE {}",
        escape_ident(&target.name),
        clauses.join(" AND ")
    );
    append_order_by(&mut sql, &operation.query, "");
    append_pagination(&mut sql, &mut params, &mut next_param, &operation.query);
    sql.push(';');

    let mut response = runner.query_checked(&sql, params).await?;
    let rows: Vec<SurrealValue> = response.take(0).map_err(map_surreal_error)?;
    rows.into_iter()
        .map(|v| surreal_record_to_json(v, Some(target)))
        .collect()
}

async fn traverse_edge(
    runner: &QueryRunner<'_>,
    source: &Resource,
    target: &Resource,
    edge: &Resource,
    operation: &Traverse,
) -> Result<Vec<JsonValue>, EngineError> {
    let src_rid = extract_identity_record_id(source, &operation.identity)?;
    let mut params = SurrealObject::new();
    let mut next_param = 0usize;
    params.insert("src_id", SurrealValue::RecordId(src_rid));

    if !operation.with_edge {
        // Native SurrealQL graph traversal (`->rel->target` / `<-rel<-source`).
        let mut edge_clauses = Vec::new();
        append_filters(
            &mut edge_clauses,
            &mut params,
            &mut next_param,
            edge,
            &operation.edge_filters,
            "",
        )?;
        let edge_step = if edge_clauses.is_empty() {
            escape_ident(&edge.name)
        } else {
            format!(
                "{}[WHERE {}]",
                escape_ident(&edge.name),
                edge_clauses.join(" AND ")
            )
        };

        let arrow = if operation.direction == "out" {
            format!("->{edge_step}->{}", escape_ident(&target.name))
        } else {
            format!("<-{edge_step}<-{}", escape_ident(&target.name))
        };

        let mut target_clauses = Vec::new();
        append_filters(
            &mut target_clauses,
            &mut params,
            &mut next_param,
            target,
            &operation.query.filters,
            "",
        )?;

        let mut sql = format!(
            "LET $targets = (SELECT VALUE {arrow} FROM ONLY $src_id); SELECT * FROM ($targets ?? [])"
        );
        if !target_clauses.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&target_clauses.join(" AND "));
        }
        append_order_by(&mut sql, &operation.query, "");
        append_pagination(&mut sql, &mut params, &mut next_param, &operation.query);
        sql.push(';');

        let mut response = runner.query_checked(&sql, params).await?;
        // Statement 0 is `LET $targets = ...`, statement 1 is `SELECT * FROM ($targets ?? []) ...`.
        let rows: Vec<SurrealValue> = response.take(1).map_err(map_surreal_error)?;
        return rows
            .into_iter()
            .map(|v| surreal_record_to_json(v, Some(target)))
            .collect();
    }

    // `with_edge == true`: return `{"record": <target>, "edge": <edge>}` pairs.
    let (src_col, dst_col) = if operation.direction == "out" {
        ("in", "out")
    } else {
        ("out", "in")
    };

    params.insert("target_tb", SurrealValue::String(target.name.clone()));
    let mut clauses = vec![
        format!("{src_col} = $src_id"),
        format!("record::tb({dst_col}) = $target_tb"),
        format!("{dst_col}.id != NONE"),
    ];
    append_filters(
        &mut clauses,
        &mut params,
        &mut next_param,
        edge,
        &operation.edge_filters,
        "",
    )?;
    let dst_prefix = format!("{dst_col}.");
    append_filters(
        &mut clauses,
        &mut params,
        &mut next_param,
        target,
        &operation.query.filters,
        &dst_prefix,
    )?;

    let mut sql = format!(
        "SELECT VALUE {{ record: {dst_col}.*, edge: $this }} FROM {} WHERE {}",
        escape_ident(&edge.name),
        clauses.join(" AND ")
    );
    append_order_by(&mut sql, &operation.query, &dst_prefix);
    append_pagination(&mut sql, &mut params, &mut next_param, &operation.query);
    sql.push(';');

    let mut response = runner.query_checked(&sql, params).await?;
    let rows: Vec<SurrealValue> = response.take(0).map_err(map_surreal_error)?;
    let mut out = Vec::with_capacity(rows.len());
    for item in rows {
        let SurrealValue::Object(mut pair) = item else {
            return Err(EngineError::InvalidRecord(
                "Invalid edge traversal row".into(),
            ));
        };
        let record_val = pair
            .remove("record")
            .ok_or_else(|| EngineError::InvalidRecord("Missing traversed record".into()))?;
        let edge_val = pair
            .remove("edge")
            .ok_or_else(|| EngineError::InvalidRecord("Missing traversed edge".into()))?;
        out.push(json!({
            "record": surreal_record_to_json(record_val, Some(target))?,
            "edge": surreal_record_to_json(edge_val, Some(edge))?,
        }));
    }
    Ok(out)
}

pub(crate) fn is_relation_resource(resource: &Resource) -> bool {
    resource
        .native
        .as_deref()
        .is_some_and(|ddl| ddl.to_ascii_uppercase().contains("TYPE RELATION"))
}

pub(crate) fn col_target_table(col: Option<&axion_db::contract::Column>) -> Option<&str> {
    let col = col?;
    col.foreign_key
        .as_ref()
        .map(|fk| fk.table.as_str())
        .or_else(|| col.logical_type.reference.as_ref().map(|r| r.name.as_str()))
}
