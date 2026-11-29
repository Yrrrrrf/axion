//! ReDoc UI renderer (`/redoc`).
use super::escape_title;

pub(crate) fn html(name: &str) -> String {
    format!(
        r#"<!DOCTYPE html><html><head><meta charset="utf-8"><title>{} - ReDoc</title></head>
<body><redoc spec-url="openapi.json"></redoc><script src="https://cdn.jsdelivr.net/npm/redoc@next/bundles/redoc.standalone.js"></script></body></html>"#,
        escape_title(name)
    )
}
