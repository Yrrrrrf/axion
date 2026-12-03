//! The `sqlite://` driver: pool setup and the [`Engine`] extension.

use crate::{adapter::SqliteAdapter, error::sqlx_err};
use async_trait::async_trait;
use axion_db::{
    driver::{Driver, PoolConfig},
    engine::{BackendAdapter, Engine, EngineError},
};
use futures::future::BoxFuture;
use sqlx::{Sqlite, SqlitePool, Transaction, sqlite::SqlitePoolOptions};
use std::sync::Arc;

/// Pluggable [`Driver`] factory for SQLite (`sqlite://`).
#[derive(Debug, Clone, Default)]
pub struct SqliteDriver {
    pool: PoolConfig,
}

impl SqliteDriver {
    pub fn new() -> Self {
        Self::default()
    }
}

// An in-memory database always uses exactly one long-lived connection; only
// `acquire_timeout` applies to it.
axion_db::impl_pool_config_builders!(SqliteDriver, pool);

#[async_trait]
impl Driver for SqliteDriver {
    fn name(&self) -> &'static str {
        "sqlite"
    }
    fn schemes(&self) -> &'static [&'static str] {
        &["sqlite"]
    }
    async fn connect(&self, url: &str) -> Result<Arc<dyn BackendAdapter>, EngineError> {
        let mut opts = SqlitePoolOptions::new();
        let pool = if url.contains(":memory:") {
            opts = opts
                .max_connections(1)
                .idle_timeout(None)
                .max_lifetime(None);
            if let Some(timeout) = self.pool.acquire_timeout {
                opts = opts.acquire_timeout(timeout);
            }
            opts.connect(url).await.map_err(sqlx_err)?
        } else {
            opts = opts.max_connections(self.pool.max_connections.unwrap_or(16));
            if let Some(min) = self.pool.min_connections {
                opts = opts.min_connections(min);
            }
            // A file-backed connection has no server that can drop it, so the ping before
            // each checkout only costs throughput. Callers can still turn it on.
            opts = opts.test_before_acquire(self.pool.test_before_acquire.unwrap_or(false));
            if let Some(timeout) = self.pool.acquire_timeout {
                opts = opts.acquire_timeout(timeout);
            }
            if let Some(timeout) = self.pool.idle_timeout {
                opts = opts.idle_timeout(timeout);
            }
            if let Some(lifetime) = self.pool.max_lifetime {
                opts = opts.max_lifetime(lifetime);
            }
            let pool = opts.connect(url).await.map_err(sqlx_err)?;
            // Enable WAL + NORMAL sync on file-backed SQLite so concurrent readers don't block.
            let _ = sqlx::query("PRAGMA journal_mode = WAL;")
                .execute(&pool)
                .await;
            let _ = sqlx::query("PRAGMA synchronous = NORMAL;")
                .execute(&pool)
                .await;
            pool
        };
        Ok(Arc::new(SqliteAdapter(pool)))
    }
}

/// Extension methods adding SQLite constructors, pool access, and native transactions onto [`Engine`].
#[async_trait]
pub trait SqliteEngineExt {
    async fn sqlite(pool: SqlitePool, namespaces: Vec<String>) -> Result<Engine, EngineError>;
    fn sqlite_pool(&self) -> Option<&SqlitePool>;
    async fn begin_sqlite_tx(&self) -> Result<Transaction<'_, Sqlite>, EngineError>;
    async fn sqlite_transaction<T: Send, F>(&self, f: F) -> Result<T, EngineError>
    where
        F: for<'a> FnOnce(&'a mut Transaction<'_, Sqlite>) -> BoxFuture<'a, Result<T, EngineError>>
            + Send;
}

#[async_trait]
impl SqliteEngineExt for Engine {
    async fn sqlite(pool: SqlitePool, namespaces: Vec<String>) -> Result<Engine, EngineError> {
        Engine::discover(Arc::new(SqliteAdapter(pool)), namespaces, "default").await
    }
    fn sqlite_pool(&self) -> Option<&SqlitePool> {
        self.adapter::<SqliteAdapter>().map(|a| &a.0)
    }
    async fn begin_sqlite_tx(&self) -> Result<Transaction<'_, Sqlite>, EngineError> {
        let pool = self
            .sqlite_pool()
            .ok_or_else(|| EngineError::Unsupported("Engine is not backed by SQLite".into()))?;
        pool.begin().await.map_err(sqlx_err)
    }
    async fn sqlite_transaction<T: Send, F>(&self, f: F) -> Result<T, EngineError>
    where
        F: for<'a> FnOnce(&'a mut Transaction<'_, Sqlite>) -> BoxFuture<'a, Result<T, EngineError>>
            + Send,
    {
        let mut tx = self.begin_sqlite_tx().await?;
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

    use axion_db::{driver::Driver, engine::EngineError};

    use serde_json::Value;

    use crate::error::sqlx_err;

    #[test]
    fn pool_timeout_maps_to_transient() {
        let err = sqlx_err(sqlx::Error::PoolTimedOut);
        assert!(matches!(err, EngineError::Transient(_)));
    }

    #[tokio::test]
    async fn sqlite_driver_memory_url_preserves_state_across_queries() {
        let driver = SqliteDriver::new().max_connections(8);
        let adapter = driver
            .connect("sqlite::memory:")
            .await
            .expect("connect to sqlite::memory:");
        adapter
            .exec_raw(
                "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
                Value::Null,
            )
            .await
            .expect("create table");
        adapter
            .exec_raw(
                "INSERT INTO items (id, name) VALUES (1, 'alpha')",
                Value::Null,
            )
            .await
            .expect("insert row");
        let graph = adapter
            .discover(&["main".into()], "default")
            .await
            .expect("discover schema");
        assert!(
            graph.resources.iter().any(|r| r.name == "items"),
            "in-memory table must persist across pool acquisitions"
        );
    }
}
