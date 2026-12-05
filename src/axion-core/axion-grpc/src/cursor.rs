//! Keyset cursor pagination and collection query parameter parsing for gRPC list RPCs.

use crate::error::{status_from_code, status_from_error};
use axion_db::{
    contract::{ErrorCode, Filter, QuerySpec, Resource, Sort},
    engine::{Engine, HttpResult},
    validation::{column_type, normalize_value},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Map, Value, value::RawValue};
use std::collections::HashMap;
use tonic::Status;

pub(crate) fn build_list_query(
    engine: &Engine,
    resource: &Resource,
    limit: Option<u64>,
    offset: Option<u64>,
    sort: Option<&str>,
    filters: &HashMap<String, String>,
    cursor: Option<&str>,
    default_limit: u64,
    max_limit: u64,
) -> Result<QuerySpec, Status> {
    let resolved_limit = limit.unwrap_or(default_limit);
    if resolved_limit == 0 || resolved_limit > max_limit {
        return Err(status_from_code(
            ErrorCode::InvalidArgument,
            format!("limit must be between 1 and {max_limit}"),
        ));
    }

    let mut query = QuerySpec {
        limit: resolved_limit,
        offset: offset.unwrap_or(0),
        ..Default::default()
    };

    if let Some(sort_raw) = sort.filter(|s| !s.trim().is_empty()) {
        for part in sort_raw.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let (descending, field) = match part.strip_prefix('-') {
                Some(f) => (true, f.trim()),
                None => (false, part),
            };
            if !resource.columns.iter().any(|c| c.name == field) {
                return Err(status_from_code(
                    ErrorCode::InvalidArgument,
                    format!("Unknown sort field `{field}`"),
                ));
            }
            query.sort.push(Sort {
                field: field.to_owned(),
                descending,
            });
        }
    }

    let mut sorted_filters: Vec<(&String, &String)> = filters.iter().collect();
    sorted_filters.sort_by_key(|(k, _)| *k);
    for (raw_key, raw_val) in sorted_filters {
        let (field_name, operator) = raw_key
            .rsplit_once("__")
            .unwrap_or((raw_key.as_str(), "eq"));
        let col = resource
            .columns
            .iter()
            .find(|c| c.name == field_name)
            .ok_or_else(|| {
                status_from_code(
                    ErrorCode::InvalidArgument,
                    format!("Unknown filter field `{field_name}`"),
                )
            })?;
        let ty = column_type(col);
        let value = parse_filter_value(&ty, operator, raw_val)?;
        query.filters.push(Filter {
            field: field_name.to_owned(),
            operator: operator.to_owned(),
            value,
        });
    }

    if let Some(token) = cursor {
        apply_cursor(engine, resource, &mut query, token)?;
    }

    Ok(query)
}

fn parse_filter_value(
    ty: &axion_db::contract::LogicalType,
    operator: &str,
    raw: &str,
) -> Result<Value, Status> {
    if matches!(operator, "in" | "nin") {
        let mut items = Vec::new();
        for item in raw.split(',') {
            items.push(coerce_scalar(ty, item.trim())?);
        }
        return Ok(Value::Array(items));
    }
    if operator == "isnull" {
        return match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => Ok(Value::Bool(true)),
            "false" | "0" => Ok(Value::Bool(false)),
            _ => Err(status_from_code(
                ErrorCode::InvalidArgument,
                "isnull filter expects boolean",
            )),
        };
    }
    coerce_scalar(ty, raw)
}

fn coerce_scalar(ty: &axion_db::contract::LogicalType, raw: &str) -> Result<Value, Status> {
    let candidate = match ty.kind.as_str() {
        "integer" => raw
            .parse::<i64>()
            .map(Value::from)
            .map_err(|_| status_from_code(ErrorCode::InvalidArgument, "Invalid integer filter"))?,
        "number" => raw
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map(Value::Number)
            .ok_or_else(|| status_from_code(ErrorCode::InvalidArgument, "Invalid number filter"))?,
        "boolean" => match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => Value::Bool(true),
            "false" | "0" => Value::Bool(false),
            _ => {
                return Err(status_from_code(
                    ErrorCode::InvalidArgument,
                    "Invalid boolean filter",
                ));
            }
        },
        _ => Value::String(raw.to_owned()),
    };
    normalize_value(ty, candidate, true).map_err(status_from_error)
}

pub(crate) fn apply_cursor(
    engine: &Engine,
    resource: &Resource,
    query: &mut QuerySpec,
    token: &str,
) -> Result<(), Status> {
    if query.offset != 0 {
        return Err(status_from_code(
            ErrorCode::InvalidArgument,
            "cursor cannot be combined with non-zero offset",
        ));
    }
    query.sort = engine
        .keyset_sort(resource, std::mem::take(&mut query.sort))
        .map_err(status_from_error)?;
    if token.is_empty() {
        return Ok(());
    }
    let keys: Vec<(String, bool, Value)> = URL_SAFE_NO_PAD
        .decode(token)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(|| status_from_code(ErrorCode::InvalidArgument, "Invalid cursor token"))?;
    let same_order = keys.len() == query.sort.len()
        && keys
            .iter()
            .zip(&query.sort)
            .all(|((field, descending, _), sort)| {
                field == &sort.field && *descending == sort.descending
            });
    if !same_order {
        return Err(status_from_code(
            ErrorCode::InvalidArgument,
            "Cursor does not match sort order",
        ));
    }
    query.after = keys.into_iter().map(|(_, _, value)| value).collect();
    Ok(())
}

pub(crate) fn next_cursor(result: &HttpResult, sort: &[Sort], limit: u64) -> Option<String> {
    if sort.is_empty() {
        return None;
    }
    let full = |len: usize| u64::try_from(len).is_ok_and(|len| len == limit);
    let parsed: Map<String, Value>;
    let last = match result {
        HttpResult::RawJson(raw) => {
            let rows: Vec<&RawValue> = serde_json::from_str(raw).ok()?;
            let last = rows.last().filter(|_| full(rows.len()))?;
            parsed = serde_json::from_str(last.get()).ok()?;
            &parsed
        }
        HttpResult::Json(Value::Array(rows)) => {
            rows.last().filter(|_| full(rows.len()))?.as_object()?
        }
        HttpResult::Json(_) => return None,
    };
    let keys = sort
        .iter()
        .map(|key| {
            let value = last.get(&key.field).filter(|v| !v.is_null())?;
            Some((&key.field, key.descending, value))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&keys).ok()?))
}
