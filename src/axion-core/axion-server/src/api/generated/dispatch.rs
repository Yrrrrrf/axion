//! Request dispatch using the `matchit` radix router, pre-serialized `Bytes` snapshots, and `O(1)` resource lookup.
use super::{
    Published, cursor, etag,
    router::{Action, docs_action, scalar_key},
    transport::{self, ApiError, Pairs},
};
use crate::api::docs;
use axion_db::{
    contract::{Operation, QuerySpec, RecordRef, ResultSpec},
    engine::{Engine, EngineError, ExecutionContext, HttpResult},
};
use axum::{
    Json,
    body::Body,
    extract::{Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    response::{Html, IntoResponse, Response},
};
use bytes::Bytes;
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tracing::Instrument;

/// How long a readiness probe waits for the database. A pool whose connections are all gone
/// would otherwise hold the probe for its whole acquire timeout.
const PING_TIMEOUT: Duration = Duration::from_secs(2);

async fn database_answers(engine: &Engine) -> bool {
    tokio::time::timeout(PING_TIMEOUT, engine.ping())
        .await
        .unwrap_or(false)
}

/// Whether the database answers, reusing a check younger than `ready_cache_ms`. Probes that
/// arrive while a check runs wait for it rather than starting their own.
async fn ready(state: &Published, engine: &Engine) -> bool {
    let fresh_for = Duration::from_millis(state.options.ready_cache_ms);
    let mut last = state.readiness.lock().await;
    if let Some((at, ready)) = *last
        && at.elapsed() < fresh_for
    {
        return ready;
    }
    let ready = database_answers(engine).await;
    *last = Some((std::time::Instant::now(), ready));
    ready
}

fn json_bytes(body: Bytes) -> Response {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        body,
    )
        .into_response()
}

fn precondition_failed() -> ApiError {
    ApiError::detail(StatusCode::PRECONDITION_FAILED, "Precondition failed")
}

pub(super) async fn dispatch(State(state): State<Arc<Published>>, request: Request) -> Response {
    let mut observer = Observer::default();
    let legacy = transport::decode_path(request.uri().path()).contains(LEGACY);
    let mut response = match handle(&state, request, &mut observer).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    };
    if legacy {
        response
            .headers_mut()
            .insert("deprecation", HeaderValue::from_static("true"));
    }
    observer.finish(&response);
    response
}

/// Before 0.0.6 the query, lookup and record routes were `…/$prism/query` and so on.
const LEGACY: &str = "/$prism/";

/// An old `…/$prism/<route>` path as the current `…/$<route>`; any other path unchanged.
fn current_path(path: std::borrow::Cow<'_, str>) -> std::borrow::Cow<'_, str> {
    for route in ["query", "lookup", "record"] {
        if let Some(base) = path.strip_suffix(&format!("{LEGACY}{route}")) {
            return std::borrow::Cow::Owned(format!("{base}/${route}"));
        }
    }
    path
}

/// Records the matched route's metrics; empty when metrics are off.
#[derive(Default)]
struct Observer {
    #[cfg(feature = "metrics")]
    route: Option<(Arc<super::metrics::RouteStats>, std::time::Instant)>,
}

impl Observer {
    fn finish(&self, response: &Response) {
        #[cfg(feature = "metrics")]
        if let Some((stats, started)) = &self.route {
            stats.record(response.status(), started.elapsed());
        }
        #[cfg(not(feature = "metrics"))]
        let _ = response;
    }
    fn read(&self, result: &HttpResult) {
        #[cfg(feature = "metrics")]
        if let Some((stats, _)) = &self.route {
            stats.record_read(matches!(result, HttpResult::RawJson(_)));
        }
        #[cfg(not(feature = "metrics"))]
        let _ = result;
    }
}

async fn handle(
    state: &Published,
    request: Request,
    observer: &mut Observer,
) -> Result<Response, ApiError> {
    let snapshot = state.snapshot();
    let (parts, body) = request.into_parts();
    let path = current_path(transport::decode_path(parts.uri.path()));

    let Some((route_idx, captures)) =
        snapshot
            .router
            .lookup(&snapshot.routes, &parts.method, &path)
    else {
        if let Some(allowed) = snapshot.router.allowed_method(&snapshot.routes, &path) {
            let mut response = ApiError::method().into_response();
            if let Ok(value) = allowed.as_str().parse() {
                response.headers_mut().insert(header::ALLOW, value);
            }
            return Ok(response);
        }
        return Ok(transport::redirect_or_missing(
            &snapshot.routes,
            &parts,
            &path,
        ));
    };

    let route = &snapshot.routes[route_idx];
    #[cfg(feature = "metrics")]
    if state.options.enable_metrics {
        observer.route = Some((
            snapshot.route_stats[route_idx].clone(),
            std::time::Instant::now(),
        ));
    }
    #[cfg(not(feature = "metrics"))]
    let _ = &observer;
    if !docs_action(&route.action) {
        if let Some(hook) = &state.options.authorize
            && let Err(response) = hook(&parts).await
        {
            return Ok(response);
        }
        if matches!(route.action, Action::Cache | Action::Refresh)
            && let Some(hook) = &state.options.authorize_admin
            && let Err(response) = hook(&parts).await
        {
            return Ok(response);
        }
    }

    let graph = snapshot.engine.graph();
    let response = match &route.action {
        Action::Graph => json_bytes(snapshot.graph_bytes.clone()),
        Action::Schemas => json_bytes(snapshot.schemas_bytes.clone()),
        Action::Metadata(label) => {
            let namespace = captures[0];
            let Some(bytes) = snapshot.metadata_bytes.get(&(namespace.to_owned(), *label)) else {
                return Err(ApiError::detail(StatusCode::NOT_FOUND, "Schema not found"));
            };
            json_bytes(bytes.clone())
        }
        Action::Ping => Json(json!({"result": "pong"})).into_response(),
        Action::Live => Json(json!({"status": "ok"})).into_response(),
        Action::Ready => {
            let ready = ready(state, &snapshot.engine).await;
            let status = if ready { "ok" } else { "error" };
            let code = if ready {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            };
            (
                code,
                Json(json!({
                    "status": status,
                    "db_status": status,
                    "db_error": if ready { None } else { Some("Database unavailable") },
                })),
            )
                .into_response()
        }
        Action::Health => {
            let ready = ready(state, &snapshot.engine).await;
            let status = if ready { "ok" } else { "error" };
            let code = if ready {
                StatusCode::OK
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            };
            (
                code,
                Json(json!({
                    "status": status,
                    "db_status": status,
                    "db_error": if ready { None } else { Some("Database unavailable") },
                    "uptime": transport::uptime(state.started.elapsed())
                })),
            )
                .into_response()
        }
        Action::Cache => Json(json!({
            "revision": snapshot.revision,
            "schemas": graph.namespaces,
            "resources": graph.resources.len(),
            "relationships": graph.relationships.len(),
            "routines": graph.routines.len()
        }))
        .into_response(),
        Action::Refresh => match state.reload().await {
            Ok(revision) => Json(json!({
                "status": "success",
                "message": "Introspection cache cleared and reloaded.",
                "revision": revision
            }))
            .into_response(),
            Err(EngineError::Unsupported(_)) => {
                return Err(ApiError::detail(
                    StatusCode::NOT_IMPLEMENTED,
                    "This adapter requires application restart to refresh",
                ));
            }
            Err(_) => {
                return Err(ApiError::detail(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Schema refresh failed; previous snapshot retained",
                ));
            }
        },
        Action::OpenApi => json_bytes(snapshot.openapi_bytes.clone()),
        Action::Docs => Html(docs::swagger::html(&state.options.title)).into_response(),
        Action::Redoc => Html(docs::redoc::html(&state.options.title)).into_response(),
        Action::Scalar => Html(docs::scalar::html(&state.options.title)).into_response(),
        Action::OAuthRedirect => Html(docs::swagger::OAUTH_REDIRECT).into_response(),
        Action::Studio => Html(docs::studio::HTML).into_response(),
        Action::Metrics => {
            #[cfg(feature = "metrics")]
            let response = (
                [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
                state.metrics.render(snapshot.engine.pool_status()),
            )
                .into_response();
            #[cfg(not(feature = "metrics"))]
            let response = ApiError::not_found().into_response();
            response
        }
        Action::Overloaded(signatures) => {
            return Err(ApiError::value(
                StatusCode::CONFLICT,
                json!({"message": "Select a routine signature", "signatures": signatures}),
            ));
        }
        Action::Routine(i) => {
            let ctx = match &state.options.context_extractor {
                Some(extract) => match extract(&parts).await {
                    Ok(ctx) => ctx,
                    Err(response) => return Ok(response),
                },
                None => ExecutionContext::default(),
            };
            let r = &graph.routines[*i];
            let params = Pairs::parse(&parts.uri)?;
            let value =
                transport::read_body(&parts.headers, body, state.options.max_body_bytes, false)
                    .await?;
            let args = transport::routine_args(r, params, value)?;
            let result = snapshot
                .engine
                .invoke_http_with(r, args, &ctx)
                .await
                .map_err(|error| {
                    if matches!(error, EngineError::InvalidRecord(_)) {
                        ApiError::detail(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Adapter returned an invalid routine result",
                        )
                    } else {
                        error.into()
                    }
                })?;
            Json(result).into_response()
        }
        action => {
            let ctx = match &state.options.context_extractor {
                Some(extract) => match extract(&parts).await {
                    Ok(ctx) => ctx,
                    Err(response) => return Ok(response),
                },
                None => ExecutionContext::default(),
            };
            let (id, kind) = match action {
                Action::Collection(id)
                | Action::ItemRead(id)
                | Action::Query(id)
                | Action::Lookup(id) => (id, "read"),
                Action::Create(id) => (id, "create"),
                Action::Update(id) | Action::MutateRef(id) => (id, "update"),
                Action::Delete(id) | Action::DeleteRef(id) => (id, "delete"),
                _ => unreachable!(),
            };
            let resource = snapshot
                .resource_index
                .get(id)
                .map(|&idx| &graph.resources[idx])
                .ok_or_else(ApiError::not_found)?;
            let mut op = Operation {
                kind: kind.into(),
                resource: id.clone(),
                query: QuerySpec::default(),
                identity: Vec::new(),
                values: Vec::new(),
                unset: Vec::new(),
            };
            let mut single = false;
            // Set when this read is keyset-paginated: (sort, limit).
            let mut page = None;
            match action {
                Action::Collection(_) => {
                    let params = Pairs::parse(&parts.uri)?;
                    if scalar_key(resource)
                        && resource.identity_spec.components.len() > 1
                        && resource
                            .identity_spec
                            .components
                            .iter()
                            .all(|c| params.contains(&c.name))
                    {
                        op.identity = transport::simple_identity(
                            &snapshot.engine,
                            resource,
                            None,
                            &params,
                            false,
                        )?;
                        single = true;
                    }
                    let ignored: Vec<&str> = op.identity.iter().map(|(k, _)| k.as_str()).collect();
                    op.query = transport::collection_query(
                        &params,
                        resource,
                        &graph.capabilities,
                        &state.options,
                        &ignored,
                    )?;
                    // A column named `cursor` keeps its meaning as a filter.
                    if !single
                        && resource.column(cursor::PARAM).is_none()
                        && let Some(token) = params.get(cursor::PARAM)
                    {
                        cursor::apply(&snapshot.engine, resource, &mut op.query, token)?;
                        page = Some((op.query.sort.clone(), op.query.limit));
                    }
                    if single {
                        op.query.limit = 2;
                        op.query.result = ResultSpec {
                            cardinality: "one".into(),
                            field: Vec::new(),
                        };
                    }
                }
                Action::ItemRead(_) | Action::Update(_) | Action::Delete(_) => {
                    let params = Pairs::parse(&parts.uri)?;
                    op.identity = transport::simple_identity(
                        &snapshot.engine,
                        resource,
                        captures.first().copied(),
                        &params,
                        true,
                    )?;
                    single = matches!(action, Action::ItemRead(_));
                    if single {
                        op.query.limit = 2;
                        op.query.result = ResultSpec {
                            cardinality: "one".into(),
                            field: Vec::new(),
                        };
                    }
                    if matches!(action, Action::Update(_)) {
                        let value = transport::read_body(
                            &parts.headers,
                            body,
                            state.options.max_body_bytes,
                            true,
                        )
                        .await?;
                        op.values = transport::record_fields(resource, kind, value)?;
                    }
                }
                Action::Create(_) => {
                    let value = transport::read_body(
                        &parts.headers,
                        body,
                        state.options.max_body_bytes,
                        true,
                    )
                    .await?;
                    op.values = transport::record_fields(resource, kind, value)?;
                }
                Action::Query(_) => {
                    let value = transport::read_body(
                        &parts.headers,
                        body,
                        state.options.max_body_bytes,
                        true,
                    )
                    .await?;
                    op.query = transport::structured_query(value, state.options.max_limit)?;
                }
                Action::Lookup(_) | Action::MutateRef(_) | Action::DeleteRef(_) => {
                    let mut value = transport::read_body(
                        &parts.headers,
                        body,
                        state.options.max_body_bytes,
                        true,
                    )
                    .await?;
                    transport::dict_required(&value)?;
                    if matches!(action, Action::MutateRef(_)) {
                        let (reference, values, unset) = transport::mutation_envelope(value)?;
                        value = reference;
                        op.values = values;
                        op.unset = unset;
                    }
                    let reference: RecordRef =
                        serde_json::from_value(value).map_err(|_| ApiError::invalid())?;
                    if reference.resource != *id {
                        return Err(ApiError::invalid());
                    }
                    op.identity = snapshot.engine.resolve_ref(&reference)?;
                    if matches!(action, Action::Lookup(_)) {
                        op.query.limit = 2;
                        op.query.result = ResultSpec {
                            cardinality: "one".into(),
                            field: Vec::new(),
                        };
                        single = true;
                    }
                }
                _ => unreachable!(),
            }
            let engine = &snapshot.engine;
            let tagging = state.options.enable_etag;
            let if_match = matches!(kind, "update" | "delete")
                .then(|| etag::header_value(&parts.headers, header::IF_MATCH))
                .flatten();
            // Debug level: free unless asked for.
            let span = tracing::debug_span!(
                "axion",
                axion.source = %id.source,
                axion.resource = %id.name,
                axion.op = kind,
                axion.fast_path = tracing::field::Empty,
            );
            let result = async {
                match if_match.as_deref() {
                    Some(candidates) if tagging => engine
                        .execute_http_if_with(op, &ctx, |current| {
                            etag::if_match(candidates, &etag::of_bytes(current))
                        })
                        .await?
                        .map(HttpResult::Json)
                        .ok_or_else(precondition_failed),
                    // Without tags no specific condition can hold, so the write must not run.
                    Some(candidates) if candidates.trim() != "*" => Err(precondition_failed()),
                    _ => Ok(engine.execute_http_raw_with(op, &ctx).await?),
                }
            }
            .instrument(span.clone())
            .await?;
            if kind == "read" {
                span.record("axion.fast_path", matches!(result, HttpResult::RawJson(_)));
                observer.read(&result);
            }
            let tagged_read = single && parts.method == Method::GET;
            let tag = (tagging && (tagged_read || kind == "update"))
                .then(|| etag::of_result(engine, id, &result))
                .flatten();
            if tagged_read
                && let Some(tag) = &tag
                && let Some(candidates) = etag::header_value(&parts.headers, header::IF_NONE_MATCH)
                && etag::if_none_match(&candidates, tag)
            {
                return Ok(etag::not_modified(tag));
            }
            let next = page.and_then(|(sort, limit)| cursor::next(&result, &sort, limit));
            let mut response = match result {
                HttpResult::RawJson(raw) => json_bytes(Bytes::from(raw)),
                HttpResult::Json(result) => {
                    if single && result.is_null() {
                        return Err(ApiError::missing());
                    }
                    match kind {
                        "create" => (StatusCode::CREATED, Json(result)).into_response(),
                        "delete" => StatusCode::NO_CONTENT.into_response(),
                        _ => Json(result).into_response(),
                    }
                }
            };
            if let Some(tag) = &tag {
                etag::attach(&mut response, tag);
            }
            if let Some(next) = next {
                response.headers_mut().insert(cursor::HEADER, next);
            }
            response
        }
    };
    if parts.method == Method::HEAD {
        let (parts, _) = response.into_parts();
        return Ok(Response::from_parts(parts, Body::empty()));
    }
    Ok(response)
}
