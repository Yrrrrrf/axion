//! Driver-agnostic gRPC transport runtime for Axion.
//!
//! Pairs two complementary layers over one [`axion_db::engine::Engine`]:
//! - **Layer 1 (`axion.v1.EngineService`):** dynamic CRUD, `StreamList`, `$query` (with `expand`
//!   graph traversals and sparse `projection`), `Invoke` (PostgreSQL & SurrealDB `fn::*` routines),
//!   and `ReloadCache`.
//! - **Layer 2 (`<Schema>Service`):** schema-compiled typed Protobuf3 unary & server-streaming RPCs
//!   with zero recompilation, backed by [`ProtoPlan`] and [`ProtoLock`].
//! - **Standard gRPC services:** `grpc.health.v1.Health` and `grpc.reflection.v1.ServerReflection`.

mod cursor;
mod descriptor;
pub mod dynamic;
pub mod engine_service;
pub mod error;
pub mod health;
pub mod options;
pub mod reflection;
mod server;
mod wire;

pub use axion_db::proto::{DEFAULT_PROTO_PACKAGE, EnumLock, MessageLock, ProtoLock, ProtoPlan};
pub use engine_service::EngineServiceClient;
pub use error::{ERROR_CODE_HEADER, grpc_code, status_from_code, status_from_error};
pub use health::{HealthCheckRequest, HealthCheckResponse, HealthClient, ServingStatus};
pub use options::{
    GrpcAuthorizer, GrpcContextExtractor, GrpcExposurePolicy, GrpcOptions, OperationPredicate,
    ResourcePredicate, RoutinePredicate,
};
pub use server::GrpcServer;
