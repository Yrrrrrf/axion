//! Configuration, exposure policies, and auth/context hooks for [`crate::GrpcServer`].

use crate::error::status_from_code;
use axion_db::{
    contract::{ErrorCode, Relationship},
    engine::ExecutionContext,
    proto::ProtoLock,
};
pub use axion_db::exposure::{
    ExposurePolicy, OperationPredicate, ResourcePredicate, RoutinePredicate,
};
use std::{future::Future, path::PathBuf, pin::Pin, sync::Arc};
use tonic::{Status, metadata::MetadataMap};

/// Alias retained for callers importing `GrpcExposurePolicy` directly.
pub type GrpcExposurePolicy = ExposurePolicy;

/// Asynchronous gRPC metadata authorization hook called before RPC dispatch.
pub type GrpcAuthorizer = Arc<
    dyn for<'a> Fn(&'a MetadataMap) -> Pin<Box<dyn Future<Output = Result<(), Status>> + Send + 'a>>
        + Send
        + Sync,
>;

/// Asynchronous gRPC metadata extractor building an [`ExecutionContext`] (e.g. Postgres RLS
/// session variables or SurrealDB `$auth` tokens) per RPC.
pub type GrpcContextExtractor = Arc<
    dyn for<'a> Fn(
            &'a MetadataMap,
        )
            -> Pin<Box<dyn Future<Output = Result<ExecutionContext, Status>> + Send + 'a>>
        + Send
        + Sync,
>;

/// Runtime configuration for [`crate::GrpcServer`].
#[derive(Clone)]
pub struct GrpcOptions {
    pub default_limit: u64,
    pub max_limit: u64,
    pub max_message_bytes: usize,
    pub exposure: GrpcExposurePolicy,
    pub authorize: Option<GrpcAuthorizer>,
    pub authorize_admin: Option<GrpcAuthorizer>,
    pub context_extractor: Option<GrpcContextExtractor>,
    pub relationships: Vec<Relationship>,
    /// Mount Layer 1 (`axion.v1.EngineService`: dynamic CRUD, `$query` with `expand`, `Invoke`, `StreamList`).
    pub enable_engine_service: bool,
    /// Mount Layer 2 (`<Schema>Service`: schema-compiled typed Protobuf RPCs & streaming).
    pub enable_typed_services: bool,
    /// Mount `grpc.reflection.v1.ServerReflection` serving live descriptors for all mounted services.
    pub enable_reflection: bool,
    /// Mount `grpc.health.v1.Health` (`Check` + `Watch`).
    pub enable_health: bool,
    /// How long `Health::Check` reuses its last database ping, in milliseconds (`0` pings every time).
    pub ready_cache_ms: u64,
    /// Publish routines owned by a database extension (PostgreSQL's pgcrypto, pg_trgm, ...).
    pub include_extension_routines: bool,
    /// Publish routines marked restricted by the database (e.g. SurrealDB `PERMISSIONS NONE`).
    pub include_restricted_routines: bool,
    /// Protobuf package name for Layer 2 typed services (`axion.generated` by default).
    pub proto_package: String,
    /// Optional lockfile keeping Layer 2 Protobuf field tags stable across schema changes.
    pub proto_lock: Option<ProtoLock>,
    /// Optional on-disk path to load the initial [`ProtoLock`] from and persist updates on startup & `ReloadCache`.
    pub proto_lock_path: Option<PathBuf>,
}

impl Default for GrpcOptions {
    fn default() -> Self {
        Self {
            default_limit: 100,
            max_limit: 1000,
            max_message_bytes: 4 * 1024 * 1024,
            exposure: GrpcExposurePolicy::default(),
            authorize: None,
            authorize_admin: None,
            context_extractor: None,
            relationships: Vec::new(),
            enable_engine_service: true,
            enable_typed_services: true,
            enable_reflection: true,
            enable_health: true,
            ready_cache_ms: 1000,
            include_extension_routines: false,
            include_restricted_routines: false,
            proto_package: axion_db::proto::DEFAULT_PROTO_PACKAGE.into(),
            proto_lock: None,
            proto_lock_path: None,
        }
    }
}

impl GrpcOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn limits(mut self, default_limit: u64, max_limit: u64) -> Self {
        self.default_limit = default_limit;
        self.max_limit = max_limit;
        self
    }

    pub fn max_message_bytes(mut self, bytes: usize) -> Self {
        self.max_message_bytes = bytes;
        self
    }

    pub fn with_engine_service(mut self, enabled: bool) -> Self {
        self.enable_engine_service = enabled;
        self
    }

    pub fn with_typed_services(mut self, enabled: bool) -> Self {
        self.enable_typed_services = enabled;
        self
    }

    pub fn with_reflection(mut self, enabled: bool) -> Self {
        self.enable_reflection = enabled;
        self
    }

    pub fn with_health(mut self, enabled: bool) -> Self {
        self.enable_health = enabled;
        self
    }

    pub fn ready_cache_ms(mut self, ms: u64) -> Self {
        self.ready_cache_ms = ms;
        self
    }

    pub fn with_extension_routines(mut self, enabled: bool) -> Self {
        self.include_extension_routines = enabled;
        self
    }

    pub fn with_restricted_routines(mut self, enabled: bool) -> Self {
        self.include_restricted_routines = enabled;
        self
    }

    pub fn proto_package(mut self, package: impl Into<String>) -> Self {
        self.proto_package = package.into();
        self
    }

    pub fn with_proto_lock(mut self, lock: ProtoLock) -> Self {
        self.proto_lock = Some(lock);
        self
    }

    pub fn with_proto_lock_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.proto_lock_path = Some(path.into());
        self
    }

    pub fn exposure(mut self, exposure: GrpcExposurePolicy) -> Self {
        self.exposure = exposure;
        self
    }

    /// Expose all resources as read-only: disables create, update, delete, and routine RPCs.
    pub fn read_only(mut self) -> Self {
        self.exposure = self.exposure.read_only();
        self
    }

    /// Exclude resources by name (matches `table` or `schema.table`).
    pub fn exclude_resources<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.exposure = self.exposure.exclude_resources(names);
        self
    }

    /// Exclude entire schemas from resource and routine exposure.
    pub fn exclude_schemas<I, S>(mut self, schemas: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.exposure = self.exposure.exclude_schemas(schemas);
        self
    }

    pub fn authorize(mut self, hook: GrpcAuthorizer) -> Self {
        self.authorize = Some(hook);
        self
    }

    pub fn authorize_admin(mut self, hook: GrpcAuthorizer) -> Self {
        self.authorize_admin = Some(hook);
        self
    }

    pub fn context_extractor(mut self, extractor: GrpcContextExtractor) -> Self {
        self.context_extractor = Some(extractor);
        self
    }

    /// Require a matching `authorization: Bearer <secret>` metadata header on every RPC.
    pub fn require_bearer_secret(self, secret: impl Into<String>) -> Self {
        let expected = format!("Bearer {}", secret.into());
        self.authorize(Arc::new(move |metadata: &MetadataMap| {
            let ok = metadata
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|h| h == expected);
            Box::pin(async move {
                if ok {
                    Ok(())
                } else {
                    Err(status_from_code(
                        ErrorCode::Unauthenticated,
                        "Missing or invalid bearer token",
                    ))
                }
            })
        }))
    }

    /// Forward `authorization: Bearer <token>` metadata into [`ExecutionContext::token`]
    /// (for database-level record auth such as SurrealDB `$auth`).
    pub fn forward_bearer_token(self) -> Self {
        self.context_extractor(Arc::new(|metadata: &MetadataMap| {
            let token = metadata
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.strip_prefix("Bearer "))
                .filter(|t| !t.is_empty())
                .map(str::to_owned);
            Box::pin(async move {
                let mut ctx = ExecutionContext::new();
                if let Some(t) = token {
                    ctx = ctx.with_token(t);
                }
                Ok(ctx)
            })
        }))
    }
}
