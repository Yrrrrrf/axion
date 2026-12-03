//! [`SurrealAdapter`]: discovery, transactions and the direct read paths.

use crate::{
    discover::discover,
    error::map_surreal_error,
    query::{builder::QueryRunner, execute_operation, read::execute_read_raw},
    transaction::SurrealTransaction,
    value::{json_to_surreal_untyped, parse_record_id, surreal_value_to_json},
};
use async_trait::async_trait;
use axion_db::{
    contract::{Operation, Resource, SchemaGraph},
    driver::FlatReadPlan,
    engine::{BackendAdapter, BackendResult, BackendTransaction, EngineError, ExecutionContext},
};
use serde_json::Value as JsonValue;
use std::{
    any::Any,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use surrealdb::{
    Surreal,
    engine::any::Any as SurrealAny,
    types::{Object as SurrealObject, ToSql, Value as SurrealValue},
};

/// SurrealDB 4.0.1 implementation of [`BackendAdapter`].
#[derive(Clone)]
pub struct SurrealAdapter {
    pool: Arc<Vec<Surreal<SurrealAny>>>,
    next: Arc<AtomicUsize>,
    namespace: String,
    database: String,
}

impl SurrealAdapter {
    /// Wrap an already-connected [`Surreal<Any>`] client scoped to `namespace` and `database`.
    pub fn new(
        db: Surreal<SurrealAny>,
        namespace: impl Into<String>,
        database: impl Into<String>,
    ) -> Self {
        Self::with_pool(vec![db], namespace, database)
    }

    /// Wrap a pool of connected [`Surreal<Any>`] clients distributed round-robin across requests.
    pub fn with_pool(
        clients: Vec<Surreal<SurrealAny>>,
        namespace: impl Into<String>,
        database: impl Into<String>,
    ) -> Self {
        assert!(!clients.is_empty(), "SurrealAdapter pool must be non-empty");
        Self {
            pool: Arc::new(clients),
            next: Arc::new(AtomicUsize::new(0)),
            namespace: namespace.into(),
            database: database.into(),
        }
    }

    fn next_client_idx(&self) -> usize {
        self.next.fetch_add(1, Ordering::Relaxed) % self.pool.len()
    }

    fn next_client(&self) -> &Surreal<SurrealAny> {
        &self.pool[self.next_client_idx()]
    }

    /// Connect to an embedded in-memory SurrealDB 4.0.1 instance (`mem://`, requires `mem` feature).
    #[cfg(feature = "mem")]
    pub async fn connect_mem(
        ns: impl Into<String>,
        db_name: impl Into<String>,
    ) -> Result<Self, EngineError> {
        let namespace = ns.into();
        let database = db_name.into();
        let db = surrealdb::engine::any::connect("mem://")
            .await
            .map_err(map_surreal_error)?;
        db.use_ns(&namespace)
            .use_db(&database)
            .await
            .map_err(map_surreal_error)?;
        Ok(Self::new(db, namespace, database))
    }

    /// Borrow the primary underlying [`Surreal<Any>`] handle.
    pub fn client(&self) -> &Surreal<SurrealAny> {
        &self.pool[0]
    }

    /// Configured SurrealDB namespace.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Configured SurrealDB database.
    pub fn database(&self) -> &str {
        &self.database
    }
}

#[async_trait]
impl BackendAdapter for SurrealAdapter {
    async fn discover(
        &self,
        namespaces: &[String],
        source: &str,
    ) -> Result<SchemaGraph, EngineError> {
        discover(self.client(), &self.database, namespaces, source).await
    }

    async fn begin(&self) -> Result<Box<dyn BackendTransaction>, EngineError> {
        let idx = self.next_client_idx();
        Ok(Box::new(SurrealTransaction::pooled(
            Arc::clone(&self.pool),
            idx,
        )))
    }

    async fn begin_with(
        &self,
        ctx: &ExecutionContext,
    ) -> Result<Box<dyn BackendTransaction>, EngineError> {
        if ctx.namespace.is_none()
            && ctx.database.is_none()
            && ctx.token.is_none()
            && ctx.session.is_empty()
        {
            return self.begin().await;
        }
        let scoped = self.next_client().clone();
        if let Some(ns) = &ctx.namespace {
            scoped.use_ns(ns).await.map_err(map_surreal_error)?;
        }
        if let Some(db_name) = &ctx.database {
            scoped.use_db(db_name).await.map_err(map_surreal_error)?;
        }
        if let Some(token) = &ctx.token {
            scoped
                .authenticate(token)
                .await
                .map_err(map_surreal_error)?;
        }
        for (key, value) in &ctx.session {
            scoped
                .set(key, json_to_surreal_untyped(value))
                .await
                .map_err(map_surreal_error)?;
        }
        Ok(Box::new(SurrealTransaction::scoped(scoped)))
    }

    async fn execute_direct(
        &self,
        resource: &Resource,
        operation: &Operation,
        ctx: &ExecutionContext,
    ) -> Option<Result<BackendResult, EngineError>> {
        if operation.kind != "read"
            || ctx.namespace.is_some()
            || ctx.database.is_some()
            || ctx.token.is_some()
            || !ctx.session.is_empty()
        {
            return None;
        }
        let runner = QueryRunner::Client(self.next_client());
        Some(execute_operation(&runner, resource, operation).await)
    }

    async fn execute_direct_raw(
        &self,
        resource: &Resource,
        operation: &Operation,
        ctx: &ExecutionContext,
    ) -> Option<Result<BackendResult, EngineError>> {
        if operation.kind != "read"
            || ctx.namespace.is_some()
            || ctx.database.is_some()
            || ctx.token.is_some()
            || !ctx.session.is_empty()
        {
            return None;
        }
        let runner = QueryRunner::Client(self.next_client());
        if let Some(plan) = FlatReadPlan::try_new(resource, operation, ctx, true) {
            return Some(match plan {
                Ok(_) => execute_read_raw(&runner, resource, operation).await,
                Err(err) => Err(err),
            });
        }
        Some(execute_operation(&runner, resource, operation).await)
    }

    async fn exec_raw(&self, query: &str, params: JsonValue) -> Result<JsonValue, EngineError> {
        let bindings = match params {
            JsonValue::Null => SurrealObject::new(),
            JsonValue::Object(map) => {
                let mut obj = SurrealObject::new();
                for (k, v) in map {
                    obj.insert(k, json_to_surreal_untyped(&v));
                }
                obj
            }
            _ => {
                return Err(EngineError::Invalid(
                    "Raw SurrealQL parameters must be a JSON object or null".into(),
                ));
            }
        };

        let runner = QueryRunner::Client(self.next_client());
        let mut response = runner.query_checked(query, bindings).await?;
        let count = response.num_statements();
        if count == 0 {
            return Ok(JsonValue::Null);
        }
        if count == 1 {
            let val: SurrealValue = response.take(0).map_err(map_surreal_error)?;
            return Ok(surreal_value_to_json(val, None));
        }
        let mut results = Vec::with_capacity(count);
        for idx in 0..count {
            let val: SurrealValue = response.take(idx).map_err(map_surreal_error)?;
            results.push(surreal_value_to_json(val, None));
        }
        Ok(JsonValue::Array(results))
    }

    async fn ping(&self) -> bool {
        self.next_client()
            .query("RETURN true;")
            .await
            .and_then(|res| res.check())
            .is_ok()
    }

    fn fork(&self) -> Result<Arc<dyn BackendAdapter>, EngineError> {
        Ok(Arc::new(self.clone()))
    }

    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }

    fn normalize_identity(
        &self,
        resource: &Resource,
        values: Vec<(String, JsonValue)>,
    ) -> Result<Vec<(String, JsonValue)>, EngineError> {
        if values.len() != 1 {
            return Err(EngineError::Invalid(
                "Complete non-null identity required".into(),
            ));
        }
        let (name, val) = values
            .into_iter()
            .next()
            .ok_or_else(|| EngineError::Invalid("Complete non-null identity required".into()))?;
        if name != "id" {
            return Err(EngineError::Invalid(
                "Complete non-null identity required".into(),
            ));
        }
        let raw = val
            .as_str()
            .ok_or_else(|| EngineError::Invalid("Record identity must be a string".into()))?;
        let rid = parse_record_id(raw, Some(&resource.name))?;
        Ok(vec![("id".into(), JsonValue::String(rid.to_sql()))])
    }
}
