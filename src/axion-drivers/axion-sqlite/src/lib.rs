use async_trait::async_trait;
use axion_db::{
    contract::{
        Capabilities, Column, ColumnReference, Constraint, FieldBehavior, Filter, LogicalType,
        Operation, QuerySpec, Relationship, Resource, SchemaGraph, Traverse,
    },
    driver::{Driver, FlatReadPlan, PoolConfig},
    engine::{
        BackendAdapter, BackendResult, BackendTransaction, Engine, EngineError, ExecutionContext,
    },
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE};
use futures::future::BoxFuture;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::{
    QueryBuilder, Row, Sqlite, SqlitePool, Transaction, TypeInfo, ValueRef,
    sqlite::{SqlitePoolOptions, SqliteRow},
};
use std::{any::Any, collections::BTreeMap, sync::Arc};

/// Map a [`sqlx::Error`] into [`EngineError`] (detecting SQLite constraint violations and
/// retryable busy/locked/pool failures).
pub(crate) fn sqlx_err(error: sqlx::Error) -> EngineError {
    if matches!(error, sqlx::Error::PoolTimedOut) {
        return EngineError::transient("Connection pool timed out");
    }
    if let Some(db_err) = error.as_database_error() {
        if db_err.is_unique_violation()
            || db_err.is_foreign_key_violation()
            || db_err.is_check_violation()
            || db_err
                .code()
                .is_some_and(|c| c.starts_with("23") || c == "1299")
        {
            return EngineError::Conflict;
        }
        let msg = db_err.message().to_ascii_lowercase();
        if db_err
            .code()
            .is_some_and(|c| matches!(c.as_ref(), "5" | "6" | "517"))
            || msg.contains("database is locked")
            || msg.contains("database is busy")
        {
            return EngineError::transient(db_err.message());
        }
    }
    EngineError::backend(error)
}

/// SQLite implementation of [`BackendAdapter`].
#[derive(Clone)]
pub struct SqliteAdapter(pub SqlitePool);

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

struct Unit(Transaction<'static, Sqlite>);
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
fn sqlite_json_safe_kind(kind: &str) -> bool {
    matches!(
        kind,
        "string"
            | "integer"
            | "number"
            | "uuid"
            | "date"
            | "time"
            | "datetime"
            | "duration"
            | "enum"
    )
}

fn sql_str_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Fast-path SQLite JSON aggregation (`json_group_array(json_object(...))`) returning a single
/// `RawJson` string across `sqlx-sqlite`'s worker channel instead of N individual `SqliteRow`s.
async fn try_read_raw_json(
    conn: &mut sqlx::SqliteConnection,
    r: &Resource,
    op: &Operation,
    plan: &FlatReadPlan<'_>,
) -> Option<Result<BackendResult, EngineError>> {
    let is_one = plan.is_single;
    if is_one && (op.query.offset != 0 || !op.query.sort.is_empty()) {
        return None;
    }

    // Resolve projected columns (or the full column list) and require each to be JSON-safe.
    let cols: Vec<&Column> = if plan.columns.is_empty() {
        r.columns.iter().collect()
    } else {
        plan.columns
            .iter()
            .map(|name| r.column(name))
            .collect::<Option<_>>()?
    };
    if cols.is_empty()
        || cols
            .iter()
            .any(|c| !sqlite_json_safe_kind(&c.logical_type.kind))
    {
        return None;
    }

    if let Err(err) = check_bind_count(
        op.identity
            .len()
            .saturating_add(op.values.len())
            .saturating_add(2),
        &[&op.query.filters],
        MAX_STATEMENT_PARAMS,
    ) {
        return Some(Err(err));
    }

    let select_cols = cols
        .iter()
        .map(|c| ident(&c.name))
        .collect::<Vec<_>>()
        .join(", ");
    let json_obj_args = cols
        .iter()
        .map(|c| format!("{}, {}", sql_str_literal(&c.name), ident(&c.name)))
        .collect::<Vec<_>>()
        .join(", ");

    if is_one {
        let mut q = QueryBuilder::new(format!(
            "SELECT json_object({json_obj_args}) FROM {}",
            table(r)
        ));
        if let Err(err) = predicate(&mut q, r, &op.identity, &op.query.filters, "", " WHERE ") {
            return Some(Err(err));
        }
        q.push(" LIMIT 1");
        let row: Option<(String,)> = match q.build_query_as().fetch_optional(conn).await {
            Ok(row) => row,
            Err(err) => return Some(Err(sqlx_err(err))),
        };
        return match row {
            Some((json_str,)) => Some(Ok(BackendResult::RawJson(json_str))),
            None => Some(Ok(BackendResult::Record(None))),
        };
    }

    let mut q = QueryBuilder::new(format!(
        "SELECT COALESCE(json_group_array(json_object({json_obj_args})), '[]') FROM (SELECT {select_cols} FROM {}",
        table(r)
    ));
    if let Err(err) = predicate(&mut q, r, &op.identity, &op.query.filters, "", " WHERE ") {
        return Some(Err(err));
    }
    if let Err(err) = seek(&mut q, r, op) {
        return Some(Err(err));
    }
    order(&mut q, r, None, &op.query, "");
    if let Err(err) = page(&mut q, &op.query) {
        return Some(Err(err));
    }
    q.push(")");

    let (json_str,): (String,) = match q.build_query_as().fetch_one(conn).await {
        Ok(row) => row,
        Err(err) => return Some(Err(sqlx_err(err))),
    };
    Some(Ok(BackendResult::RawJson(json_str)))
}

async fn read_rows(
    conn: &mut sqlx::SqliteConnection,
    r: &Resource,
    op: &Operation,
) -> Result<BackendResult, EngineError> {
    check_bind_count(
        op.identity
            .len()
            .saturating_add(op.values.len())
            .saturating_add(2),
        &[&op.query.filters],
        MAX_STATEMENT_PARAMS,
    )?;
    let mut q = QueryBuilder::new(format!("SELECT * FROM {}", table(r)));
    predicate(&mut q, r, &op.identity, &op.query.filters, "", " WHERE ")?;
    seek(&mut q, r, op)?;
    order(&mut q, r, None, &op.query, "");
    page(&mut q, &op.query)?;
    Ok(BackendResult::Rows(
        q.build()
            .fetch_all(conn)
            .await
            .map_err(sqlx_err)?
            .iter()
            .map(|row| decode(r, row, None))
            .collect::<Result<_, _>>()?,
    ))
}

#[async_trait]
impl BackendTransaction for Unit {
    async fn lock(&mut self, r: &Resource, _: &[(String, Value)]) -> Result<(), EngineError> {
        // SQLite locks the whole database: a write matching no row takes that lock, so a
        // concurrent writer waits here instead of reading a record about to change.
        let Some(key) = r.primary_key_columns.first() else {
            return Err(EngineError::Unsupported(
                "Resource has no primary key".into(),
            ));
        };
        let sql = format!(
            "UPDATE {} SET {key} = {key} WHERE 0",
            table(r),
            key = ident(key)
        );
        sqlx::query(&sql)
            .execute(&mut *self.0)
            .await
            .map_err(sqlx_err)?;
        Ok(())
    }
    async fn execute(
        &mut self,
        r: &Resource,
        op: &Operation,
    ) -> Result<BackendResult, EngineError> {
        if op.kind == "read" {
            return read_rows(&mut self.0, r, op).await;
        }
        check_bind_count(
            op.identity
                .len()
                .saturating_add(op.values.len())
                .saturating_add(2),
            &[&op.query.filters],
            MAX_STATEMENT_PARAMS,
        )?;
        let mut q = QueryBuilder::new(match op.kind.as_str() {
            "create" => format!("INSERT INTO {}", table(r)),
            "update" if !op.values.is_empty() => format!("UPDATE {} SET ", table(r)),
            "update" => format!("SELECT * FROM {}", table(r)),
            "delete" => format!("DELETE FROM {}", table(r)),
            _ => return Err(EngineError::Unsupported("Operation unsupported".into())),
        });
        match op.kind.as_str() {
            "create" if op.values.is_empty() => {
                q.push(" DEFAULT VALUES");
            }
            "create" => {
                q.push(" (")
                    .push(
                        op.values
                            .iter()
                            .map(|(n, _)| ident(n))
                            .collect::<Vec<_>>()
                            .join(","),
                    )
                    .push(") VALUES (");
                for (i, (n, v)) in op.values.iter().enumerate() {
                    if i > 0 {
                        q.push(",");
                    }
                    bind(&mut q, r, n, v)?;
                }
                q.push(")");
            }
            "update" => {
                for (i, (n, v)) in op.values.iter().enumerate() {
                    if i > 0 {
                        q.push(",");
                    }
                    q.push(ident(n)).push("=");
                    bind(&mut q, r, n, v)?;
                }
            }
            _ => (),
        }
        if op.kind != "create" {
            if op.identity.is_empty() {
                return Err(bad("Complete identity required"));
            }
            predicate(&mut q, r, &op.identity, &[], "", " WHERE ")?;
        }
        if op.kind == "delete" {
            return Ok(BackendResult::Count(
                q.build()
                    .execute(&mut *self.0)
                    .await
                    .map_err(sqlx_err)?
                    .rows_affected(),
            ));
        }
        if op.kind == "create" || !op.values.is_empty() {
            q.push(" RETURNING *");
        }
        Ok(BackendResult::Record(
            q.build()
                .fetch_optional(&mut *self.0)
                .await
                .map_err(sqlx_err)?
                .map(|row| decode(r, &row, None))
                .transpose()?,
        ))
    }
    async fn traverse(
        &mut self,
        source: &Resource,
        target: &Resource,
        backing: Option<&Resource>,
        rel: &Relationship,
        op: &Traverse,
    ) -> Result<Vec<Value>, EngineError> {
        check_bind_count(
            op.identity.len().saturating_add(2),
            &[&op.query.filters, &op.edge_filters],
            MAX_STATEMENT_PARAMS,
        )?;
        if !matches!(rel.kind.as_str(), "foreign_key" | "edge") {
            return Err(EngineError::Unsupported(
                "Relationship traversal unsupported".into(),
            ));
        }
        let (from, to, ef, et) = if op.direction == "out" {
            (
                &rel.source_fields,
                &rel.target_fields,
                &rel.backing_source_fields,
                &rel.backing_target_fields,
            )
        } else {
            (
                &rel.target_fields,
                &rel.source_fields,
                &rel.backing_target_fields,
                &rel.backing_source_fields,
            )
        };
        let pair = |l: &str, r: &str, a: &[String], b: &[String]| {
            a.iter()
                .zip(b)
                .map(|(a, b)| format!("{l}.{}={r}.{}", ident(a), ident(b)))
                .collect::<Vec<_>>()
                .join(" AND ")
        };
        let select = |r: &Resource, alias: &str| {
            r.columns
                .iter()
                .enumerate()
                .map(|(i, c)| format!("{alias}.{} AS {alias}{i}", ident(&c.name)))
                .collect::<Vec<_>>()
                .join(",")
        };
        let mut q = QueryBuilder::new(format!("SELECT {}", select(target, "b")));
        if op.with_edge {
            q.push(",").push(select(
                backing.ok_or_else(|| bad("Missing edge resource"))?,
                "e",
            ));
        }
        q.push(" FROM ").push(table(source)).push(" a");
        if let Some(edge) = backing {
            let f = pair("a", "e", from, ef);
            let t = pair("b", "e", to, et);
            q.push(" JOIN ").push(table(edge)).push(" e ON ");
            if !rel.directed && rel.source == rel.target {
                let rf = pair("a", "e", to, et);
                let rt = pair("b", "e", from, ef);
                q.push(format!(
                    "({f}) OR ({rf}) JOIN {} b ON (({f}) AND ({t})) OR (({rf}) AND ({rt}))",
                    table(target)
                ));
            } else {
                q.push(f)
                    .push(" JOIN ")
                    .push(table(target))
                    .push(" b ON ")
                    .push(t);
            }
        } else {
            q.push(" JOIN ")
                .push(table(target))
                .push(" b ON ")
                .push(pair("a", "b", from, to));
        }
        predicate(&mut q, source, &op.identity, &[], "a", " WHERE ")?;
        predicate(&mut q, target, &[], &op.query.filters, "b", " AND ")?;
        if let Some(edge) = backing {
            predicate(&mut q, edge, &[], &op.edge_filters, "e", " AND ")?;
        }
        order(&mut q, target, backing, &op.query, "b");
        page(&mut q, &op.query)?;
        q.build()
            .fetch_all(&mut *self.0)
            .await
            .map_err(sqlx_err)?
            .iter()
            .map(|row| {
                let record = decode(target, row, Some("b"))?;
                if let Some(edge) = backing.filter(|_| op.with_edge) {
                    Ok(json!({"record":record,"edge":decode(edge,row,Some("e"))?}))
                } else {
                    Ok(record)
                }
            })
            .collect()
    }
    async fn traverse_batch(
        &mut self,
        source: &Resource,
        target: &Resource,
        backing: Option<&Resource>,
        rel: &Relationship,
        parent_keys: &[Vec<(String, Value)>],
        op: &Traverse,
    ) -> Result<Option<Vec<Vec<Value>>>, EngineError> {
        if parent_keys.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let Some(q) = traverse_batch_query(source, target, backing, rel, parent_keys, op)? else {
            return Ok(None);
        };
        let mut buckets: Vec<Vec<Value>> = parent_keys.iter().map(|_| Vec::new()).collect();
        let rows = { q }
            .build()
            .fetch_all(&mut *self.0)
            .await
            .map_err(sqlx_err)?;
        for row in &rows {
            let parent: i64 = row.try_get("__axion_parent_idx").map_err(sqlx_err)?;
            usize::try_from(parent)
                .ok()
                .and_then(|i| buckets.get_mut(i))
                .ok_or_else(|| bad("Batched traversal parent index out of range"))?
                .push(decode(target, row, Some("b"))?);
        }
        Ok(Some(buckets))
    }
    async fn commit(self: Box<Self>) -> Result<(), EngineError> {
        Ok(self.0.commit().await.map_err(sqlx_err)?)
    }
    async fn rollback(self: Box<Self>) -> Result<(), EngineError> {
        Ok(self.0.rollback().await.map_err(sqlx_err)?)
    }
}
/// Bind budget of one batched traversal; beyond it the engine falls back to per-parent reads.
const MAX_SQLITE_PARAMS: usize = 900;

/// One statement for the children of every parent: the parent keys become a `VALUES` CTE and
/// `ROW_NUMBER()` applies the per-parent offset and limit. `None` when this shape is unsupported.
fn traverse_batch_query(
    source: &Resource,
    target: &Resource,
    backing: Option<&Resource>,
    rel: &Relationship,
    parent_keys: &[Vec<(String, Value)>],
    op: &Traverse,
) -> Result<Option<QueryBuilder<'static, Sqlite>>, EngineError> {
    if rel.kind != "foreign_key" || backing.is_some() || op.with_edge || !op.edge_filters.is_empty()
    {
        return Ok(None);
    }
    let (from, to) = match op.direction.as_str() {
        "out" => (&rel.source_fields, &rel.target_fields),
        "in" => (&rel.target_fields, &rel.source_fields),
        _ => return Err(bad("Invalid traversal direction")),
    };
    if from.is_empty()
        || from.len() != to.len()
        || from.iter().any(|f| source.column(f).is_none())
        || to.iter().any(|f| target.column(f).is_none())
    {
        return Err(bad("Invalid relationship join fields"));
    }
    if source.primary_key_columns.is_empty() {
        return Ok(None);
    }
    // Join keys that are part of the parent identity come straight from VALUES; otherwise
    // the parent table is joined on its primary key to read them.
    let direct = from.iter().all(|f| source.primary_key_columns.contains(f));
    let keys: &[String] = if direct {
        from
    } else {
        &source.primary_key_columns
    };
    let binds = parent_keys.len().saturating_mul(keys.len() + 1) + 2;
    if check_bind_count(binds, &[&op.query.filters], MAX_SQLITE_PARAMS).is_err() {
        return Ok(None);
    }

    let key_names = (0..keys.len())
        .map(|i| format!("__axion_k{i}"))
        .collect::<Vec<_>>();
    let mut q = QueryBuilder::<Sqlite>::new("WITH __axion_parents(__axion_parent_idx,");
    q.push(key_names.join(",")).push(") AS (VALUES ");
    for (index, identity) in parent_keys.iter().enumerate() {
        axion_db::driver::complete_identity(source, identity)?;
        q.push(if index == 0 { "(" } else { ",(" });
        q.push_bind(i64::try_from(index).map_err(|_| bad("Batch too large"))?);
        for key in keys {
            let (_, value) = identity
                .iter()
                .find(|(name, _)| name == key)
                .ok_or_else(|| bad("Complete identity required"))?;
            q.push(",");
            bind(&mut q, source, key, value)?;
        }
        q.push(")");
    }

    let columns = target
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| format!("b.{} AS b{i}", ident(&c.name)))
        .collect::<Vec<_>>()
        .join(",");
    let order = order_keys(target, None, &op.query, "b");
    let order = if order.is_empty() {
        String::new()
    } else {
        format!(" ORDER BY {}", order.join(","))
    };
    q.push(") SELECT * FROM (SELECT p.__axion_parent_idx AS __axion_parent_idx,")
        .push(columns)
        .push(",ROW_NUMBER() OVER (PARTITION BY p.__axion_parent_idx")
        .push(order)
        .push(") AS __axion_rn FROM __axion_parents p");
    let on = |alias: &str, fields: &[String]| {
        key_names
            .iter()
            .zip(fields)
            .map(|(key, field)| format!("{alias}.{}=p.{key}", ident(field)))
            .collect::<Vec<_>>()
            .join(" AND ")
    };
    if direct {
        q.push(" JOIN ")
            .push(table(target))
            .push(" b ON ")
            .push(on("b", to));
    } else {
        let join = from
            .iter()
            .zip(to)
            .map(|(a, b)| format!("a.{}=b.{}", ident(a), ident(b)))
            .collect::<Vec<_>>()
            .join(" AND ");
        q.push(" JOIN ")
            .push(table(source))
            .push(" a ON ")
            .push(on("a", keys));
        q.push(" JOIN ")
            .push(table(target))
            .push(" b ON ")
            .push(join);
    }
    predicate(&mut q, target, &[], &op.query.filters, "b", " WHERE ")?;

    let offset = i64::try_from(op.query.offset).map_err(|_| bad("Invalid offset"))?;
    let limit = i64::try_from(op.query.limit).map_err(|_| bad("Invalid limit"))?;
    q.push(") WHERE __axion_rn > ");
    q.push_bind(offset);
    q.push(" AND __axion_rn <= ");
    q.push_bind(offset.saturating_add(limit));
    q.push(" ORDER BY __axion_parent_idx ASC, __axion_rn ASC");
    Ok(Some(q))
}
fn bad(s: impl Into<String>) -> EngineError {
    EngineError::Invalid(s.into())
}
fn ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}
fn table(r: &Resource) -> String {
    format!("{}.{}", ident(&r.schema), ident(&r.name))
}
fn field(alias: &str, name: &str) -> String {
    if alias.is_empty() {
        ident(name)
    } else {
        format!("{alias}.{}", ident(name))
    }
}
fn order(
    q: &mut QueryBuilder<'_, Sqlite>,
    r: &Resource,
    b: Option<&Resource>,
    spec: &QuerySpec,
    alias: &str,
) {
    let keys = order_keys(r, b, spec, alias);
    if !keys.is_empty() {
        q.push(" ORDER BY ").push(keys.join(","));
    }
}
fn order_keys(r: &Resource, b: Option<&Resource>, spec: &QuerySpec, alias: &str) -> Vec<String> {
    let mut keys = b
        .into_iter()
        .flat_map(|e| e.primary_key_columns.iter())
        .map(|n| field("e", n))
        .collect::<Vec<_>>();
    if spec.sort.is_empty() {
        keys.extend(r.primary_key_columns.iter().map(|n| field(alias, n)));
    } else {
        keys.extend(spec.sort.iter().map(|s| {
            format!(
                "{} {}",
                field(alias, &s.field),
                if s.descending { "DESC" } else { "ASC" }
            )
        }));
    }
    keys
}
fn page(q: &mut QueryBuilder<'_, Sqlite>, spec: &QuerySpec) -> Result<(), EngineError> {
    q.push(" LIMIT ")
        .push_bind(i64::try_from(spec.limit).map_err(|_| bad("Invalid limit"))?)
        .push(" OFFSET ")
        .push_bind(i64::try_from(spec.offset).map_err(|_| bad("Invalid offset"))?);
    Ok(())
}
/// SQLite's default bound-parameter ceiling for one statement.
const MAX_STATEMENT_PARAMS: usize = 32_766;
fn check_bind_count(initial: usize, filters: &[&[Filter]], max: usize) -> Result<(), EngineError> {
    let count = filters
        .iter()
        .flat_map(|f| f.iter())
        .fold(initial, |count, f| {
            count.saturating_add(match f.operator.as_str() {
                "in" | "notin" => f.value.as_array().map_or(0, Vec::len),
                "isnull" => 0,
                _ => 1,
            })
        });
    if count > max {
        return Err(bad("Too many query arguments"));
    }
    Ok(())
}
/// Restrict a collection read to the rows after its keyset cursor.
fn seek(q: &mut QueryBuilder<'_, Sqlite>, r: &Resource, op: &Operation) -> Result<(), EngineError> {
    let groups = op.query.keyset();
    if groups.is_empty() {
        return Ok(());
    }
    let filtered = !op.identity.is_empty() || !op.query.filters.is_empty();
    q.push(if filtered { " AND (" } else { " WHERE (" });
    for (i, group) in groups.iter().enumerate() {
        q.push(if i == 0 { "(" } else { " OR (" });
        predicate(q, r, &[], group, "", "")?;
        q.push(")");
    }
    q.push(")");
    Ok(())
}
fn predicate(
    q: &mut QueryBuilder<'_, Sqlite>,
    r: &Resource,
    keys: &[(String, Value)],
    filters: &[Filter],
    alias: &str,
    prefix: &str,
) -> Result<(), EngineError> {
    for (i, (name, op, v)) in keys
        .iter()
        .map(|(n, v)| (n.as_str(), "eq", v))
        .chain(
            filters
                .iter()
                .map(|f| (f.field.as_str(), f.operator.as_str(), &f.value)),
        )
        .enumerate()
    {
        q.push(if i == 0 { prefix } else { " AND " });
        let col = field(alias, name);
        if op == "ilike" {
            q.push("lower(").push(col).push(") LIKE lower(");
            bind(q, r, name, v)?;
            q.push(")");
            continue;
        }
        if matches!(op, "in" | "notin") {
            let values = v
                .as_array()
                .ok_or_else(|| bad("Membership requires a list"))?;
            if values.is_empty() {
                q.push(if op == "in" { "0" } else { "1" });
                continue;
            }
            q.push(col)
                .push(if op == "in" { " IN (" } else { " NOT IN (" });
            for (i, v) in values.iter().enumerate() {
                if i > 0 {
                    q.push(",");
                }
                bind(q, r, name, v)?;
            }
            q.push(")");
        } else {
            q.push(col);
            if op == "isnull" || (v.is_null() && matches!(op, "eq" | "ne" | "neq")) {
                q.push(
                    if op == "eq" || (op == "isnull" && v.as_bool() == Some(true)) {
                        " IS NULL"
                    } else {
                        " IS NOT NULL"
                    },
                );
            } else {
                q.push(match op {
                    "eq" => " = ",
                    "ne" | "neq" => " != ",
                    "gt" => " > ",
                    "gte" => " >= ",
                    "lt" => " < ",
                    "lte" => " <= ",
                    "like" => " LIKE ",
                    _ => return Err(bad("Invalid filter operator")),
                });
                bind(q, r, name, v)?;
            }
        }
    }
    Ok(())
}
fn bind(
    q: &mut QueryBuilder<'_, Sqlite>,
    r: &Resource,
    n: &str,
    v: &Value,
) -> Result<(), EngineError> {
    let kind = r
        .column(n)
        .ok_or_else(|| bad("Unknown column"))?
        .logical_type
        .kind
        .as_str();
    match (kind, v) {
        ("json", _) => {
            q.push_bind(v.to_string());
        }
        (_, Value::Null) => {
            q.push_bind(Option::<String>::None);
        }
        ("binary", Value::String(v)) => {
            q.push_bind(
                axion_db::validation::decode_binary(v)
                    .ok_or_else(|| bad("Invalid binary value"))?,
            );
        }
        (_, Value::String(v)) => {
            q.push_bind(v.clone());
        }
        (_, Value::Bool(v)) => {
            q.push_bind(*v);
        }
        (_, Value::Number(v)) => {
            if let Some(i) = v.as_i64() {
                q.push_bind(i);
            } else if let Some(f) = v.as_f64() {
                q.push_bind(f);
            } else {
                return Err(bad("Number outside SQLite range"));
            }
        }
        (_, v) => {
            q.push_bind(v.to_string());
        }
    }
    Ok(())
}
fn decode(r: &Resource, row: &SqliteRow, alias: Option<&str>) -> Result<Value, EngineError> {
    let mut out = Map::with_capacity(r.columns.len());
    for (i, col) in r.columns.iter().enumerate() {
        let k = col.logical_type.kind.as_str();
        let decimal = |f: f64| {
            json!(format!(
                "{:.*}",
                col.logical_type.scale.unwrap_or(10).clamp(0, 64) as usize,
                f
            ))
        };
        let v = if let Some(a) = alias {
            let slot = format!("{a}{i}");
            let raw = row.try_get_raw(slot.as_str()).map_err(sqlx_err)?;
            if raw.is_null() {
                Value::Null
            } else {
                match raw.type_info().name() {
                    "INTEGER" | "INT" | "BOOLEAN" => {
                        let n: i64 = row.try_get_unchecked(slot.as_str()).map_err(sqlx_err)?;
                        if k == "boolean" {
                            json!(n != 0)
                        } else if k == "decimal" {
                            Value::String(n.to_string())
                        } else {
                            json!(n)
                        }
                    }
                    "REAL" | "FLOAT" => {
                        let f: f64 = row.try_get_unchecked(slot.as_str()).map_err(sqlx_err)?;
                        if k == "decimal" { decimal(f) } else { json!(f) }
                    }
                    "BLOB" => {
                        let bytes: Vec<u8> =
                            row.try_get_unchecked(slot.as_str()).map_err(sqlx_err)?;
                        json!(URL_SAFE.encode(bytes))
                    }
                    _ => {
                        let s: String = row.try_get_unchecked(slot.as_str()).map_err(sqlx_err)?;
                        if k == "json" {
                            serde_json::from_str(&s).map_err(|_| {
                                EngineError::InvalidRecord("Invalid JSON value".into())
                            })?
                        } else {
                            json!(s)
                        }
                    }
                }
            }
        } else {
            // Positional index access avoids 2 column-name hash lookups per cell.
            let raw = row.try_get_raw(i).map_err(sqlx_err)?;
            if raw.is_null() {
                Value::Null
            } else {
                match raw.type_info().name() {
                    "INTEGER" | "INT" | "BOOLEAN" => {
                        let n: i64 = row.try_get_unchecked(i).map_err(sqlx_err)?;
                        if k == "boolean" {
                            json!(n != 0)
                        } else if k == "decimal" {
                            Value::String(n.to_string())
                        } else {
                            json!(n)
                        }
                    }
                    "REAL" | "FLOAT" => {
                        let f: f64 = row.try_get_unchecked(i).map_err(sqlx_err)?;
                        if k == "decimal" { decimal(f) } else { json!(f) }
                    }
                    "BLOB" => {
                        let bytes: Vec<u8> = row.try_get_unchecked(i).map_err(sqlx_err)?;
                        json!(URL_SAFE.encode(bytes))
                    }
                    _ => {
                        let s: String = row.try_get_unchecked(i).map_err(sqlx_err)?;
                        if k == "json" {
                            serde_json::from_str(&s).map_err(|_| {
                                EngineError::InvalidRecord("Invalid JSON value".into())
                            })?
                        } else {
                            json!(s)
                        }
                    }
                }
            }
        };
        out.insert(col.name.clone(), v);
    }
    Ok(Value::Object(out))
}

async fn discover(
    pool: &SqlitePool,
    namespaces: &[String],
    source: &str,
) -> Result<SchemaGraph, EngineError> {
    let mut tx = pool.begin().await.map_err(sqlx_err)?;
    let available: Vec<String> = sqlx::query("PRAGMA database_list")
        .fetch_all(&mut *tx)
        .await
        .map_err(sqlx_err)?
        .iter()
        .map(|row| row.try_get("name"))
        .collect::<Result<_, _>>()
        .map_err(sqlx_err)?;
    let mut ns = if namespaces.is_empty() {
        available
            .iter()
            .filter(|n| n.as_str() != "temp")
            .cloned()
            .collect::<Vec<_>>()
    } else {
        namespaces.to_vec()
    };
    ns.sort();
    if ns.windows(2).any(|p| p[0] == p[1]) || ns.iter().any(|n| !available.contains(n)) {
        return Err(bad("Invalid SQLite namespaces"));
    }
    let mut graph = SchemaGraph {
        source: source.into(),
        namespaces: ns,
        capabilities: Capabilities {
            operations: ["read", "create", "update", "delete"]
                .map(str::to_owned)
                .into(),
            filter_operators: [
                "eq", "ne", "neq", "gt", "gte", "lt", "lte", "like", "ilike", "in", "notin",
                "isnull",
            ]
            .map(str::to_owned)
            .into(),
            relationships: ["foreign_key", "edge"].map(str::to_owned).into(),
            transactions: true,
            native_queries: true,
            sorting: true,
            projection: true,
            expansion: true,
            unset_fields: false,
            keyset_types: ["integer", "string", "enum", "uuid"]
                .map(str::to_owned)
                .into(),
        },
        ..Default::default()
    };
    for schema in &graph.namespaces {
        let list=sqlx::query(&format!("SELECT name,type,coalesce(sql,'') AS ddl FROM {}.sqlite_schema WHERE type IN ('table','view') AND name NOT LIKE 'sqlite!_%' ESCAPE '!' ORDER BY name",ident(schema))).fetch_all(&mut *tx).await.map_err(sqlx_err)?;
        for entity in list {
            let name: String = entity.try_get("name").map_err(sqlx_err)?;
            let kind: String = entity.try_get("type").map_err(sqlx_err)?;
            let ddl: String = entity.try_get("ddl").map_err(sqlx_err)?;
            let rows=sqlx::query("SELECT name,type,\"notnull\",dflt_value,pk,hidden FROM pragma_table_xinfo(?,?) ORDER BY cid").bind(&name).bind(schema).fetch_all(&mut *tx).await.map_err(sqlx_err)?;
            let mut pk: BTreeMap<i64, String> = BTreeMap::new();
            for row in &rows {
                let position: i64 = row.try_get("pk").map_err(sqlx_err)?;
                if position > 0 {
                    pk.insert(position, row.try_get("name").map_err(sqlx_err)?);
                }
            }
            let pk: Vec<_> = pk.into_values().collect();
            let mut columns = Vec::new();
            for row in rows {
                let hidden: i64 = row.try_get("hidden").map_err(sqlx_err)?;
                if hidden == 1 {
                    continue;
                }
                let name: String = row.try_get("name").map_err(sqlx_err)?;
                let is_pk = pk.contains(&name);
                let is_nullable = row.try_get::<i64, _>("notnull").map_err(sqlx_err)? == 0;
                let native: String = row.try_get("type").map_err(sqlx_err)?;
                let (sql_type, logical_type) = declared(&native, is_nullable);
                let computed = hidden >= 2;
                let generated = computed
                    || (is_pk
                        && pk.len() == 1
                        && logical_type.kind == "integer"
                        && kind == "table");
                let default_value: Option<String> = row.try_get("dflt_value").map_err(sqlx_err)?;
                let behavior = FieldBehavior {
                    create_allowed: !computed,
                    update_allowed: !computed && !is_pk,
                    required_on_create: Some(!generated && default_value.is_none() && !is_nullable),
                    immutable: is_pk,
                    default_on: (default_value.is_some() && !computed).then(|| "create".into()),
                    derived_on: computed.then(|| "write".into()),
                    expression: computed.then(|| computed_sql(&ddl, &name)).flatten(),
                    ..Default::default()
                };
                columns.push(Column {
                    name,
                    sql_type,
                    is_nullable,
                    is_pk,
                    default_value,
                    max_length: logical_type.max_length,
                    logical_type,
                    generated,
                    read_only: computed,
                    behavior: Some(behavior),
                    ..Default::default()
                });
            }
            let is_view = kind == "view";
            let supported_operations = if is_view || pk.is_empty() {
                vec!["read".into()]
            } else {
                graph.capabilities.operations.clone()
            };
            let mut r = Resource {
                name,
                schema: schema.clone(),
                kind,
                is_view,
                columns,
                primary_key_columns: pk,
                supported_operations,
                ..Default::default()
            };
            r.infer_identity().map_err(|e| bad(e.to_string()))?;
            r.constraints.push(Constraint {
                name: constraint_name(&ddl, "PRIMARY KEY").unwrap_or_default(),
                kind: "primary_key".into(),
                fields: r.primary_key_columns.clone(),
                ..Default::default()
            });
            let indexes=sqlx::query("SELECT name,origin,partial FROM pragma_index_list(?,?) WHERE \"unique\"=1 AND origin!='pk' ORDER BY name").bind(&r.name).bind(schema).fetch_all(&mut *tx).await.map_err(sqlx_err)?;
            for index in indexes {
                let name: String = index.try_get("name").map_err(sqlx_err)?;
                let origin: String = index.try_get("origin").map_err(sqlx_err)?;
                let partial = index.try_get::<i64, _>("partial").map_err(sqlx_err)? != 0;
                let fields: Vec<Option<String>> =
                    sqlx::query_scalar("SELECT name FROM pragma_index_info(?,?) ORDER BY seqno")
                        .bind(&name)
                        .bind(schema)
                        .fetch_all(&mut *tx)
                        .await
                        .map_err(sqlx_err)?;
                let Some(fields) = fields.into_iter().collect::<Option<Vec<_>>>() else {
                    continue;
                };
                let expression = if partial {
                    let ddl: Option<String> = sqlx::query_scalar(&format!(
                        "SELECT sql FROM {}.sqlite_schema WHERE name=?",
                        ident(schema)
                    ))
                    .bind(&name)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(sqlx_err)?
                    .flatten();
                    ddl.and_then(|ddl| {
                        regex::Regex::new(r"(?i)\bwhere\b")
                            .ok()?
                            .find(&ddl)
                            .map(|m| ddl[m.end()..].trim().into())
                    })
                } else {
                    None
                };
                let name = if origin == "u" {
                    let Some(name) = reflected_unique(&ddl, &fields) else {
                        continue;
                    };
                    name
                } else {
                    name
                };
                r.constraints.push(Constraint {
                    name,
                    kind: if partial { "unique_partial" } else { "unique" }.into(),
                    fields,
                    expression,
                    native: (origin != "u").then(|| "index".into()),
                });
            }
            for (name, expression) in check_constraints(&ddl) {
                r.constraints.push(Constraint {
                    name,
                    kind: "check".into(),
                    expression: Some(expression),
                    ..Default::default()
                });
            }
            let fks=sqlx::query("SELECT id,seq,\"table\",\"from\",\"to\",on_update,on_delete FROM pragma_foreign_key_list(?,?) ORDER BY id,seq").bind(&r.name).bind(schema).fetch_all(&mut *tx).await.map_err(sqlx_err)?;
            let mut groups: BTreeMap<i64, Vec<SqliteRow>> = BTreeMap::new();
            for fk in fks {
                groups
                    .entry(fk.try_get("id").map_err(sqlx_err)?)
                    .or_default()
                    .push(fk);
            }
            let mut relationships = Vec::new();
            for group in groups.values() {
                let name: String = group[0].try_get("table").map_err(sqlx_err)?;
                let fields: Vec<String> = group
                    .iter()
                    .map(|f| f.try_get("from"))
                    .collect::<Result<_, _>>()
                    .map_err(sqlx_err)?;
                let constraint = fk_constraint_name(&ddl, &fields).unwrap_or_default();
                let mut targets: Vec<Option<String>> = group
                    .iter()
                    .map(|f| f.try_get("to"))
                    .collect::<Result<_, _>>()
                    .map_err(sqlx_err)?;
                if targets.iter().any(Option::is_none) {
                    let keys: Vec<String> = sqlx::query_scalar(
                        "SELECT name FROM pragma_table_xinfo(?,?) WHERE pk>0 ORDER BY pk",
                    )
                    .bind(&name)
                    .bind(schema)
                    .fetch_all(&mut *tx)
                    .await
                    .map_err(sqlx_err)?;
                    for (i, col) in targets.iter_mut().enumerate() {
                        if col.is_none() {
                            *col = keys.get(i).cloned();
                        }
                    }
                }
                let targets: Vec<String> = targets
                    .into_iter()
                    .collect::<Option<_>>()
                    .ok_or_else(|| bad("Unresolved foreign key"))?;
                let source = r.resource_id(source);
                let target = axion_db::contract::ResourceId {
                    name: name.clone(),
                    kind: "table".into(),
                    ..source.clone()
                };
                let relname = if constraint.is_empty() {
                    format!("fk_{}", fields.join("_"))
                } else {
                    constraint.clone()
                };
                let seed = format!(
                    "{}{}{}{}",
                    source.key(),
                    relname,
                    tuple_repr(&fields),
                    target.key()
                );
                let digest = format!("{:x}", Sha256::digest(seed));
                let single = r.constraints.iter().any(|c| {
                    matches!(c.kind.as_str(), "primary_key" | "unique")
                        && !c.fields.is_empty()
                        && c.fields.iter().all(|n| fields.contains(n))
                });
                let action = |n| {
                    group[0]
                        .try_get::<String, _>(n)
                        .ok()
                        .filter(|s| s != "NO ACTION")
                };
                for (from, to) in fields.iter().zip(&targets) {
                    if let Some(col) = r.columns.iter_mut().find(|c| c.name == *from) {
                        col.foreign_key.get_or_insert(ColumnReference {
                            schema: schema.clone(),
                            table: name.clone(),
                            column: to.clone(),
                        });
                    }
                }
                r.constraints.push(Constraint {
                    name: constraint.clone(),
                    kind: "foreign_key".into(),
                    fields: fields.clone(),
                    ..Default::default()
                });
                relationships.push((
                    constraint,
                    Relationship {
                        id: digest[..24].into(),
                        name: relname,
                        source,
                        target,
                        source_fields: fields,
                        target_fields: targets,
                        kind: "foreign_key".into(),
                        cardinality: if single { "one_to_one" } else { "many_to_one" }.into(),
                        enforced_by: "database".into(),
                        provenance: "catalog".into(),
                        on_update: action("on_update"),
                        on_delete: action("on_delete"),
                        ..Default::default()
                    },
                ));
            }
            r.constraints
                .sort_by(|a, b| (&a.kind, &a.name, &a.fields).cmp(&(&b.kind, &b.name, &b.fields)));
            relationships
                .sort_by(|(an, a), (bn, b)| (an, &a.source_fields).cmp(&(bn, &b.source_fields)));
            graph
                .relationships
                .extend(relationships.into_iter().map(|(_, r)| r));
            graph.resources.push(r);
        }
    }
    tx.commit().await.map_err(sqlx_err)?;
    Ok(graph)
}
fn declared(native: &str, nullable: bool) -> (String, LogicalType) {
    let native = native.trim().to_ascii_uppercase();
    let name = native.split('(').next().unwrap_or("").trim();
    let args = native
        .split_once('(')
        .and_then(|(_, args)| args.strip_suffix(')'))
        .map(|args| args.split(',').map(str::trim).collect::<Vec<_>>())
        .unwrap_or_default();
    let (sql, kind) = match name {
        "INTEGER" | "SMALLINT" | "BIGINT" => (name, "integer"),
        "INT" => ("INTEGER", "integer"),
        "TEXT" | "CLOB" | "VARCHAR" | "CHAR" | "NCHAR" | "NVARCHAR" => (name, "string"),
        "REAL" | "FLOAT" | "DOUBLE" | "DOUBLE PRECISION" => (name, "number"),
        "JSON" => ("JSON", "json"),
        "DATE" => ("DATE", "date"),
        "TIME" => ("TIME", "time"),
        "DATETIME" | "TIMESTAMP" => (name, "datetime"),
        "BOOLEAN" => ("BOOLEAN", "boolean"),
        "BLOB" => ("BLOB", "binary"),
        "DECIMAL" | "NUMERIC" => (name, "decimal"),
        _ if name.contains("INT") => ("INTEGER", "integer"),
        _ if ["CHAR", "CLOB", "TEXT"].iter().any(|s| name.contains(s)) => ("TEXT", "string"),
        _ if ["REAL", "FLOA", "DOUB"].iter().any(|s| name.contains(s)) => ("REAL", "number"),
        "" => ("NULL", "unknown"),
        _ if name.contains("BLOB") => ("NULL", "unknown"),
        _ => ("NUMERIC", "decimal"),
    };
    let sql = if args.is_empty() || !matches!(kind, "number" | "decimal" | "string") {
        sql.to_owned()
    } else {
        format!("{sql}({})", args.join(", "))
    };
    let mut ty = LogicalType::new(kind, nullable);
    ty.native = Some(sql.clone());
    // SQLite stores every integer in 64 bits, whatever the declared name.
    if kind == "integer" {
        ty.bits = Some(64);
    }
    if kind == "string" {
        ty.max_length = args.first().and_then(|s| s.parse().ok());
    }
    if kind == "decimal" {
        ty.precision = args.first().and_then(|s| s.parse().ok());
        ty.scale = args.get(1).and_then(|s| s.parse().ok());
    }
    (sql, ty)
}
fn tuple_repr(fields: &[String]) -> String {
    let parts = fields
        .iter()
        .map(|s| {
            let quote = if s.contains('\'') && !s.contains('"') {
                '"'
            } else {
                '\''
            };
            let mut out = String::from(quote);
            for c in s.chars() {
                match c {
                    '\\' => out.push_str("\\\\"),
                    '\t' => out.push_str("\\t"),
                    '\r' => out.push_str("\\r"),
                    '\n' => out.push_str("\\n"),
                    c if c == quote => {
                        out.push('\\');
                        out.push(c);
                    }
                    c if c.is_control() => {
                        use std::fmt::Write;
                        let _ = write!(out, "\\x{:02x}", c as u32);
                    }
                    c => out.push(c),
                }
            }
            out.push(quote);
            out
        })
        .collect::<Vec<_>>();
    format!(
        "({}{})",
        parts.join(", "),
        if parts.len() == 1 { "," } else { "" }
    )
}
fn captured_name(c: &regex::Captures<'_>) -> Option<String> {
    (1..=4).find_map(|n| c.get(n).map(|m| m.as_str().to_owned()))
}
const CONSTRAINT: &str = r#"\bCONSTRAINT\s+(?:"([^"]+)"|`([^`]+)`|\[([^\]]+)\]|([^\s(]+))\s+"#;
fn constraint_name(ddl: &str, kind: &str) -> Option<String> {
    let re =
        regex::Regex::new(&format!(r"(?i){CONSTRAINT}{}\b", kind.replace(' ', r"\s+"))).ok()?;
    captured_name(&re.captures(ddl)?)
}
fn reflected_unique(ddl: &str, fields: &[String]) -> Option<String> {
    // The relational reference publishes only declared unique constraints it
    // recognizes; automatic indexes are not all emitted as graph constraints.
    let table = regex::Regex::new(&format!(r"(?i)(?:{CONSTRAINT})?\bUNIQUE\s*\(([^)]*)\)")).ok()?;
    for candidate in table.captures_iter(ddl) {
        if candidate[5]
            .split(',')
            .map(|s| s.trim().trim_matches(['"', '`', '[', ']']))
            .eq(fields.iter().map(String::as_str))
        {
            return Some(captured_name(&candidate).unwrap_or_default());
        }
    }
    let [field] = fields else {
        return None;
    };
    let field = regex::escape(field);
    let pattern = format!(r#"(?i)[,(][\t ]*"?{field}"?[\t ]+\w+(?:[\t ]+\w+)*?[\t ]+UNIQUE\b"#);
    regex::Regex::new(&pattern)
        .ok()?
        .is_match(ddl)
        .then(String::new)
}
fn fk_constraint_name(ddl: &str, fields: &[String]) -> Option<String> {
    let re = regex::Regex::new(&format!(r"(?i){CONSTRAINT}FOREIGN\s+KEY\s*\(([^)]*)\)")).ok()?;
    let c = re.captures_iter(ddl).find(|c| {
        c[5].split(',')
            .map(|s| s.trim().trim_matches(['"', '`', '[', ']']))
            .eq(fields.iter().map(String::as_str))
    })?;
    captured_name(&c)
}
fn computed_sql(ddl: &str, name: &str) -> Option<String> {
    let re = regex::Regex::new(&format!(
        r#"(?i)[,(]\s*"?{}"?\s+[^,]*?\bAS\s*\("#,
        regex::escape(name)
    ))
    .ok()?;
    expression(&ddl[re.find(ddl)?.end()..])
}
fn check_constraints(ddl: &str) -> Vec<(String, String)> {
    let re = regex::Regex::new(&format!(r"(?i)(?:{CONSTRAINT})?\bCHECK\s*\(")).unwrap();
    re.captures_iter(ddl)
        .filter_map(|c| {
            Some((
                captured_name(&c).unwrap_or_default(),
                expression(&ddl[c.get(0)?.end()..])?,
            ))
        })
        .collect()
}
fn expression(body: &str) -> Option<String> {
    let mut depth = 1;
    let mut quote = None;
    for (i, c) in body.char_indices() {
        if quote.is_some() {
            if quote == Some(c) {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' | '`' => quote = Some(c),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(body[..i].trim().into());
                }
            }
            _ => (),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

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

#[cfg(test)]
mod batch_tests {
    use super::*;
    use axion_db::contract::Sort;

    const SCHEMA: [&str; 4] = [
        "CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
        "CREATE TABLE books (id INTEGER PRIMARY KEY, author_id INTEGER REFERENCES authors(id), title TEXT NOT NULL)",
        "INSERT INTO authors VALUES (1, 'a'), (2, 'b'), (3, 'none')",
        "INSERT INTO books VALUES (1, 1, 'e'), (2, 1, 'd'), (3, 2, 'c'), (4, 1, 'b'), (5, 2, 'a'), (6, NULL, 'z')",
    ];

    fn request(relation: &Relationship, direction: &str, offset: u64, limit: u64) -> Traverse {
        Traverse {
            relationship: relation.id.clone(),
            query: QuerySpec {
                filters: vec![Filter {
                    field: if direction == "in" { "title" } else { "name" }.into(),
                    operator: "ne".into(),
                    value: json!("c"),
                }],
                sort: vec![Sort {
                    field: "id".into(),
                    descending: true,
                }],
                offset,
                limit,
                ..QuerySpec::default()
            },
            identity: Vec::new(),
            direction: direction.into(),
            edge_filters: Vec::new(),
            with_edge: false,
        }
    }

    fn keys(ids: &[i64]) -> Vec<Vec<(String, Value)>> {
        ids.iter()
            .map(|id| vec![("id".to_owned(), json!(id))])
            .collect()
    }

    #[tokio::test]
    async fn batched_traversal_matches_per_parent_traversal() {
        let adapter = adapter_with(&SCHEMA).await;
        let graph = adapter.discover(&[], "default").await.unwrap();
        let table = |name: &str| graph.resources.iter().find(|r| r.name == name).unwrap();
        let relation = &graph.relationships[0];
        let mut tx = adapter.begin().await.unwrap();
        // "in" reads join keys from the parent identity; "out" has to join the parent table.
        for (direction, source, target, parents) in [
            ("in", table("authors"), table("books"), keys(&[1, 2, 3])),
            ("out", table("books"), table("authors"), keys(&[1, 3, 6])),
        ] {
            for (offset, limit) in [(0, 10), (1, 1), (5, 2)] {
                let mut op = request(relation, direction, offset, limit);
                let batched = tx
                    .traverse_batch(source, target, None, relation, &parents, &op)
                    .await
                    .unwrap()
                    .expect("foreign keys batch");
                let mut single = Vec::new();
                for parent in &parents {
                    op.identity = parent.clone();
                    single.push(
                        tx.traverse(source, target, None, relation, &op)
                            .await
                            .unwrap(),
                    );
                }
                assert_eq!(batched, single, "{direction} offset {offset} limit {limit}");
            }
        }
        tx.rollback().await.unwrap();
    }

    #[tokio::test]
    async fn batched_query_shape_and_fallbacks() {
        let adapter = adapter_with(&SCHEMA).await;
        let graph = adapter.discover(&[], "default").await.unwrap();
        let table = |name: &str| graph.resources.iter().find(|r| r.name == name).unwrap();
        let (authors, books) = (table("authors"), table("books"));
        let relation = &graph.relationships[0];
        let mut op = request(relation, "in", 0, 5);
        let build = |op: &Traverse, parents: &[Vec<(String, Value)>]| {
            traverse_batch_query(authors, books, None, relation, parents, op).unwrap()
        };

        let sql = sql_text(build(&op, &keys(&[1, 2])).unwrap());
        assert!(
            sql.starts_with("WITH __axion_parents(__axion_parent_idx,__axion_k0) AS (VALUES (")
        );
        assert!(sql.contains(
            "ROW_NUMBER() OVER (PARTITION BY p.__axion_parent_idx ORDER BY b.\"id\" DESC)"
        ));
        assert!(sql.contains("JOIN \"main\".\"books\" b ON b.\"author_id\"=p.__axion_k0"));
        assert!(
            !sql.contains("\"authors\""),
            "direct keys skip the parent table"
        );
        assert!(sql.ends_with("ORDER BY __axion_parent_idx ASC, __axion_rn ASC"));

        // Two binds per parent: 450 parents no longer fit the 900 parameter budget.
        let many: Vec<i64> = (0..450).collect();
        assert!(build(&op, &keys(&many)).is_none());
        op.with_edge = true;
        assert!(build(&op, &keys(&[1])).is_none());
    }

    async fn adapter_with(statements: &[&str]) -> Arc<dyn BackendAdapter> {
        let adapter = SqliteDriver::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        for statement in statements {
            adapter.exec_raw(statement, Value::Null).await.unwrap();
        }
        adapter
    }

    fn sql_text(q: QueryBuilder<'static, Sqlite>) -> String {
        q.sql().to_owned()
    }
}
