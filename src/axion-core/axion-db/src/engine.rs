//! Shared operation engine. One graph generation and transaction per operation.
use std::{
    any::Any,
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use async_trait::async_trait;
use futures::future::BoxFuture;
use serde_json::{Map, Value, json};
use thiserror::Error;

pub use crate::contract::ReadLimits;
use crate::{
    contract::{
        ErrorCode, Filter, Operation, QuerySpec, RecordRef, Relationship, Resource, ResourceId,
        Routine, SchemaGraph, Sort, Traverse,
    },
    validation::{self, Purpose},
};

/// Optional per-request execution context (caller identity, tenant scope, session variables).
///
/// Drivers that enforce database-level permissions (e.g. SurrealDB `$auth`, PostgreSQL RLS)
/// can inspect this context in [`BackendAdapter::begin_with`] and [`BackendAdapter::execute_direct`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecutionContext {
    /// Bearer/session token for database-native record authentication (e.g. SurrealDB `$auth`).
    pub token: Option<String>,
    /// Arbitrary caller claims (user id, roles, tenant id).
    pub claims: Value,
    /// Optional namespace override for multi-tenant backends.
    pub namespace: Option<String>,
    /// Optional database override for multi-tenant backends.
    pub database: Option<String>,
    /// Driver-specific session variables (e.g. PostgreSQL `SET LOCAL` or SurrealQL `LET`).
    pub session: BTreeMap<String, Value>,
}

impl ExecutionContext {
    pub fn new() -> Self {
        Self::default()
    }
    /// Whether the request changes the database session: a token, a namespace or database
    /// override, or session variables. Unscoped requests can share pooled connections.
    pub fn is_scoped(&self) -> bool {
        self.namespace.is_some()
            || self.database.is_some()
            || self.token.is_some()
            || !self.session.is_empty()
    }
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }
    pub fn with_claims(mut self, claims: Value) -> Self {
        self.claims = claims;
        self
    }
    pub fn with_scope(mut self, namespace: impl Into<String>, database: impl Into<String>) -> Self {
        self.namespace = Some(namespace.into());
        self.database = Some(database.into());
        self
    }
    pub fn with_var(mut self, key: impl Into<String>, value: Value) -> Self {
        self.session.insert(key.into(), value);
        self
    }
}

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    InvalidRecord(String),
    #[error("{0}")]
    Unsupported(String),
    #[error("Record not found")]
    Missing,
    #[error("Database constraint conflict")]
    Conflict,
    /// Retryable concurrency/snapshot failure (e.g. Turso MVCC `BusySnapshot`, SurrealDB OCC conflict).
    #[error("Transient backend conflict: {0}")]
    Transient(String),
    /// Opaque driver/backend error (never leaked directly to HTTP clients).
    #[error("Database operation failed")]
    Backend(#[source] Box<dyn std::error::Error + Send + Sync>),
}

impl EngineError {
    /// Wrap any driver-specific error into [`EngineError::Backend`].
    pub fn backend(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Backend(Box::new(error))
    }
    /// Construct a retryable MVCC/OCC conflict error.
    pub fn transient(message: impl Into<String>) -> Self {
        Self::Transient(message.into())
    }
    /// The request is invalid: [`EngineError::Invalid`].
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }
    /// A stored record cannot be read as the schema says: [`EngineError::InvalidRecord`].
    pub fn invalid_record(message: impl Into<String>) -> Self {
        Self::InvalidRecord(message.into())
    }
    /// The backend cannot do this: [`EngineError::Unsupported`].
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::Unsupported(message.into())
    }
    /// Canonical transport-independent error code for HTTP, client SDKs, and gRPC.
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::Invalid(_) => ErrorCode::InvalidArgument,
            Self::Missing => ErrorCode::NotFound,
            Self::Conflict => ErrorCode::Conflict,
            Self::Transient(_) => ErrorCode::Unavailable,
            Self::Unsupported(_) => ErrorCode::Unsupported,
            Self::InvalidRecord(_) | Self::Backend(_) => ErrorCode::Internal,
        }
    }
}

#[derive(Debug)]
pub enum BackendResult {
    Rows(Vec<Value>),
    Record(Option<Value>),
    Count(u64),
    /// Pre-encoded JSON payload emitted directly by the backend (skips `Value` parse/re-serialize on HTTP reads).
    RawJson(String),
    /// Supports bridging a dynamically typed adapter.
    DeleteValue(Value),
}

/// HTTP execution result allowing zero-parse JSON passthrough when supported by the backend.
#[derive(Debug)]
pub enum HttpResult {
    Json(Value),
    RawJson(String),
}

#[async_trait]
pub trait BackendTransaction: Send {
    async fn execute(
        &mut self,
        resource: &Resource,
        operation: &Operation,
    ) -> Result<BackendResult, EngineError>;
    /// Optional transactional fast path allowing zero-parse [`BackendResult::RawJson`] inside
    /// tenant-scoped (RLS) transactions. Defaults to [`Self::execute`].
    async fn execute_raw(
        &mut self,
        resource: &Resource,
        operation: &Operation,
    ) -> Result<BackendResult, EngineError> {
        self.execute(resource, operation).await
    }
    async fn traverse(
        &mut self,
        source: &Resource,
        target: &Resource,
        backing: Option<&Resource>,
        relationship: &Relationship,
        operation: &Traverse,
    ) -> Result<Vec<Value>, EngineError> {
        if relationship.kind != "foreign_key" || backing.is_some() {
            return Err(EngineError::unsupported(
                "Relationship traversal unsupported",
            ));
        }
        traverse_fk(self, source, target, relationship, operation).await
    }
    /// Hold a write lock on one record until the transaction ends, so that what is read next
    /// stays current. Required for conditional writes ([`Engine::execute_http_if_with`]).
    async fn lock(
        &mut self,
        _resource: &Resource,
        _identity: &[(String, Value)],
    ) -> Result<(), EngineError> {
        Err(EngineError::unsupported(
            "Conditional writes unsupported by adapter",
        ))
    }
    /// Optional batched relationship traversal for level-order (BFS) expansion.
    ///
    /// Returns `Ok(Some(grouped))` with one `Vec<Value>` per entry in `parent_keys`, or
    /// `Ok(None)` to fall back to per-parent [`Self::traverse`].
    async fn traverse_batch(
        &mut self,
        _source: &Resource,
        _target: &Resource,
        _backing: Option<&Resource>,
        _relationship: &Relationship,
        _parent_keys: &[Vec<(String, Value)>],
        _operation: &Traverse,
    ) -> Result<Option<Vec<Vec<Value>>>, EngineError> {
        Ok(None)
    }
    async fn invoke(
        &mut self,
        _routine: &Routine,
        _arguments: Value,
    ) -> Result<Value, EngineError> {
        Err(EngineError::unsupported("Routine invocation unsupported"))
    }
    async fn commit(self: Box<Self>) -> Result<(), EngineError>;
    async fn rollback(self: Box<Self>) -> Result<(), EngineError>;
}
#[async_trait]
pub trait BackendAdapter: Send + Sync {
    async fn discover(
        &self,
        namespaces: &[String],
        source: &str,
    ) -> Result<SchemaGraph, EngineError>;
    async fn begin(&self) -> Result<Box<dyn BackendTransaction>, EngineError>;
    /// Begin a transaction with per-request [`ExecutionContext`] (defaults to [`Self::begin`]).
    async fn begin_with(
        &self,
        _ctx: &ExecutionContext,
    ) -> Result<Box<dyn BackendTransaction>, EngineError> {
        self.begin().await
    }
    /// Optional fast-path single-statement execution without an explicit `BEGIN`/`COMMIT`.
    ///
    /// Return `Some(result)` when the driver can execute `operation` atomically in one round-trip
    /// (e.g. pool-direct reads or deletes on PostgreSQL/SQLite, or standalone statements on SurrealDB/Turso).
    async fn execute_direct(
        &self,
        _resource: &Resource,
        _operation: &Operation,
        _ctx: &ExecutionContext,
    ) -> Option<Result<BackendResult, EngineError>> {
        None
    }
    /// Optional fast-path direct read allowing zero-parse [`BackendResult::RawJson`] output.
    ///
    /// Only invoked by [`Engine`] when raw JSON passthrough is eligible (`allow_raw`, top-level
    /// projection, `one`/`many` cardinality, `limit <= max_nodes`). Defaults to [`Self::execute_direct`].
    async fn execute_direct_raw(
        &self,
        resource: &Resource,
        operation: &Operation,
        ctx: &ExecutionContext,
    ) -> Option<Result<BackendResult, EngineError>> {
        self.execute_direct(resource, operation, ctx).await
    }
    /// Optional hook to invalidate adapter-side metadata caches. [`Engine::with_graph`] calls it
    /// when the new graph adds or redefines a resource or routine; removing some, or narrowing
    /// `supported_operations`, keeps the caches that discovery filled.
    fn invalidate_cache(&self) {}
    /// Optional driver-native raw query escape hatch (SQL, SurrealQL, etc.).
    async fn exec_raw(&self, _query: &str, _params: Value) -> Result<Value, EngineError> {
        Err(EngineError::unsupported(
            "Adapter does not support raw query execution",
        ))
    }
    /// `(active, idle)` connections of the adapter's pool, when it has one to report.
    fn pool_status(&self) -> Option<(u64, u64)> {
        None
    }
    async fn ping(&self) -> bool;
    fn fork(&self) -> Result<Arc<dyn BackendAdapter>, EngineError> {
        Err(EngineError::unsupported("Adapter does not support refresh"))
    }
    /// Optional downcast hook so [`Engine::adapter`] can expose driver-specific handles cleanly.
    fn as_any(&self) -> Option<&dyn Any> {
        None
    }
    fn normalize_identity(
        &self,
        resource: &Resource,
        values: Vec<(String, Value)>,
    ) -> Result<Vec<(String, Value)>, EngineError> {
        normalize_identity(resource, values, true)
    }
    fn encode_reference(
        &self,
        resource: &Resource,
        id: ResourceId,
        values: Vec<(String, Value)>,
    ) -> Result<RecordRef, EngineError> {
        RecordRef::from_identity(id, &resource.identity_spec, &values)
            .map_err(|e| EngineError::invalid(e.to_string()))
    }
    fn decode_reference(
        &self,
        resource: &Resource,
        reference: &RecordRef,
    ) -> Result<Vec<(String, Value)>, EngineError> {
        reference
            .decoded_identity_for_spec(&resource.identity_spec)
            .map_err(|e| EngineError::invalid(e.to_string()))
    }
}

/// Whether every resource and routine of `new` is already defined identically in `old`, so
/// metadata that an adapter derived from `old` is still valid for `new`.
fn definitions_unchanged(old: &SchemaGraph, new: &SchemaGraph) -> bool {
    let known: HashMap<_, _> = old
        .resources
        .iter()
        .map(|r| ((&r.schema, &r.name, &r.kind), r))
        .collect();
    old.source == new.source
        && new.resources.iter().all(|r| {
            known
                .get(&(&r.schema, &r.name, &r.kind))
                .is_some_and(|&previous| {
                    *r == Resource {
                        supported_operations: r.supported_operations.clone(),
                        ..previous.clone()
                    }
                })
        })
        && new.routines.iter().all(|r| old.routines.contains(r))
}

fn index_resources(graph: &SchemaGraph) -> Arc<HashMap<ResourceId, usize>> {
    Arc::new(
        graph
            .resources
            .iter()
            .enumerate()
            .map(|(i, r)| (r.resource_id(&graph.source), i))
            .collect(),
    )
}

#[derive(Clone)]
pub struct Engine {
    adapter: Arc<dyn BackendAdapter>,
    graph: Arc<SchemaGraph>,
    resource_index: Arc<HashMap<ResourceId, usize>>,
    namespaces: Arc<[String]>,
    limits: ReadLimits,
}
impl Engine {
    pub async fn discover(
        adapter: Arc<dyn BackendAdapter>,
        namespaces: Vec<String>,
        source: impl Into<String>,
    ) -> Result<Self, EngineError> {
        let graph = adapter.discover(&namespaces, &source.into()).await?;
        graph
            .validate()
            .map_err(|e| EngineError::invalid(e.to_string()))?;
        let resource_index = index_resources(&graph);
        Ok(Self {
            adapter,
            graph: Arc::new(graph),
            resource_index,
            namespaces: namespaces.into(),
            limits: ReadLimits::default(),
        })
    }
    pub fn graph(&self) -> &SchemaGraph {
        &self.graph
    }
    pub fn with_graph(&self, graph: SchemaGraph) -> Result<Self, EngineError> {
        graph
            .validate()
            .map_err(|e| EngineError::invalid(e.to_string()))?;
        if !definitions_unchanged(&self.graph, &graph) {
            self.adapter.invalidate_cache();
        }
        let resource_index = index_resources(&graph);
        Ok(Self {
            graph: Arc::new(graph),
            resource_index,
            ..self.clone()
        })
    }
    pub fn with_limits(self, limits: ReadLimits) -> Result<Self, EngineError> {
        limits
            .validate()
            .map_err(|e| EngineError::invalid(e.to_string()))?;
        Ok(Self { limits, ..self })
    }
    pub async fn rediscover(&self) -> Result<Self, EngineError> {
        Self::discover(
            self.adapter.fork()?,
            self.namespaces.to_vec(),
            self.graph.source.clone(),
        )
        .await?
        .with_limits(self.limits.clone())
    }
    /// See [`BackendAdapter::pool_status`].
    pub fn pool_status(&self) -> Option<(u64, u64)> {
        self.adapter.pool_status()
    }
    pub async fn ping(&self) -> bool {
        self.adapter.ping().await
    }
    /// Downcast the underlying [`BackendAdapter`] to a concrete driver type (e.g. `PostgresAdapter`).
    pub fn adapter<T: BackendAdapter + 'static>(&self) -> Option<&T> {
        self.adapter.as_any()?.downcast_ref::<T>()
    }
    /// Execute a driver-native raw query (SQL, SurrealQL, etc.) with optional JSON parameters.
    pub async fn exec_raw(&self, query: &str, params: Value) -> Result<Value, EngineError> {
        self.adapter.exec_raw(query, params).await
    }
    /// Execute a native SQL statement on the underlying SQL backend, returning rows affected.
    pub async fn exec_raw_sql(&self, sql: &str) -> Result<u64, EngineError> {
        let result = self.exec_raw(sql, Value::Null).await?;
        result
            .get("rows_affected")
            .and_then(Value::as_u64)
            .ok_or_else(|| EngineError::invalid_record("Adapter did not return rows_affected"))
    }
    pub fn parse_identity(
        &self,
        resource: &Resource,
        pairs: Vec<(String, Value)>,
    ) -> Result<Vec<(String, Value)>, EngineError> {
        self.adapter
            .normalize_identity(resource, normalize_identity(resource, pairs, false)?)
    }
    pub fn resolve_ref(&self, reference: &RecordRef) -> Result<Vec<(String, Value)>, EngineError> {
        let resource = self.resource(&reference.resource)?;
        self.adapter.normalize_identity(
            resource,
            self.adapter.decode_reference(resource, reference)?,
        )
    }
    pub fn reference(
        &self,
        id: ResourceId,
        values: Vec<(String, Value)>,
    ) -> Result<RecordRef, EngineError> {
        let resource = self.resource(&id)?;
        self.adapter.encode_reference(
            resource,
            id,
            self.adapter.normalize_identity(resource, values)?,
        )
    }
    pub async fn read(&self, resource: ResourceId, query: QuerySpec) -> Result<Value, EngineError> {
        self.execute(read_operation(resource, query, vec![])).await
    }
    pub async fn mutate(
        &self,
        reference: &RecordRef,
        values: Vec<(String, Value)>,
        unset: Vec<String>,
    ) -> Result<Value, EngineError> {
        self.execute(Operation {
            kind: "update".into(),
            resource: reference.resource.clone(),
            query: Default::default(),
            identity: self.resolve_ref(reference)?,
            values,
            unset,
        })
        .await
    }
    pub async fn execute(&self, operation: Operation) -> Result<Value, EngineError> {
        self.run(operation, false, &ExecutionContext::default())
            .await
    }
    pub async fn execute_with(
        &self,
        operation: Operation,
        ctx: &ExecutionContext,
    ) -> Result<Value, EngineError> {
        self.run(operation, false, ctx).await
    }
    pub async fn execute_http(&self, operation: Operation) -> Result<Value, EngineError> {
        self.run(operation, true, &ExecutionContext::default())
            .await
    }
    pub async fn execute_http_with(
        &self,
        operation: Operation,
        ctx: &ExecutionContext,
    ) -> Result<Value, EngineError> {
        self.run(operation, true, ctx).await
    }
    /// Execute an HTTP operation with zero-parse [`HttpResult::RawJson`] passthrough when eligible.
    pub async fn execute_http_raw_with(
        &self,
        operation: Operation,
        ctx: &ExecutionContext,
    ) -> Result<HttpResult, EngineError> {
        self.run_raw(operation, true, ctx, true).await
    }
    async fn run(
        &self,
        operation: Operation,
        http: bool,
        ctx: &ExecutionContext,
    ) -> Result<Value, EngineError> {
        match self.run_raw(operation, http, ctx, false).await? {
            HttpResult::Json(value) => Ok(value),
            HttpResult::RawJson(raw) => serde_json::from_str(&raw).map_err(|e| {
                EngineError::invalid_record(format!("Invalid raw JSON from adapter: {e}"))
            }),
        }
    }
    /// Canonical bytes of one record, independent of how a driver formatted it. This is the
    /// basis for entity tags: equal records always give equal bytes.
    pub fn canonical_record(
        &self,
        resource: &ResourceId,
        record: Value,
    ) -> Result<Vec<u8>, EngineError> {
        canonical_record(self.resource(resource)?, record)
    }
    /// Run an `update` or `delete` only if `precondition` accepts the canonical bytes of the
    /// current record. The record is locked, read, checked and written in one transaction.
    ///
    /// Returns `Ok(None)`, changing nothing, when the precondition fails or the record is gone.
    /// Backends without [`BackendTransaction::lock`] return [`EngineError::Unsupported`].
    pub async fn execute_http_if_with<F>(
        &self,
        mut operation: Operation,
        ctx: &ExecutionContext,
        precondition: F,
    ) -> Result<Option<Value>, EngineError>
    where
        F: FnOnce(&[u8]) -> bool + Send,
    {
        if !matches!(operation.kind.as_str(), "update" | "delete") {
            return Err(EngineError::invalid(
                "Preconditions apply to updates and deletes",
            ));
        }
        let resource = self.prepare(&mut operation)?;
        let read = read_operation(
            operation.resource.clone(),
            QuerySpec {
                limit: 2,
                ..QuerySpec::default()
            },
            operation.identity.clone(),
        );
        let mut tx = self.adapter.begin_with(ctx).await?;
        let result = async {
            tx.lock(resource, &operation.identity).await?;
            let current = match tx.execute(resource, &read).await? {
                BackendResult::Rows(mut rows) if rows.len() <= 1 => rows.pop(),
                BackendResult::Record(record) => record,
                _ => {
                    return Err(EngineError::invalid_record(
                        "Adapter read must return one record",
                    ));
                }
            };
            let Some(current) = current else {
                return Ok(None);
            };
            if !precondition(&canonical_record(resource, current)?) {
                return Ok(None);
            }
            let result = tx.execute(resource, &operation).await?;
            shape_mutation_result(resource, &operation.kind, result, true).map(Some)
        }
        .await;
        finish(tx, result).await
    }
    /// Validate an operation and normalize its identity and values in place.
    fn prepare(&self, operation: &mut Operation) -> Result<&Resource, EngineError> {
        operation
            .validate()
            .map_err(|e| EngineError::invalid(e.to_string()))?;
        let resource = self.resource(&operation.resource)?;
        if !self.supports(resource, &operation.kind) {
            return Err(EngineError::unsupported(
                "Operation unsupported for resource",
            ));
        }
        if !operation.identity.is_empty() || matches!(operation.kind.as_str(), "update" | "delete")
        {
            operation.identity = self
                .adapter
                .normalize_identity(resource, std::mem::take(&mut operation.identity))?;
        }
        match operation.kind.as_str() {
            "create" | "update" => {
                let purpose = if operation.kind == "create" {
                    Purpose::Create
                } else {
                    Purpose::Update
                };
                let values = std::mem::take(&mut operation.values);
                let value = Value::Object(values.into_iter().collect());
                operation.values = object(validation::normalize_record(resource, purpose, value)?)?
                    .into_iter()
                    .collect();
                validation::validate_unset(
                    resource,
                    &operation.unset,
                    self.graph.capabilities.unset_fields,
                )?;
            }
            "read" | "delete" if operation.values.is_empty() && operation.unset.is_empty() => (),
            "read" | "delete" => return Err(EngineError::invalid("Values require a mutation")),
            _ => return Err(EngineError::unsupported("Operation unsupported")),
        }
        Ok(resource)
    }
    async fn run_raw(
        &self,
        mut operation: Operation,
        http: bool,
        ctx: &ExecutionContext,
        allow_raw: bool,
    ) -> Result<HttpResult, EngineError> {
        let resource = self.prepare(&mut operation)?;
        if operation.kind == "read" {
            self.validate_query(resource, &mut operation.query, 0)?;
            if operation.query.expand.is_empty() {
                let top_level_projection = operation.query.projection.iter().all(|p| p.len() == 1);
                let can_passthrough = allow_raw
                    && top_level_projection
                    && operation.query.result.field.is_empty()
                    && matches!(operation.query.result.cardinality.as_str(), "one" | "many")
                    && operation.query.limit <= self.limits.max_nodes as u64;

                // Track D: pass `&operation` directly without cloning `Operation` or `identity`
                // on the hot passthrough path; only swap `query` for non-passthrough direct reads.
                let direct_res = if can_passthrough {
                    self.adapter
                        .execute_direct_raw(resource, &operation, ctx)
                        .await
                } else {
                    let stripped = raw_query(&operation.query);
                    let saved = std::mem::replace(&mut operation.query, stripped);
                    let res = self.adapter.execute_direct(resource, &operation, ctx).await;
                    operation.query = saved;
                    res
                };

                if let Some(direct) = direct_res {
                    return self.finish_flat_read(
                        resource,
                        direct?,
                        &operation.query,
                        can_passthrough,
                    );
                }

                // Track B: preserve RawJson passthrough inside tenant-scoped (RLS) transactions.
                if can_passthrough {
                    let mut tx = self.adapter.begin_with(ctx).await?;
                    let res = match tx.execute_raw(resource, &operation).await {
                        Ok(backend_res) => {
                            self.finish_flat_read(resource, backend_res, &operation.query, true)
                        }
                        Err(err) => Err(err),
                    };
                    return match res {
                        Ok(val) => {
                            tx.commit().await?;
                            Ok(val)
                        }
                        Err(err) => {
                            let _ = tx.rollback().await;
                            Err(err)
                        }
                    };
                }
            }
        } else if let Some(direct) = self.adapter.execute_direct(resource, &operation, ctx).await {
            return shape_mutation_result(resource, &operation.kind, direct?, http)
                .map(HttpResult::Json);
        }
        let mut tx = self.adapter.begin_with(ctx).await?;
        let result = if operation.kind == "read" {
            Reader::new(self, tx.as_mut())
                .read(resource, operation)
                .await
        } else {
            async {
                let result = tx.execute(resource, &operation).await?;
                shape_mutation_result(resource, &operation.kind, result, http)
            }
            .await
        };
        finish(tx, result).await.map(HttpResult::Json)
    }
    fn finish_flat_read(
        &self,
        resource: &Resource,
        result: BackendResult,
        query: &QuerySpec,
        can_passthrough: bool,
    ) -> Result<HttpResult, EngineError> {
        match result {
            BackendResult::RawJson(payload) if can_passthrough => Ok(HttpResult::RawJson(payload)),
            BackendResult::RawJson(payload) => {
                let parsed: Value = serde_json::from_str(&payload).map_err(|e| {
                    EngineError::invalid_record(format!("Invalid raw JSON from adapter: {e}"))
                })?;
                let rows = match parsed {
                    Value::Array(items) => items,
                    Value::Null => Vec::new(),
                    other => vec![other],
                };
                if rows.len() > self.limits.max_nodes {
                    return Err(EngineError::invalid("Read record limit exceeded"));
                }
                shape_flat_rows(resource, rows, query).map(HttpResult::Json)
            }
            BackendResult::Record(None) if query.result.cardinality == "one" => {
                Ok(HttpResult::Json(Value::Null))
            }
            BackendResult::Rows(rows) => {
                if rows.len() > self.limits.max_nodes {
                    return Err(EngineError::invalid("Read record limit exceeded"));
                }
                shape_flat_rows(resource, rows, query).map(HttpResult::Json)
            }
            _ => Err(EngineError::invalid_record("Adapter did not return rows")),
        }
    }
    pub async fn traverse(&self, mut op: Traverse) -> Result<Value, EngineError> {
        op.validate()
            .map_err(|e| EngineError::invalid(e.to_string()))?;
        if !op.query.after.is_empty() {
            return Err(EngineError::invalid(
                "Cursors apply to collection reads only",
            ));
        }
        let ep = self.traversal(&op.relationship, &op.direction)?;
        self.validate_edge(ep.backing, &mut op.edge_filters, op.with_edge)?;
        if op.with_edge && op.query.result.cardinality != "many" {
            return Err(EngineError::invalid(
                "Edge results require many cardinality",
            ));
        }
        op.identity = self.adapter.normalize_identity(ep.source, op.identity)?;
        self.validate_query(ep.target, &mut op.query, 0)?;
        let mut tx = self.adapter.begin().await?;
        let result = Reader::new(self, tx.as_mut()).related(op).await;
        finish(tx, result).await
    }
    pub async fn invoke_http(
        &self,
        routine: &Routine,
        arguments: Value,
    ) -> Result<Value, EngineError> {
        self.invoke_http_with(routine, arguments, &ExecutionContext::default())
            .await
    }
    pub async fn invoke_http_with(
        &self,
        routine: &Routine,
        arguments: Value,
        ctx: &ExecutionContext,
    ) -> Result<Value, EngineError> {
        self.invoke_with(routine, arguments, ctx).await
    }
    pub async fn invoke(&self, routine: &Routine, arguments: Value) -> Result<Value, EngineError> {
        self.invoke_with(routine, arguments, &ExecutionContext::default())
            .await
    }
    pub async fn invoke_with(
        &self,
        routine: &Routine,
        arguments: Value,
        ctx: &ExecutionContext,
    ) -> Result<Value, EngineError> {
        let routine = self
            .graph
            .routines
            .iter()
            .find(|r| *r == routine)
            .ok_or(EngineError::Missing)?;
        if !routine.supported
            || !self
                .graph
                .capabilities
                .operations
                .iter()
                .any(|op| op == "invoke")
        {
            return Err(EngineError::unsupported("Routine invocation unsupported"));
        }
        let args = validation::normalize_routine_args(routine, arguments)?;
        let mut tx = self.adapter.begin_with(ctx).await?;
        let result = async {
            let result = tx.invoke(routine, args).await?;
            validation::normalize_routine_output(routine, result)
        }
        .await;
        finish(tx, result).await
    }
    fn supports(&self, resource: &Resource, operation: &str) -> bool {
        self.graph.supports(resource, operation)
    }
    fn resource(&self, id: &ResourceId) -> Result<&Resource, EngineError> {
        self.resource_index
            .get(id)
            .map(|&idx| &self.graph.resources[idx])
            .ok_or(EngineError::Missing)
    }
    fn traversal(&self, id: &str, direction: &str) -> Result<Endpoints<'_>, EngineError> {
        let relation = self
            .graph
            .relationships
            .iter()
            .find(|r| r.id == id)
            .ok_or_else(|| EngineError::invalid("Unknown or excluded relationship"))?;
        if !self
            .graph
            .capabilities
            .relationships
            .contains(&relation.kind)
        {
            return Err(EngineError::unsupported("Relationship kind unsupported"));
        }
        let locate = |id| {
            self.graph
                .resource(id)
                .ok_or_else(|| EngineError::invalid("Unknown or excluded relationship endpoint"))
        };
        let (source, target) = match direction {
            "out" => (locate(&relation.source)?, locate(&relation.target)?),
            "in" => (locate(&relation.target)?, locate(&relation.source)?),
            _ => return Err(EngineError::invalid("Invalid traversal direction")),
        };
        let backing = relation.backing_resource.as_ref().map(locate).transpose()?;
        if source.identity_spec.components.is_empty()
            || !self.supports(source, "read")
            || !self.supports(target, "read")
            || backing.is_some_and(|b| !self.supports(b, "read"))
        {
            return Err(EngineError::invalid(
                "Relationship endpoint is not readable or addressable",
            ));
        }
        Ok(Endpoints {
            relation,
            source,
            target,
            backing,
        })
    }
    fn validate_edge(
        &self,
        backing: Option<&Resource>,
        filters: &mut [Filter],
        with_edge: bool,
    ) -> Result<(), EngineError> {
        if let Some(b) = backing {
            validation::normalize_filters(b, &self.graph.capabilities, filters)?;
        } else if with_edge || !filters.is_empty() {
            return Err(EngineError::invalid("Relationship has no edge resource"));
        }
        Ok(())
    }
    /// The total order keyset pagination follows for `resource`: the requested `sort` followed
    /// by any identity components it lacks. Fails when the backend or a key cannot support it.
    pub fn keyset_sort(
        &self,
        resource: &Resource,
        mut sort: Vec<Sort>,
    ) -> Result<Vec<Sort>, EngineError> {
        let types = &self.graph.capabilities.keyset_types;
        if types.is_empty() || resource.identity_spec.components.is_empty() {
            return Err(EngineError::unsupported("Keyset pagination unsupported"));
        }
        for name in resource.identity_spec.names() {
            if !sort.iter().any(|s| s.field == name) {
                sort.push(Sort {
                    field: name.into(),
                    descending: false,
                });
            }
        }
        for key in &sort {
            let column = resource
                .column(&key.field)
                .ok_or_else(|| EngineError::invalid("Unknown sort field"))?;
            // NULLs have no portable position. Identity components are never null, even when
            // a catalog reports their column as nullable.
            let identity = resource.identity_spec.names().any(|n| n == column.name);
            if (column.is_nullable && !identity)
                || !types.contains(&validation::column_type(column).kind)
            {
                return Err(EngineError::invalid("Field cannot be a cursor sort key"));
            }
        }
        Ok(sort)
    }
    fn validate_cursor(
        &self,
        resource: &Resource,
        query: &mut QuerySpec,
        depth: usize,
    ) -> Result<(), EngineError> {
        if query.after.is_empty() {
            return Ok(());
        }
        if depth != 0
            || query.offset != 0
            || query.after.len() != query.sort.len()
            || self.keyset_sort(resource, query.sort.clone())? != query.sort
        {
            return Err(EngineError::invalid("Invalid cursor"));
        }
        for (key, value) in query.sort.iter().zip(&mut query.after) {
            let column = resource
                .column(&key.field)
                .filter(|_| !value.is_null())
                .ok_or_else(|| EngineError::invalid("Invalid cursor"))?;
            let logical = validation::column_type(column);
            *value = validation::normalize_value(&logical, std::mem::take(value), false)?;
        }
        Ok(())
    }
    fn validate_query(
        &self,
        resource: &Resource,
        query: &mut QuerySpec,
        depth: usize,
    ) -> Result<(), EngineError> {
        let caps = &self.graph.capabilities;
        if !self.supports(resource, "read") {
            return Err(EngineError::invalid("Resource is not readable"));
        }
        if query.limit == 0 || query.limit > self.limits.max_limit || query.offset > i64::MAX as u64
        {
            return Err(EngineError::invalid("Invalid pagination"));
        }
        validation::normalize_filters(resource, caps, &mut query.filters)?;
        self.validate_cursor(resource, query, depth)?;
        if (!caps.sorting && !query.sort.is_empty())
            || query
                .sort
                .iter()
                .any(|s| resource.column(&s.field).is_none())
        {
            return Err(EngineError::invalid("Sorting unsupported or field unknown"));
        }
        let scalar = query.result.cardinality == "scalar";
        if (!query.projection.is_empty() || scalar) && !caps.projection {
            return Err(EngineError::invalid("Projection unsupported"));
        }
        if scalar {
            selection_type(resource, &query.result.field)?;
        }
        for path in &query.projection {
            selection_type(resource, path)?;
        }
        if !query.expand.is_empty() && (!caps.expansion || depth >= self.limits.max_depth) {
            return Err(EngineError::invalid(
                "Expansion unsupported or depth exceeded",
            ));
        }
        let mut aliases = HashSet::new();
        for e in &mut query.expand {
            if resource.column(&e.alias).is_some() || !aliases.insert(e.alias.clone()) {
                return Err(EngineError::invalid(
                    "Invalid or conflicting expansion alias",
                ));
            }
            let ep = self.traversal(&e.relationship, &e.direction)?;
            if resource.resource_id(&self.graph.source) != ep.source.resource_id(&self.graph.source)
            {
                return Err(EngineError::invalid("Expansion starts at another resource"));
            }
            self.validate_edge(ep.backing, &mut e.edge_filters, e.with_edge)?;
            self.validate_query(ep.target, &mut e.query, depth + 1)?;
        }
        Ok(())
    }
}
struct Endpoints<'a> {
    relation: &'a Relationship,
    source: &'a Resource,
    target: &'a Resource,
    backing: Option<&'a Resource>,
}
struct Reader<'a> {
    engine: &'a Engine,
    tx: &'a mut dyn BackendTransaction,
    queries: usize,
    nodes: usize,
}
impl<'a> Reader<'a> {
    fn new(engine: &'a Engine, tx: &'a mut dyn BackendTransaction) -> Self {
        Self {
            engine,
            tx,
            queries: 0,
            nodes: 0,
        }
    }
    fn query(&mut self) -> Result<(), EngineError> {
        if self.queries >= self.engine.limits.max_queries {
            return Err(EngineError::invalid("Expansion query budget exceeded"));
        }
        self.queries += 1;
        Ok(())
    }
    fn account(&mut self, rows: &[Value], limit: u64, edges: bool) -> Result<(), EngineError> {
        if rows.len() as u64 > limit {
            return Err(EngineError::invalid_record(
                "Adapter exceeded the requested row limit",
            ));
        }
        self.nodes += rows.len() * if edges { 2 } else { 1 };
        if self.nodes > self.engine.limits.max_nodes {
            return Err(EngineError::invalid("Expansion node budget exceeded"));
        }
        Ok(())
    }
    async fn read(&mut self, resource: &Resource, mut op: Operation) -> Result<Value, EngineError> {
        let query = std::mem::take(&mut op.query);
        op.query = raw_query(&query);
        self.query()?;
        let rows = rows(self.tx.execute(resource, &op).await?)?;
        self.account(&rows, query.limit, false)?;
        self.shape(resource, rows, &query).await
    }
    fn related<'b>(&'b mut self, mut op: Traverse) -> BoxFuture<'b, Result<Value, EngineError>> {
        Box::pin(async move {
            let ep = self.engine.traversal(&op.relationship, &op.direction)?;
            let query = std::mem::take(&mut op.query);
            op.query = raw_query(&query);
            self.query()?;
            let rows = self
                .tx
                .traverse(ep.source, ep.target, ep.backing, ep.relation, &op)
                .await?;
            self.account(&rows, query.limit, op.with_edge)?;
            if !op.with_edge {
                return self.shape(ep.target, rows, &query).await;
            }
            let backing = ep
                .backing
                .ok_or_else(|| EngineError::invalid("Relationship has no edge resource"))?;
            let mut shaped = self
                .shape_edge_groups(ep.target, backing, vec![rows], &query)
                .await?;
            Ok(shaped.pop().unwrap_or(Value::Null))
        })
    }
    fn row_identity(
        &self,
        resource: &Resource,
        row: &Value,
    ) -> Result<Vec<(String, Value)>, EngineError> {
        let values = resource
            .identity_spec
            .names()
            .map(|name| {
                row.get(name)
                    .cloned()
                    .map(|v| (name.to_owned(), v))
                    .ok_or_else(|| EngineError::invalid_record("Missing identity component"))
            })
            .collect::<Result<_, _>>()?;
        self.engine
            .adapter
            .normalize_identity(resource, values)
            .map_err(|_| EngineError::invalid_record("Invalid adapter identity"))
    }
    /// Shape groups of `{record, edge}` pairs into one array per group. The
    /// records of every group are shaped in a single pass, so their nested
    /// expansions are batched together.
    async fn shape_edge_groups(
        &mut self,
        target: &Resource,
        backing: &Resource,
        groups: Vec<Vec<Value>>,
        query: &QuerySpec,
    ) -> Result<Vec<Value>, EngineError> {
        let lens: Vec<usize> = groups.iter().map(Vec::len).collect();
        let total = lens.iter().sum();
        let mut records = Vec::with_capacity(total);
        let mut edges = Vec::with_capacity(total);
        for pair in groups.into_iter().flatten() {
            let mut pair =
                object(pair).map_err(|_| EngineError::invalid_record("Invalid edge result"))?;
            if pair.len() != 2 {
                return Err(EngineError::invalid_record("Invalid edge result"));
            }
            let record = pair
                .remove("record")
                .ok_or_else(|| EngineError::invalid_record("Invalid edge result"))?;
            let edge = pair
                .remove("edge")
                .ok_or_else(|| EngineError::invalid_record("Invalid edge result"))?;
            let identity = self.row_identity(backing, &edge)?;
            let reference = self
                .engine
                .adapter
                .encode_reference(
                    backing,
                    backing.resource_id(&self.engine.graph.source),
                    identity,
                )
                .map_err(|_| EngineError::invalid_record("Invalid edge identity"))?;
            let reference = serde_json::to_value(reference)
                .map_err(|_| EngineError::invalid_record("Invalid edge identity"))?;
            let edge = validation::normalize_record(backing, Purpose::Read, edge)?;
            // Each record is its own group: cardinality applies per record.
            records.push(vec![record]);
            edges.push((edge, reference));
        }
        let records = self.shape_groups(target, records, query).await?;
        let mut pairs = records.into_iter().zip(edges);
        Ok(lens
            .into_iter()
            .map(|len| {
                Value::Array(
                    pairs
                        .by_ref()
                        .take(len)
                        .map(|(record, (edge, reference))| {
                            let record = match record {
                                Value::Array(items) => {
                                    items.into_iter().next().unwrap_or(Value::Null)
                                }
                                _ => Value::Null,
                            };
                            let mut out = Map::new();
                            out.insert("record".into(), record);
                            out.insert("edge".into(), edge);
                            out.insert("ref".into(), reference);
                            Value::Object(out)
                        })
                        .collect(),
                )
            })
            .collect())
    }
    async fn shape(
        &mut self,
        resource: &Resource,
        rows: Vec<Value>,
        q: &QuerySpec,
    ) -> Result<Value, EngineError> {
        let mut shaped = self.shape_groups(resource, vec![rows], q).await?;
        Ok(shaped.pop().unwrap_or(Value::Null))
    }
    /// Shape sibling result groups (one per parent) as one level, so that each
    /// nested expansion costs one batch per level instead of one per parent.
    fn shape_groups<'b>(
        &'b mut self,
        resource: &'b Resource,
        groups: Vec<Vec<Value>>,
        q: &'b QuerySpec,
    ) -> BoxFuture<'b, Result<Vec<Value>, EngineError>> {
        Box::pin(async move {
            let many = q.result.cardinality == "many";
            if !many && groups.iter().any(|rows| rows.len() > 1) {
                return Err(EngineError::invalid("Result cardinality exceeded"));
            }
            let lens: Vec<usize> = groups.iter().map(Vec::len).collect();
            let rows = groups.into_iter().flatten().collect();
            let mut shaped = self.shape_rows(resource, rows, q).await?.into_iter();
            Ok(lens
                .into_iter()
                .map(|len| {
                    let mut group = shaped.by_ref().take(len);
                    if many {
                        Value::Array(group.collect())
                    } else {
                        group.next().unwrap_or(Value::Null)
                    }
                })
                .collect())
        })
    }
    /// Normalize and project every row, then attach its expansions.
    async fn shape_rows(
        &mut self,
        resource: &Resource,
        rows: Vec<Value>,
        q: &QuerySpec,
    ) -> Result<Vec<Value>, EngineError> {
        let needs_expand = q.result.cardinality != "scalar" && !q.expand.is_empty();
        let mut out = Vec::with_capacity(rows.len());
        let mut identities = if needs_expand {
            Vec::with_capacity(rows.len())
        } else {
            Vec::new()
        };
        for row in rows {
            if needs_expand {
                identities.push(self.row_identity(resource, &row)?);
            }
            out.push(shape_row(resource, row, q)?);
        }
        if !needs_expand || out.is_empty() {
            return Ok(out);
        }

        // Deduplicate parent identities across the level so shared keys are queried once,
        // while tracking occurrence counts so node budgets charge repeated copies.
        let mut unique_keys: Vec<Vec<(String, Value)>> = Vec::new();
        let mut group_counts: Vec<usize> = Vec::new();
        let mut key_lookup: HashMap<String, usize> = HashMap::new();
        let mut parent_to_unique: Vec<usize> = Vec::with_capacity(identities.len());
        for id in &identities {
            let sig = serde_json::to_string(id)
                .map_err(|_| EngineError::invalid_record("Invalid parent identity"))?;
            let idx = match key_lookup.get(&sig).copied() {
                Some(idx) => {
                    group_counts[idx] += 1;
                    idx
                }
                None => {
                    let idx = unique_keys.len();
                    key_lookup.insert(sig, idx);
                    unique_keys.push(id.clone());
                    group_counts.push(1);
                    idx
                }
            };
            parent_to_unique.push(idx);
        }

        for e in &q.expand {
            let ep = self.engine.traversal(&e.relationship, &e.direction)?;
            let batch_op = Traverse {
                relationship: e.relationship.clone(),
                query: raw_query(&e.query),
                identity: Vec::new(),
                direction: e.direction.clone(),
                edge_filters: e.edge_filters.clone(),
                with_edge: e.with_edge,
            };

            // Enforce query budget BEFORE invoking the driver.
            if self.queries >= self.engine.limits.max_queries {
                return Err(EngineError::invalid("Expansion query budget exceeded"));
            }

            if let Some(grouped) = self
                .tx
                .traverse_batch(
                    ep.source,
                    ep.target,
                    ep.backing,
                    ep.relation,
                    &unique_keys,
                    &batch_op,
                )
                .await?
            {
                self.query()?;
                if grouped.len() != unique_keys.len() {
                    return Err(EngineError::invalid_record(
                        "Adapter returned mismatched batch traversal groups",
                    ));
                }
                for (child_rows, &count) in grouped.iter().zip(&group_counts) {
                    for _ in 0..count {
                        self.account(child_rows, e.query.limit, e.with_edge)?;
                    }
                }
                let mut shaped_groups = if e.with_edge {
                    let backing = ep
                        .backing
                        .ok_or_else(|| EngineError::invalid("Relationship has no edge resource"))?;
                    self.shape_edge_groups(ep.target, backing, grouped, &e.query)
                        .await?
                } else {
                    self.shape_groups(ep.target, grouped, &e.query).await?
                };
                // The last parent using a group takes it; only earlier ones copy it.
                let mut pending = group_counts.clone();
                for (data, &group) in out.iter_mut().zip(&parent_to_unique) {
                    pending[group] -= 1;
                    let children = if pending[group] == 0 {
                        std::mem::take(&mut shaped_groups[group])
                    } else {
                        shaped_groups[group].clone()
                    };
                    data.as_object_mut()
                        .ok_or_else(|| EngineError::invalid_record("Invalid adapter record"))?
                        .insert(e.alias.clone(), children);
                }
            } else {
                for (data, identity) in out.iter_mut().zip(&identities) {
                    let nested = self
                        .related(Traverse {
                            relationship: e.relationship.clone(),
                            query: e.query.clone(),
                            identity: identity.clone(),
                            direction: e.direction.clone(),
                            edge_filters: e.edge_filters.clone(),
                            with_edge: e.with_edge,
                        })
                        .await?;
                    data.as_object_mut()
                        .ok_or_else(|| EngineError::invalid_record("Invalid adapter record"))?
                        .insert(e.alias.clone(), nested);
                }
            }
        }
        Ok(out)
    }
}
fn canonical_record(resource: &Resource, record: Value) -> Result<Vec<u8>, EngineError> {
    let mut record = validation::normalize_record(resource, Purpose::Read, record)?;
    canonical_numbers(&mut record);
    serde_json::to_vec(&record)
        .map_err(|_| EngineError::invalid_record("Failed to serialize record"))
}
/// Backends print the same float differently (`1e+20`, `100000000000000000000.0`).
fn canonical_numbers(value: &mut Value) {
    match value {
        Value::Number(n) if n.as_str().contains(['.', 'e', 'E']) => {
            if let Some(float) = n.as_f64().and_then(serde_json::Number::from_f64) {
                *n = float;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(canonical_numbers),
        Value::Object(map) => map.values_mut().for_each(canonical_numbers),
        _ => (),
    }
}
fn shape_row(resource: &Resource, row: Value, q: &QuerySpec) -> Result<Value, EngineError> {
    let data = validation::normalize_record(resource, Purpose::Read, row)?;
    if q.result.cardinality == "scalar" {
        return Ok(q
            .result
            .field
            .iter()
            .try_fold(&data, |v, k| v.get(k))
            .cloned()
            .unwrap_or(Value::Null));
    }
    if !q.projection.is_empty() {
        let mut result = Map::new();
        for path in &q.projection {
            project(&mut result, &data, path);
        }
        return Ok(Value::Object(result));
    }
    Ok(data)
}
fn shape_mutation_result(
    resource: &Resource,
    kind: &str,
    result: BackendResult,
    http: bool,
) -> Result<Value, EngineError> {
    match (kind, result) {
        ("create" | "update", BackendResult::Record(Some(row))) => {
            validation::normalize_record(resource, Purpose::Read, row)
        }
        ("create", BackendResult::Record(None)) => Err(EngineError::invalid_record(
            "Adapter did not return the created record",
        )),
        ("update", BackendResult::Record(None)) if http => Err(EngineError::Missing),
        ("update", BackendResult::Record(None)) => Ok(Value::Null),
        ("delete", BackendResult::Count(0)) if http => Err(EngineError::Missing),
        ("delete", BackendResult::Count(count)) => Ok(json!(count)),
        ("delete", BackendResult::DeleteValue(value)) if http => {
            if truthy(&value) {
                Ok(Value::Null)
            } else {
                Err(EngineError::Missing)
            }
        }
        ("delete", BackendResult::DeleteValue(value)) => {
            if value.as_u64().is_some() {
                Ok(value)
            } else {
                Err(EngineError::invalid_record(
                    "Adapter did not return a deletion count",
                ))
            }
        }
        _ => Err(EngineError::invalid_record(
            "Adapter returned the wrong operation result",
        )),
    }
}

fn shape_flat_rows(
    resource: &Resource,
    rows: Vec<Value>,
    q: &QuerySpec,
) -> Result<Value, EngineError> {
    let many = q.result.cardinality == "many";
    if !many && rows.len() > 1 {
        return Err(EngineError::invalid("Result cardinality exceeded"));
    }
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(shape_row(resource, row, q)?);
    }
    Ok(if many {
        Value::Array(out)
    } else {
        out.pop().unwrap_or(Value::Null)
    })
}
fn raw_query(q: &QuerySpec) -> QuerySpec {
    QuerySpec {
        projection: vec![],
        expand: vec![],
        result: Default::default(),
        ..q.clone()
    }
}
fn read_operation(
    resource: ResourceId,
    query: QuerySpec,
    identity: Vec<(String, Value)>,
) -> Operation {
    Operation {
        kind: "read".into(),
        resource,
        query,
        identity,
        values: vec![],
        unset: vec![],
    }
}
fn rows(result: BackendResult) -> Result<Vec<Value>, EngineError> {
    match result {
        BackendResult::Rows(rows) => Ok(rows),
        _ => Err(EngineError::invalid_record("Adapter read must return rows")),
    }
}
async fn traverse_fk(
    tx: &mut (impl BackendTransaction + ?Sized),
    source: &Resource,
    target: &Resource,
    rel: &Relationship,
    op: &Traverse,
) -> Result<Vec<Value>, EngineError> {
    let (from, to, fs, ts) = if op.direction == "out" {
        (
            &rel.source,
            &rel.target,
            &rel.source_fields,
            &rel.target_fields,
        )
    } else {
        (
            &rel.target,
            &rel.source,
            &rel.target_fields,
            &rel.source_fields,
        )
    };
    let from_op = read_operation(
        from.clone(),
        QuerySpec {
            limit: 1,
            ..Default::default()
        },
        op.identity.clone(),
    );
    let result = rows(tx.execute(source, &from_op).await?)?;
    let Some(row) = result.first() else {
        return Ok(vec![]);
    };
    let mut query = op.query.clone();
    for (f, t) in fs.iter().zip(ts) {
        let Some(value) = row.get(f).filter(|v| !v.is_null()) else {
            return Ok(vec![]);
        };
        query.filters.push(Filter {
            field: t.clone(),
            operator: "eq".into(),
            value: value.clone(),
        });
    }
    rows(
        tx.execute(target, &read_operation(to.clone(), query, vec![]))
            .await?,
    )
}
fn project(out: &mut Map<String, Value>, original: &Value, path: &[String]) {
    let Some((head, tail)) = path.split_first() else {
        return;
    };
    let Some(value) = original.get(head) else {
        return;
    };
    if tail.is_empty() || value.is_null() {
        out.insert(head.clone(), value.clone());
    } else if let Some(nested) = out
        .entry(head.clone())
        .or_insert_with(|| json!({}))
        .as_object_mut()
    {
        project(nested, value, tail);
    }
}
fn selection_type(resource: &Resource, path: &[String]) -> Result<(), EngineError> {
    let Some((first, rest)) = path.split_first() else {
        return Err(EngineError::invalid("Empty projection path"));
    };
    let mut tp = &resource
        .column(first)
        .ok_or_else(|| EngineError::invalid("Unknown projection field"))?
        .logical_type;
    for part in rest {
        if tp.kind != "object" {
            return Err(EngineError::invalid(
                "Projection requires a declared object field",
            ));
        }
        tp = &tp
            .fields
            .iter()
            .find(|(key, _)| key == part)
            .ok_or_else(|| EngineError::invalid("Unknown projection field"))?
            .1;
    }
    Ok(())
}
fn normalize_identity(
    resource: &Resource,
    values: Vec<(String, Value)>,
    strict: bool,
) -> Result<Vec<(String, Value)>, EngineError> {
    let count = values.len();
    let mut values: Map<String, Value> = values.into_iter().collect();
    let parts = &resource.identity_spec.components;
    if parts.is_empty() || parts.len() != count || parts.len() != values.len() {
        return Err(EngineError::invalid("Complete non-null identity required"));
    }
    parts
        .iter()
        .map(|part| {
            let value = values
                .remove(&part.name)
                .filter(|v| !v.is_null())
                .ok_or_else(|| EngineError::invalid("Complete non-null identity required"))?;
            Ok((
                part.name.clone(),
                validation::normalize_value(&part.r#type, value, strict)?,
            ))
        })
        .collect()
}
fn object(value: Value) -> Result<Map<String, Value>, EngineError> {
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(EngineError::invalid("Expected record object")),
    }
}
fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}
async fn finish<T>(
    tx: Box<dyn BackendTransaction>,
    result: Result<T, EngineError>,
) -> Result<T, EngineError> {
    match result {
        Ok(value) => {
            tx.commit().await?;
            Ok(value)
        }
        Err(error) => {
            if let Err(err) = tx.rollback().await {
                tracing::warn!(error = %err,"Operation rollback failed");
            }
            Err(error)
        }
    }
}

#[cfg(test)]
mod wave2_tests {
    use super::*;
    use crate::contract::{
        Capabilities, Column, Expand, IdentityComponent, IdentitySpec, LogicalType,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct BatchMockAdapter {
        invalidations: Arc<AtomicUsize>,
        batch_calls: Arc<AtomicUsize>,
        raw_tx_calls: Arc<AtomicUsize>,
    }

    struct BatchMockTx {
        batch_calls: Arc<AtomicUsize>,
        raw_tx_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl BackendTransaction for BatchMockTx {
        async fn execute(
            &mut self,
            _resource: &Resource,
            _operation: &Operation,
        ) -> Result<BackendResult, EngineError> {
            let rows: Vec<Value> = (1..=50)
                .map(|i| json!({"id": i, "name": format!("p{i}")}))
                .collect();
            Ok(BackendResult::Rows(rows))
        }

        async fn execute_raw(
            &mut self,
            _resource: &Resource,
            _operation: &Operation,
        ) -> Result<BackendResult, EngineError> {
            self.raw_tx_calls.fetch_add(1, Ordering::SeqCst);
            Ok(BackendResult::RawJson(r#"[{"id":1,"name":"p1"}]"#.into()))
        }

        async fn traverse_batch(
            &mut self,
            _source: &Resource,
            target: &Resource,
            _backing: Option<&Resource>,
            _relationship: &Relationship,
            parent_keys: &[Vec<(String, Value)>],
            _operation: &Traverse,
        ) -> Result<Option<Vec<Vec<Value>>>, EngineError> {
            self.batch_calls.fetch_add(1, Ordering::SeqCst);
            let grouped = parent_keys
                .iter()
                .map(|key| {
                    let pid = key[0].1.as_i64().unwrap();
                    if target.name == "parents" {
                        vec![json!({"id": pid, "name": "p"})]
                    } else {
                        vec![json!({"id": pid * 10, "parent_id": pid})]
                    }
                })
                .collect();
            Ok(Some(grouped))
        }

        async fn commit(self: Box<Self>) -> Result<(), EngineError> {
            Ok(())
        }
        async fn rollback(self: Box<Self>) -> Result<(), EngineError> {
            Ok(())
        }
    }

    #[async_trait]
    impl BackendAdapter for BatchMockAdapter {
        async fn discover(
            &self,
            _namespaces: &[String],
            source: &str,
        ) -> Result<SchemaGraph, EngineError> {
            let int_col = |name: &str, is_pk: bool| Column {
                name: name.into(),
                sql_type: "integer".into(),
                is_nullable: false,
                is_pk,
                logical_type: LogicalType {
                    kind: "integer".into(),
                    nullable: false,
                    ..LogicalType::default()
                },
                ..Column::default()
            };
            let str_col = |name: &str| Column {
                name: name.into(),
                sql_type: "text".into(),
                is_nullable: false,
                is_pk: false,
                logical_type: LogicalType {
                    kind: "string".into(),
                    nullable: false,
                    ..LogicalType::default()
                },
                ..Column::default()
            };
            let pk_spec = IdentitySpec {
                strategy: "columns".into(),
                components: vec![IdentityComponent {
                    name: "id".into(),
                    r#type: LogicalType {
                        kind: "integer".into(),
                        nullable: false,
                        ..LogicalType::default()
                    },
                    generated: false,
                    native: None,
                }],
                equality: "canonical".into(),
            };
            let parent = Resource {
                name: "parents".into(),
                schema: "public".into(),
                columns: vec![int_col("id", true), str_col("name")],
                primary_key_columns: vec!["id".into()],
                identity_spec: pk_spec.clone(),
                supported_operations: vec!["read".into()],
                ..Resource::default()
            };
            let child = Resource {
                name: "children".into(),
                schema: "public".into(),
                columns: vec![int_col("id", true), int_col("parent_id", false)],
                primary_key_columns: vec!["id".into()],
                identity_spec: pk_spec,
                supported_operations: vec!["read".into()],
                ..Resource::default()
            };
            let rel1 = Relationship {
                id: "rel_a".into(),
                kind: "foreign_key".into(),
                source: parent.resource_id(source),
                target: child.resource_id(source),
                source_fields: vec!["id".into()],
                target_fields: vec!["parent_id".into()],
                ..Relationship::default()
            };
            let rel2 = Relationship {
                id: "rel_b".into(),
                kind: "foreign_key".into(),
                source: parent.resource_id(source),
                target: child.resource_id(source),
                source_fields: vec!["id".into()],
                target_fields: vec!["parent_id".into()],
                ..Relationship::default()
            };
            Ok(SchemaGraph {
                source: source.into(),
                namespaces: vec!["public".into()],
                resources: vec![parent, child],
                relationships: vec![rel1, rel2],
                capabilities: Capabilities {
                    operations: vec!["read".into()],
                    relationships: vec!["foreign_key".into()],
                    expansion: true,
                    projection: true,
                    ..Capabilities::default()
                },
                ..SchemaGraph::default()
            })
        }

        async fn begin(&self) -> Result<Box<dyn BackendTransaction>, EngineError> {
            Ok(Box::new(BatchMockTx {
                batch_calls: self.batch_calls.clone(),
                raw_tx_calls: self.raw_tx_calls.clone(),
            }))
        }

        fn invalidate_cache(&self) {
            self.invalidations.fetch_add(1, Ordering::SeqCst);
        }

        async fn ping(&self) -> bool {
            true
        }
    }

    #[test]
    fn batch_expansion_runs_50_parents_x_2_expands_in_2_batch_calls_and_rls_uses_execute_raw() {
        let batch_calls = Arc::new(AtomicUsize::new(0));
        let raw_tx_calls = Arc::new(AtomicUsize::new(0));
        let adapter = Arc::new(BatchMockAdapter {
            invalidations: Default::default(),
            batch_calls: batch_calls.clone(),
            raw_tx_calls: raw_tx_calls.clone(),
        });

        tokio_test::block_on(async {
            let engine = Engine::discover(adapter, vec!["public".into()], "default")
                .await
                .unwrap();
            let parent_id = ResourceId {
                source: "default".into(),
                namespace: "public".into(),
                name: "parents".into(),
                kind: "table".into(),
            };

            // Track A: 50 parents x 2 expansions -> 1 parent read + 2 batch calls = 3 queries!
            let op = Operation {
                kind: "read".into(),
                resource: parent_id.clone(),
                query: QuerySpec {
                    limit: 50,
                    expand: vec![
                        Expand {
                            alias: "a".into(),
                            relationship: "rel_a".into(),
                            direction: "out".into(),
                            query: QuerySpec::new().limit(5),
                            ..Expand::default()
                        },
                        Expand {
                            alias: "b".into(),
                            relationship: "rel_b".into(),
                            direction: "out".into(),
                            query: QuerySpec::new().limit(5),
                            ..Expand::default()
                        },
                    ],
                    ..QuerySpec::default()
                },
                ..Operation::default()
            };
            let result = engine.execute(op).await.unwrap();
            assert_eq!(result.as_array().unwrap().len(), 50);
            assert_eq!(batch_calls.load(Ordering::SeqCst), 2);
            assert_eq!(result[0]["a"][0]["id"], json!(10));
            assert_eq!(result[49]["b"][0]["id"], json!(500));

            // Track B: RLS transaction preserves HttpResult::RawJson via execute_raw
            let rls_ctx = ExecutionContext::new().with_var("app.tenant_id", json!("acme"));
            let flat_op = Operation {
                kind: "read".into(),
                resource: parent_id,
                query: QuerySpec::new().limit(10),
                ..Operation::default()
            };
            let res = engine
                .execute_http_raw_with(flat_op, &rls_ctx)
                .await
                .unwrap();
            assert!(matches!(res, HttpResult::RawJson(_)));
            assert_eq!(raw_tx_calls.load(Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn nested_expansion_costs_one_batch_per_level() {
        tokio_test::block_on(async {
            let batch_calls = Arc::new(AtomicUsize::new(0));
            let adapter = Arc::new(BatchMockAdapter {
                batch_calls: batch_calls.clone(),
                ..Default::default()
            });
            let engine = Engine::discover(adapter, vec!["public".into()], "default")
                .await
                .unwrap();
            let back = Expand {
                alias: "parent".into(),
                relationship: "rel_a".into(),
                direction: "in".into(),
                ..Expand::default()
            };
            let children = Expand {
                alias: "a".into(),
                relationship: "rel_a".into(),
                query: QuerySpec {
                    expand: vec![back],
                    ..QuerySpec::default()
                },
                ..Expand::default()
            };
            let op = Operation {
                kind: "read".into(),
                resource: engine.graph().resources[0].resource_id("default"),
                query: QuerySpec {
                    limit: 50,
                    expand: vec![children],
                    ..QuerySpec::default()
                },
                ..Operation::default()
            };
            let result = engine.execute(op).await.unwrap();
            assert_eq!(batch_calls.load(Ordering::SeqCst), 2);
            assert_eq!(result[49]["a"][0]["parent"][0]["id"], json!(500));
        });
    }

    #[test]
    fn with_graph_keeps_adapter_caches_unless_definitions_change() {
        tokio_test::block_on(async {
            let invalidations = Arc::new(AtomicUsize::new(0));
            let adapter = Arc::new(BatchMockAdapter {
                invalidations: invalidations.clone(),
                ..Default::default()
            });
            let engine = Engine::discover(adapter, vec!["public".into()], "default")
                .await
                .unwrap();

            // Narrowing what is exposed leaves every remaining definition valid.
            let mut narrowed = engine.graph().clone();
            narrowed.resources[0].supported_operations.clear();
            engine.with_graph(narrowed).unwrap();
            assert_eq!(invalidations.load(Ordering::SeqCst), 0);

            let mut redefined = engine.graph().clone();
            redefined.resources[0].columns[1].sql_type = "varchar".into();
            engine.with_graph(redefined).unwrap();
            assert_eq!(invalidations.load(Ordering::SeqCst), 1);
        });
    }
}
