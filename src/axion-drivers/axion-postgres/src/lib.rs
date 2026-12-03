//! PostgreSQL driver plugin for Axion: catalog discovery, query execution, codecs, and connection pool adapter.

pub(crate) mod backend;
pub(crate) mod catalog;

use async_trait::async_trait;
use axion_db::{
    contract::{Operation, Relationship, Resource, Routine, SchemaGraph, Traverse},
    driver::{Driver, PoolConfig},
    engine::{
        BackendAdapter, BackendResult, BackendTransaction, Engine, EngineError, ExecutionContext,
    },
};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use sqlx::{Connection, PgPool, Postgres, Transaction, postgres::PgPoolOptions};
use std::{
    any::Any,
    collections::HashMap,
    sync::{Arc, RwLock},
    time::Duration,
};

pub(crate) type CastMap = HashMap<String, (String, char)>;
/// Nested `schema -> table -> ResourceMeta` cache for zero-allocation hot-path lookups.
pub(crate) type MetaCache = Arc<RwLock<HashMap<String, HashMap<String, Arc<ResourceMeta>>>>>;
/// Cached routine argument type casts keyed by PostgreSQL `pg_proc.oid`.
pub(crate) type RoutineCache = Arc<RwLock<HashMap<u64, Arc<Vec<String>>>>>;

/// Cached per-resource PostgreSQL execution metadata built once at discovery time.
pub(crate) struct ResourceMeta {
    pub(crate) casts: CastMap,
    pub(crate) quoted_table: Box<str>,
    pub(crate) quoted_columns: HashMap<String, Box<str>>,
    pub(crate) column_index: HashMap<String, usize>,
    /// Precomputed SQL `SELECT` projection that decodes top-level `decimal` (`::text`) and
    /// `binary` (URL-safe base64) directly inside PostgreSQL for zero-parse `RawJson` passthrough.
    pub(crate) select_list: Box<str>,
    /// True only when `RawJson` SQL-side decoding cannot represent a column (top-level `duration`
    /// or nested `array`/`set`/`object`/`tuple`/`union` containing `decimal`/`binary`/`duration`).
    pub(crate) needs_rust_decode: bool,
    /// True when `to_jsonb` outputs (used by `create`/`update` RETURNING or embedded reads) need
    /// Rust-side `decode_record` (any `decimal`, `binary`, or `duration` column).
    pub(crate) needs_value_decode: bool,
    pub(crate) pk_lookup_raw_sql: Option<Arc<str>>,
    pub(crate) pk_delete_sql: Option<Arc<str>>,
    pub(crate) default_list_raw_sql: Option<Arc<str>>,
}

impl ResourceMeta {
    pub(crate) fn build(resource: &Resource, casts: CastMap) -> Self {
        let quoted_table: Box<str> =
            catalog::qualified(&resource.schema, &resource.name).into_boxed_str();
        let mut quoted_columns = HashMap::with_capacity(resource.columns.len());
        let mut column_index = HashMap::with_capacity(resource.columns.len());
        for (idx, col) in resource.columns.iter().enumerate() {
            quoted_columns.insert(
                col.name.clone(),
                catalog::quote_ident(&col.name).into_boxed_str(),
            );
            column_index.insert(col.name.clone(), idx);
        }
        let needs_rust_decode = backend::resource_needs_rust_decode(resource);
        let needs_value_decode = backend::resource_needs_value_decode(resource);

        let select_list: Box<str> = if resource.columns.is_empty() {
            "*".into()
        } else {
            resource
                .columns
                .iter()
                .map(|col| {
                    let qcol = quoted_columns
                        .get(&col.name)
                        .map(Box::as_ref)
                        .unwrap_or("*");
                    match col.logical_type.kind.as_str() {
                        "decimal" => format!("{qcol}::text AS {qcol}"),
                        "binary" => format!(
                            "translate(replace(encode({qcol}, 'base64'), E'\\n', ''), '+/', '-_') AS {qcol}"
                        ),
                        _ => qcol.to_owned(),
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
                .into_boxed_str()
        };

        let (pk_lookup_raw_sql, pk_delete_sql) = if resource.primary_key_columns.len() == 1 {
            let pk_name = &resource.primary_key_columns[0];
            if let (Some((pk_cast, _)), Some(qpk)) =
                (casts.get(pk_name), quoted_columns.get(pk_name))
            {
                let delete_sql: Arc<str> =
                    format!("DELETE FROM {quoted_table} WHERE {qpk} = $1::{pk_cast}").into();
                let lookup_sql = (!needs_rust_decode).then(|| {
                    Arc::<str>::from(format!(
                        "SELECT pg_catalog.row_to_json(t)::text FROM (SELECT {select_list} FROM {quoted_table} WHERE {qpk} = $1::{pk_cast} LIMIT 1) AS t"
                    ))
                });
                (lookup_sql, Some(delete_sql))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        let default_list_raw_sql = (!needs_rust_decode).then(|| {
            let order_by = if resource.primary_key_columns.is_empty() {
                String::new()
            } else {
                let cols: Vec<String> = resource
                    .primary_key_columns
                    .iter()
                    .map(|c| {
                        let q = quoted_columns
                            .get(c)
                            .map(Box::as_ref)
                            .map(std::borrow::Cow::Borrowed)
                            .unwrap_or_else(|| std::borrow::Cow::Owned(catalog::quote_ident(c)));
                        format!("{quoted_table}.{q} ASC")
                    })
                    .collect();
                format!(" ORDER BY {}", cols.join(", "))
            };
            Arc::<str>::from(format!(
                "SELECT coalesce(pg_catalog.json_agg(t), '[]'::json)::text FROM (SELECT {select_list} FROM {quoted_table}{order_by} LIMIT $1 OFFSET $2) AS t"
            ))
        });

        Self {
            casts,
            quoted_table,
            quoted_columns,
            column_index,
            select_list,
            needs_rust_decode,
            needs_value_decode,
            pk_lookup_raw_sql,
            pk_delete_sql,
            default_list_raw_sql,
        }
    }
}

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

struct PgUnit {
    tx: Transaction<'static, Postgres>,
    meta: MetaCache,
    routines: RoutineCache,
}

fn render_session_value(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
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
            catalog::discover_with_casts(&self.pool, namespaces, source).await?;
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
                        .bind(render_session_value(value))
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
                    vals.push(render_session_value(value));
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
        Some(backend::execute_with_cache(&mut conn, resource, operation, &self.meta, false).await)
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
        Some(backend::execute_with_cache(&mut conn, resource, operation, &self.meta, true).await)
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

#[async_trait]
impl BackendTransaction for PgUnit {
    async fn lock(
        &mut self,
        r: &Resource,
        identity: &[(String, Value)],
    ) -> Result<(), EngineError> {
        backend::lock(&mut self.tx, r, identity, &self.meta).await
    }
    async fn execute(
        &mut self,
        r: &Resource,
        op: &Operation,
    ) -> Result<BackendResult, EngineError> {
        backend::execute_with_cache(&mut self.tx, r, op, &self.meta, false).await
    }
    async fn execute_raw(
        &mut self,
        r: &Resource,
        op: &Operation,
    ) -> Result<BackendResult, EngineError> {
        backend::execute_with_cache(&mut self.tx, r, op, &self.meta, true).await
    }
    async fn traverse(
        &mut self,
        source: &Resource,
        target: &Resource,
        b: Option<&Resource>,
        rel: &Relationship,
        op: &Traverse,
    ) -> Result<Vec<Value>, EngineError> {
        backend::traverse_with_cache(&mut self.tx, source, target, b, rel, op, &self.meta).await
    }
    async fn traverse_batch(
        &mut self,
        source: &Resource,
        target: &Resource,
        b: Option<&Resource>,
        rel: &Relationship,
        parent_keys: &[Vec<(String, Value)>],
        op: &Traverse,
    ) -> Result<Option<Vec<Vec<Value>>>, EngineError> {
        backend::traverse_batch_with_cache(
            &mut self.tx,
            backend::TraverseEndpoints {
                source,
                target,
                backing: b,
                relation: rel,
            },
            parent_keys,
            op,
            &self.meta,
        )
        .await
    }
    async fn invoke(&mut self, r: &Routine, args: Value) -> Result<Value, EngineError> {
        backend::invoke_with_cache(&mut self.tx, r, args, &self.routines).await
    }
    async fn commit(self: Box<Self>) -> Result<(), EngineError> {
        self.tx.commit().await.map_err(sqlx_err)
    }
    async fn rollback(self: Box<Self>) -> Result<(), EngineError> {
        self.tx.rollback().await.map_err(sqlx_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axion_db::contract::{Column, LogicalType};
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
        let (proj_sql, proj_needs_rust) = backend::resolve_projection(
            &resource,
            &dur_meta,
            &[vec!["id".into()], vec!["payload".into()]],
        )
        .unwrap();
        assert!(!proj_needs_rust);
        assert!(proj_sql.contains("\"id\", translate(replace(encode(\"payload\""));

        // Projecting `price` or `elapsed` requires Rust decoding
        let (_, dec_proj_needs_rust) = backend::resolve_projection(
            &resource,
            &dur_meta,
            &[vec!["id".into()], vec!["price".into()]],
        )
        .unwrap();
        assert!(dec_proj_needs_rust);

        let (_, dur_proj_needs_rust) = backend::resolve_projection(
            &resource,
            &dur_meta,
            &[vec!["id".into()], vec!["elapsed".into()]],
        )
        .unwrap();
        assert!(dur_proj_needs_rust);
    }
}
