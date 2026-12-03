//! [`SqliteAdapter`]: discovery, transactions and the direct read paths.

use crate::{
    discover::discover,
    error::sqlx_err,
    query::read::{read_rows, try_read_raw_json},
    transaction::Unit,
};
use async_trait::async_trait;
use axion_db::{
    contract::{Operation, Resource, SchemaGraph},
    driver::FlatReadPlan,
    engine::{BackendAdapter, BackendResult, BackendTransaction, EngineError, ExecutionContext},
};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use std::{any::Any, sync::Arc};

/// SQLite implementation of [`BackendAdapter`].
#[derive(Clone)]
pub struct SqliteAdapter(pub SqlitePool);

#[async_trait]
impl BackendAdapter for SqliteAdapter {
    fn pool_status(&self) -> Option<(u64, u64)> {
        let total = u64::from(self.0.size());
        let idle = u64::try_from(self.0.num_idle()).unwrap_or(total).min(total);
        Some((total - idle, idle))
    }
    async fn discover(
        &self,
        namespaces: &[String],
        source: &str,
    ) -> Result<SchemaGraph, EngineError> {
        discover(&self.0, namespaces, source).await
    }
    async fn begin(&self) -> Result<Box<dyn BackendTransaction>, EngineError> {
        Ok(Box::new(Unit(self.0.begin().await.map_err(sqlx_err)?)))
    }
    async fn execute_direct(
        &self,
        resource: &Resource,
        operation: &Operation,
        _ctx: &ExecutionContext,
    ) -> Option<Result<BackendResult, EngineError>> {
        if operation.kind != "read" {
            return None;
        }
        let mut conn = match self.0.acquire().await {
            Ok(conn) => conn,
            Err(err) => return Some(Err(sqlx_err(err))),
        };
        Some(read_rows(&mut conn, resource, operation).await)
    }
    async fn execute_direct_raw(
        &self,
        resource: &Resource,
        operation: &Operation,
        ctx: &ExecutionContext,
    ) -> Option<Result<BackendResult, EngineError>> {
        if operation.kind != "read" {
            return None;
        }
        let mut conn = match self.0.acquire().await {
            Ok(conn) => conn,
            Err(err) => return Some(Err(sqlx_err(err))),
        };
        match FlatReadPlan::try_new(resource, operation, ctx, false) {
            Some(Ok(plan)) => {
                if let Some(res) = try_read_raw_json(&mut conn, resource, operation, &plan).await {
                    return Some(res);
                }
            }
            Some(Err(err)) => return Some(Err(err)),
            None => (),
        }
        Some(read_rows(&mut conn, resource, operation).await)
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
