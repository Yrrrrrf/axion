//! Turso Database (v0.8.4) implementation of [`BackendAdapter`] and [`BackendTransaction`].

mod discover;

use async_trait::async_trait;
use axion_db::{
    contract::{Filter, Operation, QuerySpec, Relationship, Resource, SchemaGraph, Traverse},
    driver::{Driver, FlatReadPlan},
    engine::{
        BackendAdapter, BackendResult, BackendTransaction, Engine, EngineError, ExecutionContext,
    },
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE};
use serde_json::{Map, Value, json};
use std::{any::Any, borrow::Cow, fmt::Write, sync::Arc, time::Duration};
use turso::{Builder, Connection, Database, Value as TursoValue, params::Params};

const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_millis(5000);

/// Turso Database (v0.8.4) implementation of [`BackendAdapter`].
#[derive(Clone)]
pub struct TursoAdapter(pub Database);

/// Pluggable [`Driver`] factory for Turso (`turso://` and `libsql://` local paths).
#[derive(Debug, Clone, Copy, Default)]
pub struct TursoDriver;

#[async_trait]
impl Driver for TursoDriver {
    fn name(&self) -> &'static str {
        "turso"
    }
    fn schemes(&self) -> &'static [&'static str] {
        &["turso", "libsql"]
    }
    async fn connect(&self, url: &str) -> Result<Arc<dyn BackendAdapter>, EngineError> {
        let path = url
            .strip_prefix("turso://")
            .or_else(|| url.strip_prefix("libsql://"))
            .unwrap_or(url);
        Ok(Arc::new(TursoAdapter::open_local(path).await?))
    }
}

/// Extension methods adding Turso constructors and handle access onto [`Engine`].
#[async_trait]
pub trait TursoEngineExt {
    async fn turso(db: Database, namespaces: Vec<String>) -> Result<Engine, EngineError>;
    fn turso_db(&self) -> Option<&Database>;
}

#[async_trait]
impl TursoEngineExt for Engine {
    async fn turso(db: Database, namespaces: Vec<String>) -> Result<Engine, EngineError> {
        Engine::discover(Arc::new(TursoAdapter::new(db)), namespaces, "default").await
    }
    fn turso_db(&self) -> Option<&Database> {
        self.adapter::<TursoAdapter>().map(|a| &a.0)
    }
}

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

struct TursoTransaction {
    conn: Connection,
}

#[async_trait]
impl BackendAdapter for TursoAdapter {
    async fn discover(
        &self,
        namespaces: &[String],
        source: &str,
    ) -> Result<SchemaGraph, EngineError> {
        let conn = self.connect()?;
        discover::discover(&conn, namespaces, source).await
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

#[async_trait]
impl BackendTransaction for TursoTransaction {
    async fn lock(&mut self, r: &Resource, _: &[(String, Value)]) -> Result<(), EngineError> {
        // A write matching no row takes the database write lock, so a concurrent writer
        // cannot change the record between the following read and write.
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
        self.conn.execute(&sql, ()).await.map_err(map_error)?;
        Ok(())
    }
    async fn execute(
        &mut self,
        r: &Resource,
        op: &Operation,
    ) -> Result<BackendResult, EngineError> {
        if op.kind == "read" {
            return read_rows(&self.conn, r, op).await;
        }
        check_bind_count(
            op.identity
                .len()
                .saturating_add(op.values.len())
                .saturating_add(2),
            &[&op.query.filters],
            MAX_STATEMENT_PARAMS,
        )?;
        let mut q = SqlBuilder::new(match op.kind.as_str() {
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
                        &op.values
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
                    bind_value(&mut q, r, n, v)?;
                }
                q.push(")");
            }
            "update" => {
                for (i, (n, v)) in op.values.iter().enumerate() {
                    if i > 0 {
                        q.push(",");
                    }
                    q.push(&ident(n)).push("=");
                    bind_value(&mut q, r, n, v)?;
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
            let (sql, params) = q.into_parts();
            let count = self.conn.execute(&sql, params).await.map_err(map_error)?;
            return Ok(BackendResult::Count(count));
        }
        if op.kind == "create" || !op.values.is_empty() {
            q.push(" RETURNING *");
        }
        let (sql, params) = q.into_parts();
        let (col_names, rows) = collect_rows(&self.conn, &sql, params).await?;
        let record = rows
            .first()
            .map(|row| RowDecoder::new(r, &col_names, None)?.decode(row))
            .transpose()?;
        Ok(BackendResult::Record(record))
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
        let mut q = SqlBuilder::new(format!("SELECT {}", select(target, "b")));
        if op.with_edge {
            let edge = backing.ok_or_else(|| bad("Missing edge resource"))?;
            q.push(",").push(&select(edge, "e"));
        }
        q.push(" FROM ").push(&table(source)).push(" a");
        if let Some(edge) = backing {
            let f = pair("a", "e", from, ef);
            let t = pair("b", "e", to, et);
            q.push(" JOIN ").push(&table(edge)).push(" e ON ");
            if !rel.directed && rel.source == rel.target {
                let rf = pair("a", "e", to, et);
                let rt = pair("b", "e", from, ef);
                q.push(&format!(
                    "({f}) OR ({rf}) JOIN {} b ON (({f}) AND ({t})) OR (({rf}) AND ({rt}))",
                    table(target)
                ));
            } else {
                q.push(&f)
                    .push(" JOIN ")
                    .push(&table(target))
                    .push(" b ON ")
                    .push(&t);
            }
        } else {
            q.push(" JOIN ")
                .push(&table(target))
                .push(" b ON ")
                .push(&pair("a", "b", from, to));
        }
        predicate(&mut q, source, &op.identity, &[], "a", " WHERE ")?;
        predicate(&mut q, target, &[], &op.query.filters, "b", " AND ")?;
        if let Some(edge) = backing {
            predicate(&mut q, edge, &[], &op.edge_filters, "e", " AND ")?;
        }
        order(&mut q, target, backing, &op.query, "b");
        page(&mut q, &op.query)?;

        let (sql, params) = q.into_parts();
        let (col_names, rows) = collect_rows(&self.conn, &sql, params).await?;
        let records = RowDecoder::new(target, &col_names, Some("b"))?;
        let edges = backing
            .filter(|_| op.with_edge)
            .map(|edge| RowDecoder::new(edge, &col_names, Some("e")))
            .transpose()?;
        rows.iter()
            .map(|row| {
                let record = records.decode(row)?;
                if let Some(edges) = &edges {
                    Ok(json!({ "record": record, "edge": edges.decode(row)? }))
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
        let (sql, params) = q.into_parts();
        let (col_names, rows) = collect_rows(&self.conn, &sql, params).await?;
        let parent_slot = col_names
            .iter()
            .position(|c| c == "__axion_parent_idx")
            .ok_or_else(|| bad("Batched traversal lost its parent index"))?;
        let records = RowDecoder::new(target, &col_names, Some("b"))?;
        for row in &rows {
            let bucket = match row.get(parent_slot) {
                Some(TursoValue::Integer(i)) => {
                    usize::try_from(*i).ok().and_then(|i| buckets.get_mut(i))
                }
                _ => None,
            };
            bucket
                .ok_or_else(|| bad("Batched traversal parent index out of range"))?
                .push(records.decode(row)?);
        }
        Ok(Some(buckets))
    }
    async fn commit(self: Box<Self>) -> Result<(), EngineError> {
        self.conn.execute("COMMIT", ()).await.map_err(map_error)?;
        Ok(())
    }

    async fn rollback(self: Box<Self>) -> Result<(), EngineError> {
        self.conn.execute("ROLLBACK", ()).await.map_err(map_error)?;
        Ok(())
    }
}

async fn read_projected_raw(
    conn: &Connection,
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
    let mut projected_cols = Vec::with_capacity(op.query.projection.len());
    for path in &op.query.projection {
        let col = r
            .column(&path[0])
            .ok_or_else(|| bad("Unknown projection column"))?;
        projected_cols.push(col);
    }
    let select_list = projected_cols
        .iter()
        .map(|c| ident(&c.name))
        .collect::<Vec<_>>()
        .join(", ");
    let mut q = SqlBuilder::new(format!("SELECT {select_list} FROM {}", table(r)));
    predicate(&mut q, r, &op.identity, &op.query.filters, "", " WHERE ")?;
    seek(&mut q, r, op)?;
    order(&mut q, r, None, &op.query, "");
    page(&mut q, &op.query)?;
    let (sql, params) = q.into_parts();
    let (_, rows) = collect_rows(conn, &sql, params).await?;
    let mut decoded = Vec::with_capacity(rows.len());
    for row in &rows {
        let mut out = Map::with_capacity(projected_cols.len());
        for (idx, col) in projected_cols.iter().enumerate() {
            let val = row
                .get(idx)
                .map(|cell| decode_value(cell, &col.logical_type))
                .transpose()?
                .unwrap_or(Value::Null);
            out.insert(col.name.clone(), val);
        }
        decoded.push(Value::Object(out));
    }
    let json_str = serde_json::to_string(&decoded)
        .map_err(|_| EngineError::InvalidRecord("Failed to serialize projected rows".into()))?;
    Ok(BackendResult::RawJson(json_str))
}

async fn read_rows(
    conn: &Connection,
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
    let mut q = SqlBuilder::new(format!("SELECT * FROM {}", table(r)));
    predicate(&mut q, r, &op.identity, &op.query.filters, "", " WHERE ")?;
    seek(&mut q, r, op)?;
    order(&mut q, r, None, &op.query, "");
    page(&mut q, &op.query)?;
    let (sql, params) = q.into_parts();
    let (col_names, rows) = collect_rows(conn, &sql, params).await?;
    let decoder = RowDecoder::new(r, &col_names, None)?;
    let decoded = rows
        .iter()
        .map(|row| decoder.decode(row))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(BackendResult::Rows(decoded))
}

/// Execute a query and fully exhaust + drop the [`turso::Rows`] handle before returning.
///
/// Turso forbids committing a transaction or starting another statement while a `Rows`
/// stream is still active on the connection.
pub(crate) async fn collect_rows(
    conn: &Connection,
    sql: &str,
    params: Params,
) -> Result<(Vec<String>, Vec<Vec<TursoValue>>), EngineError> {
    let mut rows = conn.query(sql, params).await.map_err(map_error)?;
    let col_names = rows.column_names();
    let col_count = col_names.len();
    let mut out = Vec::new();
    while let Some(row) = rows.next().await.map_err(map_error)? {
        let mut values = Vec::with_capacity(col_count);
        for i in 0..col_count {
            values.push(row.get_value(i).map_err(map_error)?);
        }
        out.push(values);
    }
    drop(rows);
    Ok((col_names, out))
}

pub(crate) fn map_error(err: turso::Error) -> EngineError {
    match &err {
        turso::Error::Constraint(_) => EngineError::Conflict,
        turso::Error::BusySnapshot(msg) | turso::Error::Busy(msg) => {
            EngineError::Transient(msg.clone())
        }
        turso::Error::Error(msg) => {
            let lower = msg.to_ascii_lowercase();
            if lower.contains("constraint failed")
                || lower.contains("unique constraint")
                || lower.contains("foreign key constraint")
                || lower.contains("check constraint")
                || lower.contains("not null constraint")
                || lower.contains("primary key")
            {
                EngineError::Conflict
            } else if lower.contains("write-write conflict")
                || lower.contains("snapshot is stale")
                || lower.contains("database is locked")
                || lower.contains("database is busy")
            {
                EngineError::Transient(msg.clone())
            } else {
                EngineError::backend(err)
            }
        }
        _ => EngineError::backend(err),
    }
}

struct SqlBuilder {
    sql: String,
    params: Vec<TursoValue>,
}

impl SqlBuilder {
    fn new(initial: impl Into<String>) -> Self {
        Self {
            sql: initial.into(),
            params: Vec::new(),
        }
    }

    fn push(&mut self, fragment: &str) -> &mut Self {
        self.sql.push_str(fragment);
        self
    }

    fn push_bind(&mut self, val: TursoValue) -> &mut Self {
        self.params.push(val);
        let _ = write!(self.sql, "?{}", self.params.len());
        self
    }

    fn into_parts(self) -> (String, Params) {
        let params = if self.params.is_empty() {
            Params::None
        } else {
            Params::Positional(self.params)
        };
        (self.sql, params)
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
) -> Result<Option<SqlBuilder>, EngineError> {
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
    let mut q = SqlBuilder::new("WITH __axion_parents(__axion_parent_idx,");
    q.push(&key_names.join(",")).push(") AS (VALUES ");
    for (index, identity) in parent_keys.iter().enumerate() {
        axion_db::driver::complete_identity(source, identity)?;
        q.push(if index == 0 { "(" } else { ",(" });
        q.push_bind(TursoValue::Integer(
            i64::try_from(index).map_err(|_| bad("Batch too large"))?,
        ));
        for key in keys {
            let (_, value) = identity
                .iter()
                .find(|(name, _)| name == key)
                .ok_or_else(|| bad("Complete identity required"))?;
            q.push(",");
            bind_value(&mut q, source, key, value)?;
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
        .push(&columns)
        .push(",ROW_NUMBER() OVER (PARTITION BY p.__axion_parent_idx")
        .push(&order)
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
            .push(&table(target))
            .push(" b ON ")
            .push(&on("b", to));
    } else {
        let join = from
            .iter()
            .zip(to)
            .map(|(a, b)| format!("a.{}=b.{}", ident(a), ident(b)))
            .collect::<Vec<_>>()
            .join(" AND ");
        q.push(" JOIN ")
            .push(&table(source))
            .push(" a ON ")
            .push(&on("a", keys));
        q.push(" JOIN ")
            .push(&table(target))
            .push(" b ON ")
            .push(&join);
    }
    predicate(&mut q, target, &[], &op.query.filters, "b", " WHERE ")?;

    let offset = i64::try_from(op.query.offset).map_err(|_| bad("Invalid offset"))?;
    let limit = i64::try_from(op.query.limit).map_err(|_| bad("Invalid limit"))?;
    q.push(") WHERE __axion_rn > ");
    q.push_bind(TursoValue::Integer(offset));
    q.push(" AND __axion_rn <= ");
    q.push_bind(TursoValue::Integer(offset.saturating_add(limit)));
    q.push(" ORDER BY __axion_parent_idx ASC, __axion_rn ASC");
    Ok(Some(q))
}

pub(crate) fn bad(s: impl Into<String>) -> EngineError {
    EngineError::Invalid(s.into())
}

pub(crate) fn ident(s: &str) -> String {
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

fn order(q: &mut SqlBuilder, r: &Resource, b: Option<&Resource>, spec: &QuerySpec, alias: &str) {
    let keys = order_keys(r, b, spec, alias);
    if !keys.is_empty() {
        q.push(" ORDER BY ").push(&keys.join(","));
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
fn page(q: &mut SqlBuilder, spec: &QuerySpec) -> Result<(), EngineError> {
    let limit = i64::try_from(spec.limit).map_err(|_| bad("Invalid limit"))?;
    let offset = i64::try_from(spec.offset).map_err(|_| bad("Invalid offset"))?;
    q.push(" LIMIT ")
        .push_bind(TursoValue::Integer(limit))
        .push(" OFFSET ")
        .push_bind(TursoValue::Integer(offset));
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
fn seek(q: &mut SqlBuilder, r: &Resource, op: &Operation) -> Result<(), EngineError> {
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
    q: &mut SqlBuilder,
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
            q.push("lower(").push(&col).push(") LIKE lower(");
            bind_value(q, r, name, v)?;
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
            q.push(&col)
                .push(if op == "in" { " IN (" } else { " NOT IN (" });
            for (j, item) in values.iter().enumerate() {
                if j > 0 {
                    q.push(",");
                }
                bind_value(q, r, name, item)?;
            }
            q.push(")");
        } else {
            q.push(&col);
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
                bind_value(q, r, name, v)?;
            }
        }
    }
    Ok(())
}

fn bind_value(q: &mut SqlBuilder, r: &Resource, name: &str, v: &Value) -> Result<(), EngineError> {
    let kind = r
        .column(name)
        .ok_or_else(|| bad("Unknown column"))?
        .logical_type
        .kind
        .as_str();
    let tv = match (kind, v) {
        ("json", _) => TursoValue::Text(v.to_string()),
        (_, Value::Null) => TursoValue::Null,
        ("binary", Value::String(s)) => TursoValue::Blob(
            axion_db::validation::decode_binary(s).ok_or_else(|| bad("Invalid binary value"))?,
        ),
        (_, Value::String(s)) => TursoValue::Text(s.clone()),
        (_, Value::Bool(b)) => TursoValue::Integer(i64::from(*b)),
        (_, Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                TursoValue::Integer(i)
            } else if let Some(f) = n.as_f64() {
                TursoValue::Real(f)
            } else {
                return Err(bad("Number outside SQLite range"));
            }
        }
        (_, other) => TursoValue::Text(other.to_string()),
    };
    q.push_bind(tv);
    Ok(())
}

fn json_to_turso_value(v: Value) -> Result<TursoValue, EngineError> {
    match v {
        Value::Null => Ok(TursoValue::Null),
        Value::Bool(b) => Ok(TursoValue::Integer(i64::from(b))),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(TursoValue::Integer(i))
            } else if let Some(f) = n.as_f64() {
                Ok(TursoValue::Real(f))
            } else {
                Err(bad("Number outside SQLite range"))
            }
        }
        Value::String(s) => Ok(TursoValue::Text(s)),
        other => Ok(TursoValue::Text(other.to_string())),
    }
}

fn json_to_params(params: Value) -> Result<Params, EngineError> {
    match params {
        Value::Null => Ok(Params::None),
        Value::Array(items) => {
            let values = items
                .into_iter()
                .map(json_to_turso_value)
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Params::Positional(values))
        }
        Value::Object(map) => {
            let named = map
                .into_iter()
                .map(|(k, v)| Ok((Cow::Owned(k), json_to_turso_value(v)?)))
                .collect::<Result<Vec<_>, EngineError>>()?;
            Ok(Params::Named(named))
        }
        _ => Err(bad(
            "Raw query parameters must be null, an array, or an object",
        )),
    }
}

fn decode_value(
    raw: &TursoValue,
    ty: &axion_db::contract::LogicalType,
) -> Result<Value, EngineError> {
    let k = ty.kind.as_str();
    let v = match raw {
        TursoValue::Null => Value::Null,
        TursoValue::Integer(n) => {
            if k == "boolean" {
                json!(*n != 0)
            } else if k == "decimal" {
                Value::String(n.to_string())
            } else {
                json!(n)
            }
        }
        TursoValue::Real(f) => {
            if k == "decimal" {
                json!(format!(
                    "{:.*}",
                    ty.scale.unwrap_or(10).clamp(0, 64) as usize,
                    f
                ))
            } else {
                json!(f)
            }
        }
        TursoValue::Blob(bytes) => json!(URL_SAFE.encode(bytes)),
        TursoValue::Text(s) => {
            if k == "json" {
                serde_json::from_str(s)
                    .map_err(|_| EngineError::InvalidRecord("Invalid JSON value".into()))?
            } else {
                json!(s)
            }
        }
    };
    Ok(v)
}

/// Turns result rows into records of `resource`. Column positions are resolved once per
/// result set, not once per cell.
struct RowDecoder<'a> {
    resource: &'a Resource,
    /// Result-set position of each resource column, in column order.
    slots: Vec<usize>,
}

impl<'a> RowDecoder<'a> {
    /// With `alias`, column `i` of the resource is selected as `{alias}{i}`.
    fn new(
        resource: &'a Resource,
        col_names: &[String],
        alias: Option<&str>,
    ) -> Result<Self, EngineError> {
        let slots = resource
            .columns
            .iter()
            .enumerate()
            .map(|(i, col)| {
                let name = alias.map_or_else(
                    || Cow::Borrowed(col.name.as_str()),
                    |a| Cow::Owned(format!("{a}{i}")),
                );
                col_names
                    .iter()
                    .position(|c| *c == name)
                    .or_else(|| col_names.iter().position(|c| c.eq_ignore_ascii_case(&name)))
                    .ok_or_else(|| {
                        EngineError::InvalidRecord(format!("Missing column '{name}' in result row"))
                    })
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { resource, slots })
    }

    fn decode(&self, row: &[TursoValue]) -> Result<Value, EngineError> {
        let mut out = Map::with_capacity(self.slots.len());
        for (col, &idx) in self.resource.columns.iter().zip(&self.slots) {
            let raw = row.get(idx).ok_or_else(|| {
                EngineError::InvalidRecord(format!("Row missing value at index {idx}"))
            })?;
            out.insert(col.name.clone(), decode_value(raw, &col.logical_type)?);
        }
        Ok(Value::Object(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axion_db::{
        contract::{Filter, Operation, QuerySpec, ResourceId, Sort, Traverse},
        engine::Engine,
    };

    async fn setup_test_db() -> Database {
        let db = Builder::new_local(":memory:")
            .build()
            .await
            .expect("open in-memory turso db");
        let conn = db.connect().expect("connect");
        conn.execute_batch(
            "CREATE TABLE authors (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL,
                email TEXT UNIQUE NOT NULL,
                active INTEGER NOT NULL DEFAULT 1
            ) STRICT;
            CREATE TABLE articles (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                author_id INTEGER NOT NULL REFERENCES authors(id) ON DELETE CASCADE,
                title TEXT NOT NULL,
                score REAL NOT NULL DEFAULT 0.0,
                embedding F32_BLOB(3)
            );
            CREATE VIEW active_authors AS
                SELECT id, name, email FROM authors WHERE active = 1;",
        )
        .await
        .expect("create schema");
        db
    }

    fn resource_id(name: &str, kind: &str) -> ResourceId {
        ResourceId {
            source: "default".into(),
            namespace: "main".into(),
            name: name.into(),
            kind: kind.into(),
        }
    }

    #[tokio::test]
    async fn discover_tables_views_pks_fks_strict_and_vector_columns() {
        let db = setup_test_db().await;
        let adapter = Arc::new(TursoAdapter::new(db));
        let engine = Engine::discover(adapter, vec![], "default")
            .await
            .expect("discover");

        let graph = engine.graph();
        assert_eq!(graph.namespaces, vec!["main".to_string()]);

        let authors = graph
            .resource(&resource_id("authors", "table"))
            .expect("authors table");
        assert!(!authors.is_view);
        assert_eq!(authors.primary_key_columns, vec!["id".to_string()]);
        assert_eq!(
            authors.column("name").expect("name").logical_type.kind,
            "string"
        );
        assert!(!authors.column("name").expect("name").is_nullable);

        let articles = graph
            .resource(&resource_id("articles", "table"))
            .expect("articles table");
        assert_eq!(articles.primary_key_columns, vec!["id".to_string()]);
        let emb = articles.column("embedding").expect("embedding col");
        assert_eq!(emb.sql_type, "F32_BLOB(3)");
        assert_eq!(emb.logical_type.kind, "binary");
        let fk_ref = articles
            .column("author_id")
            .expect("author_id")
            .foreign_key
            .as_ref()
            .expect("fk reference");
        assert_eq!(fk_ref.table, "authors");
        assert_eq!(fk_ref.column, "id");

        let view = graph
            .resource(&resource_id("active_authors", "view"))
            .expect("active_authors view");
        assert!(view.is_view);
        assert_eq!(view.supported_operations, vec!["read".to_string()]);

        assert_eq!(graph.relationships.len(), 1);
        let rel = &graph.relationships[0];
        assert_eq!(rel.kind, "foreign_key");
        assert_eq!(rel.source.name, "articles");
        assert_eq!(rel.target.name, "authors");
        assert_eq!(rel.source_fields, vec!["author_id".to_string()]);
        assert_eq!(rel.target_fields, vec!["id".to_string()]);
        assert_eq!(rel.on_delete.as_deref(), Some("CASCADE"));
    }

    #[tokio::test]
    async fn full_crud_filters_sort_pagination_and_conflict() {
        let db = setup_test_db().await;
        let engine = Engine::discover(Arc::new(TursoAdapter(db)), vec![], "default")
            .await
            .expect("discover");

        let authors_id = resource_id("authors", "table");

        // Create records
        let alice = engine
            .execute(Operation {
                kind: "create".into(),
                resource: authors_id.clone(),
                values: vec![
                    ("name".into(), json!("Alice")),
                    ("email".into(), json!("alice@example.com")),
                ],
                ..Default::default()
            })
            .await
            .expect("create alice");
        assert_eq!(alice["name"], "Alice");
        assert_eq!(alice["active"], 1);
        let alice_id = alice["id"].as_i64().expect("alice id");

        let bob = engine
            .execute(Operation {
                kind: "create".into(),
                resource: authors_id.clone(),
                values: vec![
                    ("name".into(), json!("Bob")),
                    ("email".into(), json!("bob@example.com")),
                    ("active".into(), json!(0)),
                ],
                ..Default::default()
            })
            .await
            .expect("create bob");
        let bob_id = bob["id"].as_i64().expect("bob id");

        let carol = engine
            .execute(Operation {
                kind: "create".into(),
                resource: authors_id.clone(),
                values: vec![
                    ("name".into(), json!("Carol")),
                    ("email".into(), json!("carol@example.com")),
                ],
                ..Default::default()
            })
            .await
            .expect("create carol");
        assert_eq!(carol["name"], "Carol");

        // Unique constraint violation -> EngineError::Conflict
        let dup_err = engine
            .execute(Operation {
                kind: "create".into(),
                resource: authors_id.clone(),
                values: vec![
                    ("name".into(), json!("Alice Clone")),
                    ("email".into(), json!("alice@example.com")),
                ],
                ..Default::default()
            })
            .await
            .expect_err("duplicate email must fail");
        assert!(
            matches!(dup_err, EngineError::Conflict),
            "expected Conflict, got {dup_err:?}"
        );

        // Read with ilike filter, sort DESC, limit & offset
        let rows = engine
            .read(
                authors_id.clone(),
                QuerySpec {
                    filters: vec![Filter {
                        field: "email".into(),
                        operator: "ilike".into(),
                        value: json!("%@EXAMPLE.COM"),
                    }],
                    sort: vec![Sort {
                        field: "name".into(),
                        descending: true,
                    }],
                    limit: 2,
                    offset: 1,
                    ..Default::default()
                },
            )
            .await
            .expect("filtered read");
        let arr = rows.as_array().expect("rows array");
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["name"], "Bob");
        assert_eq!(arr[1]["name"], "Alice");

        // Read with `in` and `eq` filters
        let active_named = engine
            .read(
                authors_id.clone(),
                QuerySpec {
                    filters: vec![
                        Filter {
                            field: "name".into(),
                            operator: "in".into(),
                            value: json!(["Alice", "Bob"]),
                        },
                        Filter {
                            field: "active".into(),
                            operator: "eq".into(),
                            value: json!(1),
                        },
                    ],
                    ..Default::default()
                },
            )
            .await
            .expect("in + eq read");
        let arr = active_named.as_array().expect("array");
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["name"], "Alice");

        // Update record
        let updated = engine
            .execute(Operation {
                kind: "update".into(),
                resource: authors_id.clone(),
                identity: vec![("id".into(), json!(alice_id))],
                values: vec![("name".into(), json!("Alice Lovelace"))],
                ..Default::default()
            })
            .await
            .expect("update alice");
        assert_eq!(updated["name"], "Alice Lovelace");

        // Delete record
        let deleted = engine
            .execute(Operation {
                kind: "delete".into(),
                resource: authors_id.clone(),
                identity: vec![("id".into(), json!(bob_id))],
                ..Default::default()
            })
            .await
            .expect("delete bob");
        assert_eq!(deleted, json!(1));

        // Verify remaining count
        let remaining = engine
            .read(authors_id, QuerySpec::default())
            .await
            .expect("read remaining");
        assert_eq!(remaining.as_array().expect("array").len(), 2);
    }

    #[tokio::test]
    async fn direct_read_exec_raw_ping_and_adapter_downcast() {
        let adapter = TursoAdapter::open_local(":memory:")
            .await
            .expect("open_local");
        assert!(adapter.ping().await);

        let raw_ddl = adapter
            .exec_raw(
                "CREATE TABLE kv (id INTEGER PRIMARY KEY, label TEXT NOT NULL) STRICT",
                Value::Null,
            )
            .await
            .expect("create table via exec_raw");
        assert_eq!(raw_ddl["rows_affected"], 0);

        let raw_insert = adapter
            .exec_raw(
                "INSERT INTO kv (id, label) VALUES (?1, ?2)",
                json!([1, "hello"]),
            )
            .await
            .expect("insert via exec_raw");
        assert_eq!(raw_insert["rows_affected"], 1);

        let engine = Engine::discover(Arc::new(adapter), vec![], "default")
            .await
            .expect("discover");
        assert!(engine.ping().await);
        assert!(engine.adapter::<TursoAdapter>().is_some());

        let kv_id = resource_id("kv", "table");
        let resource = engine.graph().resource(&kv_id).expect("kv resource");
        let direct = engine
            .adapter::<TursoAdapter>()
            .expect("turso adapter")
            .execute_direct(
                resource,
                &Operation {
                    kind: "read".into(),
                    resource: kv_id.clone(),
                    query: QuerySpec::default(),
                    ..Default::default()
                },
                &ExecutionContext::default(),
            )
            .await
            .expect("direct read should return Some")
            .expect("direct read ok");
        match direct {
            BackendResult::Rows(rows) => {
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0]["label"], "hello");
            }
            other => panic!("expected BackendResult::Rows, got {other:?}"),
        }

        // Non-read operations must return None from execute_direct
        let non_read = engine
            .adapter::<TursoAdapter>()
            .expect("turso adapter")
            .execute_direct(
                resource,
                &Operation {
                    kind: "delete".into(),
                    resource: kv_id,
                    ..Default::default()
                },
                &ExecutionContext::default(),
            )
            .await;
        assert!(non_read.is_none());
    }

    #[tokio::test]
    async fn foreign_key_traversal_through_engine() {
        let db = setup_test_db().await;
        let engine = Engine::discover(Arc::new(TursoAdapter(db)), vec![], "default")
            .await
            .expect("discover");

        let authors_id = resource_id("authors", "table");
        let articles_id = resource_id("articles", "table");

        let author = engine
            .execute(Operation {
                kind: "create".into(),
                resource: authors_id.clone(),
                values: vec![
                    ("name".into(), json!("Ada")),
                    ("email".into(), json!("ada@example.com")),
                ],
                ..Default::default()
            })
            .await
            .expect("create author");
        let author_id = author["id"].as_i64().expect("author id");

        let vec_bytes: Vec<u8> = [0.5_f32, -0.25_f32, 1.0_f32]
            .iter()
            .flat_map(|f| f.to_le_bytes())
            .collect();
        let vec_b64 = URL_SAFE.encode(&vec_bytes);

        let art1 = engine
            .execute(Operation {
                kind: "create".into(),
                resource: articles_id.clone(),
                values: vec![
                    ("author_id".into(), json!(author_id)),
                    ("title".into(), json!("Analytical Engine")),
                    ("score".into(), json!(9.5)),
                    ("embedding".into(), json!(vec_b64)),
                ],
                ..Default::default()
            })
            .await
            .expect("create article 1");
        let art1_id = art1["id"].as_i64().expect("art1 id");
        assert_eq!(art1["embedding"], json!(vec_b64));

        engine
            .execute(Operation {
                kind: "create".into(),
                resource: articles_id,
                values: vec![
                    ("author_id".into(), json!(author_id)),
                    ("title".into(), json!("Notes on Babbage")),
                    ("score".into(), json!(8.0)),
                ],
                ..Default::default()
            })
            .await
            .expect("create article 2");

        let rel_id = engine.graph().relationships[0].id.clone();

        // Outbound traversal: article -> author
        let out_authors = engine
            .traverse(Traverse {
                relationship: rel_id.clone(),
                direction: "out".into(),
                identity: vec![("id".into(), json!(art1_id))],
                ..Default::default()
            })
            .await
            .expect("traverse out");
        let out_arr = out_authors.as_array().expect("out array");
        assert_eq!(out_arr.len(), 1);
        assert_eq!(out_arr[0]["name"], "Ada");

        // Inbound traversal: author -> articles (sorted by score DESC)
        let in_articles = engine
            .traverse(Traverse {
                relationship: rel_id,
                direction: "in".into(),
                identity: vec![("id".into(), json!(author_id))],
                query: QuerySpec {
                    sort: vec![Sort {
                        field: "score".into(),
                        descending: true,
                    }],
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .expect("traverse in");
        let in_arr = in_articles.as_array().expect("in array");
        assert_eq!(in_arr.len(), 2);
        assert_eq!(in_arr[0]["title"], "Analytical Engine");
        assert_eq!(in_arr[1]["title"], "Notes on Babbage");
    }

    #[tokio::test]
    async fn filter_operators_rollback_and_rediscover() {
        let db = setup_test_db().await;
        let adapter = Arc::new(TursoAdapter::new(db));
        let engine = Engine::discover(adapter.clone(), vec![], "default")
            .await
            .expect("discover");

        let authors_id = resource_id("authors", "table");
        let articles_id = resource_id("articles", "table");

        let author = engine
            .execute(Operation {
                kind: "create".into(),
                resource: authors_id.clone(),
                values: vec![
                    ("name".into(), json!("Grace")),
                    ("email".into(), json!("grace@example.com")),
                ],
                ..Default::default()
            })
            .await
            .expect("create author");
        let author_id = author["id"].as_i64().expect("author id");

        for (title, score) in [("Alpha", 1.5), ("Beta", 5.0), ("Gamma", 9.0)] {
            engine
                .execute(Operation {
                    kind: "create".into(),
                    resource: articles_id.clone(),
                    values: vec![
                        ("author_id".into(), json!(author_id)),
                        ("title".into(), json!(title)),
                        ("score".into(), json!(score)),
                    ],
                    ..Default::default()
                })
                .await
                .expect("create article");
        }

        // Test gte, lt, notin, isnull, neq, like
        let filtered = engine
            .read(
                articles_id.clone(),
                QuerySpec {
                    filters: vec![
                        Filter {
                            field: "score".into(),
                            operator: "gte".into(),
                            value: json!(1.5),
                        },
                        Filter {
                            field: "score".into(),
                            operator: "lt".into(),
                            value: json!(9.0),
                        },
                        Filter {
                            field: "title".into(),
                            operator: "notin".into(),
                            value: json!(["Alpha"]),
                        },
                        Filter {
                            field: "embedding".into(),
                            operator: "isnull".into(),
                            value: json!(true),
                        },
                        Filter {
                            field: "title".into(),
                            operator: "like".into(),
                            value: json!("B%"),
                        },
                    ],
                    ..Default::default()
                },
            )
            .await
            .expect("filter operators");
        let arr = filtered.as_array().expect("array");
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["title"], "Beta");

        // Test explicit transaction rollback
        let authors_res = engine.graph().resource(&authors_id).expect("authors");
        let mut tx = adapter.begin().await.expect("begin tx");
        tx.execute(
            authors_res,
            &Operation {
                kind: "create".into(),
                resource: authors_id.clone(),
                values: vec![
                    ("name".into(), json!("Rolled Back")),
                    ("email".into(), json!("rb@example.com")),
                ],
                ..Default::default()
            },
        )
        .await
        .expect("insert inside tx");
        tx.rollback().await.expect("rollback");

        let after_rb = engine
            .read(authors_id, QuerySpec::default())
            .await
            .expect("read after rollback");
        assert_eq!(after_rb.as_array().expect("array").len(), 1);

        // Test fork + rediscover
        let rediscovered = engine.rediscover().await.expect("rediscover");
        let names: Vec<&str> = rediscovered
            .graph()
            .resources
            .iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["active_authors", "articles", "authors"],
            "unexpected resources after rediscover"
        );
    }

    #[test]
    fn error_mapping_covers_conflict_and_transient() {
        assert!(matches!(
            map_error(turso::Error::Constraint("UNIQUE constraint failed".into())),
            EngineError::Conflict
        ));
        assert!(matches!(
            map_error(turso::Error::BusySnapshot("snapshot is stale".into())),
            EngineError::Transient(_)
        ));
        assert!(matches!(
            map_error(turso::Error::Busy("database is locked".into())),
            EngineError::Transient(_)
        ));
        assert!(matches!(
            map_error(turso::Error::Error("Write-write conflict".into())),
            EngineError::Transient(_)
        ));
        assert!(matches!(
            map_error(turso::Error::Error("syntax error".into())),
            EngineError::Backend(_)
        ));
    }
}

#[cfg(test)]
mod batch_tests {
    use super::*;
    use axion_db::contract::{Column, Sort};

    #[test]
    fn row_decoder_resolves_columns_by_name_or_alias() {
        let column = |name: &str| Column {
            name: name.into(),
            ..Column::default()
        };
        let resource = Resource {
            columns: vec![column("id"), column("Name")],
            ..Resource::default()
        };
        let names = |n: &[&str]| n.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let row = [TursoValue::Text("x".into()), TursoValue::Integer(7)];

        // Result order differs from column order, and the case does not match.
        let plain = RowDecoder::new(&resource, &names(&["name", "id"]), None).unwrap();
        assert_eq!(plain.decode(&row).unwrap(), json!({"id": 7, "Name": "x"}));
        let aliased = RowDecoder::new(&resource, &names(&["b1", "b0"]), Some("b")).unwrap();
        assert_eq!(aliased.decode(&row).unwrap(), json!({"id": 7, "Name": "x"}));
        assert!(RowDecoder::new(&resource, &names(&["id"]), None).is_err());
    }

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
        let adapter = TursoDriver.connect(":memory:").await.unwrap();
        for statement in statements {
            adapter.exec_raw(statement, Value::Null).await.unwrap();
        }
        adapter
    }

    fn sql_text(q: SqlBuilder) -> String {
        q.into_parts().0
    }
}
