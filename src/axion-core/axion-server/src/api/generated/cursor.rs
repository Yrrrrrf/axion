//! Keyset pagination for collection reads: `?cursor=` in, `x-next-cursor` out.
//!
//! The token is opaque to clients: base64url JSON of `[field, descending, value]` for every
//! sort key of the last row returned.

use super::transport::ApiError;
use axion_db::{
    contract::{QuerySpec, Resource, Sort},
    engine::{Engine, HttpResult},
};
use axum::http::HeaderValue;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Map, Value, value::RawValue};

pub(super) const PARAM: &str = "cursor";
pub(super) const HEADER: &str = "x-next-cursor";

/// Switch `query` to keyset order and seek past `token`; an empty token is the first page.
pub(super) fn apply(
    engine: &Engine,
    resource: &Resource,
    query: &mut QuerySpec,
    token: &str,
) -> Result<(), ApiError> {
    if query.offset != 0 {
        return Err(ApiError::invalid());
    }
    query.sort = engine.keyset_sort(resource, std::mem::take(&mut query.sort))?;
    if token.is_empty() {
        return Ok(());
    }
    let keys: Vec<(String, bool, Value)> = URL_SAFE_NO_PAD
        .decode(token)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(ApiError::invalid)?;
    // A cursor is only meaningful for the order it was issued under.
    let same_order = keys.len() == query.sort.len()
        && keys
            .iter()
            .zip(&query.sort)
            .all(|((field, descending, _), sort)| {
                field == &sort.field && *descending == sort.descending
            });
    if !same_order {
        return Err(ApiError::invalid());
    }
    query.after = keys.into_iter().map(|(_, _, value)| value).collect();
    Ok(())
}

/// The token for the page after `result`, or `None` when `result` was not a full page.
pub(super) fn next(result: &HttpResult, sort: &[Sort], limit: u64) -> Option<HeaderValue> {
    let full = |len: usize| u64::try_from(len).is_ok_and(|len| len == limit);
    let parsed: Map<String, Value>;
    let last = match result {
        HttpResult::RawJson(raw) => {
            // Only the last row is parsed; the others are just delimited.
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
    let token = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&keys).ok()?);
    HeaderValue::from_str(&token).ok()
}
