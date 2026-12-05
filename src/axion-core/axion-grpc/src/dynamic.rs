//! Layer 2 schema-compiled typed Protobuf gRPC router (`<Schema>Service`s).
//!
//! Dispatches incoming gRPC paths `/{package}.{Service}/{Method}` against the live
//! [`GrpcGeneration`] using [`RawBytesCodec`] and [`WireSchema`], supporting both unary
//! CRUD/routine RPCs and server-streaming `StreamList<Resource>` RPCs with zero recompilation.

use crate::{
    cursor::{build_list_query, next_cursor},
    engine_service::authorize_and_context,
    error::{status_from_code, status_from_error},
    health::unimplemented_response,
    server::{GrpcGeneration, GrpcState},
};
use axion_db::{
    contract::{ErrorCode, Operation, QuerySpec, ResultSpec},
    engine::{EngineError, HttpResult},
    proto::{ProtoMethod, ProtoMethodKind},
};
use bytes::{Buf, BufMut, Bytes};
use futures::Stream;
use http::{Request, Response};
use serde_json::{Map, Value};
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
    codec::{BufferSettings, Codec, DecodeBuf, Decoder, EncodeBuf, Encoder},
    server::{Grpc, ServerStreamingService, UnaryService},
};
use tower::Service;

/// Pass-through gRPC codec operating on framed Protobuf payload [`Bytes`].
#[derive(Debug, Clone, Default)]
pub struct RawBytesCodec;

#[derive(Debug, Clone, Default)]
pub struct RawBytesEncoder(BufferSettings);

#[derive(Debug, Clone, Default)]
pub struct RawBytesDecoder(BufferSettings);

impl Codec for RawBytesCodec {
    type Encode = Bytes;
    type Decode = Bytes;
    type Encoder = RawBytesEncoder;
    type Decoder = RawBytesDecoder;

    fn encoder(&mut self) -> Self::Encoder {
        RawBytesEncoder::default()
    }

    fn decoder(&mut self) -> Self::Decoder {
        RawBytesDecoder::default()
    }
}

impl Encoder for RawBytesEncoder {
    type Item = Bytes;
    type Error = Status;

    fn encode(&mut self, item: Self::Item, buf: &mut EncodeBuf<'_>) -> Result<(), Self::Error> {
        buf.put(item);
        Ok(())
    }

    fn buffer_settings(&self) -> BufferSettings {
        self.0
    }
}

impl Decoder for RawBytesDecoder {
    type Item = Bytes;
    type Error = Status;

    fn decode(&mut self, buf: &mut DecodeBuf<'_>) -> Result<Option<Self::Item>, Self::Error> {
        Ok(Some(buf.copy_to_bytes(buf.remaining())))
    }

    fn buffer_settings(&self) -> BufferSettings {
        self.0
    }
}

#[derive(Clone)]
pub(crate) struct DynamicTypedRouter {
    pub state: Arc<GrpcState>,
}

impl Service<Request<axum::body::Body>> for DynamicTypedRouter {
    type Response = Response<Body>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: Request<axum::body::Body>) -> Self::Future {
        let state = self.state.clone();
        Box::pin(async move {
            let generation = state.current.load_full();
            let Some(method) = generation.typed_methods.get(req.uri().path()).cloned() else {
                return Ok(unimplemented_response());
            };
            let req = req.map(Body::new);
            let mut grpc = Grpc::new(RawBytesCodec)
                .max_decoding_message_size(state.options.max_message_bytes)
                .max_encoding_message_size(state.options.max_message_bytes);
            if method.server_streaming {
                let svc = DynamicStreamHandler {
                    state,
                    generation,
                    method,
                };
                Ok(grpc.server_streaming(svc, req).await)
            } else {
                let svc = DynamicUnaryHandler {
                    state,
                    generation,
                    method,
                };
                Ok(grpc.unary(svc, req).await)
            }
        })
    }
}

struct DynamicUnaryHandler {
    state: Arc<GrpcState>,
    generation: Arc<GrpcGeneration>,
    method: ProtoMethod,
}

impl UnaryService<Bytes> for DynamicUnaryHandler {
    type Response = Bytes;
    type Future = Pin<Box<dyn Future<Output = Result<tonic::Response<Bytes>, Status>> + Send>>;

    fn call(&mut self, request: tonic::Request<Bytes>) -> Self::Future {
        let state = self.state.clone();
        let generation = self.generation.clone();
        let method = self.method.clone();
        Box::pin(async move {
            let ctx = authorize_and_context(&state, request.metadata(), false).await?;
            let payload = request.into_inner();
            let input_obj = generation.wire.decode_message(&method.input_type, &payload)?;
            let out_bytes = execute_unary(&state, &generation, &method, input_obj, &ctx).await?;
            Ok(tonic::Response::new(out_bytes))
        })
    }
}

struct DynamicStreamHandler {
    state: Arc<GrpcState>,
    generation: Arc<GrpcGeneration>,
    method: ProtoMethod,
}

impl ServerStreamingService<Bytes> for DynamicStreamHandler {
    type Response = Bytes;
    type ResponseStream = Pin<Box<dyn Stream<Item = Result<Bytes, Status>> + Send>>;
    type Future =
        Pin<Box<dyn Future<Output = Result<tonic::Response<Self::ResponseStream>, Status>> + Send>>;

    fn call(&mut self, request: tonic::Request<Bytes>) -> Self::Future {
        let state = self.state.clone();
        let generation = self.generation.clone();
        let method = self.method.clone();
        Box::pin(async move {
            let ctx = authorize_and_context(&state, request.metadata(), false).await?;
            let payload = request.into_inner();
            let input_obj = generation.wire.decode_message(&method.input_type, &payload)?;
            let ProtoMethodKind::StreamList { resource: res_id } = &method.kind else {
                return Err(Status::unimplemented("Method is not server-streaming"));
            };
            let resource = generation
                .resource_index
                .get(res_id)
                .map(|&idx| &generation.engine.graph().resources[idx])
                .ok_or_else(|| status_from_code(ErrorCode::NotFound, "Resource not found"))?;
            let query = list_query_from_decoded(&state, &generation, resource, &input_obj)?.0;
            let op = Operation {
                kind: "read".into(),
                resource: res_id.clone(),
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
            let out_msg = method.output_type.clone();
            let stream: Self::ResponseStream = Box::pin(futures::stream::iter(rows.into_iter().map(move |row| {
                let obj = row.as_object().ok_or_else(|| {
                    status_from_code(ErrorCode::Internal, "Expected JSON object row")
                })?;
                generation.wire.encode_message(&out_msg, obj)
            })));
            Ok(tonic::Response::new(stream))
        })
    }
}

async fn execute_unary(
    state: &GrpcState,
    generation: &GrpcGeneration,
    method: &ProtoMethod,
    mut input: Map<String, Value>,
    ctx: &axion_db::engine::ExecutionContext,
) -> Result<Bytes, Status> {
    let graph = generation.engine.graph();
    match &method.kind {
        ProtoMethodKind::List { resource: res_id } => {
            let resource = generation
                .resource_index
                .get(res_id)
                .map(|&idx| &graph.resources[idx])
                .ok_or_else(|| status_from_code(ErrorCode::NotFound, "Resource not found"))?;
            let (query, has_cursor) =
                list_query_from_decoded(state, generation, resource, &input)?;
            let cursor_meta = has_cursor.then(|| (query.sort.clone(), query.limit));
            let op = Operation {
                kind: "read".into(),
                resource: res_id.clone(),
                query,
                identity: Vec::new(),
                values: Vec::new(),
                unset: Vec::new(),
            };
            let rows_val = generation
                .engine
                .execute_http_with(op, ctx)
                .await
                .map_err(status_from_error)?;
            let http_res = HttpResult::Json(rows_val.clone());
            let next = cursor_meta.and_then(|(sort, limit)| next_cursor(&http_res, &sort, limit));
            let mut resp_obj = Map::new();
            resp_obj.insert("rows".into(), rows_val);
            if let Some(c) = next {
                resp_obj.insert("next_cursor".into(), Value::String(c));
            }
            generation.wire.encode_message(&method.output_type, &resp_obj)
        }
        ProtoMethodKind::Get { resource: res_id } => {
            let resource = generation
                .resource_index
                .get(res_id)
                .map(|&idx| &graph.resources[idx])
                .ok_or_else(|| status_from_code(ErrorCode::NotFound, "Resource not found"))?;
            let identity = generation
                .engine
                .parse_identity(resource, input.into_iter().collect())
                .map_err(status_from_error)?;
            let op = Operation {
                kind: "read".into(),
                resource: res_id.clone(),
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
                .execute_http_with(op, ctx)
                .await
                .map_err(status_from_error)?;
            if result.is_null() {
                return Err(status_from_code(ErrorCode::NotFound, "Record not found"));
            }
            let obj = result
                .as_object()
                .ok_or_else(|| status_from_code(ErrorCode::Internal, "Expected JSON object"))?;
            generation.wire.encode_message(&method.output_type, obj)
        }
        ProtoMethodKind::Create { resource: res_id } => {
            let op = Operation {
                kind: "create".into(),
                resource: res_id.clone(),
                query: Default::default(),
                identity: Vec::new(),
                values: input.into_iter().collect(),
                unset: Vec::new(),
            };
            let result = generation
                .engine
                .execute_http_with(op, ctx)
                .await
                .map_err(status_from_error)?;
            let obj = result
                .as_object()
                .ok_or_else(|| status_from_code(ErrorCode::Internal, "Expected JSON object"))?;
            generation.wire.encode_message(&method.output_type, obj)
        }
        ProtoMethodKind::Update { resource: res_id } => {
            let resource = generation
                .resource_index
                .get(res_id)
                .map(|&idx| &graph.resources[idx])
                .ok_or_else(|| status_from_code(ErrorCode::NotFound, "Resource not found"))?;
            let id_val = input.remove("__identity").ok_or_else(|| {
                status_from_code(ErrorCode::InvalidArgument, "Update `identity` is required")
            })?;
            let Value::Object(id_map) = id_val else {
                return Err(status_from_code(
                    ErrorCode::InvalidArgument,
                    "Update `identity` must be a message",
                ));
            };
            let identity = generation
                .engine
                .parse_identity(resource, id_map.into_iter().collect())
                .map_err(status_from_error)?;
            let unset = match input.remove("__unset") {
                Some(Value::Array(items)) => items
                    .into_iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect(),
                _ => Vec::new(),
            };
            let op = Operation {
                kind: "update".into(),
                resource: res_id.clone(),
                query: Default::default(),
                identity,
                values: input.into_iter().collect(),
                unset,
            };
            let result = generation
                .engine
                .execute_http_with(op, ctx)
                .await
                .map_err(status_from_error)?;
            if result.is_null() {
                return Err(status_from_code(ErrorCode::NotFound, "Record not found"));
            }
            let obj = result
                .as_object()
                .ok_or_else(|| status_from_code(ErrorCode::Internal, "Expected JSON object"))?;
            generation.wire.encode_message(&method.output_type, obj)
        }
        ProtoMethodKind::Delete { resource: res_id } => {
            let resource = generation
                .resource_index
                .get(res_id)
                .map(|&idx| &graph.resources[idx])
                .ok_or_else(|| status_from_code(ErrorCode::NotFound, "Resource not found"))?;
            let identity = generation
                .engine
                .parse_identity(resource, input.into_iter().collect())
                .map_err(status_from_error)?;
            let op = Operation {
                kind: "delete".into(),
                resource: res_id.clone(),
                query: Default::default(),
                identity,
                values: Vec::new(),
                unset: Vec::new(),
            };
            let result = generation
                .engine
                .execute_http_with(op, ctx)
                .await
                .map_err(status_from_error)?;
            let deleted = result.as_u64().unwrap_or(1);
            let mut resp = Map::new();
            resp.insert("deleted".into(), Value::from(deleted));
            generation.wire.encode_message(&method.output_type, &resp)
        }
        ProtoMethodKind::Invoke {
            schema,
            name,
            object_type,
            signature_id,
            is_void,
        } => {
            let routine = graph
                .routines
                .iter()
                .find(|r| {
                    &r.schema == schema
                        && &r.name == name
                        && &r.object_type == object_type
                        && &r.signature_id == signature_id
                })
                .ok_or_else(|| status_from_code(ErrorCode::NotFound, "Routine not found"))?;
            let result = generation
                .engine
                .invoke_http_with(routine, Value::Object(input), ctx)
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
            let mut resp = Map::new();
            if !*is_void && !result.is_null() {
                resp.insert("value".into(), result);
            }
            generation.wire.encode_message(&method.output_type, &resp)
        }
        ProtoMethodKind::StreamList { .. } => {
            Err(Status::internal("StreamList routed to unary handler"))
        }
    }
}

fn list_query_from_decoded(
    state: &GrpcState,
    generation: &GrpcGeneration,
    resource: &axion_db::contract::Resource,
    input: &Map<String, Value>,
) -> Result<(QuerySpec, bool), Status> {
    let limit = input.get("limit").and_then(Value::as_u64);
    let offset = input.get("offset").and_then(Value::as_u64);
    let sort = input.get("sort").and_then(Value::as_str);
    let cursor = input.get("cursor").and_then(Value::as_str);
    let mut filters = HashMap::new();
    if let Some(Value::Object(map)) = input.get("filters") {
        for (k, v) in map {
            if let Some(s) = v.as_str() {
                filters.insert(k.clone(), s.to_owned());
            } else {
                filters.insert(k.clone(), v.to_string());
            }
        }
    }
    let query = build_list_query(
        &generation.engine,
        resource,
        limit,
        offset,
        sort,
        &filters,
        cursor,
        state.options.default_limit,
        state.options.max_limit,
    )?;
    Ok((query, cursor.is_some()))
}
