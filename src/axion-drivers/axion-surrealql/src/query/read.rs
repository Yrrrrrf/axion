//! Collection and record reads.

use crate::{
    error::map_surreal_error,
    query::{
        builder::{QueryRunner, alloc_param, escape_ident},
        filter::{append_filters, append_order_by, append_pagination},
    },
    value::{extract_identity_record_id, surreal_record_to_json},
};
use axion_db::{
    contract::{Operation, Resource},
    engine::{BackendResult, EngineError},
};
use surrealdb::types::{Object as SurrealObject, Value as SurrealValue};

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

pub(crate) async fn execute_read(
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
