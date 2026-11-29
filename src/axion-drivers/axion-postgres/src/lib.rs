//! PostgreSQL driver plugin for Axion: catalog discovery, query execution, codecs, and connection pool adapter.

pub(crate) mod backend;
pub(crate) mod catalog;

use axion_db::{
    contract::{Operation, Relationship, Resource, Routine, SchemaGraph, Traverse},
    driver::Driver,
    engine::{
        BackendAdapter, BackendResult, BackendTransaction, Engine, EngineError, ExecutionContext,
    },
};
use async_trait::async_trait;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction, postgres::PgPoolOptions};
use std::{any::Any, sync::Arc, time::Duration};

/// Map a [`sqlx::Error`] into [`EngineError`] (detecting SQLSTATE constraint violations and
/// retryable concurrency/pool failures).
pub(crate) fn sqlx_err(error: sqlx::Error) -> EngineError {
    if matches!(error, sqlx::Error::PoolTimedOut) {
        return EngineError::transient("Connection pool timed out");
    }
    if let Some(db_err) = error.as_database_error() {
        if db_err.is_unique_violation()
            || db_err.is_foreign_key_violation()
            || db_err.is_check_violation()
            || db_err.code().is_some_and(|c| c.starts_with("23"))
        {
            return EngineError::Conflict;
        }
        if db_err
            .code()
            .is_some_and(|c| matches!(c.as_ref(), "40001" | "40P01" | "55P03"))
        {
            return EngineError::transient(db_err.message());
        }
    }
    EngineError::backend(error)
}

/// PostgreSQL implementation of [`BackendAdapter`].
#[derive(Clone)]
pub struct PostgresAdapter(pub PgPool);

/// Pluggable [`Driver`] factory for PostgreSQL (`postgresql://` and `postgres://`).
#[derive(Debug, Clone, Default)]
pub struct PostgresDriver {
    max_connections: Option<u32>,
    min_connections: Option<u32>,
    acquire_timeout: Option<Duration>,
    idle_timeout: Option<Duration>,
    max_lifetime: Option<Duration>,
}

impl PostgresDriver {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn max_connections(mut self, max: u32) -> Self {
        self.max_connections = Some(max);
        self
    }
    pub fn min_connections(mut self, min: u32) -> Self {
        self.min_connections = Some(min);
        self
    }
    pub fn acquire_timeout(mut self, timeout: Duration) -> Self {
        self.acquire_timeout = Some(timeout);
        self
    }
    pub fn idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = Some(timeout);
        self
    }
    pub fn max_lifetime(mut self, lifetime: Duration) -> Self {
        self.max_lifetime = Some(lifetime);
        self
    }
}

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
        if let Some(max) = self.max_connections {
            opts = opts.max_connections(max);
        }
        if let Some(min) = self.min_connections {
            opts = opts.min_connections(min);
        }
        if let Some(timeout) = self.acquire_timeout {
            opts = opts.acquire_timeout(timeout);
        }
        if let Some(timeout) = self.idle_timeout {
            opts = opts.idle_timeout(timeout);
        }
        if let Some(lifetime) = self.max_lifetime {
            opts = opts.max_lifetime(lifetime);
        }
        let pool = opts.connect(url).await.map_err(sqlx_err)?;
        Ok(Arc::new(PostgresAdapter(pool)))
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
        Engine::discover(Arc::new(PostgresAdapter(pool)), namespaces, "default").await
    }
    fn pg_pool(&self) -> Option<&PgPool> {
        self.adapter::<PostgresAdapter>().map(|a| &a.0)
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

struct PgUnit(Transaction<'static, Postgres>);

#[async_trait]
impl BackendAdapter for PostgresAdapter {
    async fn discover(
        &self,
        namespaces: &[String],
        source: &str,
    ) -> Result<SchemaGraph, EngineError> {
        catalog::discover(&self.0, namespaces, source).await
    }
    async fn begin(&self) -> Result<Box<dyn BackendTransaction>, EngineError> {
        Ok(Box::new(PgUnit(self.0.begin().await.map_err(sqlx_err)?)))
    }
    async fn begin_with(
        &self,
        ctx: &ExecutionContext,
    ) -> Result<Box<dyn BackendTransaction>, EngineError> {
        let mut tx = self.0.begin().await.map_err(sqlx_err)?;
        for (key, value) in &ctx.session {
            let rendered = match value {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            sqlx::query("SELECT set_config($1, $2, true)")
                .bind(key)
                .bind(rendered)
                .execute(&mut *tx)
                .await
                .map_err(sqlx_err)?;
        }
        Ok(Box::new(PgUnit(tx)))
    }
    async fn execute_direct(
        &self,
        resource: &Resource,
        operation: &Operation,
        ctx: &ExecutionContext,
    ) -> Option<Result<BackendResult, EngineError>> {
        if operation.kind != "read" || !ctx.session.is_empty() {
            return None;
        }
        let mut conn = match self.0.acquire().await {
            Ok(conn) => conn,
            Err(err) => return Some(Err(sqlx_err(err))),
        };
        Some(backend::execute(&mut conn, resource, operation).await)
    }
    async fn exec_raw(&self, query: &str, _params: Value) -> Result<Value, EngineError> {
        let rows_affected = sqlx::query(query)
            .execute(&self.0)
            .await
            .map_err(sqlx_err)?
            .rows_affected();
        Ok(json!({ "rows_affected": rows_affected }))
    }
    async fn ping(&self) -> bool {
        sqlx::query("SELECT 1").execute(&self.0).await.is_ok()
    }
    fn fork(&self) -> Result<Arc<dyn BackendAdapter>, EngineError> {
        Ok(Arc::new(self.clone()))
    }
    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }
}

#[async_trait]
impl BackendTransaction for PgUnit {
    async fn execute(
        &mut self,
        r: &Resource,
        op: &Operation,
    ) -> Result<BackendResult, EngineError> {
        backend::execute(&mut self.0, r, op).await
    }
    async fn traverse(
        &mut self,
        source: &Resource,
        target: &Resource,
        b: Option<&Resource>,
        rel: &Relationship,
        op: &Traverse,
    ) -> Result<Vec<Value>, EngineError> {
        backend::traverse(&mut self.0, source, target, b, rel, op).await
    }
    async fn invoke(&mut self, r: &Routine, args: Value) -> Result<Value, EngineError> {
        backend::invoke(&mut self.0, r, args).await
    }
    async fn commit(self: Box<Self>) -> Result<(), EngineError> {
        self.0.commit().await.map_err(sqlx_err)
    }
    async fn rollback(self: Box<Self>) -> Result<(), EngineError> {
        self.0.rollback().await.map_err(sqlx_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            .max_lifetime(Duration::from_secs(600));
        assert_eq!(driver.max_connections, Some(32));
        assert_eq!(driver.min_connections, Some(4));
        assert_eq!(driver.acquire_timeout, Some(Duration::from_secs(5)));
        assert_eq!(driver.idle_timeout, Some(Duration::from_secs(60)));
        assert_eq!(driver.max_lifetime, Some(Duration::from_secs(600)));
    }
}
