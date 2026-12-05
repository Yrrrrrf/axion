//! High-performance automatic REST API generator from database schemas.
//!
//! This facade crate re-exports [`axion_db`], [`axion_server`], optional procedural macros
//! (`macros` feature), and whichever pluggable `axion-drivers/*` crates are enabled via Cargo
//! features (`postgres`, `sqlite`, `turso`, `surrealql`).

pub use axion_db::{Language, rust_type_name};
pub use axion_db::{contract, driver, engine, naming, proto, resource};
#[cfg(feature = "grpc")]
pub use axion_grpc as grpc;
#[cfg(feature = "macros")]
pub use axion_macros::{AxionResource, axion_authorizer, axion_context, axion_routine};
pub use axion_server::api;

/// Internal re-exports consumed by `axion-macros` expansions.
/// Not part of the public SemVer API.
#[doc(hidden)]
pub mod __private {
    pub use axion_db::{
        contract::{RecordRef, ResourceId},
        engine::{Engine, EngineError, ExecutionContext},
        resource::AxionResource,
    };
    pub use axion_server::{Authorizer, ContextExtractor};
    pub use axum::{http::request::Parts, response::Response};
    pub use serde::{Serialize, de::DeserializeOwned};
    pub use serde_json;
    pub use std::{boxed::Box, clone::Clone, future::Future, pin::Pin, sync::Arc};
}

/// Re-exported database driver plugins enabled by Cargo features.
pub mod drivers {
    #[cfg(feature = "mssql")]
    pub use axion_mssql as mssql;
    #[cfg(feature = "postgres")]
    pub use axion_postgres as postgresql;
    #[cfg(feature = "sqlite")]
    pub use axion_sqlite as sqlite;
    #[cfg(feature = "surrealql")]
    pub use axion_surrealql as surrealql;
    #[cfg(feature = "turso")]
    pub use axion_turso as turso;
}

#[cfg(any(
    feature = "postgres",
    feature = "sqlite",
    feature = "turso",
    feature = "surrealql",
    feature = "mssql"
))]
macro_rules! define_connect_ext {
    (
        $(
            #[cfg(feature = $feat:literal)]
            $connect:ident / $connect_opts:ident ( $($arg:ident : $ty:ty),+ ) => ($driver:expr, $url:expr);
        )+
    ) => {
        /// Convenience connection helpers on [`api::GeneratedApi`] for enabled driver plugins.
        #[async_trait::async_trait]
        pub trait GeneratedApiConnectExt: Sized {
            $(
                #[cfg(feature = $feat)]
                async fn $connect(
                    $($arg: $ty,)+
                    schemas: Vec<String>,
                ) -> Result<Self, engine::EngineError>;

                #[cfg(feature = $feat)]
                async fn $connect_opts(
                    $($arg: $ty,)+
                    schemas: Vec<String>,
                    options: api::GeneratedOptions,
                ) -> Result<Self, engine::EngineError>;
            )+
        }

        #[async_trait::async_trait]
        impl GeneratedApiConnectExt for api::GeneratedApi {
            $(
                #[cfg(feature = $feat)]
                async fn $connect(
                    $($arg: $ty,)+
                    schemas: Vec<String>,
                ) -> Result<Self, engine::EngineError> {
                    Self::$connect_opts($($arg,)+ schemas, api::GeneratedOptions::default()).await
                }

                #[cfg(feature = $feat)]
                async fn $connect_opts(
                    $($arg: $ty,)+
                    schemas: Vec<String>,
                    options: api::GeneratedOptions,
                ) -> Result<Self, engine::EngineError> {
                    let driver = $driver;
                    Self::connect_driver(&driver, $url, schemas, options).await
                }
            )+
        }
    };
}

#[cfg(any(
    feature = "postgres",
    feature = "sqlite",
    feature = "turso",
    feature = "surrealql",
    feature = "mssql"
))]
define_connect_ext! {
    #[cfg(feature = "postgres")]
    connect_postgres / connect_postgres_with_options(database_url: &str) => (
        axion_postgres::PostgresDriver::default(),
        database_url
    );
    #[cfg(feature = "sqlite")]
    connect_sqlite / connect_sqlite_with_options(database_url: &str) => (
        axion_sqlite::SqliteDriver::default(),
        database_url
    );
    #[cfg(feature = "turso")]
    connect_turso / connect_turso_with_options(path: &str) => (
        axion_turso::TursoDriver,
        path
    );
    #[cfg(feature = "surrealql")]
    connect_surreal / connect_surreal_with_options(endpoint: &str, namespace: &str, database: &str) => (
        axion_surrealql::SurrealDriver {
            namespace: namespace.into(),
            database: database.into(),
        },
        endpoint
    );
    #[cfg(feature = "mssql")]
    connect_mssql / connect_mssql_with_options(database_url: &str) => (
        axion_mssql::MssqlDriver::default(),
        database_url
    );
}

/// Everything needed to build and serve an Axion API in one import.
pub mod prelude {
    pub use axion_db::prelude::*;
    #[cfg(feature = "grpc")]
    pub use axion_grpc::{
        EngineServiceClient, GrpcAuthorizer, GrpcContextExtractor, GrpcExposurePolicy, GrpcOptions,
        GrpcServer, HealthClient, ProtoLock,
    };
    #[cfg(feature = "macros")]
    pub use axion_macros::{AxionResource, axion_authorizer, axion_context, axion_routine};
    pub use axion_server::{
        Authorizer, ContextExtractor, DocsConfig, ExposurePolicy, GeneratedApi, GeneratedOptions,
        OpenApiContact, OpenApiLicense, OpenApiSecurityScheme,
    };
    pub use axum::{
        http::{StatusCode, request::Parts},
        response::{IntoResponse, Response},
    };

    #[cfg(any(
        feature = "postgres",
        feature = "sqlite",
        feature = "turso",
        feature = "surrealql",
        feature = "mssql"
    ))]
    pub use crate::GeneratedApiConnectExt;

    #[cfg(feature = "mssql")]
    pub use axion_mssql::{MssqlAdapter, MssqlDriver, MssqlEngineExt};
    #[cfg(feature = "postgres")]
    pub use axion_postgres::{PostgresAdapter, PostgresDriver, PostgresEngineExt};
    #[cfg(feature = "sqlite")]
    pub use axion_sqlite::{SqliteAdapter, SqliteDriver, SqliteEngineExt};
    #[cfg(feature = "surrealql")]
    pub use axion_surrealql::{SurrealAdapter, SurrealDriver, SurrealEngineExt};
    #[cfg(feature = "turso")]
    pub use axion_turso::{TursoAdapter, TursoDriver, TursoEngineExt};
}
