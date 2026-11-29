//! Scalar API Reference UI renderer (`/scalar`).
use super::escape_title;

pub(crate) fn html(name: &str) -> String {
    format!(
        r#"<!DOCTYPE html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>{} - Scalar</title></head>
<body><script id="api-reference" data-url="openapi.json"></script><script src="https://cdn.jsdelivr.net/npm/@scalar/api-reference"></script></body></html>"#,
        escape_title(name)
    )
}
