//! Request dispatch using the `matchit` radix router, pre-serialized `Bytes` snapshots, and `O(1)` resource lookup.
use super::{
    Published,
    router::{Action, docs_action, scalar_key},
    transport::{self, ApiError, Pairs},
};
use crate::api::docs;
use axion_db::{
    contract::{Operation, QuerySpec, RecordRef, ResultSpec},
    engine::{EngineError, ExecutionContext, HttpResult},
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
use std::sync::Arc;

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

pub(super) async fn dispatch(State(state): State<Arc<Published>>, request: Request) -> Response {
    match handle(&state, request).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    }
}

async fn handle(state: &Published, request: Request) -> Result<Response, ApiError> {
    let snapshot = state.snapshot();
    let (parts, body) = request.into_parts();
    let path = transport::decode_path(parts.uri.path());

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
            let ready = snapshot.engine.ping().await;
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
            let ready = snapshot.engine.ping().await;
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
            match snapshot.engine.execute_http_raw_with(op, &ctx).await? {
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
            }
        }
    };
    if parts.method == Method::HEAD {
        let (parts, _) = response.into_parts();
        return Ok(Response::from_parts(parts, Body::empty()));
    }
    Ok(response)
}
