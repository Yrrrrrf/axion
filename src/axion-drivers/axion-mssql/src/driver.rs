//! The SQL Server driver: the login probe, pool setup and the [`Engine`] extension.

use crate::{
    adapter::MssqlAdapter,
    connection::{MssqlConnectionManager, MssqlPool, parse_config, trusts_certificate},
    error::tiberius_err,
};
use async_trait::async_trait;
use axion_db::{
    driver::{Driver, PoolConfig},
    engine::{BackendAdapter, Engine, EngineError},
};
use bb8::Pool;
use std::{sync::Arc, time::Duration};

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

const LOGIN_REFUSED: u32 = 18456;

const LOGIN_UNTRUSTED: u32 = 18452;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::MssqlDriver;
    use crate::error::pool_err;
    use axion_db::{driver::Driver, engine::EngineError};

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
