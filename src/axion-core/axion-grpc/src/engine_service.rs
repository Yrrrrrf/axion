//! Layer 1 dynamic gRPC contract (`axion.v1.EngineService`) + Rust client.
//!
//! Exposes `GetGraph`, `ReloadCache`, `List`, `StreamList`, `Get`, `Create`, `Update`, `Delete`,
//! dynamic `Query` (including nested `expand` graph traversals and sparse `projection`), and
//! `Invoke` (PostgreSQL functions/procedures and SurrealDB `fn::*` routines).

use crate::{
    cursor::{build_list_query, next_cursor},
    error::{status_from_code, status_from_error},
    health::unimplemented_response,
    server::{GrpcGeneration, GrpcState},
};
use axion_db::{
    contract::{ErrorCode, Operation, QuerySpec, RecordRef, Resource, ResourceId, ResultSpec},
    engine::{Engine, EngineError, ExecutionContext, HttpResult},
};
use bytes::Bytes;
use futures::Stream;
use http::{Request, Response};
use serde_json::Value;
use std::{
    collections::HashMap,
    convert::Infallible,
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tonic::{
    Status,
    body::Body,
    metadata::MetadataMap,
    server::{Grpc, NamedService, ServerStreamingService, UnaryService},
};
use tonic_prost::ProstCodec;
use tower::Service;

// --- Protobuf message definitions (`axion.v1`) -------------------------------

#[derive(Clone, PartialEq, prost::Message)]
pub struct GetGraphRequest {}

#[derive(Clone, PartialEq, prost::Message)]
pub struct GetGraphResponse {
    #[prost(string, tag = "1")]
    pub revision: String,
    #[prost(bytes = "bytes", tag = "2")]
    pub graph_json: Bytes,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ReloadCacheRequest {}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ReloadCacheResponse {
    #[prost(string, tag = "1")]
    pub revision: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ListRequest {
    #[prost(string, tag = "1")]
    pub namespace: String,
    #[prost(string, tag = "2")]
    pub resource: String,
    #[prost(uint64, optional, tag = "3")]
    pub limit: Option<u64>,
    #[prost(uint64, optional, tag = "4")]
    pub offset: Option<u64>,
    #[prost(string, optional, tag = "5")]
    pub sort: Option<String>,
    #[prost(map = "string, string", tag = "6")]
    pub filters: HashMap<String, String>,
    #[prost(string, optional, tag = "7")]
    pub cursor: Option<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ListResponse {
    #[prost(bytes = "bytes", tag = "1")]
    pub rows_json: Bytes,
    #[prost(string, optional, tag = "2")]
    pub next_cursor: Option<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct RecordChunk {
    #[prost(bytes = "bytes", tag = "1")]
    pub record_json: Bytes,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct GetRequest {
    #[prost(string, tag = "1")]
    pub namespace: String,
    #[prost(string, tag = "2")]
    pub resource: String,
    #[prost(bytes = "bytes", tag = "3")]
    pub identity_json: Bytes,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct CreateRequest {
    #[prost(string, tag = "1")]
    pub namespace: String,
    #[prost(string, tag = "2")]
    pub resource: String,
    #[prost(bytes = "bytes", tag = "3")]
    pub values_json: Bytes,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct UpdateRequest {
    #[prost(string, tag = "1")]
    pub namespace: String,
    #[prost(string, tag = "2")]
    pub resource: String,
    #[prost(bytes = "bytes", tag = "3")]
    pub identity_json: Bytes,
    #[prost(bytes = "bytes", tag = "4")]
    pub values_json: Bytes,
    #[prost(string, repeated, tag = "5")]
    pub unset: Vec<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct DeleteRequest {
    #[prost(string, tag = "1")]
    pub namespace: String,
    #[prost(string, tag = "2")]
    pub resource: String,
    #[prost(bytes = "bytes", tag = "3")]
    pub identity_json: Bytes,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct RecordResponse {
    #[prost(bytes = "bytes", tag = "1")]
    pub record_json: Bytes,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct DeleteResponse {
    #[prost(uint64, tag = "1")]
    pub deleted: u64,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct QueryRequest {
    #[prost(string, tag = "1")]
    pub namespace: String,
    #[prost(string, tag = "2")]
    pub resource: String,
    #[prost(bytes = "bytes", tag = "3")]
    pub query_spec_json: Bytes,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct QueryResponse {
    #[prost(bytes = "bytes", tag = "1")]
    pub result_json: Bytes,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct InvokeRequest {
    #[prost(string, tag = "1")]
    pub namespace: String,
    #[prost(string, tag = "2")]
    pub routine: String,
    #[prost(string, optional, tag = "3")]
    pub object_type: Option<String>,
    #[prost(string, optional, tag = "4")]
    pub signature_id: Option<String>,
    #[prost(bytes = "bytes", tag = "5")]
    pub arguments_json: Bytes,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct InvokeResponse {
    #[prost(bytes = "bytes", tag = "1")]
    pub result_json: Bytes,
}

// --- Server implementation ---------------------------------------------------

#[derive(Clone)]
pub(crate) struct EngineServiceServer {
    pub state: Arc<GrpcState>,
}

impl NamedService for EngineServiceServer {
    const NAME: &'static str = "axion.v1.EngineService";
}

macro_rules! unary_fn {
    ($state:expr, $req:expr, $in_ty:ty, $out_ty:ty, $handler:ident) => {{
        let mut grpc = Grpc::new(ProstCodec::<$out_ty, $in_ty>::default())
            .max_decoding_message_size($state.options.max_message_bytes)
            .max_encoding_message_size($state.options.max_message_bytes);
        let svc = UnaryFn($state, $handler, std::marker::PhantomData);
        Ok(grpc.unary(svc, $req).await)
    }};
}

struct UnaryFn<Req, Resp, F>(Arc<GrpcState>, F, std::marker::PhantomData<fn(Req) -> Resp>)
where
    F: Fn(Arc<GrpcState>, tonic::Request<Req>) -> Pin<Box<dyn Future<Output = Result<tonic::Response<Resp>, Status>> + Send>>
        + Send
        + Sync
        + 'static;

impl<Req, Resp, F> UnaryService<Req> for UnaryFn<Req, Resp, F>
where
    Req: Send + 'static,
    Resp: Send + 'static,
    F: Fn(Arc<GrpcState>, tonic::Request<Req>) -> Pin<Box<dyn Future<Output = Result<tonic::Response<Resp>, Status>> + Send>>
        + Send
        + Sync
        + 'static,
{
    type Response = Resp;
    type Future = Pin<Box<dyn Future<Output = Result<tonic::Response<Resp>, Status>> + Send>>;

    fn call(&mut self, request: tonic::Request<Req>) -> Self::Future {
        (self.1)(self.0.clone(), request)
    }
}

impl Service<Request<Body>> for EngineServiceServer {
    type Response = Response<Body>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        let state = self.state.clone();
        Box::pin(async move {
            match req.uri().path() {
                "/axion.v1.EngineService/GetGraph" => {
                    unary_fn!(state, req, GetGraphRequest, GetGraphResponse, handle_get_graph)
                }
                "/axion.v1.EngineService/ReloadCache" => {
                    unary_fn!(state, req, ReloadCacheRequest, ReloadCacheResponse, handle_reload)
                }
                "/axion.v1.EngineService/List" => {
                    unary_fn!(state, req, ListRequest, ListResponse, handle_list)
                }
                "/axion.v1.EngineService/StreamList" => {
                    let mut grpc = Grpc::new(ProstCodec::<RecordChunk, ListRequest>::default())
                        .max_decoding_message_size(state.options.max_message_bytes)
                        .max_encoding_message_size(state.options.max_message_bytes);
                    Ok(grpc.server_streaming(StreamListHandler { state }, req).await)
                }
                "/axion.v1.EngineService/Get" => {
                    unary_fn!(state, req, GetRequest, RecordResponse, handle_get)
                }
                "/axion.v1.EngineService/Create" => {
                    unary_fn!(state, req, CreateRequest, RecordResponse, handle_create)
                }
                "/axion.v1.EngineService/Update" => {
                    unary_fn!(state, req, UpdateRequest, RecordResponse, handle_update)
                }
                "/axion.v1.EngineService/Delete" => {
                    unary_fn!(state, req, DeleteRequest, DeleteResponse, handle_delete)
                }
                "/axion.v1.EngineService/Query" => {
                    unary_fn!(state, req, QueryRequest, QueryResponse, handle_query)
                }
                "/axion.v1.EngineService/Invoke" => {
                    unary_fn!(state, req, InvokeRequest, InvokeResponse, handle_invoke)
                }
                _ => Ok(unimplemented_response()),
            }
        })
    }
}

pub(crate) async fn authorize_and_context(
    state: &GrpcState,
    metadata: &MetadataMap,
    admin: bool,
) -> Result<ExecutionContext, Status> {
    if admin {
        if let Some(auth) = state
            .options
            .authorize_admin
            .as_ref()
            .or(state.options.authorize.as_ref())
        {
            auth(metadata).await?;
        }
    } else if let Some(auth) = &state.options.authorize {
        auth(metadata).await?;
    }
    match &state.options.context_extractor {
        Some(extract) => extract(metadata).await,
        None => Ok(ExecutionContext::default()),
    }
}

pub(crate) fn lookup_resource<'a>(
    generation: &'a GrpcGeneration,
    namespace: &str,
    name: &str,
    required_op: &str,
) -> Result<(ResourceId, &'a Resource), Status> {
    let graph = generation.engine.graph();
    let idx = generation
        .by_ns_name
        .get(&(namespace.to_owned(), name.to_owned()))
        .copied()
        .ok_or_else(|| {
            status_from_code(
                ErrorCode::NotFound,
                format!("Resource `{namespace}.{name}` not found"),
            )
        })?;
    let resource = &graph.resources[idx];
    if !graph.supports(resource, required_op) {
        return Err(status_from_code(
            ErrorCode::MethodNotAllowed,
            format!("Operation `{required_op}` is not supported on `{namespace}.{name}`"),
        ));
    }
    Ok((resource.resource_id(&graph.source), resource))
}

pub(crate) fn parse_identity_bytes(
    engine: &Engine,
    resource: &Resource,
    res_id: &ResourceId,
    bytes: &[u8],
) -> Result<Vec<(String, Value)>, Status> {
    if bytes.is_empty() {
        return Err(status_from_code(
            ErrorCode::InvalidArgument,
            "Identity JSON payload is required",
        ));
    }
    let val: Value = serde_json::from_slice(bytes).map_err(|e| {
        status_from_code(ErrorCode::InvalidArgument, format!("Invalid identity JSON: {e}"))
    })?;
    // Accept a full `RecordRef`, a `{ key: val }` object, or a scalar single-key value.
    if val.get("resource").is_some()
        && let Ok(reference) = serde_json::from_value::<RecordRef>(val.clone())
    {
        if &reference.resource != res_id {
            return Err(status_from_code(
                ErrorCode::InvalidArgument,
                "RecordRef resource mismatch",
            ));
        }
        return engine.resolve_ref(&reference).map_err(status_from_error);
    }
    match val {
        Value::Object(map) => {
            let pairs = map.into_iter().collect();
            engine
                .parse_identity(resource, pairs)
                .map_err(status_from_error)
        }
        scalar if resource.identity_spec.components.len() == 1 => {
            let key_name = resource.identity_spec.components[0].name.clone();
            engine
                .parse_identity(resource, vec![(key_name, scalar)])
                .map_err(status_from_error)
        }
        _ => Err(status_from_code(
            ErrorCode::InvalidArgument,
            "Expected JSON object (or scalar for single-key resource) for identity",
        )),
    }
}

pub(crate) fn parse_values_bytes(bytes: &[u8]) -> Result<Vec<(String, Value)>, Status> {
    let val: Value = if bytes.is_empty() {
        Value::Object(Default::default())
    } else {
        serde_json::from_slice(bytes).map_err(|e| {
            status_from_code(ErrorCode::InvalidArgument, format!("Invalid values JSON: {e}"))
        })?
    };
    let Value::Object(map) = val else {
        return Err(status_from_code(
            ErrorCode::InvalidArgument,
            "Values payload must be a JSON object",
        ));
    };
    Ok(map.into_iter().collect())
}

fn encode_http_result(result: HttpResult) -> Result<Bytes, Status> {
    match result {
        HttpResult::RawJson(raw) => Ok(Bytes::from(raw)),
        HttpResult::Json(val) => serde_json::to_vec(&val)
            .map(Bytes::from)
            .map_err(|e| status_from_code(ErrorCode::Internal, e.to_string())),
    }
}

fn handle_get_graph(
    state: Arc<GrpcState>,
    req: tonic::Request<GetGraphRequest>,
) -> Pin<Box<dyn Future<Output = Result<tonic::Response<GetGraphResponse>, Status>> + Send>> {
    Box::pin(async move {
        authorize_and_context(&state, req.metadata(), false).await?;
        let generation = state.current.load();
        Ok(tonic::Response::new(GetGraphResponse {
            revision: generation.revision.clone(),
            graph_json: generation.graph_bytes.clone(),
        }))
    })
}

fn handle_reload(
    state: Arc<GrpcState>,
    req: tonic::Request<ReloadCacheRequest>,
) -> Pin<Box<dyn Future<Output = Result<tonic::Response<ReloadCacheResponse>, Status>> + Send>> {
    Box::pin(async move {
        authorize_and_context(&state, req.metadata(), true).await?;
        let revision = state.reload().await.map_err(status_from_error)?;
        Ok(tonic::Response::new(ReloadCacheResponse { revision }))
    })
}

fn handle_list(
    state: Arc<GrpcState>,
    req: tonic::Request<ListRequest>,
) -> Pin<Box<dyn Future<Output = Result<tonic::Response<ListResponse>, Status>> + Send>> {
    Box::pin(async move {
        let ctx = authorize_and_context(&state, req.metadata(), false).await?;
        let inner = req.into_inner();
        let generation = state.current.load();
        let (res_id, resource) =
            lookup_resource(&generation, &inner.namespace, &inner.resource, "read")?;
        let query = build_list_query(
            &generation.engine,
            resource,
            inner.limit,
            inner.offset,
            inner.sort.as_deref(),
            &inner.filters,
            inner.cursor.as_deref(),
            state.options.default_limit,
            state.options.max_limit,
        )?;
        let cursor_meta = inner
            .cursor
            .as_ref()
            .map(|_| (query.sort.clone(), query.limit));
        let op = Operation {
            kind: "read".into(),
            resource: res_id,
            query,
            identity: Vec::new(),
            values: Vec::new(),
            unset: Vec::new(),
        };
        let result = generation
            .engine
            .execute_http_raw_with(op, &ctx)
            .await
            .map_err(status_from_error)?;
        let next = cursor_meta.and_then(|(sort, limit)| next_cursor(&result, &sort, limit));
        Ok(tonic::Response::new(ListResponse {
            rows_json: encode_http_result(result)?,
            next_cursor: next,
        }))
    })
}

struct StreamListHandler {
    state: Arc<GrpcState>,
}

impl ServerStreamingService<ListRequest> for StreamListHandler {
    type Response = RecordChunk;
    type ResponseStream = Pin<Box<dyn Stream<Item = Result<RecordChunk, Status>> + Send>>;
    type Future =
        Pin<Box<dyn Future<Output = Result<tonic::Response<Self::ResponseStream>, Status>> + Send>>;

    fn call(&mut self, req: tonic::Request<ListRequest>) -> Self::Future {
        let state = self.state.clone();
        Box::pin(async move {
            let ctx = authorize_and_context(&state, req.metadata(), false).await?;
            let inner = req.into_inner();
            let generation = state.current.load();
            let (res_id, resource) =
                lookup_resource(&generation, &inner.namespace, &inner.resource, "read")?;
            let query = build_list_query(
                &generation.engine,
                resource,
                inner.limit,
                inner.offset,
                inner.sort.as_deref(),
                &inner.filters,
                inner.cursor.as_deref(),
                state.options.default_limit,
                state.options.max_limit,
            )?;
            let op = Operation {
                kind: "read".into(),
                resource: res_id,
                query,
                identity: Vec::new(),
                values: Vec::new(),
                unset: Vec::new(),
            };
            let value = generation
                .engine
                .execute_http_with(op, &ctx)
                .await
                .map_err(status_from_error)?;
            let rows = match value {
                Value::Array(rows) => rows,
                other => vec![other],
            };
            let stream: Self::ResponseStream = Box::pin(futures::stream::iter(rows.into_iter().map(|row| {
                serde_json::to_vec(&row)
                    .map(|b| RecordChunk {
                        record_json: Bytes::from(b),
                    })
                    .map_err(|e| status_from_code(ErrorCode::Internal, e.to_string()))
            })));
            Ok(tonic::Response::new(stream))
        })
    }
}

fn handle_get(
    state: Arc<GrpcState>,
    req: tonic::Request<GetRequest>,
) -> Pin<Box<dyn Future<Output = Result<tonic::Response<RecordResponse>, Status>> + Send>> {
    Box::pin(async move {
        let ctx = authorize_and_context(&state, req.metadata(), false).await?;
        let inner = req.into_inner();
        let generation = state.current.load();
        let (res_id, resource) =
            lookup_resource(&generation, &inner.namespace, &inner.resource, "read")?;
        let identity =
            parse_identity_bytes(&generation.engine, resource, &res_id, &inner.identity_json)?;
        let op = Operation {
            kind: "read".into(),
            resource: res_id,
            query: QuerySpec {
                limit: 2,
                result: ResultSpec {
                    cardinality: "one".into(),
                    field: Vec::new(),
                },
                ..Default::default()
            },
            identity,
            values: Vec::new(),
            unset: Vec::new(),
        };
        let result = generation
            .engine
            .execute_http_with(op, &ctx)
            .await
            .map_err(status_from_error)?;
        if result.is_null() {
            return Err(status_from_code(ErrorCode::NotFound, "Record not found"));
        }
        let record_json = serde_json::to_vec(&result)
            .map(Bytes::from)
            .map_err(|e| status_from_code(ErrorCode::Internal, e.to_string()))?;
        Ok(tonic::Response::new(RecordResponse { record_json }))
    })
}

fn handle_create(
    state: Arc<GrpcState>,
    req: tonic::Request<CreateRequest>,
) -> Pin<Box<dyn Future<Output = Result<tonic::Response<RecordResponse>, Status>> + Send>> {
    Box::pin(async move {
        let ctx = authorize_and_context(&state, req.metadata(), false).await?;
        let inner = req.into_inner();
        let generation = state.current.load();
        let (res_id, _) =
            lookup_resource(&generation, &inner.namespace, &inner.resource, "create")?;
        let values = parse_values_bytes(&inner.values_json)?;
        let op = Operation {
            kind: "create".into(),
            resource: res_id,
            query: Default::default(),
            identity: Vec::new(),
            values,
            unset: Vec::new(),
        };
        let result = generation
            .engine
            .execute_http_with(op, &ctx)
            .await
            .map_err(status_from_error)?;
        let record_json = serde_json::to_vec(&result)
            .map(Bytes::from)
            .map_err(|e| status_from_code(ErrorCode::Internal, e.to_string()))?;
        Ok(tonic::Response::new(RecordResponse { record_json }))
    })
}

fn handle_update(
    state: Arc<GrpcState>,
    req: tonic::Request<UpdateRequest>,
) -> Pin<Box<dyn Future<Output = Result<tonic::Response<RecordResponse>, Status>> + Send>> {
    Box::pin(async move {
        let ctx = authorize_and_context(&state, req.metadata(), false).await?;
        let inner = req.into_inner();
        let generation = state.current.load();
        let (res_id, resource) =
            lookup_resource(&generation, &inner.namespace, &inner.resource, "update")?;
        let identity =
            parse_identity_bytes(&generation.engine, resource, &res_id, &inner.identity_json)?;
        let values = parse_values_bytes(&inner.values_json)?;
        let op = Operation {
            kind: "update".into(),
            resource: res_id,
            query: Default::default(),
            identity,
            values,
            unset: inner.unset,
        };
        let result = generation
            .engine
            .execute_http_with(op, &ctx)
            .await
            .map_err(status_from_error)?;
        if result.is_null() {
            return Err(status_from_code(ErrorCode::NotFound, "Record not found"));
        }
        let record_json = serde_json::to_vec(&result)
            .map(Bytes::from)
            .map_err(|e| status_from_code(ErrorCode::Internal, e.to_string()))?;
        Ok(tonic::Response::new(RecordResponse { record_json }))
    })
}

fn handle_delete(
    state: Arc<GrpcState>,
    req: tonic::Request<DeleteRequest>,
) -> Pin<Box<dyn Future<Output = Result<tonic::Response<DeleteResponse>, Status>> + Send>> {
    Box::pin(async move {
        let ctx = authorize_and_context(&state, req.metadata(), false).await?;
        let inner = req.into_inner();
        let generation = state.current.load();
        let (res_id, resource) =
            lookup_resource(&generation, &inner.namespace, &inner.resource, "delete")?;
        let identity =
            parse_identity_bytes(&generation.engine, resource, &res_id, &inner.identity_json)?;
        let op = Operation {
            kind: "delete".into(),
            resource: res_id,
            query: Default::default(),
            identity,
            values: Vec::new(),
            unset: Vec::new(),
        };
        let result = generation
            .engine
            .execute_http_with(op, &ctx)
            .await
            .map_err(status_from_error)?;
        let deleted = result.as_u64().unwrap_or(1);
        Ok(tonic::Response::new(DeleteResponse { deleted }))
    })
}

fn handle_query(
    state: Arc<GrpcState>,
    req: tonic::Request<QueryRequest>,
) -> Pin<Box<dyn Future<Output = Result<tonic::Response<QueryResponse>, Status>> + Send>> {
    Box::pin(async move {
        let ctx = authorize_and_context(&state, req.metadata(), false).await?;
        let inner = req.into_inner();
        let generation = state.current.load();
        let (res_id, _) =
            lookup_resource(&generation, &inner.namespace, &inner.resource, "read")?;
        let query: QuerySpec = if inner.query_spec_json.is_empty() {
            QuerySpec {
                limit: state.options.default_limit,
                ..Default::default()
            }
        } else {
            serde_json::from_slice(&inner.query_spec_json).map_err(|e| {
                status_from_code(
                    ErrorCode::InvalidArgument,
                    format!("Invalid QuerySpec JSON: {e}"),
                )
            })?
        };
        if query.limit == 0 || query.limit > state.options.max_limit {
            return Err(status_from_code(
                ErrorCode::InvalidArgument,
                format!("QuerySpec limit must be between 1 and {}", state.options.max_limit),
            ));
        }
        let op = Operation {
            kind: "read".into(),
            resource: res_id,
            query,
            identity: Vec::new(),
            values: Vec::new(),
            unset: Vec::new(),
        };
        let result = generation
            .engine
            .execute_http_raw_with(op, &ctx)
            .await
            .map_err(status_from_error)?;
        Ok(tonic::Response::new(QueryResponse {
            result_json: encode_http_result(result)?,
        }))
    })
}

fn handle_invoke(
    state: Arc<GrpcState>,
    req: tonic::Request<InvokeRequest>,
) -> Pin<Box<dyn Future<Output = Result<tonic::Response<InvokeResponse>, Status>> + Send>> {
    Box::pin(async move {
        let ctx = authorize_and_context(&state, req.metadata(), false).await?;
        let inner = req.into_inner();
        let generation = state.current.load();
        let graph = generation.engine.graph();

        let matches: Vec<_> = graph
            .routines
            .iter()
            .filter(|r| {
                r.supported
                    && r.schema == inner.namespace
                    && r.name == inner.routine
                    && inner
                        .object_type
                        .as_deref()
                        .is_none_or(|kind| r.object_type == kind)
                    && inner
                        .signature_id
                        .as_deref()
                        .is_none_or(|sig| r.signature_id == sig)
            })
            .collect();

        let routine = match matches.as_slice() {
            [] => {
                return Err(status_from_code(
                    ErrorCode::NotFound,
                    format!("Routine `{}.{}` not found", inner.namespace, inner.routine),
                ));
            }
            [single] => *single,
            many => {
                let sigs: Vec<_> = many.iter().map(|r| r.signature_id.as_str()).collect();
                return Err(status_from_code(
                    ErrorCode::Conflict,
                    format!(
                        "Overloaded routine `{}.{}`; specify signature_id ({})",
                        inner.namespace,
                        inner.routine,
                        sigs.join(", ")
                    ),
                ));
            }
        };

        let args: Value = if inner.arguments_json.is_empty() {
            Value::Object(Default::default())
        } else {
            serde_json::from_slice(&inner.arguments_json).map_err(|e| {
                status_from_code(
                    ErrorCode::InvalidArgument,
                    format!("Invalid routine arguments JSON: {e}"),
                )
            })?
        };

        let result = generation
            .engine
            .invoke_http_with(routine, args, &ctx)
            .await
            .map_err(|err| {
                if matches!(err, EngineError::InvalidRecord(_)) {
                    status_from_code(
                        ErrorCode::Internal,
                        "Adapter returned an invalid routine result",
                    )
                } else {
                    status_from_error(err)
                }
            })?;

        let result_json = serde_json::to_vec(&result)
            .map(Bytes::from)
            .map_err(|e| status_from_code(ErrorCode::Internal, e.to_string()))?;
        Ok(tonic::Response::new(InvokeResponse { result_json }))
    })
}

// --- Client implementation (`EngineServiceClient`) ---------------------------

#[derive(Clone)]
pub struct EngineServiceClient<T> {
    inner: tonic::client::Grpc<T>,
}

impl EngineServiceClient<tonic::transport::Channel> {
    pub async fn connect<D>(dst: D) -> Result<Self, tonic::transport::Error>
    where
        D: TryInto<tonic::transport::Endpoint>,
        D::Error: Into<tonic::codegen::StdError>,
    {
        let conn = tonic::transport::Endpoint::new(dst)?.connect().await?;
        Ok(Self::new(conn))
    }
}

impl<T> EngineServiceClient<T>
where
    T: tonic::client::GrpcService<tonic::body::Body>,
    T::Error: Into<tonic::codegen::StdError>,
    T::ResponseBody: tonic::codegen::Body<Data = Bytes> + Send + 'static,
    <T::ResponseBody as tonic::codegen::Body>::Error: Into<tonic::codegen::StdError> + Send,
{
    pub fn new(inner: T) -> Self {
        Self {
            inner: tonic::client::Grpc::new(inner),
        }
    }

    pub fn max_decoding_message_size(mut self, limit: usize) -> Self {
        self.inner = self.inner.max_decoding_message_size(limit);
        self
    }

    pub fn max_encoding_message_size(mut self, limit: usize) -> Self {
        self.inner = self.inner.max_encoding_message_size(limit);
        self
    }

    async fn unary_call<Req, Resp>(
        &mut self,
        request: impl tonic::IntoRequest<Req>,
        method: &'static str,
        path_str: &'static str,
    ) -> Result<tonic::Response<Resp>, Status>
    where
        Req: prost::Message + 'static,
        Resp: prost::Message + Default + 'static,
    {
        self.inner
            .ready()
            .await
            .map_err(|e| Status::unknown(format!("Service was not ready: {}", e.into())))?;
        let codec = ProstCodec::default();
        let path = http::uri::PathAndQuery::from_static(path_str);
        let mut req = request.into_request();
        req.extensions_mut()
            .insert(tonic::GrpcMethod::new("axion.v1.EngineService", method));
        self.inner.unary(req, path, codec).await
    }

    pub async fn get_graph(
        &mut self,
        request: impl tonic::IntoRequest<GetGraphRequest>,
    ) -> Result<tonic::Response<GetGraphResponse>, Status> {
        self.unary_call(request, "GetGraph", "/axion.v1.EngineService/GetGraph")
            .await
    }

    pub async fn reload_cache(
        &mut self,
        request: impl tonic::IntoRequest<ReloadCacheRequest>,
    ) -> Result<tonic::Response<ReloadCacheResponse>, Status> {
        self.unary_call(request, "ReloadCache", "/axion.v1.EngineService/ReloadCache")
            .await
    }

    pub async fn list(
        &mut self,
        request: impl tonic::IntoRequest<ListRequest>,
    ) -> Result<tonic::Response<ListResponse>, Status> {
        self.unary_call(request, "List", "/axion.v1.EngineService/List")
            .await
    }

    pub async fn stream_list(
        &mut self,
        request: impl tonic::IntoRequest<ListRequest>,
    ) -> Result<tonic::Response<tonic::Streaming<RecordChunk>>, Status> {
        self.inner
            .ready()
            .await
            .map_err(|e| Status::unknown(format!("Service was not ready: {}", e.into())))?;
        let codec = ProstCodec::default();
        let path = http::uri::PathAndQuery::from_static("/axion.v1.EngineService/StreamList");
        let mut req = request.into_request();
        req.extensions_mut()
            .insert(tonic::GrpcMethod::new("axion.v1.EngineService", "StreamList"));
        self.inner.server_streaming(req, path, codec).await
    }

    pub async fn get(
        &mut self,
        request: impl tonic::IntoRequest<GetRequest>,
    ) -> Result<tonic::Response<RecordResponse>, Status> {
        self.unary_call(request, "Get", "/axion.v1.EngineService/Get")
            .await
    }

    pub async fn create(
        &mut self,
        request: impl tonic::IntoRequest<CreateRequest>,
    ) -> Result<tonic::Response<RecordResponse>, Status> {
        self.unary_call(request, "Create", "/axion.v1.EngineService/Create")
            .await
    }

    pub async fn update(
        &mut self,
        request: impl tonic::IntoRequest<UpdateRequest>,
    ) -> Result<tonic::Response<RecordResponse>, Status> {
        self.unary_call(request, "Update", "/axion.v1.EngineService/Update")
            .await
    }

    pub async fn delete(
        &mut self,
        request: impl tonic::IntoRequest<DeleteRequest>,
    ) -> Result<tonic::Response<DeleteResponse>, Status> {
        self.unary_call(request, "Delete", "/axion.v1.EngineService/Delete")
            .await
    }

    pub async fn query(
        &mut self,
        request: impl tonic::IntoRequest<QueryRequest>,
    ) -> Result<tonic::Response<QueryResponse>, Status> {
        self.unary_call(request, "Query", "/axion.v1.EngineService/Query")
            .await
    }

    pub async fn invoke(
        &mut self,
        request: impl tonic::IntoRequest<InvokeRequest>,
    ) -> Result<tonic::Response<InvokeResponse>, Status> {
        self.unary_call(request, "Invoke", "/axion.v1.EngineService/Invoke")
            .await
    }
}
