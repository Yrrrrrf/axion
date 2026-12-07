//! Thin gRPC wrapper around [`axion_db::cursor`] for list-query parsing and keyset pagination.

use crate::error::{status_from_code, status_from_error};
use axion_db::{
    contract::{Capabilities, ErrorCode, QuerySpec, Resource, Sort},
    cursor::{
        apply_cursor, next_cursor as encode_next_cursor,
        next_cursor_from_value as encode_next_cursor_from_value, parse_filter_entry,
        parse_sort_tokens,
    },
    engine::{Engine, HttpResult},
};
use serde_json::Value;
use std::collections::HashMap;
use tonic::Status;

pub(crate) fn build_list_query(
    engine: &Engine,
    resource: &Resource,
    capabilities: &Capabilities,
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
        query.sort = parse_sort_tokens(resource, capabilities, sort_raw, false)
            .map_err(status_from_error)?;
    }

    let mut sorted_filters: Vec<(&String, &String)> = filters.iter().collect();
    sorted_filters.sort_by_key(|(k, _)| *k);
    for (raw_key, raw_val) in sorted_filters {
        let filter = parse_filter_entry(resource, capabilities, raw_key, raw_val)
            .map_err(status_from_error)?;
        query.filters.push(filter);
    }

    if let Some(token) = cursor {
        apply_cursor(engine, resource, &mut query, token).map_err(status_from_error)?;
    }

    Ok(query)
}

pub(crate) fn next_cursor(result: &HttpResult, sort: &[Sort], limit: u64) -> Option<String> {
    encode_next_cursor(result, sort, limit)
}

pub(crate) fn next_cursor_from_value(value: &Value, sort: &[Sort], limit: u64) -> Option<String> {
    encode_next_cursor_from_value(value, sort, limit)
}
