//! Standard `grpc.health.v1.Health` service backed by [`GrpcState::check_ready`].

use crate::server::GrpcState;
use futures::Stream;
use http::{Request, Response};
use std::{
    convert::Infallible,
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tonic::{
    Status,
    body::Body,
    server::{Grpc, NamedService, ServerStreamingService, UnaryService},
};
use tonic_prost::ProstCodec;
use tower::Service;

#[derive(Clone, PartialEq, prost::Message)]
pub struct HealthCheckRequest {
    #[prost(string, tag = "1")]
    pub service: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct HealthCheckResponse {
    #[prost(enumeration = "ServingStatus", tag = "1")]
    pub status: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, prost::Enumeration)]
#[repr(i32)]
pub enum ServingStatus {
    Unknown = 0,
    Serving = 1,
    NotServing = 2,
    ServiceUnknown = 3,
}

#[derive(Clone)]
pub(crate) struct HealthService {
    pub state: Arc<GrpcState>,
}

impl NamedService for HealthService {
    const NAME: &'static str = "grpc.health.v1.Health";
}

impl Service<Request<Body>> for HealthService {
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
                "/grpc.health.v1.Health/Check" => {
                    let mut grpc = Grpc::new(ProstCodec::<HealthCheckResponse, HealthCheckRequest>::default());
                    let svc = CheckHandler { state };
                    Ok(grpc.unary(svc, req).await)
                }
                "/grpc.health.v1.Health/Watch" => {
                    let mut grpc = Grpc::new(ProstCodec::<HealthCheckResponse, HealthCheckRequest>::default());
                    let svc = WatchHandler { state };
                    Ok(grpc.server_streaming(svc, req).await)
                }
                _ => Ok(unimplemented_response()),
            }
        })
    }
}

struct CheckHandler {
    state: Arc<GrpcState>,
}

impl UnaryService<HealthCheckRequest> for CheckHandler {
    type Response = HealthCheckResponse;
    type Future = Pin<Box<dyn Future<Output = Result<tonic::Response<Self::Response>, Status>> + Send>>;

    fn call(&mut self, request: tonic::Request<HealthCheckRequest>) -> Self::Future {
        let state = self.state.clone();
        Box::pin(async move {
            let status = resolve_status(&state, &request.into_inner().service).await?;
            Ok(tonic::Response::new(HealthCheckResponse {
                status: status as i32,
            }))
        })
    }
}

struct WatchHandler {
    state: Arc<GrpcState>,
}

impl ServerStreamingService<HealthCheckRequest> for WatchHandler {
    type Response = HealthCheckResponse;
    type ResponseStream = Pin<Box<dyn Stream<Item = Result<HealthCheckResponse, Status>> + Send>>;
    type Future =
        Pin<Box<dyn Future<Output = Result<tonic::Response<Self::ResponseStream>, Status>> + Send>>;

    fn call(&mut self, request: tonic::Request<HealthCheckRequest>) -> Self::Future {
        let state = self.state.clone();
        Box::pin(async move {
            let service = request.into_inner().service;
            let initial = match resolve_status(&state, &service).await {
                Ok(s) => s,
                Err(_) => ServingStatus::ServiceUnknown,
            };
            let (tx, rx) = tokio::sync::mpsc::channel(4);
            let _ = tx
                .send(Ok(HealthCheckResponse {
                    status: initial as i32,
                }))
                .await;
            let poll_ms = state.options.ready_cache_ms.max(250);
            tokio::spawn(async move {
                let mut last = initial;
                let mut interval = tokio::time::interval(std::time::Duration::from_millis(poll_ms));
                interval.tick().await;
                loop {
                    tokio::select! {
                        _ = tx.closed() => break,
                        _ = interval.tick() => {
                            let next = match resolve_status(&state, &service).await {
                                Ok(s) => s,
                                Err(_) => ServingStatus::ServiceUnknown,
                            };
                            if next != last {
                                last = next;
                                if tx.send(Ok(HealthCheckResponse { status: next as i32 })).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }
            });
            let stream: Self::ResponseStream =
                Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx));
            Ok(tonic::Response::new(stream))
        })
    }
}

async fn resolve_status(state: &GrpcState, service: &str) -> Result<ServingStatus, Status> {
    if !service.is_empty() {
        let generation = state.current.load();
        let known = generation
            .reflection
            .services
            .iter()
            .any(|s| s == service);
        if !known {
            return Err(Status::not_found(format!("Unknown service `{service}`")));
        }
    }
    if state.check_ready().await {
        Ok(ServingStatus::Serving)
    } else {
        Ok(ServingStatus::NotServing)
    }
}

pub(crate) fn unimplemented_response() -> Response<Body> {
    let (parts, ()) = Status::unimplemented("Method not implemented")
        .into_http::<()>()
        .into_parts();
    Response::from_parts(parts, Body::empty())
}

/// Client helper for `grpc.health.v1.Health` (used by health checks & tests).
#[derive(Clone)]
pub struct HealthClient<T> {
    inner: tonic::client::Grpc<T>,
}

impl HealthClient<tonic::transport::Channel> {
    pub async fn connect<D>(dst: D) -> Result<Self, tonic::transport::Error>
    where
        D: TryInto<tonic::transport::Endpoint>,
        D::Error: Into<tonic::codegen::StdError>,
    {
        let conn = tonic::transport::Endpoint::new(dst)?.connect().await?;
        Ok(Self::new(conn))
    }
}

impl<T> HealthClient<T>
where
    T: tonic::client::GrpcService<tonic::body::Body>,
    T::Error: Into<tonic::codegen::StdError>,
    T::ResponseBody: tonic::codegen::Body<Data = bytes::Bytes> + Send + 'static,
    <T::ResponseBody as tonic::codegen::Body>::Error: Into<tonic::codegen::StdError> + Send,
{
    pub fn new(inner: T) -> Self {
        Self {
            inner: tonic::client::Grpc::new(inner),
        }
    }

    pub async fn check(
        &mut self,
        request: impl tonic::IntoRequest<HealthCheckRequest>,
    ) -> Result<tonic::Response<HealthCheckResponse>, Status> {
        self.inner
            .ready()
            .await
            .map_err(|e| Status::unknown(format!("Service not ready: {}", e.into())))?;
        let codec = ProstCodec::default();
        let path = http::uri::PathAndQuery::from_static("/grpc.health.v1.Health/Check");
        let mut req = request.into_request();
        req.extensions_mut()
            .insert(tonic::GrpcMethod::new("grpc.health.v1.Health", "Check"));
        self.inner.unary(req, path, codec).await
    }
}
