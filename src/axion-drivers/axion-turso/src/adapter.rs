//! [`TursoAdapter`]: discovery, transactions and the direct read paths.

use crate::{
    discover::discover,
    driver::DEFAULT_BUSY_TIMEOUT,
    error::map_error,
    query::{
        builder::json_to_params,
        read::{collect_rows, read_projected_raw, read_rows},
    },
    transaction::TursoTransaction,
};
use async_trait::async_trait;
use axion_db::{
    contract::{Operation, Resource, SchemaGraph},
    driver::FlatReadPlan,
    engine::{BackendAdapter, BackendResult, BackendTransaction, EngineError, ExecutionContext},
};
use serde_json::{Value, json};
use std::{any::Any, sync::Arc};
use turso::{Builder, Connection, Database, params::Params};

/// Turso Database (v0.8.4) implementation of [`BackendAdapter`].
#[derive(Clone)]
pub struct TursoAdapter(pub Database);

impl TursoAdapter {
    /// Wrap an existing [`turso::Database`] handle.
    pub fn new(db: Database) -> Self {
        Self(db)
    }

    /// Open a local Turso database at `path` (or `":memory:"` for an ephemeral in-memory database).
    pub async fn open_local(path: &str) -> Result<Self, EngineError> {
        let db = Builder::new_local(path)
            .experimental_generated_columns(true)
            .build()
            .await
            .map_err(map_error)?;
        Ok(Self(db))
    }

    fn connect(&self) -> Result<Connection, EngineError> {
        let conn = self.0.connect().map_err(map_error)?;
        conn.busy_timeout(DEFAULT_BUSY_TIMEOUT).map_err(map_error)?;
        Ok(conn)
    }
}

#[async_trait]
impl BackendAdapter for TursoAdapter {
    async fn discover(
        &self,
        namespaces: &[String],
        source: &str,
    ) -> Result<SchemaGraph, EngineError> {
        let conn = self.connect()?;
        discover(&conn, namespaces, source).await
    }

    async fn begin(&self) -> Result<Box<dyn BackendTransaction>, EngineError> {
        let conn = self.connect()?;
        conn.execute("BEGIN", ()).await.map_err(map_error)?;
        Ok(Box::new(TursoTransaction { conn }))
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
        let conn = match self.connect() {
            Ok(conn) => conn,
            Err(err) => return Some(Err(err)),
        };
        Some(read_rows(&conn, resource, operation).await)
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
        let conn = match self.connect() {
            Ok(conn) => conn,
            Err(err) => return Some(Err(err)),
        };
        match FlatReadPlan::try_new(resource, operation, ctx, false) {
            Some(Ok(plan)) if !plan.is_single && !plan.columns.is_empty() => {
                Some(read_projected_raw(&conn, resource, operation).await)
            }
            Some(Err(err)) => Some(Err(err)),
            _ => Some(read_rows(&conn, resource, operation).await),
        }
    }

    async fn exec_raw(&self, query: &str, params: Value) -> Result<Value, EngineError> {
        let conn = self.connect()?;
        let bound = json_to_params(params)?;
        let rows_affected = conn.execute(query, bound).await.map_err(map_error)?;
        Ok(json!({ "rows_affected": rows_affected }))
    }

    async fn ping(&self) -> bool {
        let Ok(conn) = self.connect() else {
            return false;
        };
        collect_rows(&conn, "SELECT 1", Params::None).await.is_ok()
    }

    fn fork(&self) -> Result<Arc<dyn BackendAdapter>, EngineError> {
        Ok(Arc::new(self.clone()))
    }

    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }
}
