//! Standard `grpc.reflection.v1.ServerReflection` serving live [`ReflectionIndex`] descriptors.

use crate::{health::unimplemented_response, server::GrpcState};
use futures::{Stream, StreamExt as _};
use http::{Request, Response};
use std::{
    collections::HashSet,
    convert::Infallible,
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tonic::{
    Status, Streaming,
    body::Body,
    server::{Grpc, NamedService, StreamingService},
};
use tonic_prost::ProstCodec;
use tower::Service;

#[derive(Clone, PartialEq, prost::Message)]
pub struct ServerReflectionRequest {
    #[prost(string, tag = "1")]
    pub host: String,
    #[prost(oneof = "MessageRequest", tags = "3, 4, 7")]
    pub message_request: Option<MessageRequest>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum MessageRequest {
    #[prost(string, tag = "3")]
    FileByFilename(String),
    #[prost(string, tag = "4")]
    FileContainingSymbol(String),
    #[prost(string, tag = "7")]
    ListServices(String),
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ServerReflectionResponse {
    #[prost(string, tag = "1")]
    pub valid_host: String,
    #[prost(message, optional, tag = "2")]
    pub original_request: Option<ServerReflectionRequest>,
    #[prost(oneof = "MessageResponse", tags = "4, 6, 7")]
    pub message_response: Option<MessageResponse>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum MessageResponse {
    #[prost(message, tag = "4")]
    FileDescriptorResponse(FileDescriptorResponse),
    #[prost(message, tag = "6")]
    ListServicesResponse(ListServiceResponse),
    #[prost(message, tag = "7")]
    ErrorResponse(ErrorResponse),
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct FileDescriptorResponse {
    #[prost(bytes = "vec", repeated, tag = "1")]
    pub file_descriptor_proto: Vec<Vec<u8>>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ListServiceResponse {
    #[prost(message, repeated, tag = "1")]
    pub service: Vec<ServiceResponse>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ServiceResponse {
    #[prost(string, tag = "1")]
    pub name: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ErrorResponse {
    #[prost(int32, tag = "1")]
    pub error_code: i32,
    #[prost(string, tag = "2")]
    pub error_message: String,
}

#[derive(Clone)]
pub(crate) struct ReflectionService {
    pub state: Arc<GrpcState>,
}

impl NamedService for ReflectionService {
    const NAME: &'static str = "grpc.reflection.v1.ServerReflection";
}

impl Service<Request<Body>> for ReflectionService {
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
                "/grpc.reflection.v1.ServerReflection/ServerReflectionInfo" => {
                    let mut grpc = Grpc::new(
                        ProstCodec::<ServerReflectionResponse, ServerReflectionRequest>::default(),
                    )
                    .max_decoding_message_size(state.options.max_message_bytes)
                    .max_encoding_message_size(state.options.max_message_bytes);
                    let handler = ReflectionStreamHandler { state };
                    Ok(grpc.streaming(handler, req).await)
                }
                _ => Ok(unimplemented_response()),
            }
        })
    }
}

struct ReflectionStreamHandler {
    state: Arc<GrpcState>,
}

impl StreamingService<ServerReflectionRequest> for ReflectionStreamHandler {
    type Response = ServerReflectionResponse;
    type ResponseStream =
        Pin<Box<dyn Stream<Item = Result<ServerReflectionResponse, Status>> + Send>>;
    type Future =
        Pin<Box<dyn Future<Output = Result<tonic::Response<Self::ResponseStream>, Status>> + Send>>;

    fn call(&mut self, request: tonic::Request<Streaming<ServerReflectionRequest>>) -> Self::Future {
        let state = self.state.clone();
        Box::pin(async move {
            if let Some(auth) = &state.options.authorize {
                auth(request.metadata()).await?;
            }
            let inbound = request.into_inner();
            let outbound = inbound.map(move |item| {
                let req = item?;
                let generation = state.current.load();
                let index = &generation.reflection;
                let message_response = match &req.message_request {
                    Some(MessageRequest::ListServices(_)) => {
                        Some(MessageResponse::ListServicesResponse(ListServiceResponse {
                            service: index
                                .services
                                .iter()
                                .map(|s| ServiceResponse { name: s.clone() })
                                .collect(),
                        }))
                    }
                    Some(MessageRequest::FileByFilename(filename)) => {
                        collect_file_and_deps(index, filename)
                    }
                    Some(MessageRequest::FileContainingSymbol(symbol)) => {
                        let clean = symbol.strip_prefix('.').unwrap_or(symbol);
                        match index.file_by_symbol.get(clean) {
                            Some(filename) => collect_file_and_deps(index, filename),
                            None => Some(MessageResponse::ErrorResponse(ErrorResponse {
                                error_code: tonic::Code::NotFound as i32,
                                error_message: format!("Symbol `{symbol}` not found"),
                            })),
                        }
                    }
                    None => Some(MessageResponse::ErrorResponse(ErrorResponse {
                        error_code: tonic::Code::InvalidArgument as i32,
                        error_message: "Empty reflection request".into(),
                    })),
                };
                Ok(ServerReflectionResponse {
                    valid_host: req.host.clone(),
                    original_request: Some(req),
                    message_response,
                })
            });
            let stream: Self::ResponseStream = Box::pin(outbound);
            Ok(tonic::Response::new(stream))
        })
    }
}

fn collect_file_and_deps(
    index: &crate::descriptor::ReflectionIndex,
    root_file: &str,
) -> Option<MessageResponse> {
    let Some(root_bytes) = index.files_by_name.get(root_file) else {
        return Some(MessageResponse::ErrorResponse(ErrorResponse {
            error_code: tonic::Code::NotFound as i32,
            error_message: format!("File `{root_file}` not found"),
        }));
    };
    let mut visited = HashSet::new();
    let mut protos = Vec::new();
    visited.insert(root_file.to_owned());
    protos.push(root_bytes.to_vec());

    // Include direct dependencies (e.g. `google/protobuf/struct.proto`) in transitive order.
    if let Some(fd) = index
        .descriptor_set
        .file
        .iter()
        .find(|f| f.name.as_deref() == Some(root_file))
    {
        for dep in &fd.dependency {
            if visited.insert(dep.clone())
                && let Some(dep_bytes) = index.files_by_name.get(dep)
            {
                protos.push(dep_bytes.to_vec());
            }
        }
    }

    Some(MessageResponse::FileDescriptorResponse(
        FileDescriptorResponse {
            file_descriptor_proto: protos,
        },
    ))
}
