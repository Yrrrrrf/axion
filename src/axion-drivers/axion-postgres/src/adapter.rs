//! [`PostgresAdapter`]: discovery, transactions and the direct read paths.

use crate::{
    cache::{MetaCache, ResourceMeta, RoutineCache},
    discover::discover_with_casts,
    error::sqlx_err,
    query::execute::execute_with_cache,
    transaction::PgUnit,
};
use async_trait::async_trait;
use axion_db::{
    contract::{Operation, Resource, SchemaGraph},
    engine::{BackendAdapter, BackendResult, BackendTransaction, EngineError, ExecutionContext},
    sql::session_value,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{
    any::Any,
    collections::HashMap,
    sync::{Arc, RwLock},
};

/// PostgreSQL implementation of [`BackendAdapter`].
#[derive(Clone)]
pub struct PostgresAdapter {
    pool: PgPool,
    meta: MetaCache,
    routines: RoutineCache,
}

impl PostgresAdapter {
    /// Construct a new adapter with fresh empty per-resource and routine metadata caches.
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            meta: Arc::new(RwLock::new(HashMap::new())),
            routines: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Borrow the underlying [`PgPool`].
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
}

#[async_trait]
impl BackendAdapter for PostgresAdapter {
    fn pool_status(&self) -> Option<(u64, u64)> {
        let total = u64::from(self.pool.size());
        let idle = u64::try_from(self.pool.num_idle())
            .unwrap_or(total)
            .min(total);
        Some((total - idle, idle))
    }
    async fn discover(
        &self,
        namespaces: &[String],
        source: &str,
    ) -> Result<SchemaGraph, EngineError> {
        let (graph, mut bulk_casts, bulk_routine_casts) =
            discover_with_casts(&self.pool, namespaces, source).await?;
        let mut entries: HashMap<String, HashMap<String, Arc<ResourceMeta>>> = HashMap::new();
        for resource in &graph.resources {
            let key = (resource.schema.clone(), resource.name.clone());
            let casts = bulk_casts.remove(&key).unwrap_or_default();
            entries.entry(resource.schema.clone()).or_default().insert(
                resource.name.clone(),
                Arc::new(ResourceMeta::build(resource, casts)),
            );
        }
        *self.meta.write().unwrap_or_else(|e| e.into_inner()) = entries;
        let routines: HashMap<u64, Arc<Vec<String>>> = bulk_routine_casts
            .into_iter()
            .map(|(oid, casts)| (oid, Arc::new(casts)))
            .collect();
        *self.routines.write().unwrap_or_else(|e| e.into_inner()) = routines;
        Ok(graph)
    }
    async fn begin(&self) -> Result<Box<dyn BackendTransaction>, EngineError> {
        Ok(Box::new(PgUnit {
            tx: self.pool.begin().await.map_err(sqlx_err)?,
            meta: self.meta.clone(),
            routines: self.routines.clone(),
        }))
    }
    async fn begin_with(
        &self,
        ctx: &ExecutionContext,
    ) -> Result<Box<dyn BackendTransaction>, EngineError> {
        let mut tx = self.pool.begin().await.map_err(sqlx_err)?;
        match ctx.session.len() {
            0 => {}
            1 => {
                if let Some((key, value)) = ctx.session.iter().next() {
                    sqlx::query("SELECT pg_catalog.set_config($1, $2, true)")
                        .bind(key)
                        .bind(session_value(value))
                        .execute(&mut *tx)
                        .await
                        .map_err(sqlx_err)?;
                }
            }
            _ => {
                let mut keys = Vec::with_capacity(ctx.session.len());
                let mut vals = Vec::with_capacity(ctx.session.len());
                for (key, value) in &ctx.session {
                    keys.push(key.as_str());
                    vals.push(session_value(value));
                }
                sqlx::query(
                    "SELECT pg_catalog.set_config(k, v, true) FROM unnest($1::text[], $2::text[]) AS t(k, v)",
                )
                .bind(&keys)
                .bind(&vals)
                .execute(&mut *tx)
                .await
                .map_err(sqlx_err)?;
            }
        }
        Ok(Box::new(PgUnit {
            tx,
            meta: self.meta.clone(),
            routines: self.routines.clone(),
        }))
    }
    async fn execute_direct(
        &self,
        resource: &Resource,
        operation: &Operation,
        ctx: &ExecutionContext,
    ) -> Option<Result<BackendResult, EngineError>> {
        // Keep `create` and `update` transactional so RETURNING validation runs before COMMIT.
        if !ctx.session.is_empty() || !matches!(operation.kind.as_str(), "read" | "delete") {
            return None;
        }
        let mut conn = match self.pool.acquire().await {
            Ok(conn) => conn,
            Err(err) => return Some(Err(sqlx_err(err))),
        };
        Some(execute_with_cache(&mut conn, resource, operation, &self.meta, false).await)
    }
    async fn execute_direct_raw(
        &self,
        resource: &Resource,
        operation: &Operation,
        ctx: &ExecutionContext,
    ) -> Option<Result<BackendResult, EngineError>> {
        if !ctx.session.is_empty() || operation.kind != "read" {
            return None;
        }
        let mut conn = match self.pool.acquire().await {
            Ok(conn) => conn,
            Err(err) => return Some(Err(sqlx_err(err))),
        };
        Some(execute_with_cache(&mut conn, resource, operation, &self.meta, true).await)
    }
    fn invalidate_cache(&self) {
        self.meta.write().unwrap_or_else(|e| e.into_inner()).clear();
        self.routines
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
    async fn exec_raw(&self, query: &str, _params: Value) -> Result<Value, EngineError> {
        let rows_affected = sqlx::query(query)
            .execute(&self.pool)
            .await
            .map_err(sqlx_err)?
            .rows_affected();
        Ok(json!({ "rows_affected": rows_affected }))
    }
    async fn ping(&self) -> bool {
        sqlx::query("SELECT 1").execute(&self.pool).await.is_ok()
    }
    fn fork(&self) -> Result<Arc<dyn BackendAdapter>, EngineError> {
        Ok(Arc::new(PostgresAdapter::new(self.pool.clone())))
    }
    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }
}
