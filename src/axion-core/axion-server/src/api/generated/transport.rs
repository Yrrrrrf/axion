use super::{GeneratedOptions, Route, cursor};
use axion_db::{
    contract::{
        Capabilities, ErrorCode, ErrorEnvelope, Filter, LogicalType, QuerySpec, Resource, Routine,
        Sort,
    },
    engine::{Engine, EngineError},
    validation::{column_type, normalize_value},
};
use axum::{
    Json,
    body::{Body, to_bytes},
    extract::{OriginalUri, Query},
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header, request::Parts},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};
use std::{cell::OnceCell, collections::BTreeSet, time::Duration};

pub(super) struct ApiError(StatusCode, ErrorCode, Value);
impl ApiError {
    pub fn with_code(status: StatusCode, code: ErrorCode, detail: Value) -> Self {
        Self(status, code, detail)
    }
    pub fn value(status: StatusCode, detail: Value) -> Self {
        Self(status, ErrorCode::from_http_status(status.as_u16()), detail)
    }
    pub fn detail(status: StatusCode, detail: &str) -> Self {
        Self::value(status, json!(detail))
    }
    pub fn invalid() -> Self {
        Self::with_code(
            StatusCode::UNPROCESSABLE_ENTITY,
            ErrorCode::InvalidArgument,
            json!("Invalid fields, identity, or query parameters"),
        )
    }
    pub fn missing() -> Self {
        Self::with_code(
            StatusCode::NOT_FOUND,
            ErrorCode::NotFound,
            json!("Record not found"),
        )
    }
    pub fn not_found() -> Self {
        Self::with_code(StatusCode::NOT_FOUND, ErrorCode::NotFound, json!("Not Found"))
    }
    pub fn method() -> Self {
        Self::with_code(
            StatusCode::METHOD_NOT_ALLOWED,
            ErrorCode::MethodNotAllowed,
            json!("Method Not Allowed"),
        )
    }
    fn validation(errors: Vec<Value>) -> Self {
        Self::with_code(
            StatusCode::UNPROCESSABLE_ENTITY,
            ErrorCode::InvalidArgument,
            Value::Array(errors),
        )
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(ErrorEnvelope::new(self.1, self.2))).into_response()
    }
}
impl From<EngineError> for ApiError {
    fn from(error: EngineError) -> Self {
        let code = error.code();
        match error {
            EngineError::Invalid(_) => Self::invalid(),
            EngineError::Missing => Self::missing(),
            EngineError::Conflict => {
                Self::with_code(StatusCode::CONFLICT, code, json!("Database constraint conflict"))
            }
            EngineError::Transient(_) => Self::with_code(
                StatusCode::SERVICE_UNAVAILABLE,
                code,
                json!("Transient database conflict; please retry"),
            ),
            EngineError::Unsupported(_) => Self::with_code(
                StatusCode::NOT_IMPLEMENTED,
                code,
                json!("Operation unsupported by adapter"),
            ),
            EngineError::InvalidRecord(_) => Self::with_code(
                StatusCode::INTERNAL_SERVER_ERROR,
                code,
                json!("Adapter returned an invalid record"),
            ),
            _ => {
                tracing::warn!("Database operation failed");
                Self::with_code(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    code,
                    json!("Database operation failed"),
                )
            }
        }
    }
}
pub(super) fn decode_path(path: &str) -> std::borrow::Cow<'_, str> {
    if !path.as_bytes().contains(&b'%') {
        return std::borrow::Cow::Borrowed(path);
    }
    fn digit(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let mut src = path.as_bytes().iter().copied();
    let mut dst = Vec::with_capacity(path.len());
    while let Some(b) = src.next() {
        if b == b'%' {
            let mut probe = src.clone();
            if let (Some(a), Some(b)) = (probe.next().and_then(digit), probe.next().and_then(digit))
            {
                dst.push(a << 4 | b);
                src = probe;
                continue;
            }
        }
        dst.push(b);
    }
    std::borrow::Cow::Owned(String::from_utf8_lossy(&dst).into_owned())
}

pub(super) fn redirect_or_missing(routes: &[Route], parts: &Parts, decoded: &str) -> Response {
    if decoded == "/" {
        return ApiError::not_found().into_response();
    }
    let uri = parts
        .extensions
        .get::<OriginalUri>()
        .map_or(&parts.uri, |u| &u.0);
    let suffix = !decoded.ends_with('/');
    let alternate = if suffix {
        format!("{decoded}/")
    } else {
        decoded.trim_end_matches('/').to_owned()
    };
    let pieces: Vec<_> = alternate
        .strip_prefix('/')
        .unwrap_or(&alternate)
        .split('/')
        .collect();
    if !routes.iter().any(|route| route.captures(&pieces).is_some()) {
        return ApiError::not_found().into_response();
    }
    let mut target = uri
        .authority()
        .map(|v| v.as_str())
        .or_else(|| {
            parts
                .headers
                .get(header::HOST)
                .and_then(|v| v.to_str().ok())
        })
        .map(|host| format!("{}://{host}", uri.scheme_str().unwrap_or("http")))
        .unwrap_or_default();
    if suffix {
        target.push_str(uri.path());
        target.push('/');
    } else {
        target.push_str(uri.path().trim_end_matches('/'));
    }
    if let Some(query) = uri.query() {
        target.push('?');
        target.push_str(query);
    }
    let Ok(location) = HeaderValue::from_str(&target) else {
        return ApiError::not_found().into_response();
    };
    (
        StatusCode::TEMPORARY_REDIRECT,
        [(header::LOCATION, location)],
    )
        .into_response()
}
pub(super) fn uptime(elapsed: Duration) -> String {
    let total = elapsed.as_secs();
    let days = total / 86400;
    let mut clock = format!(
        "{}:{:02}:{:02}",
        total / 3600 % 24,
        total / 60 % 60,
        total % 60
    );
    let micros = elapsed.subsec_micros();
    if micros != 0 {
        clock.push_str(&format!(".{micros:06}"));
    }
    if days == 0 {
        clock
    } else if days == 1 {
        format!("1 day, {clock}")
    } else {
        format!("{days} days, {clock}")
    }
}

pub(super) struct Pairs(Vec<(String, String)>);
impl Pairs {
    pub fn parse(uri: &Uri) -> Result<Self, ApiError> {
        Query::<Vec<(String, String)>>::try_from_uri(uri)
            .map(|Query(v)| Self(v))
            .map_err(|_| ApiError::invalid())
    }
    pub(super) fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, v)| v.as_str())
    }
    pub fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }
    fn count(&self, name: &str) -> usize {
        self.0.iter().filter(|(key, _)| key == name).count()
    }
}
fn issue(kind: &str, path: Vec<Value>, message: &str, input: Value, ctx: Option<Value>) -> Value {
    let mut error = json!({"type":kind,"loc":path,"msg":message,"input":input});
    if let Some(ctx) = ctx {
        error["ctx"] = ctx;
    }
    error
}
/// Largest value echoed back as the `input` of a `missing` error. Several fields
/// can be missing from one object, so echoing a large one would multiply it.
const MAX_ECHO_BYTES: usize = 4096;
/// Cap on the errors reported for the parts of a body that the client controls.
const MAX_ERRORS: usize = 100;

/// `value` itself when its JSON is at most [`MAX_ECHO_BYTES`] long, else `null`.
fn echo(value: &Value) -> Value {
    struct Budget(usize);
    impl std::io::Write for Budget {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(buf.len())
                .ok_or(std::io::ErrorKind::FileTooLarge)?;
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    if serde_json::to_writer(Budget(MAX_ECHO_BYTES), value).is_ok() {
        value.clone()
    } else {
        Value::Null
    }
}
fn missing(path: Vec<Value>, input: Value) -> Value {
    issue("missing", path, "Field required", input, None)
}
fn model_error(input: Value) -> ApiError {
    ApiError::validation(vec![issue(
        "model_attributes_type",
        vec![json!("body")],
        "Input should be a valid dictionary or object to extract fields from",
        input,
        None,
    )])
}
pub(super) fn dict_required(value: &Value) -> Result<(), ApiError> {
    if value.is_object() {
        return Ok(());
    }
    Err(ApiError::validation(vec![issue(
        "dict_type",
        vec![json!("body")],
        "Input should be a valid dictionary",
        value.clone(),
        None,
    )]))
}
fn value_issue(ty: &LogicalType, path: Vec<Value>, value: Value) -> Value {
    let (kind, message, ctx) = match ty.kind.as_str() {
        "integer" if value.is_string() => (
            "int_parsing",
            "Input should be a valid integer, unable to parse string as an integer".into(),
            None,
        ),
        "integer" if value.is_number() => (
            "int_from_float",
            "Input should be a valid integer, got a number with a fractional part".into(),
            None,
        ),
        "integer" => ("int_type", "Input should be a valid integer".into(), None),
        "number" if value.is_string() => (
            "float_parsing",
            "Input should be a valid number, unable to parse string as a number".into(),
            None,
        ),
        "number" => ("float_type", "Input should be a valid number".into(), None),
        "decimal" if value.is_number() || value.is_string() => (
            "decimal_parsing",
            "Input should be a valid decimal".into(),
            None,
        ),
        "decimal" => (
            "decimal_type",
            "Decimal input should be an integer, float, string or Decimal object".into(),
            None,
        ),
        "boolean" if value.is_string() || value.is_number() => (
            "bool_parsing",
            "Input should be a valid boolean, unable to interpret input".into(),
            None,
        ),
        "boolean" => ("bool_type", "Input should be a valid boolean".into(), None),
        "string" => {
            let len = value.as_str().map(|s| s.chars().count() as u64);
            if let Some(max) = ty.max_length.filter(|n| len.is_some_and(|l| l > *n)) {
                (
                    "string_too_long",
                    format!(
                        "String should have at most {max} character{}",
                        if max == 1 { "" } else { "s" }
                    ),
                    Some(json!({"max_length":max})),
                )
            } else if let Some(min) = ty.min_length.filter(|n| len.is_some_and(|l| l < *n)) {
                (
                    "string_too_short",
                    format!(
                        "String should have at least {min} character{}",
                        if min == 1 { "" } else { "s" }
                    ),
                    Some(json!({"min_length":min})),
                )
            } else {
                ("string_type", "Input should be a valid string".into(), None)
            }
        }
        "array" | "set" => ("list_type", "Input should be a valid list".into(), None),
        "object" => (
            "dict_type",
            "Input should be a valid dictionary".into(),
            None,
        ),
        _ => (
            "value_error",
            "Value error, Invalid value".into(),
            Some(json!({"error":{}})),
        ),
    };
    issue(kind, path, &message, value, ctx)
}
pub(super) fn simple_identity(
    engine: &Engine,
    resource: &Resource,
    scalar: Option<&str>,
    params: &Pairs,
    signature_errors: bool,
) -> Result<Vec<(String, Value)>, ApiError> {
    let mut pairs = Vec::new();
    let mut errors = Vec::new();
    for field in &resource.identity_spec.components {
        let location = if scalar.is_some() { "path" } else { "query" };
        let name = if scalar.is_some() {
            super::key_path_name(resource)
        } else {
            &field.name
        };
        let path = vec![json!(location), json!(name)];
        let Some(raw) = scalar.or_else(|| params.get(&field.name)) else {
            if !signature_errors {
                return Err(ApiError::invalid());
            }
            errors.push(missing(path, Value::Null));
            continue;
        };
        let value = json!(raw);
        if normalize_value(&field.r#type, value.clone(), false).is_err() {
            if !signature_errors {
                return Err(ApiError::invalid());
            }
            errors.push(value_issue(&field.r#type, path, value.clone()));
        }
        pairs.push((field.name.clone(), value));
    }
    if !errors.is_empty() {
        return Err(ApiError::validation(errors));
    }
    if scalar.is_none()
        && resource
            .identity_spec
            .components
            .iter()
            .any(|c| params.count(&c.name) != 1)
    {
        return Err(ApiError::invalid());
    }
    engine.parse_identity(resource, pairs).map_err(Into::into)
}
fn parse_int(raw: &str) -> Option<u64> {
    let raw = raw.trim().strip_prefix('+').unwrap_or(raw.trim());
    if raw.starts_with('_') || raw.ends_with('_') || raw.contains("__") {
        return None;
    }
    if !raw.bytes().all(|b| b.is_ascii_digit() || b == b'_') {
        return None;
    }
    raw.replace('_', "").parse().ok()
}
pub(super) fn collection_query(
    params: &Pairs,
    resource: &Resource,
    capabilities: &Capabilities,
    options: &GeneratedOptions,
    ignored: &[&str],
) -> Result<QuerySpec, ApiError> {
    let mut q = QuerySpec {
        limit: options.default_limit,
        ..Default::default()
    };
    let mut controls = BTreeSet::new();
    let mut direction = params.get("order_dir").unwrap_or("asc");
    if !matches!(direction, "asc" | "desc") {
        return Err(ApiError::invalid());
    }
    for (key, raw) in &params.0 {
        if key == "order_dir" {
            if params.count(key) != 1 {
                return Err(ApiError::invalid());
            }
            continue;
        }
        if key == cursor::PARAM
            && resource.column(key).is_none()
            && !capabilities.keyset_types.is_empty()
        {
            if params.count(key) != 1 {
                return Err(ApiError::invalid());
            }
            continue;
        }
        if ignored.contains(&key.as_str()) {
            continue;
        }
        if matches!(key.as_str(), "limit" | "offset" | "sort" | "order_by") {
            if !controls.insert(key) {
                return Err(ApiError::invalid());
            }
            if key == "limit" || key == "offset" {
                let value = parse_int(raw).ok_or_else(ApiError::invalid)?;
                if key == "limit" {
                    if !(1..=options.max_limit).contains(&value) {
                        return Err(ApiError::invalid());
                    }
                    q.limit = value;
                } else {
                    q.offset = value;
                }
            } else {
                if !capabilities.sorting {
                    return Err(ApiError::invalid());
                }
                for token in raw.split(',') {
                    let name = token.trim_start_matches(['+', '-']);
                    let mut descending =
                        token.starts_with('-') || key == "order_by" && direction == "desc";
                    let name = if let Some((n, explicit)) = name.rsplit_once(':') {
                        direction = explicit;
                        if !matches!(direction, "asc" | "desc") {
                            return Err(ApiError::invalid());
                        }
                        descending = direction == "desc";
                        n
                    } else {
                        name
                    };
                    if resource.column(name).is_none() {
                        return Err(ApiError::invalid());
                    }
                    q.sort.push(Sort {
                        field: name.into(),
                        descending,
                    });
                }
            }
            continue;
        }
        let (field, op) = if resource.column(key).is_some() {
            (key.as_str(), "eq")
        } else if let Some((name, op)) = key
            .strip_suffix(']')
            .and_then(|k| k.rsplit_once('['))
            .filter(|(n, o)| {
                !n.is_empty() && !o.is_empty() && o.bytes().all(|b| b.is_ascii_lowercase())
            })
        {
            (name, op)
        } else {
            key.rsplit_once("__").unwrap_or((key, "eq"))
        };
        let c = resource.column(field).ok_or_else(ApiError::invalid)?;
        if !capabilities
            .filter_operators
            .iter()
            .any(|allowed| allowed == op)
        {
            return Err(ApiError::invalid());
        }
        let value = match op {
            "isnull" => match raw.to_ascii_lowercase().as_str() {
                "true" | "1" => json!(true),
                "false" | "0" => json!(false),
                _ => return Err(ApiError::invalid()),
            },
            "like" | "ilike" if !matches!(c.logical_type.kind.as_str(), "string" | "enum") => {
                return Err(ApiError::invalid());
            }
            "in" | "notin" => Value::Array(raw.split(',').map(|s| json!(s.trim())).collect()),
            "like" | "ilike" => json!(raw),
            _ if matches!(c.logical_type.kind.as_str(), "array" | "json" | "object") => {
                serde_json::from_str(raw).map_err(|_| ApiError::invalid())?
            }
            _ => json!(raw),
        };
        q.filters.push(Filter {
            field: field.into(),
            operator: op.into(),
            value,
        });
    }
    Ok(q)
}
pub(super) async fn read_body(
    headers: &HeaderMap,
    body: Body,
    maximum: usize,
    required: bool,
) -> Result<Value, ApiError> {
    let bytes = to_bytes(body, maximum)
        .await
        .map_err(|_| ApiError::detail(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large"))?;
    // FastAPI normally requires content type on raw bodies, and accepts vendor +json.
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|value| {
            let mime = value
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            mime.strip_prefix("application/")
                .is_some_and(|t| t == "json" || t.ends_with("+json"))
        });
    let value = if bytes.is_empty() {
        Value::Null
    } else if is_json {
        serde_json::from_slice::<Value>(&bytes).map_err(|error| {
            let line_offset = bytes
                .split(|&b| b == b'\n')
                .take(error.line().saturating_sub(1))
                .map(|line| line.len() + 1)
                .sum::<usize>();
            let byte_index = line_offset
                + if error.is_eof() {
                    error.column()
                } else {
                    error.column().saturating_sub(1)
                };
            let index = String::from_utf8_lossy(&bytes[..byte_index.min(bytes.len())])
                .chars()
                .count();
            let detail = if bytes.starts_with(b"{")
                && error.is_eof()
                && bytes.iter().all(|b| b.is_ascii_whitespace() || *b == b'{')
            {
                "Expecting property name enclosed in double quotes"
            } else if error.is_eof() {
                "Expecting value"
            } else {
                "Invalid JSON"
            };
            ApiError::validation(vec![issue(
                "json_invalid",
                vec![json!("body"), json!(index)],
                "JSON decode error",
                json!({}),
                Some(json!({"error":detail})),
            )])
        })?
    } else {
        json!(String::from_utf8_lossy(&bytes))
    };
    if value.is_null() && required {
        return Err(ApiError::validation(vec![missing(
            vec![json!("body")],
            Value::Null,
        )]));
    }
    Ok(value)
}

fn explicit_null(name: &str, body: Value) -> ApiError {
    body_value_error(&format!("{name} cannot be null"), body)
}

/// A `value_error` about the whole request body: "Value error, {message}".
fn body_value_error(message: &str, input: Value) -> ApiError {
    ApiError::validation(vec![issue(
        "value_error",
        vec![json!("body")],
        &format!("Value error, {message}"),
        input,
        Some(json!({"error":{}})),
    )])
}
fn extra_issue(name: &str, value: &Value) -> Value {
    issue(
        "extra_forbidden",
        vec![json!("body"), json!(name)],
        "Extra inputs are not permitted",
        value.clone(),
        None,
    )
}

pub(super) fn record_fields(
    resource: &Resource,
    purpose: &str,
    body: Value,
) -> Result<Vec<(String, Value)>, ApiError> {
    let Some(values) = body.as_object() else {
        return Err(model_error(body));
    };
    let mut allowed = BTreeSet::new();
    let mut errors = Vec::new();
    // Built only if a field is missing, so valid requests never pay for it.
    let echoed = OnceCell::new();
    for column in &resource.columns {
        if !(if purpose == "create" {
            column.create_allowed()
        } else {
            column.update_allowed() && !resource.is_identity(&column.name)
        }) {
            continue;
        }
        allowed.insert(&column.name);
        let required = purpose == "create" && column.required_on_create();
        let path = vec![json!("body"), json!(column.name)];
        match values.get(&column.name) {
            None if required => {
                errors.push(missing(path, echoed.get_or_init(|| echo(&body)).clone()))
            }
            Some(value) if value.is_null() && !column.is_nullable => {
                return Err(explicit_null(&column.name, body.clone()));
            }
            Some(value) => {
                let ty = column_type(column);
                if normalize_value(
                    &ty,
                    value.clone(),
                    resource.identity_spec.strategy == "native"
                        && resource.is_identity(&column.name),
                )
                .is_err()
                {
                    errors.push(value_issue(&ty, path, value.clone()));
                }
            }
            _ => (),
        }
    }
    for (name, value) in values {
        if errors.len() >= MAX_ERRORS {
            break;
        }
        if !allowed.contains(name) {
            errors.push(extra_issue(name, value));
        }
    }
    if !errors.is_empty() {
        return Err(ApiError::validation(errors));
    }
    let Value::Object(values) = body else {
        unreachable!()
    };
    Ok(values.into_iter().collect())
}
pub(super) fn routine_args(
    routine: &Routine,
    query: Pairs,
    body: Value,
) -> Result<Value, ApiError> {
    let parameters: Vec<_> = routine
        .parameters
        .iter()
        .filter(|p| matches!(p.mode.as_str(), "IN" | "INOUT" | "VARIADIC"))
        .collect();
    let mut args = Map::new();
    if !body.is_null() {
        let Some(values) = body.as_object() else {
            return Err(model_error(body));
        };
        let mut errors = Vec::new();
        // Built only if a field is missing, so valid requests never pay for it.
        let echoed = OnceCell::new();
        for p in &parameters {
            let path = vec![json!("body"), json!(p.name)];
            match values.get(&p.name) {
                None if !p.has_default => {
                    errors.push(missing(path, echoed.get_or_init(|| echo(&body)).clone()))
                }
                Some(value) if value.is_null() && !p.logical_type.nullable => {
                    return Err(explicit_null(&p.name, body.clone()));
                }
                Some(value) if normalize_value(&p.logical_type, value.clone(), false).is_err() => {
                    errors.push(value_issue(&p.logical_type, path, value.clone()))
                }
                _ => (),
            }
        }
        for (name, value) in values {
            if errors.len() >= MAX_ERRORS {
                break;
            }
            if !parameters.iter().any(|p| p.name == *name) {
                errors.push(extra_issue(name, value));
            }
        }
        if !errors.is_empty() {
            return Err(ApiError::validation(errors));
        }
        args.extend(values.clone());
    }
    for (name, raw) in query.0 {
        let param = parameters
            .iter()
            .find(|p| p.name == name)
            .ok_or_else(ApiError::invalid)?;
        let value = if matches!(
            param.logical_type.kind.as_str(),
            "array" | "json" | "object"
        ) {
            serde_json::from_str(&raw).map_err(|_| ApiError::invalid())?
        } else {
            json!(raw)
        };
        if args.insert(name, value).is_some() {
            return Err(ApiError::invalid());
        }
    }
    Ok(Value::Object(args))
}
pub(super) type MutationEnvelope = (Value, Vec<(String, Value)>, Vec<String>);

pub(super) fn mutation_envelope(value: Value) -> Result<MutationEnvelope, ApiError> {
    dict_required(&value)?;
    let Value::Object(mut object) = value else {
        unreachable!()
    };
    let reference = object.remove("ref").ok_or_else(ApiError::invalid)?;
    let values = match object.remove("values") {
        None => Vec::new(),
        Some(Value::Object(values)) => values.into_iter().collect(),
        _ => return Err(ApiError::invalid()),
    };
    let unset = match object.remove("unset") {
        None => Vec::new(),
        Some(Value::Array(values)) => values
            .into_iter()
            .map(|value| {
                if let Value::String(s) = value {
                    Ok(s)
                } else {
                    Err(ApiError::invalid())
                }
            })
            .collect::<Result<_, _>>()?,
        _ => return Err(ApiError::invalid()),
    };
    if !object.is_empty() {
        return Err(ApiError::invalid());
    }
    Ok((reference, values, unset))
}
fn coerce_query(value: &mut Value) {
    let Some(map) = value.as_object_mut() else {
        return;
    };
    for name in ["limit", "offset"] {
        if let Some(value) = map.get_mut(name) {
            if let Some(raw) = value.as_str().and_then(parse_int) {
                *value = json!(raw);
            } else if let Some(raw) = value.as_bool() {
                *value = json!(u8::from(raw));
            } else if let Some(raw) = value
                .as_f64()
                .filter(|v| v.fract() == 0.0 && *v >= 0.0 && *v < u64::MAX as f64)
                && value.as_u64().is_none()
            {
                *value = json!(raw as u64);
            }
        }
    }
    if let Some(Value::Array(items)) = map.get_mut("expand") {
        for item in items {
            if let Some(query) = item.get_mut("query") {
                coerce_query(query);
            }
        }
    }
}
pub(super) fn structured_query(mut value: Value, max_limit: u64) -> Result<QuerySpec, ApiError> {
    if !value.is_object() {
        return Err(model_error(value));
    }
    let original = value.clone();
    coerce_query(&mut value);
    if value["limit"].as_i64().is_some_and(|n| n < 1)
        || value["limit"].as_u64().is_some_and(|n| n > max_limit)
        || value["offset"].as_i64().is_some_and(|n| n < 0)
    {
        return Err(body_value_error("Invalid pagination", original));
    }
    let mut errors = Vec::new();
    for (name, fields) in [
        ("filters", &["field", "operator", "value"][..]),
        ("sort", &["field"][..]),
        ("expand", &["alias", "relationship"][..]),
    ] {
        if let Some(items) = value[name].as_array() {
            for (i, item) in items.iter().enumerate() {
                if errors.len() >= MAX_ERRORS {
                    break;
                }
                for field in fields {
                    if item.is_object() && item.get(*field).is_none() {
                        errors.push(missing(
                            vec![json!("body"), json!(name), json!(i), json!(field)],
                            echo(item),
                        ));
                    }
                }
            }
        }
    }
    if !errors.is_empty() {
        return Err(ApiError::validation(errors));
    }
    serde_json::from_value(value).map_err(|_| body_value_error("Invalid query", original))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_keeps_small_values_and_drops_large_ones() {
        let small = json!({"name": "a"});
        assert_eq!(echo(&small), small);
        assert_eq!(
            echo(&json!({"blob": "x".repeat(MAX_ECHO_BYTES)})),
            Value::Null
        );
    }

    #[test]
    fn client_sized_error_lists_are_capped() {
        let filters = vec![json!({}); 10 * MAX_ERRORS];
        let error = structured_query(json!({ "filters": filters }), 1000).unwrap_err();
        // One item can add one error per required field after the cap is checked.
        assert_eq!(error.1, ErrorCode::InvalidArgument);
        assert!(error.2.as_array().unwrap().len() < MAX_ERRORS + 3);
    }
}
