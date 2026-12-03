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
use std::time::{Duration, Instant};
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
    /// When the server last answered on this connection during setup or validation.
    checked_at: Instant,
}

/// A connection validated more recently than this is handed out without another `SELECT 1`.
/// Measured from the last validation, not the last use, so a dead connection cannot stay
/// "fresh" by being borrowed over and over.
const PING_EVERY: Duration = Duration::from_secs(1);

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const LOGIN_REFUSED: u32 = 18456;
const LOGIN_UNTRUSTED: u32 = 18452;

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

    Config::from_ado_string(&ado_keys(trimmed))
        .map_err(|e| EngineError::Invalid(format!("Invalid SQL Server ADO string: {e}")))
}

/// Whether a URL or ADO.NET string turns certificate validation off.
fn trusts_certificate(url: &str) -> bool {
    let compact: String = url
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_lowercase()
        .replace("trust_server_certificate", "trustservercertificate");
    ["true", "yes", "1"]
        .iter()
        .any(|v| compact.contains(&format!("trustservercertificate={v}")))
}

/// [`bb8::ManageConnection`] implementation backed by [`tiberius::Client`] over Tokio TCP.
#[derive(Clone)]
pub struct MssqlConnectionManager {
    config: Config,
    ping_every: Duration,
}

impl MssqlConnectionManager {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            ping_every: PING_EVERY,
        }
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
            checked_at: Instant::now(),
        })
    }

    async fn is_valid(&self, conn: &mut Self::Connection) -> Result<(), Self::Error> {
        if conn.checked_at.elapsed() < self.ping_every {
            return Ok(());
        }
        conn.client
            .simple_query("SELECT 1")
            .await?
            .into_results()
            .await?;
        conn.checked_at = Instant::now();
        Ok(())
    }

    fn has_broken(&self, conn: &mut Self::Connection) -> bool {
        conn.dirty
    }
}

/// `Microsoft.Data.SqlClient` writes some keywords with spaces (`Trust Server Certificate`)
/// that the parser only knows without them, and would silently ignore. Rewrite those keys;
/// values, including quoted ones, are copied unchanged.
fn ado_keys(connection: &str) -> String {
    const SPACED: [(&str, &str); 2] = [
        ("trust server certificate", "TrustServerCertificate"),
        ("server certificate", "TrustServerCertificateCA"),
    ];
    let mut out = String::with_capacity(connection.len());
    let mut rest = connection;
    while let Some(equals) = rest.find('=') {
        let (head, tail) = rest.split_at(equals);
        let key_start = head.rfind(';').map_or(0, |i| i + 1);
        let (before, key) = head.split_at(key_start);
        let canonical = SPACED
            .iter()
            .find(|(spaced, _)| key.trim().eq_ignore_ascii_case(spaced))
            .map_or(key, |(_, canonical)| *canonical);
        out.push_str(before);
        out.push_str(canonical);
        out.push('=');
        let value = &tail[1..];
        let end = value_end(value);
        out.push_str(&value[..end]);
        rest = &value[end..];
    }
    out.push_str(rest);
    out
}

/// Length of one ADO value: up to the next `;` outside quotes or braces.
fn value_end(value: &str) -> usize {
    let leading = value.len() - value.trim_start().len();
    let close = match value[leading..].chars().next() {
        Some('\'') => Some('\''),
        Some('"') => Some('"'),
        Some('{') => Some('}'),
        _ => None,
    };
    let mut from = 0;
    if let Some(close) = close {
        // A doubled closing character is a literal one.
        let mut chars = value[leading + 1..].char_indices().peekable();
        from = value.len();
        while let Some((i, c)) = chars.next() {
            if c == close && chars.next_if(|(_, next)| *next == close).is_none() {
                from = leading + 1 + i + 1;
                break;
            }
        }
    }
    value[from..].find(';').map_or(value.len(), |i| from + i)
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
        // tiberius warns on every connection the pool opens; once is enough.
        if trusts_certificate(url) {
            tracing::warn!("Trusting the SQL Server certificate without validation");
        }
        let mut manager = MssqlConnectionManager::new(config);
        if self.pool.test_before_acquire == Some(true) {
            manager.ping_every = Duration::ZERO;
        }
        // The pool retries every failure until its timeout. A rejected login will not start
        // working, so find that out first. Anything else, such as a server still booting, is
        // left to the pool.
        let probe = tokio::time::timeout(PROBE_TIMEOUT, bb8::ManageConnection::connect(&manager));
        if let Ok(Err(tiberius::error::Error::Server(token))) = probe.await
            && matches!(token.code(), LOGIN_REFUSED | LOGIN_UNTRUSTED)
        {
            return Err(tiberius_err(tiberius::error::Error::Server(token)));
        }
        let mut builder = Pool::builder()
            .max_size(self.pool.max_connections.unwrap_or(16))
            // Default to 1 warm connection at startup (bb8 otherwise eagerly opens `max_size`
            // full TLS + TDS handshakes synchronously before `connect_pool()` returns).
            .min_idle(Some(self.pool.min_connections.unwrap_or(1)))
            // Without this, connections killed by a server restart are never replaced.
            // `is_valid` skips the round trip for recently checked connections.
            .test_on_check_out(self.pool.test_before_acquire.unwrap_or(true));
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
    fn detects_a_trusted_certificate_in_urls_and_ado_strings() {
        assert!(trusts_certificate("Server=x;TrustServerCertificate=true"));
        assert!(trusts_certificate(
            "Server=x; Trust Server Certificate = Yes"
        ));
        assert!(trusts_certificate(
            "mssql://sa@x/db?trust_server_certificate=1"
        ));
        assert!(!trusts_certificate("Server=x;TrustServerCertificate=false"));
        assert!(!trusts_certificate("mssql://sa@x/db"));
    }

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

#[cfg(test)]
mod ado_tests {
    use super::*;

    #[test]
    fn sqlclient_keywords_are_understood_and_values_are_untouched() {
        let written = "Data Source=db,1433;Initial Catalog=app;User ID=sa;\
                       Password=\"a;Trust Server Certificate=x\"\"y\";Encrypt=True;\
                       Trust Server Certificate=True";
        let rewritten = ado_keys(written);
        assert!(rewritten.ends_with(";Encrypt=True;TrustServerCertificate=True"));
        // The quoted password keeps its look-alike keyword.
        assert!(rewritten.contains("a;Trust Server Certificate=x"));
        assert_eq!(
            ado_keys("server=x;password={a};b}}c};x=1"),
            "server=x;password={a};b}}c};x=1"
        );
        assert!(parse_config(written).is_ok());
    }
}
