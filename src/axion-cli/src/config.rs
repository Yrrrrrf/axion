//! Server TOML configuration deserialization and validation for `axion serve`.

use crate::CliError;
use axion::driver::PoolConfig;
use serde::Deserialize;
use std::{collections::HashSet, env, fs, net::SocketAddr, path::Path, time::Duration};

pub const DEFAULT_BIND: &str = "127.0.0.1:3000";

const KNOWN_DRIVERS: &[&str] = &["sqlite", "postgres", "turso", "surrealql", "mssql"];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    server: RawServerSection,
    database: RawDatabaseSection,
    #[serde(default)]
    api: RawApiSection,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawServerSection {
    bind: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDatabaseSection {
    driver: String,
    url: Option<String>,
    url_env: Option<String>,
    schemas: Option<Vec<String>>,
    namespace: Option<String>,
    database: Option<String>,
    max_connections: Option<u32>,
    min_connections: Option<u32>,
    acquire_timeout_secs: Option<u64>,
    idle_timeout_secs: Option<u64>,
    test_before_acquire: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawApiSection {
    title: Option<String>,
    #[serde(default = "default_true")]
    metadata: bool,
    #[serde(default = "default_true")]
    health: bool,
    #[serde(default)]
    read_only: bool,
    #[serde(default)]
    compression: bool,
    #[serde(default)]
    etag: bool,
    #[serde(default)]
    metrics: bool,
}

impl Default for RawApiSection {
    fn default() -> Self {
        Self {
            title: None,
            metadata: true,
            health: true,
            read_only: false,
            compression: false,
            etag: false,
            metrics: false,
        }
    }
}

fn default_true() -> bool {
    true
}

/// Validated database driver choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverKind {
    Sqlite,
    Postgres,
    Turso,
    Surrealql,
    Mssql,
}

impl DriverKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sqlite => "sqlite",
            Self::Postgres => "postgres",
            Self::Turso => "turso",
            Self::Surrealql => "surrealql",
            Self::Mssql => "mssql",
        }
    }

    pub fn is_compiled_in(self) -> bool {
        match self {
            Self::Sqlite => cfg!(feature = "sqlite"),
            Self::Postgres => cfg!(feature = "postgres"),
            Self::Turso => cfg!(feature = "turso"),
            Self::Surrealql => cfg!(feature = "surrealql"),
            Self::Mssql => cfg!(feature = "mssql"),
        }
    }
}

/// Fully validated runtime configuration for `axion serve`.
#[derive(Debug)]
pub struct ResolvedConfig {
    pub bind: SocketAddr,
    pub driver: DriverKind,
    pub url: String,
    pub schemas: Vec<String>,
    /// Connection pool settings; unset fields keep the driver's defaults.
    pub pool: PoolConfig,
    #[cfg(feature = "surrealql")]
    pub surreal_ns_db: Option<(String, String)>,
    pub title: Option<String>,
    pub metadata: bool,
    pub health: bool,
    pub read_only: bool,
    pub compression: bool,
    pub etag: bool,
    pub metrics: bool,
}

pub fn compiled_drivers() -> Vec<&'static str> {
    let mut out = Vec::new();
    if cfg!(feature = "sqlite") {
        out.push("sqlite");
    }
    if cfg!(feature = "postgres") {
        out.push("postgres");
    }
    if cfg!(feature = "turso") {
        out.push("turso");
    }
    if cfg!(feature = "surrealql") {
        out.push("surrealql");
    }
    if cfg!(feature = "mssql") {
        out.push("mssql");
    }
    out
}

pub fn load_and_resolve(
    path: &Path,
    bind_override: Option<&str>,
) -> Result<ResolvedConfig, CliError> {
    let content = fs::read_to_string(path).map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            CliError::operational(format!(
                "configuration file `{}` was not found.\nCreate an `axion.toml` file (or pass `--config <PATH>`), for example:\n\n[database]\ndriver = \"sqlite\"\nurl = \"sqlite:./app.db\"",
                path.display()
            ))
        } else {
            CliError::operational(format!(
                "failed to read configuration file `{}`: {err}",
                path.display()
            ))
        }
    })?;

    let raw: RawConfig = toml::from_str(&content).map_err(|err| {
        CliError::operational(format!(
            "invalid TOML configuration in `{}`: {err}",
            path.display()
        ))
    })?;

    // Resolve socket address (`--bind` wins over `[server].bind`, defaulting to 127.0.0.1:3000).
    let bind_str = bind_override
        .or(raw.server.bind.as_deref())
        .unwrap_or(DEFAULT_BIND);
    let bind: SocketAddr = bind_str.parse().map_err(|err| {
        CliError::operational(format!(
            "invalid bind address `{bind_str}` (expected IP:PORT such as 127.0.0.1:3000): {err}"
        ))
    })?;

    // Resolve and validate database driver + feature availability before connecting.
    let driver = match raw.database.driver.trim().to_ascii_lowercase().as_str() {
        "sqlite" => DriverKind::Sqlite,
        "postgres" => DriverKind::Postgres,
        "turso" => DriverKind::Turso,
        "surrealql" => DriverKind::Surrealql,
        "mssql" => DriverKind::Mssql,
        other => {
            return Err(CliError::operational(format!(
                "unsupported database.driver `{other}` (known drivers: {})",
                KNOWN_DRIVERS.join(", ")
            )));
        }
    };

    if !driver.is_compiled_in() {
        let enabled = compiled_drivers();
        let enabled_str = if enabled.is_empty() {
            "none".to_owned()
        } else {
            enabled.join(", ")
        };
        return Err(CliError::operational(format!(
            "database driver `{}` is not enabled in this build (enabled drivers: {enabled_str}); rebuild with `--features {}`",
            driver.as_str(),
            driver.as_str()
        )));
    }

    // Exactly one of `database.url` or `database.url_env` must be provided.
    let url = match (raw.database.url, raw.database.url_env) {
        (Some(_), Some(_)) => {
            return Err(CliError::operational(
                "specify exactly one of `database.url` or `database.url_env`, not both",
            ));
        }
        (None, None) => {
            return Err(CliError::operational(
                "missing database connection: specify either `database.url` or `database.url_env`",
            ));
        }
        (Some(direct), None) => {
            if direct.trim().is_empty() {
                return Err(CliError::operational("`database.url` must not be empty"));
            }
            direct
        }
        (None, Some(var_name)) => {
            if var_name.trim().is_empty() {
                return Err(CliError::operational(
                    "`database.url_env` must not be empty",
                ));
            }
            let val = env::var(&var_name).map_err(|_| {
                CliError::operational(format!(
                    "environment variable `{var_name}` referenced by `database.url_env` is not set"
                ))
            })?;
            if val.trim().is_empty() {
                return Err(CliError::operational(format!(
                    "environment variable `{var_name}` referenced by `database.url_env` is empty"
                )));
            }
            val
        }
    };

    // Validate optional `database.schemas` (no empty or duplicate entries).
    let schemas = if let Some(list) = raw.database.schemas {
        let mut seen = HashSet::with_capacity(list.len());
        for name in &list {
            if name.trim().is_empty() {
                return Err(CliError::operational(
                    "`database.schemas` must not contain empty schema names",
                ));
            }
            if !seen.insert(name.as_str()) {
                return Err(CliError::operational(format!(
                    "`database.schemas` contains duplicate schema name `{name}`"
                )));
            }
        }
        list
    } else {
        Vec::new()
    };

    // Validate `database.namespace` / `database.database` (required for SurrealDB, forbidden elsewhere).
    let _surreal_ns_db = match driver {
        DriverKind::Surrealql => {
            let ns = raw
                .database
                .namespace
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    CliError::operational(
                        "`database.namespace` is required when `database.driver = \"surrealql\"`",
                    )
                })?;
            let db = raw
                .database
                .database
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    CliError::operational(
                        "`database.database` is required when `database.driver = \"surrealql\"`",
                    )
                })?;
            Some((ns, db))
        }
        _ => {
            if raw.database.namespace.is_some() || raw.database.database.is_some() {
                return Err(CliError::operational(format!(
                    "`database.namespace` and `database.database` are only supported for `surrealql`, not `{}`",
                    driver.as_str()
                )));
            }
            None
        }
    };

    let pool = PoolConfig {
        max_connections: raw.database.max_connections,
        min_connections: raw.database.min_connections,
        acquire_timeout: raw.database.acquire_timeout_secs.map(Duration::from_secs),
        idle_timeout: raw.database.idle_timeout_secs.map(Duration::from_secs),
        max_lifetime: None,
        test_before_acquire: raw.database.test_before_acquire,
    };
    if pool != PoolConfig::default()
        && !matches!(
            driver,
            DriverKind::Sqlite | DriverKind::Postgres | DriverKind::Mssql
        )
    {
        return Err(CliError::operational(format!(
            "connection pool settings are not supported by the `{}` driver",
            driver.as_str()
        )));
    }
    if pool.max_connections == Some(0) {
        return Err(CliError::operational(
            "`database.max_connections` must be at least 1",
        ));
    }
    if let (Some(min), Some(max)) = (pool.min_connections, pool.max_connections)
        && min > max
    {
        return Err(CliError::operational(
            "`database.min_connections` must not exceed `database.max_connections`",
        ));
    }

    Ok(ResolvedConfig {
        pool,
        bind,
        driver,
        url,
        schemas,
        #[cfg(feature = "surrealql")]
        surreal_ns_db: _surreal_ns_db,
        title: raw.api.title,
        metadata: raw.api.metadata,
        health: raw.api.health,
        read_only: raw.api.read_only,
        compression: raw.api.compression,
        etag: raw.api.etag,
        metrics: raw.api.metrics,
    })
}
