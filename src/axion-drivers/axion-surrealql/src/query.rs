//! SurrealQL 4.0.1 query builder, value codec, CRUD execution, and graph traversal.

use std::str::FromStr;

use base64::{Engine as _, engine::general_purpose::URL_SAFE};
use serde_json::{Map, Value as JsonValue, json};
use surrealdb::{
    IndexedResults, Surreal,
    engine::any::Any,
    method::Transaction,
    types::{
        Array as SurrealArray, Bytes as SurrealBytes, Datetime as SurrealDatetime,
        Decimal as SurrealDecimal, Number as SurrealNumber, Object as SurrealObject, RecordId,
        RecordIdKey, Set as SurrealSet, ToSql, Uuid as SurrealUuid, Value as SurrealValue,
    },
};

use axion_db::{
    contract::{Filter, LogicalType, Operation, QuerySpec, Relationship, Resource, Traverse},
    engine::{BackendResult, EngineError},
    validation::decode_binary,
};

use super::map_surreal_error;

/// Abstraction over a standalone [`Surreal<Any>`] client or an active [`Transaction<Any>`].
pub(crate) enum QueryRunner<'a> {
    Client(&'a Surreal<Any>),
    Tx(&'a Transaction<Any>),
}

impl QueryRunner<'_> {
    pub(crate) async fn query_checked(
        &self,
        sql: &str,
        params: SurrealObject,
    ) -> Result<IndexedResults, EngineError> {
        let res = match self {
            Self::Client(db) => {
                if params.is_empty() {
                    db.query(sql).await
                } else {
                    db.query(sql).bind(params).await
                }
            }
            Self::Tx(tx) => {
                if params.is_empty() {
                    tx.query(sql).await
                } else {
                    tx.query(sql).bind(params).await
                }
            }
        }
        .map_err(map_surreal_error)?;

        res.check().map_err(map_surreal_error)
    }
}

/// Backtick-escape a SurrealQL identifier safely (matching SurrealDB's lexer escape rules).
pub(crate) fn escape_ident(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 2);
    out.push('`');
    for ch in name.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '`' => out.push_str("\\`"),
            '\0' => out.push_str("\\0"),
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('`');
    out
}

/// Execute a CRUD [`Operation`] against either a direct client or a transaction.
pub(crate) async fn execute_operation(
    runner: &QueryRunner<'_>,
    resource: &Resource,
    operation: &Operation,
) -> Result<BackendResult, EngineError> {
    match operation.kind.as_str() {
        "read" => execute_read(runner, resource, operation).await,
        "create" => execute_create(runner, resource, operation).await,
        "update" => execute_update(runner, resource, operation).await,
        "delete" => execute_delete(runner, resource, operation).await,
        _ => Err(EngineError::Unsupported("Operation unsupported".into())),
    }
}

fn build_read_query(
    resource: &Resource,
    operation: &Operation,
    push_projection: bool,
) -> Result<(String, SurrealObject), EngineError> {
    let mut params = SurrealObject::new();
    let mut next_param = 0usize;
    let select_expr = if push_projection
        && !operation.query.projection.is_empty()
        && operation.query.expand.is_empty()
        && operation.query.projection.iter().all(|p| p.len() == 1)
    {
        let mut cols = Vec::with_capacity(operation.query.projection.len());
        for path in &operation.query.projection {
            let name = path
                .first()
                .ok_or_else(|| EngineError::Invalid("Empty projection path".into()))?;
            if name != "id" && resource.column(name).is_none() {
                return Err(EngineError::Invalid(format!(
                    "Unknown projection field '{name}'"
                )));
            }
            cols.push(escape_ident(name));
        }
        cols.join(", ")
    } else {
        "*".to_owned()
    };
    let mut sql = format!("SELECT {select_expr} FROM {}", escape_ident(&resource.name));

    let mut clauses = Vec::new();
    if !operation.identity.is_empty() {
        let rid = extract_identity_record_id(resource, &operation.identity)?;
        let key = alloc_param(&mut next_param);
        params.insert(key.clone(), SurrealValue::RecordId(rid));
        clauses.push(format!("id = ${key}"));
    }

    append_filters(
        &mut clauses,
        &mut params,
        &mut next_param,
        resource,
        &operation.query.filters,
        "",
    )?;

    if !clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&clauses.join(" AND "));
    }

    append_order_by(&mut sql, &operation.query, "");
    append_pagination(&mut sql, &mut params, &mut next_param, &operation.query);
    sql.push(';');
    Ok((sql, params))
}

async fn execute_read(
    runner: &QueryRunner<'_>,
    resource: &Resource,
    operation: &Operation,
) -> Result<BackendResult, EngineError> {
    let (sql, params) = build_read_query(resource, operation, true)?;
    let mut response = runner.query_checked(&sql, params).await?;
    let rows: Vec<SurrealValue> = response.take(0).map_err(map_surreal_error)?;
    let json_rows = rows
        .into_iter()
        .map(|v| surreal_record_to_json(v, Some(resource)))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(BackendResult::Rows(json_rows))
}

/// Flat read returning `BackendResult::RawJson` directly with SurrealQL projection pushdown.
pub(crate) async fn execute_read_raw(
    runner: &QueryRunner<'_>,
    resource: &Resource,
    operation: &Operation,
) -> Result<BackendResult, EngineError> {
    let (sql, params) = build_read_query(resource, operation, true)?;
    let mut response = runner.query_checked(&sql, params).await?;
    let rows: Vec<SurrealValue> = response.take(0).map_err(map_surreal_error)?;
    let json_rows = rows
        .into_iter()
        .map(|v| surreal_record_to_json(v, Some(resource)))
        .collect::<Result<Vec<_>, _>>()?;
    if operation.query.result.cardinality == "one" {
        return match json_rows.as_slice() {
            [] => Ok(BackendResult::Rows(Vec::new())),
            [single] => {
                let json_str = serde_json::to_string(single)
                    .map_err(|_| EngineError::InvalidRecord("Failed to serialize row".into()))?;
                Ok(BackendResult::RawJson(json_str))
            }
            _ => Err(EngineError::Invalid("Expected single record".into())),
        };
    }
    let json_str = serde_json::to_string(&json_rows)
        .map_err(|_| EngineError::InvalidRecord("Failed to serialize rows".into()))?;
    Ok(BackendResult::RawJson(json_str))
}

async fn execute_create(
    runner: &QueryRunner<'_>,
    resource: &Resource,
    operation: &Operation,
) -> Result<BackendResult, EngineError> {
    let mut params = SurrealObject::new();
    let mut content = SurrealObject::new();
    let mut explicit_id: Option<RecordId> = None;
    let mut relation_in: Option<RecordId> = None;
    let mut relation_out: Option<RecordId> = None;

    let is_relation = is_relation_resource(resource);

    for (name, val) in &operation.values {
        if name == "id" {
            let s = val
                .as_str()
                .ok_or_else(|| EngineError::Invalid("Record id must be a string".into()))?;
            explicit_id = Some(parse_record_id(s, Some(&resource.name))?);
            continue;
        }
        let col = resource.column(name);
        if is_relation && name == "in" {
            let s = val
                .as_str()
                .ok_or_else(|| EngineError::Invalid("Edge `in` must be a record id".into()))?;
            relation_in = Some(parse_record_id(s, col_target_table(col))?);
            continue;
        }
        if is_relation && name == "out" {
            let s = val
                .as_str()
                .ok_or_else(|| EngineError::Invalid("Edge `out` must be a record id".into()))?;
            relation_out = Some(parse_record_id(s, col_target_table(col))?);
            continue;
        }
        let converted = json_to_surreal_for_column(val, col)?;
        content.insert(name.clone(), converted);
    }

    let sql = if is_relation && let (Some(in_id), Some(out_id)) = (relation_in, relation_out) {
        params.insert("rel_in", SurrealValue::RecordId(in_id));
        params.insert("rel_out", SurrealValue::RecordId(out_id));
        params.insert("content", SurrealValue::Object(content));
        if let Some(id) = explicit_id {
            params.insert("target_id", SurrealValue::RecordId(id));
            "RELATE ONLY $rel_in->$target_id->$rel_out CONTENT $content RETURN AFTER;".to_owned()
        } else {
            format!(
                "RELATE ONLY $rel_in->{}->$rel_out CONTENT $content RETURN AFTER;",
                escape_ident(&resource.name)
            )
        }
    } else if let Some(id) = explicit_id {
        params.insert("target_id", SurrealValue::RecordId(id));
        params.insert("content", SurrealValue::Object(content));
        "CREATE ONLY $target_id CONTENT $content RETURN AFTER;".to_owned()
    } else {
        params.insert("content", SurrealValue::Object(content));
        format!(
            "CREATE ONLY {} CONTENT $content RETURN AFTER;",
            escape_ident(&resource.name)
        )
    };

    let mut response = runner.query_checked(&sql, params).await?;
    let val: SurrealValue = response.take(0).map_err(map_surreal_error)?;
    match val {
        SurrealValue::None | SurrealValue::Null => Ok(BackendResult::Record(None)),
        other => Ok(BackendResult::Record(Some(surreal_record_to_json(
            other,
            Some(resource),
        )?))),
    }
}

async fn execute_update(
    runner: &QueryRunner<'_>,
    resource: &Resource,
    operation: &Operation,
) -> Result<BackendResult, EngineError> {
    let rid = extract_identity_record_id(resource, &operation.identity)?;
    let mut params = SurrealObject::new();
    params.insert("target_id", SurrealValue::RecordId(rid));

    if operation.values.is_empty() && operation.unset.is_empty() {
        let mut response = runner
            .query_checked("SELECT * FROM ONLY $target_id;", params)
            .await?;
        let val: SurrealValue = response.take(0).map_err(map_surreal_error)?;
        return match val {
            SurrealValue::None | SurrealValue::Null => Ok(BackendResult::Record(None)),
            other => Ok(BackendResult::Record(Some(surreal_record_to_json(
                other,
                Some(resource),
            )?))),
        };
    }

    let (sql, result_idx) = match (!operation.values.is_empty(), !operation.unset.is_empty()) {
        (true, false) => {
            let mut assignments = Vec::with_capacity(operation.values.len());
            for (idx, (name, val)) in operation.values.iter().enumerate() {
                let key = format!("v{idx}");
                let converted = json_to_surreal_for_column(val, resource.column(name))?;
                params.insert(key.clone(), converted);
                assignments.push(format!("{} = ${key}", escape_ident(name)));
            }
            (
                format!(
                    "UPDATE ONLY $target_id SET {} RETURN AFTER;",
                    assignments.join(", ")
                ),
                0usize,
            )
        }
        (false, true) => {
            let fields: Vec<String> = operation.unset.iter().map(|f| escape_ident(f)).collect();
            (
                format!(
                    "UPDATE ONLY $target_id UNSET {} RETURN AFTER;",
                    fields.join(", ")
                ),
                0usize,
            )
        }
        (true, true) => {
            let mut assignments = Vec::with_capacity(operation.values.len());
            for (idx, (name, val)) in operation.values.iter().enumerate() {
                let key = format!("v{idx}");
                let converted = json_to_surreal_for_column(val, resource.column(name))?;
                params.insert(key.clone(), converted);
                assignments.push(format!("{} = ${key}", escape_ident(name)));
            }
            let fields: Vec<String> = operation.unset.iter().map(|f| escape_ident(f)).collect();
            (
                format!(
                    "UPDATE ONLY $target_id SET {} RETURN NONE; UPDATE ONLY $target_id UNSET {} RETURN AFTER;",
                    assignments.join(", "),
                    fields.join(", ")
                ),
                1usize,
            )
        }
        (false, false) => unreachable!(),
    };

    let mut response = runner.query_checked(&sql, params).await?;
    let val: SurrealValue = response.take(result_idx).map_err(map_surreal_error)?;
    match val {
        SurrealValue::None | SurrealValue::Null => Ok(BackendResult::Record(None)),
        other => Ok(BackendResult::Record(Some(surreal_record_to_json(
            other,
            Some(resource),
        )?))),
    }
}

async fn execute_delete(
    runner: &QueryRunner<'_>,
    resource: &Resource,
    operation: &Operation,
) -> Result<BackendResult, EngineError> {
    let rid = extract_identity_record_id(resource, &operation.identity)?;
    let mut params = SurrealObject::new();
    params.insert("target_id", SurrealValue::RecordId(rid));

    let mut response = runner
        .query_checked("DELETE $target_id RETURN BEFORE;", params)
        .await?;
    let deleted: Vec<SurrealValue> = response.take(0).map_err(map_surreal_error)?;
    Ok(BackendResult::Count(deleted.len() as u64))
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

fn append_filters(
    clauses: &mut Vec<String>,
    params: &mut SurrealObject,
    next_param: &mut usize,
    resource: &Resource,
    filters: &[Filter],
    prefix: &str,
) -> Result<(), EngineError> {
    for filter in filters {
        let col = resource.column(&filter.field);
        let field_expr = format!("{prefix}{}", escape_ident(&filter.field));
        match filter.operator.as_str() {
            "eq" | "ne" | "neq" if filter.value.is_null() => {
                if filter.operator == "eq" {
                    clauses.push(format!("({field_expr} IS NONE OR {field_expr} IS NULL)"));
                } else {
                    clauses.push(format!(
                        "({field_expr} IS NOT NONE AND {field_expr} IS NOT NULL)"
                    ));
                }
            }
            "eq" | "ne" | "neq" | "gt" | "gte" | "lt" | "lte" => {
                let op = match filter.operator.as_str() {
                    "eq" => "=",
                    "ne" | "neq" => "!=",
                    "gt" => ">",
                    "gte" => ">=",
                    "lt" => "<",
                    "lte" => "<=",
                    _ => unreachable!(),
                };
                let key = alloc_param(next_param);
                let val = json_to_surreal_for_column(&filter.value, col)?;
                params.insert(key.clone(), val);
                clauses.push(format!("{field_expr} {op} ${key}"));
            }
            "in" | "notin" => {
                let JsonValue::Array(items) = &filter.value else {
                    return Err(EngineError::Invalid(
                        "Membership filter requires a list".into(),
                    ));
                };
                let converted: Vec<SurrealValue> = items
                    .iter()
                    .map(|item| json_to_surreal_for_column(item, col))
                    .collect::<Result<_, _>>()?;
                let key = alloc_param(next_param);
                params.insert(
                    key.clone(),
                    SurrealValue::Array(SurrealArray::from(converted)),
                );
                let kw = if filter.operator == "in" {
                    "IN"
                } else {
                    "NOT IN"
                };
                clauses.push(format!("{field_expr} {kw} ${key}"));
            }
            "isnull" => {
                let is_null = filter
                    .value
                    .as_bool()
                    .ok_or_else(|| EngineError::Invalid("isnull requires a boolean".into()))?;
                if is_null {
                    clauses.push(format!("({field_expr} IS NONE OR {field_expr} IS NULL)"));
                } else {
                    clauses.push(format!(
                        "({field_expr} IS NOT NONE AND {field_expr} IS NOT NULL)"
                    ));
                }
            }
            "like" | "ilike" => {
                let pattern = filter
                    .value
                    .as_str()
                    .ok_or_else(|| EngineError::Invalid("Pattern requires a string".into()))?;
                let regex = if filter.operator == "ilike" {
                    like_to_regex(&pattern.to_lowercase())
                } else {
                    like_to_regex(pattern)
                };
                let key = alloc_param(next_param);
                params.insert(key.clone(), SurrealValue::String(regex));
                if filter.operator == "ilike" {
                    clauses.push(format!(
                        "string::matches(string::lowercase({field_expr}), ${key})"
                    ));
                } else {
                    clauses.push(format!("string::matches({field_expr}, ${key})"));
                }
            }
            other => {
                return Err(EngineError::Unsupported(format!(
                    "Unsupported filter operator: {other}"
                )));
            }
        }
    }
    Ok(())
}

fn append_order_by(sql: &mut String, query: &QuerySpec, prefix: &str) {
    let mut parts: Vec<String> = Vec::with_capacity(query.sort.len() + 1);
    let mut has_id = false;
    for sort in &query.sort {
        if sort.field == "id" {
            has_id = true;
        }
        let dir = if sort.descending { "DESC" } else { "ASC" };
        parts.push(format!("{prefix}{} {dir}", escape_ident(&sort.field)));
    }
    if !has_id {
        parts.push(format!("{prefix}id ASC"));
    }
    sql.push_str(" ORDER BY ");
    sql.push_str(&parts.join(", "));
}

fn append_pagination(
    sql: &mut String,
    params: &mut SurrealObject,
    next_param: &mut usize,
    query: &QuerySpec,
) {
    let limit_key = alloc_param(next_param);
    params.insert(
        limit_key.clone(),
        SurrealValue::Number(SurrealNumber::Int(query.limit as i64)),
    );
    sql.push_str(&format!(" LIMIT ${limit_key}"));

    if query.offset > 0 {
        let offset_key = alloc_param(next_param);
        params.insert(
            offset_key.clone(),
            SurrealValue::Number(SurrealNumber::Int(query.offset as i64)),
        );
        sql.push_str(&format!(" START ${offset_key}"));
    }
}

fn alloc_param(counter: &mut usize) -> String {
    let id = *counter;
    *counter += 1;
    format!("p{id}")
}

fn like_to_regex(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len() + 4);
    out.push('^');
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                if let Some(next) = chars.next() {
                    out.push_str(&regex::escape(&next.to_string()));
                } else {
                    out.push_str("\\\\");
                }
            }
            '%' => out.push_str(".*"),
            '_' => out.push('.'),
            other => out.push_str(&regex::escape(&other.to_string())),
        }
    }
    out.push('$');
    out
}

fn is_relation_resource(resource: &Resource) -> bool {
    resource
        .native
        .as_deref()
        .is_some_and(|ddl| ddl.to_ascii_uppercase().contains("TYPE RELATION"))
}

fn col_target_table(col: Option<&axion_db::contract::Column>) -> Option<&str> {
    let col = col?;
    col.foreign_key
        .as_ref()
        .map(|fk| fk.table.as_str())
        .or_else(|| col.logical_type.reference.as_ref().map(|r| r.name.as_str()))
}

pub(crate) fn extract_identity_record_id(
    resource: &Resource,
    identity: &[(String, JsonValue)],
) -> Result<RecordId, EngineError> {
    let (_, val) = identity
        .iter()
        .find(|(k, _)| k == "id")
        .ok_or_else(|| EngineError::Invalid("Complete non-null identity required".into()))?;
    let raw = val
        .as_str()
        .ok_or_else(|| EngineError::Invalid("Record identity must be a string".into()))?;
    parse_record_id(raw, Some(&resource.name))
}

/// Parse a SurrealDB record identifier (`table:key` or bare `key` when `expected_table` is known).
///
/// When `expected_table` is `Some(t)`, qualified identifiers whose table differs from `t` are
/// rejected so callers cannot escape the authorized resource.
pub(crate) fn parse_record_id(
    raw: &str,
    expected_table: Option<&str>,
) -> Result<RecordId, EngineError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(EngineError::Invalid("Empty record identifier".into()));
    }
    if let Some((table_part, key_part)) = split_table_and_key(trimmed) {
        let key_trimmed = key_part.trim();
        let parsed = if let Some(uuid_str) = key_trimmed
            .strip_prefix("u'")
            .and_then(|s| s.strip_suffix('\''))
            .or_else(|| {
                key_trimmed
                    .strip_prefix("u\"")
                    .and_then(|s| s.strip_suffix('"'))
            })
            && let Ok(u) = uuid::Uuid::parse_str(uuid_str)
        {
            let table = unescape_table_part(table_part);
            RecordId::new(table, RecordIdKey::Uuid(surrealdb::types::Uuid::from(u)))
        } else if !key_trimmed.starts_with('`')
            && !key_trimmed.starts_with('\'')
            && let Ok(u) = uuid::Uuid::parse_str(key_trimmed)
        {
            let table = unescape_table_part(table_part);
            RecordId::new(table, RecordIdKey::Uuid(surrealdb::types::Uuid::from(u)))
        } else if !key_trimmed.starts_with('`')
            && !key_trimmed.starts_with('\'')
            && let Ok(num) = key_trimmed.parse::<i64>()
        {
            let table = unescape_table_part(table_part);
            RecordId::new(table, RecordIdKey::Number(num))
        } else {
            RecordId::parse_simple(trimmed)
                .map_err(|e| EngineError::Invalid(format!("Invalid record identifier: {e}")))?
        };
        if let Some(expected) = expected_table
            && parsed.table.as_str() != expected
        {
            return Err(EngineError::Invalid(format!(
                "Record identifier table `{}` does not match expected resource `{expected}`",
                parsed.table
            )));
        }
        return Ok(parsed);
    }
    let Some(table) = expected_table else {
        return Err(EngineError::Invalid(format!(
            "Record identifier missing table prefix: {trimmed}"
        )));
    };
    if let Some(uuid_str) = trimmed
        .strip_prefix("u'")
        .and_then(|s| s.strip_suffix('\''))
        .or_else(|| {
            trimmed
                .strip_prefix("u\"")
                .and_then(|s| s.strip_suffix('"'))
        })
        && let Ok(u) = uuid::Uuid::parse_str(uuid_str)
    {
        return Ok(RecordId::new(
            table.to_owned(),
            RecordIdKey::Uuid(surrealdb::types::Uuid::from(u)),
        ));
    }
    if let Ok(u) = uuid::Uuid::parse_str(trimmed) {
        return Ok(RecordId::new(
            table.to_owned(),
            RecordIdKey::Uuid(surrealdb::types::Uuid::from(u)),
        ));
    }
    Ok(RecordId::new(table.to_owned(), trimmed.to_owned()))
}

fn split_table_and_key(s: &str) -> Option<(&str, &str)> {
    if !s.starts_with('`') {
        return s.split_once(':');
    }
    let mut chars = s.char_indices().skip(1);
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '`' => {
                let end = i + 1;
                return Some((&s[..end], s[end..].strip_prefix(':')?));
            }
            _ => {}
        }
    }
    None
}

fn unescape_table_part(s: &str) -> String {
    if let Some(inner) = s.strip_prefix('`').and_then(|t| t.strip_suffix('`')) {
        inner.replace("\\`", "`")
    } else {
        s.to_owned()
    }
}

/// Convert a JSON value into a typed [`SurrealValue`] guided by an optional [`axion_db::contract::Column`].
pub(crate) fn json_to_surreal_for_column(
    value: &JsonValue,
    col: Option<&axion_db::contract::Column>,
) -> Result<SurrealValue, EngineError> {
    match col {
        Some(c) => {
            let default_table = col_target_table(Some(c));
            json_to_surreal_for_type(value, &c.logical_type, default_table)
        }
        None => Ok(json_to_surreal_untyped(value)),
    }
}

fn is_record_logical_type(ty: &LogicalType) -> bool {
    ty.native
        .as_deref()
        .is_some_and(|n| n.to_ascii_lowercase().starts_with("record"))
}

fn json_to_surreal_for_type(
    value: &JsonValue,
    ty: &LogicalType,
    default_table: Option<&str>,
) -> Result<SurrealValue, EngineError> {
    if value.is_null() {
        return Ok(SurrealValue::Null);
    }
    if is_record_logical_type(ty) {
        let raw = value
            .as_str()
            .ok_or_else(|| EngineError::Invalid("Record reference must be a string".into()))?;
        let target = ty
            .reference
            .as_ref()
            .map(|r| r.name.as_str())
            .or(default_table);
        return Ok(SurrealValue::RecordId(parse_record_id(raw, target)?));
    }

    match ty.kind.as_str() {
        "string" | "enum" => {
            let s = value
                .as_str()
                .ok_or_else(|| EngineError::Invalid("Expected string value".into()))?;
            Ok(SurrealValue::String(s.to_owned()))
        }
        "integer" => {
            let i = value
                .as_i64()
                .ok_or_else(|| EngineError::Invalid("Expected integer value".into()))?;
            Ok(SurrealValue::Number(SurrealNumber::Int(i)))
        }
        "number" => {
            let f = value
                .as_f64()
                .ok_or_else(|| EngineError::Invalid("Expected numeric value".into()))?;
            Ok(SurrealValue::Number(SurrealNumber::Float(f)))
        }
        "decimal" => {
            let text = value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string());
            let dec = SurrealDecimal::from_str(&text)
                .map_err(|_| EngineError::Invalid("Invalid decimal value".into()))?;
            Ok(SurrealValue::Number(SurrealNumber::Decimal(dec)))
        }
        "boolean" => {
            let b = value
                .as_bool()
                .ok_or_else(|| EngineError::Invalid("Expected boolean value".into()))?;
            Ok(SurrealValue::Bool(b))
        }
        "datetime" => {
            let s = value
                .as_str()
                .ok_or_else(|| EngineError::Invalid("Expected datetime string".into()))?;
            let dt = chrono::DateTime::parse_from_rfc3339(s)
                .map_err(|_| EngineError::Invalid("Invalid RFC3339 datetime".into()))?;
            Ok(SurrealValue::Datetime(SurrealDatetime::from(
                dt.with_timezone(&chrono::Utc),
            )))
        }
        "uuid" => {
            let s = value
                .as_str()
                .ok_or_else(|| EngineError::Invalid("Expected uuid string".into()))?;
            let u = uuid::Uuid::parse_str(s)
                .map_err(|_| EngineError::Invalid("Invalid UUID value".into()))?;
            Ok(SurrealValue::Uuid(SurrealUuid::from(u)))
        }
        "binary" => {
            let s = value
                .as_str()
                .ok_or_else(|| EngineError::Invalid("Expected base64 binary string".into()))?;
            let bytes = decode_binary(s)
                .ok_or_else(|| EngineError::Invalid("Invalid base64 binary value".into()))?;
            Ok(SurrealValue::Bytes(SurrealBytes::from(bytes)))
        }
        "array" => {
            let JsonValue::Array(items) = value else {
                return Err(EngineError::Invalid("Expected array value".into()));
            };
            let converted: Vec<SurrealValue> = match ty.element.as_deref() {
                Some(elem) => items
                    .iter()
                    .map(|item| json_to_surreal_for_type(item, elem, None))
                    .collect::<Result<_, _>>()?,
                None => items.iter().map(json_to_surreal_untyped).collect(),
            };
            Ok(SurrealValue::Array(SurrealArray::from(converted)))
        }
        "set" => {
            let JsonValue::Array(items) = value else {
                return Err(EngineError::Invalid("Expected set value".into()));
            };
            let converted: Vec<SurrealValue> = match ty.element.as_deref() {
                Some(elem) => items
                    .iter()
                    .map(|item| json_to_surreal_for_type(item, elem, None))
                    .collect::<Result<_, _>>()?,
                None => items.iter().map(json_to_surreal_untyped).collect(),
            };
            Ok(SurrealValue::Set(SurrealSet::from(converted)))
        }
        "object" => {
            let JsonValue::Object(map) = value else {
                return Err(EngineError::Invalid("Expected object value".into()));
            };
            let mut obj = SurrealObject::new();
            for (k, v) in map {
                let field_ty = ty.fields.iter().find(|(n, _)| n == k).map(|(_, t)| t);
                let converted = match field_ty {
                    Some(ft) => json_to_surreal_for_type(v, ft, None)?,
                    None => json_to_surreal_untyped(v),
                };
                obj.insert(k.clone(), converted);
            }
            Ok(SurrealValue::Object(obj))
        }
        _ => Ok(json_to_surreal_untyped(value)),
    }
}

pub(crate) fn json_to_surreal_untyped(value: &JsonValue) -> SurrealValue {
    match value {
        JsonValue::Null => SurrealValue::Null,
        JsonValue::Bool(b) => SurrealValue::Bool(*b),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                SurrealValue::Number(SurrealNumber::Int(i))
            } else if let Some(u) = n.as_u64() {
                SurrealValue::Number(SurrealNumber::U64(u))
            } else if let Some(f) = n.as_f64() {
                SurrealValue::Number(SurrealNumber::Float(f))
            } else {
                SurrealValue::String(n.to_string())
            }
        }
        JsonValue::String(s) => SurrealValue::String(s.clone()),
        JsonValue::Array(items) => SurrealValue::Array(SurrealArray::from(
            items
                .iter()
                .map(json_to_surreal_untyped)
                .collect::<Vec<_>>(),
        )),
        JsonValue::Object(map) => {
            let mut obj = SurrealObject::new();
            for (k, v) in map {
                obj.insert(k.clone(), json_to_surreal_untyped(v));
            }
            SurrealValue::Object(obj)
        }
    }
}

/// Convert a SurrealDB record object to JSON, omitting `Value::None` fields and encoding bytes as base64.
pub(crate) fn surreal_record_to_json(
    value: SurrealValue,
    resource: Option<&Resource>,
) -> Result<JsonValue, EngineError> {
    match value {
        SurrealValue::Object(obj) => {
            let mut map = Map::with_capacity(obj.len());
            for (k, v) in obj {
                if matches!(v, SurrealValue::None) {
                    continue;
                }
                let ty = resource.and_then(|r| r.column(&k)).map(|c| &c.logical_type);
                map.insert(k, surreal_value_to_json(v, ty));
            }
            Ok(JsonValue::Object(map))
        }
        other => Ok(surreal_value_to_json(other, None)),
    }
}

pub(crate) fn surreal_value_to_json(value: SurrealValue, _ty: Option<&LogicalType>) -> JsonValue {
    match value {
        SurrealValue::None | SurrealValue::Null => JsonValue::Null,
        SurrealValue::Bytes(bytes) => JsonValue::String(URL_SAFE.encode(bytes.into_inner())),
        SurrealValue::RecordId(rid) => JsonValue::String(rid.to_sql()),
        SurrealValue::Array(arr) => JsonValue::Array(
            arr.into_iter()
                .map(|v| surreal_value_to_json(v, None))
                .collect(),
        ),
        SurrealValue::Set(set) => JsonValue::Array(
            set.into_iter()
                .map(|v| surreal_value_to_json(v, None))
                .collect(),
        ),
        SurrealValue::Object(obj) => {
            let mut map = Map::with_capacity(obj.len());
            for (k, v) in obj {
                if matches!(v, SurrealValue::None) {
                    continue;
                }
                map.insert(k, surreal_value_to_json(v, None));
            }
            JsonValue::Object(map)
        }
        other => other.into_json_value(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_record_id_rejects_cross_table_escape() {
        let ok = parse_record_id("posts:1", Some("posts")).unwrap();
        assert_eq!(ok.table.as_str(), "posts");

        let bare = parse_record_id("abc", Some("posts")).unwrap();
        assert_eq!(bare.table.as_str(), "posts");

        let err = parse_record_id("users:admin", Some("posts")).unwrap_err();
        assert!(matches!(err, EngineError::Invalid(_)));

        let numeric_err = parse_record_id("users:42", Some("posts")).unwrap_err();
        assert!(matches!(numeric_err, EngineError::Invalid(_)));
    }
}
