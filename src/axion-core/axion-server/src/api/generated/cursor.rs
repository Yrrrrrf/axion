//! Keyset pagination for HTTP collection reads: `?cursor=` in, `x-next-cursor` out.
//!
//! Delegates token encoding, decoding, and sort validation to [`axion_db::cursor`].

use super::transport::ApiError;
use axion_db::{
    contract::{QuerySpec, Resource, Sort},
    cursor,
    engine::{Engine, HttpResult},
};
use axum::http::HeaderValue;

pub(super) const PARAM: &str = "cursor";
pub(super) const HEADER: &str = "x-next-cursor";

/// Switch `query` to keyset order and seek past `token`; an empty token is the first page.
pub(super) fn apply(
    engine: &Engine,
    resource: &Resource,
    query: &mut QuerySpec,
    token: &str,
) -> Result<(), ApiError> {
    cursor::apply_cursor(engine, resource, query, token).map_err(ApiError::from)
}

/// The token for the page after `result`, or `None` when `result` was not a full page.
pub(super) fn next(result: &HttpResult, sort: &[Sort], limit: u64) -> Option<HeaderValue> {
    let token = cursor::next_cursor(result, sort, limit)?;
    HeaderValue::from_str(&token).ok()
}
