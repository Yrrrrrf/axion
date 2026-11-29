//! High-performance automatic REST API generator from database schemas.
//!
//! This facade crate re-exports [`axion_db`], [`axion_server`], and whichever pluggable
//! `axion-drivers/*` crates are enabled via Cargo features (`postgres`, `sqlite`, `turso`, `surrealql`).

pub use axion_db::{contract, driver, engine};
#[cfg(feature = "display")]
pub use axion_db::rust_type_name;
pub use axion_server::api;

/// Re-exported database driver plugins enabled by Cargo features.
pub mod drivers {
    #[cfg(feature = "postgres")]
    pub use axion_postgres as postgresql;
    #[cfg(feature = "sqlite")]
    pub use axion_sqlite as sqlite;
    #[cfg(feature = "surrealql")]
    pub use axion_surrealql as surrealql;
    #[cfg(feature = "turso")]
    pub use axion_turso as turso;
}

/// Convenience connection helpers on [`api::GeneratedApi`] for enabled driver plugins.
#[cfg(any(
    feature = "postgres",
    feature = "sqlite",
    feature = "turso",
    feature = "surrealql"
))]
#[async_trait::async_trait]
pub trait GeneratedApiConnectExt: Sized {
    #[cfg(feature = "postgres")]
    async fn connect_postgres(
        database_url: &str,
        schemas: Vec<String>,
    ) -> Result<Self, engine::EngineError>;

    #[cfg(feature = "postgres")]
    async fn connect_postgres_with_options(
        database_url: &str,
        schemas: Vec<String>,
        options: api::GeneratedOptions,
    ) -> Result<Self, engine::EngineError>;

    #[cfg(feature = "sqlite")]
    async fn connect_sqlite(
        database_url: &str,
        schemas: Vec<String>,
    ) -> Result<Self, engine::EngineError>;

    #[cfg(feature = "sqlite")]
    async fn connect_sqlite_with_options(
        database_url: &str,
        schemas: Vec<String>,
        options: api::GeneratedOptions,
    ) -> Result<Self, engine::EngineError>;

    #[cfg(feature = "turso")]
    async fn connect_turso(
        path: &str,
        schemas: Vec<String>,
    ) -> Result<Self, engine::EngineError>;

    #[cfg(feature = "turso")]
    async fn connect_turso_with_options(
        path: &str,
        schemas: Vec<String>,
        options: api::GeneratedOptions,
    ) -> Result<Self, engine::EngineError>;

    #[cfg(feature = "surrealql")]
    async fn connect_surreal(
        endpoint: &str,
        namespace: &str,
        database: &str,
        schemas: Vec<String>,
    ) -> Result<Self, engine::EngineError>;

    #[cfg(feature = "surrealql")]
    async fn connect_surreal_with_options(
        endpoint: &str,
        namespace: &str,
        database: &str,
        schemas: Vec<String>,
        options: api::GeneratedOptions,
    ) -> Result<Self, engine::EngineError>;
}

#[cfg(any(
    feature = "postgres",
    feature = "sqlite",
    feature = "turso",
    feature = "surrealql"
))]
#[async_trait::async_trait]
impl GeneratedApiConnectExt for api::GeneratedApi {
    #[cfg(feature = "postgres")]
    async fn connect_postgres(
        database_url: &str,
        schemas: Vec<String>,
    ) -> Result<Self, engine::EngineError> {
        Self::connect_postgres_with_options(database_url, schemas, api::GeneratedOptions::default())
            .await
    }

    #[cfg(feature = "postgres")]
    async fn connect_postgres_with_options(
        database_url: &str,
        schemas: Vec<String>,
        options: api::GeneratedOptions,
    ) -> Result<Self, engine::EngineError> {
        Self::connect_driver(
            &axion_postgres::PostgresDriver::default(),
            database_url,
            schemas,
            options,
        )
        .await
    }

    #[cfg(feature = "sqlite")]
    async fn connect_sqlite(
        database_url: &str,
        schemas: Vec<String>,
    ) -> Result<Self, engine::EngineError> {
        Self::connect_sqlite_with_options(database_url, schemas, api::GeneratedOptions::default())
            .await
    }

    #[cfg(feature = "sqlite")]
    async fn connect_sqlite_with_options(
        database_url: &str,
        schemas: Vec<String>,
        options: api::GeneratedOptions,
    ) -> Result<Self, engine::EngineError> {
        Self::connect_driver(
            &axion_sqlite::SqliteDriver::default(),
            database_url,
            schemas,
            options,
        )
        .await
    }

    #[cfg(feature = "turso")]
    async fn connect_turso(
        path: &str,
        schemas: Vec<String>,
    ) -> Result<Self, engine::EngineError> {
        Self::connect_turso_with_options(path, schemas, api::GeneratedOptions::default()).await
    }

    #[cfg(feature = "turso")]
    async fn connect_turso_with_options(
        path: &str,
        schemas: Vec<String>,
        options: api::GeneratedOptions,
    ) -> Result<Self, engine::EngineError> {
        Self::connect_driver(&axion_turso::TursoDriver, path, schemas, options).await
    }

    #[cfg(feature = "surrealql")]
    async fn connect_surreal(
        endpoint: &str,
        namespace: &str,
        database: &str,
        schemas: Vec<String>,
    ) -> Result<Self, engine::EngineError> {
        Self::connect_surreal_with_options(
            endpoint,
            namespace,
            database,
            schemas,
            api::GeneratedOptions::default(),
        )
        .await
    }

    #[cfg(feature = "surrealql")]
    async fn connect_surreal_with_options(
        endpoint: &str,
        namespace: &str,
        database: &str,
        schemas: Vec<String>,
        options: api::GeneratedOptions,
    ) -> Result<Self, engine::EngineError> {
        let driver = axion_surrealql::SurrealDriver {
            namespace: namespace.into(),
            database: database.into(),
        };
        Self::connect_driver(&driver, endpoint, schemas, options).await
    }
}

/// Everything needed to build and serve an Axion API in one import.
pub mod prelude {
    pub use axion_db::prelude::*;
    pub use axion_server::{
        Authorizer, DocsConfig, ExposurePolicy, GeneratedApi, GeneratedOptions, OpenApiContact,
        OpenApiLicense,
    };

    #[cfg(any(
        feature = "postgres",
        feature = "sqlite",
        feature = "turso",
        feature = "surrealql"
    ))]
    pub use crate::GeneratedApiConnectExt;

    #[cfg(feature = "postgres")]
    pub use axion_postgres::{PostgresAdapter, PostgresDriver, PostgresEngineExt};
    #[cfg(feature = "sqlite")]
    pub use axion_sqlite::{SqliteAdapter, SqliteDriver, SqliteEngineExt};
    #[cfg(feature = "surrealql")]
    pub use axion_surrealql::{SurrealAdapter, SurrealDriver, SurrealEngineExt};
    #[cfg(feature = "turso")]
    pub use axion_turso::{TursoAdapter, TursoDriver, TursoEngineExt};
}
