//! PostgreSQL driver plugin for Axion: catalog discovery, query execution, codecs, and connection pool adapter.

pub(crate) mod backend;
pub(crate) mod catalog;

use async_trait::async_trait;
use axion_db::{
    contract::{Operation, Relationship, Resource, Routine, SchemaGraph, Traverse},
    driver::Driver,
    engine::{
        BackendAdapter, BackendResult, BackendTransaction, Engine, EngineError, ExecutionContext,
    },
};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction, postgres::PgPoolOptions};
use std::{
    any::Any,
    collections::HashMap,
    sync::{Arc, RwLock},
    time::Duration,
};

pub(crate) type CastMap = HashMap<String, (String, char)>;
pub(crate) type MetaCache = Arc<RwLock<HashMap<(String, String), Arc<ResourceMeta>>>>;

/// Cached per-resource PostgreSQL execution metadata built once at discovery time.
pub(crate) struct ResourceMeta {
    pub(crate) casts: CastMap,
    pub(crate) quoted_table: Box<str>,
    pub(crate) quoted_columns: HashMap<String, Box<str>>,
    pub(crate) column_index: HashMap<String, usize>,
    pub(crate) needs_post_decode: bool,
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
        let needs_post_decode = backend::resource_needs_post_decode(resource);

        let (pk_lookup_raw_sql, pk_delete_sql) = if resource.primary_key_columns.len() == 1 {
            let pk_name = &resource.primary_key_columns[0];
            if let (Some((pk_cast, _)), Some(qpk)) =
                (casts.get(pk_name), quoted_columns.get(pk_name))
            {
                let delete_sql: Arc<str> =
                    format!("DELETE FROM {quoted_table} WHERE {qpk} = $1::{pk_cast}").into();
                let lookup_sql = (!needs_post_decode).then(|| {
                    Arc::<str>::from(format!(
                        "SELECT pg_catalog.row_to_json(t)::text FROM {quoted_table} AS t WHERE t.{qpk} = $1::{pk_cast} LIMIT 1"
                    ))
                });
                (lookup_sql, Some(delete_sql))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        let default_list_raw_sql = (!needs_post_decode).then(|| {
            let order_by = if resource.primary_key_columns.is_empty() {
                String::new()
            } else {
                let cols: Vec<String> = resource
                    .primary_key_columns
                    .iter()
                    .map(|c| {
                        quoted_columns
                            .get(c)
                            .map(|q| format!("{q} ASC"))
                            .unwrap_or_else(|| format!("{} ASC", catalog::quote_ident(c)))
                    })
                    .collect();
                format!(" ORDER BY {}", cols.join(", "))
            };
            Arc::<str>::from(format!(
                "SELECT coalesce(pg_catalog.json_agg(t), '[]'::json)::text FROM (SELECT * FROM {quoted_table}{order_by} LIMIT $1 OFFSET $2) AS t"
            ))
        });

        Self {
            casts,
            quoted_table,
            quoted_columns,
            column_index,
            needs_post_decode,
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
}

impl PostgresAdapter {
    /// Construct a new adapter with an empty per-resource metadata cache.
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            meta: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Borrow the underlying [`PgPool`].
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
}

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
    async fn discover(
        &self,
        namespaces: &[String],
        source: &str,
    ) -> Result<SchemaGraph, EngineError> {
        let (graph, mut bulk_casts) =
            catalog::discover_with_casts(&self.pool, namespaces, source).await?;
        let mut entries = HashMap::with_capacity(graph.resources.len());
        for resource in &graph.resources {
            let key = (resource.schema.clone(), resource.name.clone());
            let casts = bulk_casts.remove(&key).unwrap_or_default();
            entries.insert(key, Arc::new(ResourceMeta::build(resource, casts)));
        }
        *self.meta.write().unwrap_or_else(|e| e.into_inner()) = entries;
        Ok(graph)
    }
    async fn begin(&self) -> Result<Box<dyn BackendTransaction>, EngineError> {
        Ok(Box::new(PgUnit {
            tx: self.pool.begin().await.map_err(sqlx_err)?,
            meta: self.meta.clone(),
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
        }))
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
        let mut conn = match self.pool.acquire().await {
            Ok(conn) => conn,
            Err(err) => return Some(Err(sqlx_err(err))),
        };
        Some(backend::execute_with_cache(&mut conn, resource, operation, &self.meta, true).await)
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
    async fn execute(
        &mut self,
        r: &Resource,
        op: &Operation,
    ) -> Result<BackendResult, EngineError> {
        backend::execute_with_cache(&mut self.tx, r, op, &self.meta, false).await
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
    async fn invoke(&mut self, r: &Routine, args: Value) -> Result<Value, EngineError> {
        backend::invoke(&mut self.tx, r, args).await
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

    #[test]
    fn resource_meta_builds_canonical_sql_and_detects_post_decode() {
        let simple = Resource {
            name: "users".into(),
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
                    name: "email".into(),
                    logical_type: LogicalType {
                        kind: "string".into(),
                        nullable: false,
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
        let meta = ResourceMeta::build(&simple, casts.clone());
        assert!(!meta.needs_post_decode);
        assert_eq!(&*meta.quoted_table, "\"public\".\"users\"");
        assert!(
            meta.pk_lookup_raw_sql
                .as_deref()
                .unwrap()
                .contains("row_to_json(t)::text")
        );
        assert!(
            meta.pk_delete_sql
                .as_deref()
                .unwrap()
                .contains("DELETE FROM \"public\".\"users\"")
        );
        assert!(
            meta.default_list_raw_sql
                .as_deref()
                .unwrap()
                .contains("json_agg(t)")
        );

        // Resource with a decimal column must disable RawJson passthrough
        let mut with_decimal = simple;
        with_decimal.columns.push(Column {
            name: "balance".into(),
            logical_type: LogicalType {
                kind: "decimal".into(),
                ..LogicalType::default()
            },
            ..Column::default()
        });
        let dec_meta = ResourceMeta::build(&with_decimal, casts);
        assert!(dec_meta.needs_post_decode);
        assert!(dec_meta.pk_lookup_raw_sql.is_none());
        assert!(dec_meta.default_list_raw_sql.is_none());
        assert!(dec_meta.pk_delete_sql.is_some());
    }
}
