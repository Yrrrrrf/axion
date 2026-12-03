//! Entity tags for single records: `If-None-Match` on reads, `If-Match` on writes.
//!
//! A tag hashes the engine's canonical form of a record, not the response bytes, so it does not
//! depend on which read path or driver produced the representation.

use axion_db::{
    contract::ResourceId,
    engine::{Engine, HttpResult},
};
use axum::{
    body::Body,
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fmt::Write;

pub(super) fn of_bytes(canonical: &[u8]) -> String {
    let digest = Sha256::digest(canonical);
    let mut tag = String::with_capacity(34);
    tag.push('"');
    for byte in &digest[..16] {
        let _ = write!(tag, "{byte:02x}");
    }
    tag.push('"');
    tag
}

/// The tag of a one-record result; `None` when it holds no taggable record.
pub(super) fn of_result(engine: &Engine, id: &ResourceId, result: &HttpResult) -> Option<String> {
    let record = match result {
        HttpResult::RawJson(raw) => serde_json::from_str(raw).ok()?,
        HttpResult::Json(value) => value.clone(),
    };
    let Value::Object(_) = record else {
        return None;
    };
    engine
        .canonical_record(id, record)
        .ok()
        .map(|bytes| of_bytes(&bytes))
}

/// The comma-separated candidates of a conditional header, if the request carries it.
pub(super) fn header_value(headers: &HeaderMap, name: HeaderName) -> Option<String> {
    let values: Vec<_> = headers
        .get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    (!values.is_empty()).then(|| values.join(","))
}

/// `If-Match` comparison: strong, so a weak candidate never matches.
pub(super) fn if_match(candidates: &str, tag: &str) -> bool {
    candidates
        .split(',')
        .map(str::trim)
        .any(|c| c == "*" || c == tag)
}

/// `If-None-Match` comparison: weak.
pub(super) fn if_none_match(candidates: &str, tag: &str) -> bool {
    candidates
        .split(',')
        .map(|c| c.trim().trim_start_matches("W/"))
        .any(|c| c == "*" || c == tag)
}

/// Attach `tag`, telling caches they must revalidate and must not share the record.
pub(super) fn attach(response: &mut Response, tag: &str) {
    if let Ok(value) = HeaderValue::from_str(tag) {
        let headers = response.headers_mut();
        headers.insert(header::ETAG, value);
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-cache"),
        );
    }
}

pub(super) fn not_modified(tag: &str) -> Response {
    let mut response = (StatusCode::NOT_MODIFIED, Body::empty()).into_response();
    attach(&mut response, tag);
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comparison_follows_strong_and_weak_rules() {
        let tag = of_bytes(b"{}");
        assert!(if_match(&format!("\"x\", {tag}"), &tag));
        assert!(if_match("*", &tag));
        assert!(!if_match(&format!("W/{tag}"), &tag));
        assert!(if_none_match(&format!("W/{tag}"), &tag));
        assert!(!if_none_match("\"x\"", &tag));
    }
}
