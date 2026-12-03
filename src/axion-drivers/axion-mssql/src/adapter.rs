//! [`MssqlAdapter`]: discovery, transactions and the direct read paths.

use crate::{
    connection::MssqlPool,
    discover::discover,
    error::{pool_err, tiberius_err},
    query::{execute::execute, read::execute_read_raw},
    transaction::MssqlUnit,
};
use async_trait::async_trait;
use axion_db::{
    contract::{Operation, Resource, SchemaGraph},
    driver::FlatReadPlan,
    engine::{BackendAdapter, BackendResult, BackendTransaction, EngineError, ExecutionContext},
    sql::session_value,
};
use serde_json::{Value, json};
use std::{any::Any, sync::Arc};
use tiberius::Query;

/// Microsoft SQL Server implementation of [`BackendAdapter`].
#[derive(Clone)]
pub struct MssqlAdapter {
    pool: MssqlPool,
}

impl MssqlAdapter {
    pub fn new(pool: MssqlPool) -> Self {
        Self { pool }
    }

    /// Borrow the underlying [`MssqlPool`].
    pub fn pool(&self) -> &MssqlPool {
        &self.pool
    }
}

#[async_trait]
impl BackendAdapter for MssqlAdapter {
    fn pool_status(&self) -> Option<(u64, u64)> {
        let state = self.pool.state();
        let idle = u64::from(state.idle_connections.min(state.connections));
        Some((u64::from(state.connections) - idle, idle))
    }
    async fn discover(
        &self,
        namespaces: &[String],
        source: &str,
    ) -> Result<SchemaGraph, EngineError> {
        let mut conn = self.pool.get().await.map_err(pool_err)?;
        discover(&mut conn.client, namespaces, source).await
    }

    async fn begin(&self) -> Result<Box<dyn BackendTransaction>, EngineError> {
        let mut conn = self.pool.get_owned().await.map_err(pool_err)?;
        conn.dirty = true;
        conn.client
            .simple_query("BEGIN TRANSACTION")
            .await
            .map_err(tiberius_err)?
            .into_results()
            .await
            .map_err(tiberius_err)?;
        Ok(Box::new(MssqlUnit {
            conn,
            session_keys: Vec::new(),
        }))
    }

    async fn begin_with(
        &self,
        ctx: &ExecutionContext,
    ) -> Result<Box<dyn BackendTransaction>, EngineError> {
        let mut conn = self.pool.get_owned().await.map_err(pool_err)?;
        conn.dirty = true;
        conn.client
            .simple_query("BEGIN TRANSACTION")
            .await
            .map_err(tiberius_err)?
            .into_results()
            .await
            .map_err(tiberius_err)?;
        let mut session_keys = Vec::with_capacity(ctx.session.len());
        for (key, value) in &ctx.session {
            let rendered = session_value(value);
            let mut q = Query::new("EXEC sys.sp_set_session_context @key = @P1, @value = @P2");
            q.bind(key.as_str());
            q.bind(rendered.as_str());
            if let Err(err) = q.execute(&mut conn.client).await {
                // `conn.dirty` stays true so bb8 discards this connection on drop.
                return Err(tiberius_err(err));
            }
            session_keys.push(key.clone());
        }
        Ok(Box::new(MssqlUnit { conn, session_keys }))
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
        let mut conn = match self.pool.get().await {
            Ok(conn) => conn,
            Err(err) => return Some(Err(pool_err(err))),
        };
        Some(execute(&mut conn.client, resource, operation).await)
    }

    async fn execute_direct_raw(
        &self,
        resource: &Resource,
        operation: &Operation,
        ctx: &ExecutionContext,
    ) -> Option<Result<BackendResult, EngineError>> {
        if operation.kind != "read" || !ctx.session.is_empty() {
            return None;
        }
        let mut conn = match self.pool.get().await {
            Ok(conn) => conn,
            Err(err) => return Some(Err(pool_err(err))),
        };
        if let Some(plan) = FlatReadPlan::try_new(resource, operation, ctx, false) {
            return Some(match plan {
                Ok(_) => execute_read_raw(&mut conn.client, resource, operation).await,
                Err(err) => Err(err),
            });
        }
        Some(execute(&mut conn.client, resource, operation).await)
    }

    async fn exec_raw(&self, query: &str, _params: Value) -> Result<Value, EngineError> {
        let mut conn = self.pool.get().await.map_err(pool_err)?;
        let rows_affected = Query::new(query)
            .execute(&mut conn.client)
            .await
            .map_err(tiberius_err)?
            .total();
        Ok(json!({ "rows_affected": rows_affected }))
    }

    async fn ping(&self) -> bool {
        let Ok(mut conn) = self.pool.get().await else {
            return false;
        };
        match conn.client.simple_query("SELECT 1").await {
            Ok(stream) => stream.into_results().await.is_ok(),
            Err(_) => false,
        }
    }

    fn fork(&self) -> Result<Arc<dyn BackendAdapter>, EngineError> {
        Ok(Arc::new(self.clone()))
    }

    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }
}
