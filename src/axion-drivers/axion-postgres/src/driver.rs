//! The `postgres://` driver: pool setup and the [`Engine`] extension.

use crate::{adapter::PostgresAdapter, error::sqlx_err};
use async_trait::async_trait;
use axion_db::{
    driver::{Driver, PoolConfig},
    engine::{BackendAdapter, Engine, EngineError},
};
use futures::future::BoxFuture;
use sqlx::{Connection, PgPool, Postgres, Transaction, postgres::PgPoolOptions};
use std::{sync::Arc, time::Duration};

/// Pluggable [`Driver`] factory for PostgreSQL (`postgresql://` and `postgres://`).
///
/// Pool sizing tip: for HTTP concurrency `C`, size [`Self::max_connections`] to `>= min(C, PG max_connections)`
/// (typically `16..=64` on local/VPC deployments) so requests do not queue on `pool.acquire()`.
#[derive(Debug, Clone, Default)]
pub struct PostgresDriver {
    pool: PoolConfig,
}

impl PostgresDriver {
    pub fn new() -> Self {
        Self::default()
    }
}

/// With `test_before_acquire` unset, only a connection idle for longer than this is pinged
/// before reuse. Busy pools skip the round-trip; a pool left idle across a database restart
/// still replaces its dead connections.
const PING_AFTER_IDLE: Duration = Duration::from_secs(1);

axion_db::impl_pool_config_builders!(PostgresDriver, pool);

#[async_trait]
impl Driver for PostgresDriver {
    fn name(&self) -> &'static str {
        "postgresql"
    }
    fn schemes(&self) -> &'static [&'static str] {
        &["postgresql", "postgres"]
    }
    async fn connect(&self, url: &str) -> Result<Arc<dyn BackendAdapter>, EngineError> {
        let mut opts = PgPoolOptions::new();
        if let Some(max) = self.pool.max_connections {
            opts = opts.max_connections(max);
        }
        if let Some(min) = self.pool.min_connections {
            opts = opts.min_connections(min);
        }
        if let Some(timeout) = self.pool.acquire_timeout {
            opts = opts.acquire_timeout(timeout);
        }
        if let Some(timeout) = self.pool.idle_timeout {
            opts = opts.idle_timeout(timeout);
        }
        if let Some(lifetime) = self.pool.max_lifetime {
            opts = opts.max_lifetime(lifetime);
        }
        opts = match self.pool.test_before_acquire {
            Some(test) => opts.test_before_acquire(test),
            None => opts
                .test_before_acquire(false)
                .before_acquire(|conn, meta| {
                    Box::pin(async move {
                        if meta.idle_for > PING_AFTER_IDLE {
                            conn.ping().await?;
                        }
                        Ok(true)
                    })
                }),
        };
        let pool = opts.connect(url).await.map_err(sqlx_err)?;
        Ok(Arc::new(PostgresAdapter::new(pool)))
    }
}

/// Extension methods adding PostgreSQL constructors, pool access, and native transactions onto [`Engine`].
#[async_trait]
pub trait PostgresEngineExt {
    async fn postgres(pool: PgPool, namespaces: Vec<String>) -> Result<Engine, EngineError>;
    fn pg_pool(&self) -> Option<&PgPool>;
    async fn begin_pg_tx(&self) -> Result<Transaction<'_, Postgres>, EngineError>;
    async fn pg_transaction<T: Send, F>(&self, f: F) -> Result<T, EngineError>
    where
        F: for<'a> FnOnce(
                &'a mut Transaction<'_, Postgres>,
            ) -> BoxFuture<'a, Result<T, EngineError>>
            + Send;
}

#[async_trait]
impl PostgresEngineExt for Engine {
    async fn postgres(pool: PgPool, namespaces: Vec<String>) -> Result<Engine, EngineError> {
        Engine::discover(Arc::new(PostgresAdapter::new(pool)), namespaces, "default").await
    }
    fn pg_pool(&self) -> Option<&PgPool> {
        self.adapter::<PostgresAdapter>().map(PostgresAdapter::pool)
    }
    async fn begin_pg_tx(&self) -> Result<Transaction<'_, Postgres>, EngineError> {
        let pool = self
            .pg_pool()
            .ok_or_else(|| EngineError::Unsupported("Engine is not backed by PostgreSQL".into()))?;
        pool.begin().await.map_err(sqlx_err)
    }
    async fn pg_transaction<T: Send, F>(&self, f: F) -> Result<T, EngineError>
    where
        F: for<'a> FnOnce(
                &'a mut Transaction<'_, Postgres>,
            ) -> BoxFuture<'a, Result<T, EngineError>>
            + Send,
    {
        let mut tx = self.begin_pg_tx().await?;
        match f(&mut tx).await {
            Ok(value) => {
                tx.commit().await.map_err(sqlx_err)?;
                Ok(value)
            }
            Err(error) => {
                let _ = tx.rollback().await;
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::CastMap;
    use crate::cache::ResourceMeta;
    use crate::error::sqlx_err;
    use crate::query::read::resolve_projection;
    use axion_db::contract::{Column, LogicalType};
    use axion_db::{contract::Resource, engine::EngineError};
    use std::time::Duration;

    #[test]
    fn pool_timeout_maps_to_transient() {
        let err = sqlx_err(sqlx::Error::PoolTimedOut);
        assert!(matches!(err, EngineError::Transient(_)));
    }

    #[test]
    fn postgres_driver_builder_sets_pool_options() {
        let driver = PostgresDriver::new()
            .max_connections(32)
            .min_connections(4)
            .acquire_timeout(Duration::from_secs(5))
            .idle_timeout(Duration::from_secs(60))
            .max_lifetime(Duration::from_secs(600))
            .test_before_acquire(false);
        assert_eq!(driver.pool.max_connections, Some(32));
        assert_eq!(driver.pool.min_connections, Some(4));
        assert_eq!(driver.pool.acquire_timeout, Some(Duration::from_secs(5)));
        assert_eq!(driver.pool.idle_timeout, Some(Duration::from_secs(60)));
        assert_eq!(driver.pool.max_lifetime, Some(Duration::from_secs(600)));
        assert_eq!(driver.pool.test_before_acquire, Some(false));
    }

    #[test]
    fn resource_meta_sql_decodes_binary_and_falls_back_on_decimal_and_duration() {
        let mut resource = Resource {
            name: "items".into(),
            schema: "public".into(),
            columns: vec![
                Column {
                    name: "id".into(),
                    logical_type: LogicalType {
                        kind: "integer".into(),
                        nullable: false,
                        ..LogicalType::default()
                    },
                    is_pk: true,
                    ..Column::default()
                },
                Column {
                    name: "payload".into(),
                    logical_type: LogicalType {
                        kind: "binary".into(),
                        ..LogicalType::default()
                    },
                    ..Column::default()
                },
            ],
            primary_key_columns: vec!["id".into()],
            ..Resource::default()
        };
        let mut casts = CastMap::new();
        casts.insert("id".into(), ("\"pg_catalog\".\"int4\"".into(), ','));

        // Top-level binary MUST stay on SQL-side RawJson fast path with qualified ORDER BY!
        let meta = ResourceMeta::build(&resource, casts.clone());
        assert!(!meta.needs_rust_decode);
        assert!(meta.needs_value_decode);
        assert_eq!(&*meta.quoted_table, "\"public\".\"items\"");
        assert!(meta.select_list.contains(
            "translate(replace(encode(\"payload\", 'base64'), E'\\n', ''), '+/', '-_') AS \"payload\""
        ));
        assert!(
            meta.default_list_raw_sql
                .as_deref()
                .unwrap()
                .contains("ORDER BY \"public\".\"items\".\"id\" ASC")
        );
        assert!(
            meta.default_list_raw_sql
                .as_deref()
                .unwrap()
                .contains("json_agg(t)")
        );
        assert!(meta.pk_delete_sql.is_some());

        // Decimal MUST fall back to Rust decoding so NaN rejection and exponent normalization
        // match the shaped path identically.
        resource.columns.push(Column {
            name: "price".into(),
            logical_type: LogicalType {
                kind: "decimal".into(),
                ..LogicalType::default()
            },
            ..Column::default()
        });
        let dec_meta = ResourceMeta::build(&resource, casts.clone());
        assert!(dec_meta.needs_rust_decode);
        assert!(dec_meta.needs_value_decode);
        assert!(dec_meta.pk_lookup_raw_sql.is_none());
        assert!(dec_meta.default_list_raw_sql.is_none());

        // Top-level duration (interval) MUST also fall back to Rust decoding
        resource.columns.push(Column {
            name: "elapsed".into(),
            logical_type: LogicalType {
                kind: "duration".into(),
                ..LogicalType::default()
            },
            ..Column::default()
        });
        let dur_meta = ResourceMeta::build(&resource, casts);
        assert!(dur_meta.needs_rust_decode);
        assert!(dur_meta.needs_value_decode);
        assert!(dur_meta.pk_lookup_raw_sql.is_none());
        assert!(dur_meta.default_list_raw_sql.is_none());
        assert!(dur_meta.pk_delete_sql.is_some());

        // Track C: projecting only ["id", "payload"] excludes `price` and `elapsed`, re-enabling RawJson!
        let (proj_sql, proj_needs_rust) = resolve_projection(
            &resource,
            &dur_meta,
            &[vec!["id".into()], vec!["payload".into()]],
        )
        .unwrap();
        assert!(!proj_needs_rust);
        assert!(proj_sql.contains("\"id\", translate(replace(encode(\"payload\""));

        // Projecting `price` or `elapsed` requires Rust decoding
        let (_, dec_proj_needs_rust) = resolve_projection(
            &resource,
            &dur_meta,
            &[vec!["id".into()], vec!["price".into()]],
        )
        .unwrap();
        assert!(dec_proj_needs_rust);

        let (_, dur_proj_needs_rust) = resolve_projection(
            &resource,
            &dur_meta,
            &[vec!["id".into()], vec!["elapsed".into()]],
        )
        .unwrap();
        assert!(dur_proj_needs_rust);
    }
}
