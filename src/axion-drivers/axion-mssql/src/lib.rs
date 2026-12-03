//! Microsoft SQL Server (T-SQL / TDS) driver plugin for Axion.
//!
//! Uses pure-Rust [`tiberius`] (`rustls`, zero OpenSSL) with [`bb8`] connection pooling,
//! native `sys.*` catalog introspection, `OUTPUT INSERTED.*` mutations, and `SESSION_CONTEXT`
//! (`sys.sp_set_session_context`) forwarding for Row-Level Security.

pub(crate) mod backend;
pub(crate) mod catalog;

use async_trait::async_trait;
use axion_db::{
    contract::{Operation, Relationship, Resource, SchemaGraph, Traverse},
    driver::{Driver, FlatReadPlan, PoolConfig},
    engine::{
        BackendAdapter, BackendResult, BackendTransaction, Engine, EngineError, ExecutionContext,
    },
};
use bb8::{Pool, PooledConnection};
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};
use std::{any::Any, sync::Arc};
use tiberius::{AuthMethod, Client, Config, EncryptionLevel, Query};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};
use url::Url;

pub(crate) type MssqlClient = Client<Compat<TcpStream>>;
pub type MssqlPool = Pool<MssqlConnectionManager>;

/// Pooled SQL Server connection tracking whether an active transaction or session context
/// makes the connection unsafe to reuse without clean commit/rollback + cleanup.
pub struct MssqlConn {
    client: MssqlClient,
    dirty: bool,
}

/// Map a [`tiberius::error::Error`] into [`EngineError`], classifying SQL Server constraint
/// violations (`2601`, `2627`, `547`) as [`EngineError::Conflict`] and deadlock/lock/throttling
/// errors (`1205`, `1222`, `4060`, `40197`, `40501`, `40613`, `49918`) as [`EngineError::Transient`].
pub(crate) fn tiberius_err(error: tiberius::error::Error) -> EngineError {
    if let tiberius::error::Error::Server(ref token) = error {
        let code = token.code();
        if matches!(code, 2601 | 2627 | 547) {
            return EngineError::Conflict;
        }
        if matches!(code, 1205 | 1222 | 4060 | 40197 | 40501 | 40613 | 49918) {
            return EngineError::transient(token.message());
        }
    }
    EngineError::backend(error)
}

pub(crate) fn pool_err(error: bb8::RunError<tiberius::error::Error>) -> EngineError {
    match error {
        bb8::RunError::TimedOut => EngineError::transient("SQL Server connection pool timed out"),
        bb8::RunError::User(err) => tiberius_err(err),
    }
}

/// Parse either a URL (`mssql://user:pass@host:1433/db?trust_server_certificate=true` or
/// `sqlserver://...`) or an ADO.NET connection string (`Server=tcp:host,1433;Database=...;...`)
/// into a [`tiberius::Config`].
pub fn parse_config(connection: &str) -> Result<Config, EngineError> {
    let trimmed = connection.trim();
    if trimmed.is_empty() {
        return Err(EngineError::Invalid(
            "Empty SQL Server connection string".into(),
        ));
    }
    if trimmed.starts_with("mssql://") || trimmed.starts_with("sqlserver://") {
        let url = Url::parse(trimmed)
            .map_err(|e| EngineError::Invalid(format!("Invalid SQL Server URL: {e}")))?;
        let mut config = Config::new();
        if let Some(host) = url.host_str() {
            config.host(host);
        }
        config.port(url.port().unwrap_or(1433));
        let db = url.path().trim_start_matches('/');
        if !db.is_empty() {
            config.database(db);
        }
        if !url.username().is_empty() {
            let user = percent_decode_str(url.username())
                .decode_utf8_lossy()
                .into_owned();
            let pass = url
                .password()
                .map(|p| percent_decode_str(p).decode_utf8_lossy().into_owned())
                .unwrap_or_default();
            config.authentication(AuthMethod::sql_server(user, pass));
        }
        for (k, v) in url.query_pairs() {
            match k.to_ascii_lowercase().as_str() {
                "trust_server_certificate" | "trustservercertificate" => {
                    if matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes") {
                        config.trust_cert();
                    }
                }
                "encrypt" => match v.to_ascii_lowercase().as_str() {
                    "false" | "0" | "no" | "off" => {
                        config.encryption(EncryptionLevel::NotSupported);
                    }
                    "true" | "1" | "yes" | "required" => {
                        config.encryption(EncryptionLevel::Required);
                    }
                    "login" => {
                        config.encryption(EncryptionLevel::On);
                    }
                    _ => {}
                },
                "database" if db.is_empty() => {
                    config.database(v.as_ref());
                }
                "application_name" | "app" => {
                    config.application_name(v.as_ref());
                }
                _ => {}
            }
        }
        return Ok(config);
    }

    Config::from_ado_string(trimmed)
        .map_err(|e| EngineError::Invalid(format!("Invalid SQL Server ADO string: {e}")))
}

/// [`bb8::ManageConnection`] implementation backed by [`tiberius::Client`] over Tokio TCP.
#[derive(Clone)]
pub struct MssqlConnectionManager {
    config: Config,
}

impl MssqlConnectionManager {
    pub fn new(config: Config) -> Self {
        Self { config }
    }
}

impl bb8::ManageConnection for MssqlConnectionManager {
    type Connection = MssqlConn;
    type Error = tiberius::error::Error;

    async fn connect(&self) -> Result<Self::Connection, Self::Error> {
        let tcp = TcpStream::connect(self.config.get_addr()).await?;
        tcp.set_nodelay(true)?;
        let client = Client::connect(self.config.clone(), tcp.compat_write()).await?;
        Ok(MssqlConn {
            client,
            dirty: false,
        })
    }

    async fn is_valid(&self, conn: &mut Self::Connection) -> Result<(), Self::Error> {
        conn.client
            .simple_query("SELECT 1")
            .await?
            .into_results()
            .await?;
        Ok(())
    }

    fn has_broken(&self, conn: &mut Self::Connection) -> bool {
        conn.dirty
    }
}

/// Pluggable [`Driver`] factory for Microsoft SQL Server (`mssql://`, `sqlserver://`, or ADO.NET).
#[derive(Debug, Clone, Default)]
pub struct MssqlDriver {
    pool: PoolConfig,
}

axion_db::impl_pool_config_builders!(MssqlDriver, pool);

impl MssqlDriver {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a configured [`MssqlPool`] from a URL or ADO.NET connection string.
    pub async fn connect_pool(&self, url: &str) -> Result<MssqlPool, EngineError> {
        let config = parse_config(url)?;
        let manager = MssqlConnectionManager::new(config);
        let mut builder = Pool::builder()
            .max_size(self.pool.max_connections.unwrap_or(16))
            // Default to 1 warm connection at startup (bb8 otherwise eagerly opens `max_size`
            // full TLS + TDS handshakes synchronously before `connect_pool()` returns).
            .min_idle(Some(self.pool.min_connections.unwrap_or(1)))
            // Skip per-checkout `SELECT 1` health pings unless explicitly opted in; broken
            // connections are caught by `has_broken` (`dirty`) or retried on transient TDS error.
            .test_on_check_out(self.pool.test_before_acquire.unwrap_or(false));
        if let Some(timeout) = self.pool.acquire_timeout {
            builder = builder.connection_timeout(timeout);
        }
        if let Some(timeout) = self.pool.idle_timeout {
            builder = builder.idle_timeout(Some(timeout));
        }
        if let Some(lifetime) = self.pool.max_lifetime {
            builder = builder.max_lifetime(Some(lifetime));
        }
        builder.build(manager).await.map_err(tiberius_err)
    }
}

#[async_trait]
impl Driver for MssqlDriver {
    fn name(&self) -> &'static str {
        "mssql"
    }
    fn schemes(&self) -> &'static [&'static str] {
        &["mssql", "sqlserver"]
    }
    async fn connect(&self, url: &str) -> Result<Arc<dyn BackendAdapter>, EngineError> {
        let pool = self.connect_pool(url).await?;
        Ok(Arc::new(MssqlAdapter::new(pool)))
    }
}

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

/// Extension methods adding SQL Server constructors and pool access onto [`Engine`].
#[async_trait]
pub trait MssqlEngineExt {
    async fn mssql(pool: MssqlPool, namespaces: Vec<String>) -> Result<Engine, EngineError>;
    fn mssql_pool(&self) -> Option<&MssqlPool>;
}

#[async_trait]
impl MssqlEngineExt for Engine {
    async fn mssql(pool: MssqlPool, namespaces: Vec<String>) -> Result<Engine, EngineError> {
        Engine::discover(Arc::new(MssqlAdapter::new(pool)), namespaces, "default").await
    }
    fn mssql_pool(&self) -> Option<&MssqlPool> {
        self.adapter::<MssqlAdapter>().map(MssqlAdapter::pool)
    }
}

fn render_session_value(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

struct MssqlUnit {
    conn: PooledConnection<'static, MssqlConnectionManager>,
    session_keys: Vec<String>,
}

impl MssqlUnit {
    async fn clear_session_context(&mut self) -> bool {
        let mut all_ok = true;
        for key in self.session_keys.drain(..) {
            let mut q = Query::new("EXEC sys.sp_set_session_context @key = @P1, @value = NULL");
            q.bind(key.as_str());
            if q.execute(&mut self.conn.client).await.is_err() {
                all_ok = false;
            }
        }
        all_ok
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
        catalog::discover(&mut conn.client, namespaces, source).await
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
            let rendered = render_session_value(value);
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
        Some(backend::execute(&mut conn.client, resource, operation).await)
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
                Ok(_) => backend::execute_read_raw(&mut conn.client, resource, operation).await,
                Err(err) => Err(err),
            });
        }
        Some(backend::execute(&mut conn.client, resource, operation).await)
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

#[async_trait]
impl BackendTransaction for MssqlUnit {
    async fn lock(
        &mut self,
        resource: &Resource,
        identity: &[(String, Value)],
    ) -> Result<(), EngineError> {
        backend::lock(&mut self.conn.client, resource, identity).await
    }
    async fn execute(
        &mut self,
        resource: &Resource,
        operation: &Operation,
    ) -> Result<BackendResult, EngineError> {
        backend::execute(&mut self.conn.client, resource, operation).await
    }

    async fn traverse(
        &mut self,
        source: &Resource,
        target: &Resource,
        backing: Option<&Resource>,
        relationship: &Relationship,
        operation: &Traverse,
    ) -> Result<Vec<Value>, EngineError> {
        backend::traverse(
            &mut self.conn.client,
            source,
            target,
            backing,
            relationship,
            operation,
        )
        .await
    }

    async fn traverse_batch(
        &mut self,
        source: &Resource,
        target: &Resource,
        backing: Option<&Resource>,
        relationship: &Relationship,
        parent_keys: &[Vec<(String, Value)>],
        operation: &Traverse,
    ) -> Result<Option<Vec<Vec<Value>>>, EngineError> {
        backend::traverse_batch(
            &mut self.conn.client,
            source,
            target,
            backing,
            relationship,
            parent_keys,
            operation,
        )
        .await
    }

    async fn commit(mut self: Box<Self>) -> Result<(), EngineError> {
        let res = match self.conn.client.simple_query("COMMIT TRANSACTION").await {
            Ok(stream) => stream
                .into_results()
                .await
                .map(|_| ())
                .map_err(tiberius_err),
            Err(e) => Err(tiberius_err(e)),
        };
        let cleaned = self.clear_session_context().await;
        if res.is_ok() && cleaned {
            self.conn.dirty = false;
        }
        res
    }

    async fn rollback(mut self: Box<Self>) -> Result<(), EngineError> {
        let res = match self.conn.client.simple_query("ROLLBACK TRANSACTION").await {
            Ok(stream) => stream
                .into_results()
                .await
                .map(|_| ())
                .map_err(tiberius_err),
            Err(e) => Err(tiberius_err(e)),
        };
        let cleaned = self.clear_session_context().await;
        if res.is_ok() && cleaned {
            self.conn.dirty = false;
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mssql_and_sqlserver_urls_and_ado_strings() {
        let cfg = parse_config(
            "mssql://sa:P%40ssw0rd@127.0.0.1:1433/appdb?trust_server_certificate=true&encrypt=true",
        )
        .expect("mssql url");
        assert_eq!(cfg.get_addr(), "127.0.0.1:1433");

        let cfg2 = parse_config("sqlserver://sa:secret@localhost/master?encrypt=false")
            .expect("sqlserver url");
        assert_eq!(cfg2.get_addr(), "localhost:1433");

        let ado = parse_config(
            "Server=tcp:127.0.0.1,1433;Database=master;User Id=sa;Password=secret;TrustServerCertificate=true;",
        )
        .expect("ado string");
        assert_eq!(ado.get_addr(), "127.0.0.1:1433");

        assert!(parse_config("").is_err());
    }

    #[test]
    fn pool_timeout_maps_to_transient() {
        let err = pool_err(bb8::RunError::TimedOut);
        assert!(matches!(err, EngineError::Transient(_)));
    }

    #[test]
    fn mssql_driver_builder_sets_pool_options() {
        use std::time::Duration;
        let driver = MssqlDriver::new()
            .max_connections(20)
            .min_connections(2)
            .acquire_timeout(Duration::from_secs(5))
            .idle_timeout(Duration::from_secs(120))
            .max_lifetime(Duration::from_secs(600));
        assert_eq!(driver.pool.max_connections, Some(20));
        assert_eq!(driver.pool.min_connections, Some(2));
        assert_eq!(driver.pool.acquire_timeout, Some(Duration::from_secs(5)));
        assert_eq!(driver.pool.idle_timeout, Some(Duration::from_secs(120)));
        assert_eq!(driver.pool.max_lifetime, Some(Duration::from_secs(600)));
        assert_eq!(driver.name(), "mssql");
        assert_eq!(driver.schemes(), &["mssql", "sqlserver"]);
    }
}
