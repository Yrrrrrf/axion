//! Creating, updating and deleting records.

use crate::{
    error::map_surreal_error,
    query::{
        builder::{QueryRunner, escape_ident},
        traverse::{col_target_table, is_relation_resource},
    },
    value::{
        extract_identity_record_id, json_to_surreal_for_column, parse_record_id,
        selected_record_to_json,
    },
};
use axion_db::{
    contract::{Operation, Resource},
    engine::{BackendResult, EngineError},
};
use surrealdb::types::{Object as SurrealObject, RecordId, Value as SurrealValue};

pub(crate) async fn execute_create(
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
                .ok_or_else(|| EngineError::invalid("Record id must be a string"))?;
            explicit_id = Some(parse_record_id(s, Some(&resource.name))?);
            continue;
        }
        let col = resource.column(name);
        if is_relation && name == "in" {
            let s = val
                .as_str()
                .ok_or_else(|| EngineError::invalid("Edge `in` must be a record id"))?;
            relation_in = Some(parse_record_id(s, col_target_table(col))?);
            continue;
        }
        if is_relation && name == "out" {
            let s = val
                .as_str()
                .ok_or_else(|| EngineError::invalid("Edge `out` must be a record id"))?;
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
        other => Ok(BackendResult::Record(Some(selected_record_to_json(
            other,
            resource,
            &[],
        )?))),
    }
}

pub(crate) async fn execute_update(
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
            other => Ok(BackendResult::Record(Some(selected_record_to_json(
                other,
                resource,
                &[],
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
        other => Ok(BackendResult::Record(Some(selected_record_to_json(
            other,
            resource,
            &[],
        )?))),
    }
}

pub(crate) async fn execute_delete(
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
