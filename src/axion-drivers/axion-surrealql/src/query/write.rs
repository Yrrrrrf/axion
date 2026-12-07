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
    let mut time_fields = Vec::new();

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
        let mut converted = json_to_surreal_for_column(val, col)?;
        if bind_time_as_text(&mut converted) {
            let field = escape_ident(name);
            time_fields.push(format!("{field}: type::time($content.{field})"));
        }
        content.insert(name.clone(), converted);
    }

    let content_expr = if time_fields.is_empty() {
        "$content".to_owned()
    } else {
        format!("object::extend($content, {{{}}})", time_fields.join(", "))
    };
    let sql = if is_relation && let (Some(in_id), Some(out_id)) = (relation_in, relation_out) {
        params.insert("rel_in", SurrealValue::RecordId(in_id));
        params.insert("rel_out", SurrealValue::RecordId(out_id));
        params.insert("content", SurrealValue::Object(content));
        if let Some(id) = explicit_id {
            params.insert("target_id", SurrealValue::RecordId(id));
            format!(
                "RELATE ONLY $rel_in->$target_id->$rel_out CONTENT {content_expr} RETURN AFTER;"
            )
        } else {
            format!(
                "RELATE ONLY $rel_in->{}->$rel_out CONTENT {content_expr} RETURN AFTER;",
                escape_ident(&resource.name)
            )
        }
    } else if let Some(id) = explicit_id {
        params.insert("target_id", SurrealValue::RecordId(id));
        params.insert("content", SurrealValue::Object(content));
        format!("CREATE ONLY $target_id CONTENT {content_expr} RETURN AFTER;")
    } else {
        params.insert("content", SurrealValue::Object(content));
        format!(
            "CREATE ONLY {} CONTENT {content_expr} RETURN AFTER;",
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

    let mut assignments = Vec::with_capacity(operation.values.len());
    for (idx, (name, val)) in operation.values.iter().enumerate() {
        let key = format!("v{idx}");
        let mut converted = json_to_surreal_for_column(val, resource.column(name))?;
        let expr = if bind_time_as_text(&mut converted) {
            format!("type::time(${key})")
        } else {
            format!("${key}")
        };
        params.insert(key, converted);
        assignments.push(format!("{} = {expr}", escape_ident(name)));
    }

    let (sql, result_idx) = match (!assignments.is_empty(), !operation.unset.is_empty()) {
        (true, false) => (
            format!(
                "UPDATE ONLY $target_id SET {} RETURN AFTER;",
                assignments.join(", ")
            ),
            0usize,
        ),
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

// The SDK's CBOR requests transport Time as Duration. Bind the validated time as text and
// cast it in SurrealQL so the schema receives a time on both remote and embedded connections.
fn bind_time_as_text(value: &mut SurrealValue) -> bool {
    if let SurrealValue::Time(time) = value {
        *value = SurrealValue::String(time.to_string());
        true
    } else {
        false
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
