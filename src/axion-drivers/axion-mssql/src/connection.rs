//! Connection strings (URLs and ADO.NET keywords) and the bb8 connection manager.

use axion_db::engine::EngineError;
use bb8::Pool;
use percent_encoding::percent_decode_str;
use std::time::{Duration, Instant};
use tiberius::{AuthMethod, Client, Config, EncryptionLevel};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};
use url::Url;

pub(crate) type MssqlClient = Client<Compat<TcpStream>>;

pub type MssqlPool = Pool<MssqlConnectionManager>;

/// Pooled SQL Server connection tracking whether an active transaction or session context
/// makes the connection unsafe to reuse without clean commit/rollback + cleanup.
pub struct MssqlConn {
    pub(crate) client: MssqlClient,
    pub(crate) dirty: bool,
    /// When the server last answered on this connection during setup or validation.
    pub(crate) checked_at: Instant,
}

/// A connection validated more recently than this is handed out without another `SELECT 1`.
/// Measured from the last validation, not the last use, so a dead connection cannot stay
/// "fresh" by being borrowed over and over.
const PING_EVERY: Duration = Duration::from_secs(1);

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
pub(crate) fn trusts_certificate(url: &str) -> bool {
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
    pub(crate) config: Config,
    pub(crate) ping_every: Duration,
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
