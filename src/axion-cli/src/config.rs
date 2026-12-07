//! Server TOML configuration deserialization and validation for `axion serve`.

use crate::CliError;
use axion::{api::ServerSettings, driver::PoolConfig};
use serde::Deserialize;
use std::{
    collections::HashSet,
    env, fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

pub const DEFAULT_BIND: &str = "127.0.0.1:3000";

const KNOWN_DRIVERS: &[&str] = &["sqlite", "postgres", "turso", "surrealql", "mssql"];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    server: RawServerSection,
    database: RawDatabaseSection,
    #[serde(default)]
    api: ServerSettings,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawServerSection {
    bind: Option<String>,
    grpc_bind: Option<String>,
    proto_lock: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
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
    pub const ALL: &'static [Self] = &[
        Self::Sqlite,
        Self::Postgres,
        Self::Turso,
        Self::Surrealql,
        Self::Mssql,
    ];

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
    #[cfg(feature = "grpc")]
    pub grpc_bind: Option<SocketAddr>,
    #[cfg(feature = "grpc")]
    pub proto_lock: Option<PathBuf>,
    pub driver: DriverKind,
    pub url: String,
    pub schemas: Vec<String>,
    /// Connection pool settings; unset fields keep the driver's defaults.
    pub pool: PoolConfig,
    #[cfg(feature = "surrealql")]
    pub surreal_ns_db: Option<(String, String)>,
    /// The `[api]` section.
    pub api: ServerSettings,
}

pub fn compiled_drivers() -> Vec<&'static str> {
    DriverKind::ALL
        .iter()
        .filter(|driver| driver.is_compiled_in())
        .map(|driver| driver.as_str())
        .collect()
}

/// TOML, or JSON when the file name ends in `.json`.
fn parse(path: &Path, content: &str) -> Result<RawConfig, CliError> {
    let json = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
    let parsed = if json {
        serde_json::from_str(content).map_err(|err| err.to_string())
    } else {
        toml::from_str(content).map_err(|err| err.to_string())
    };
    parsed.map_err(|err| {
        let format = if json { "JSON" } else { "TOML" };
        CliError::operational(format!(
            "invalid {format} configuration in `{}`: {err}",
            path.display()
        ))
    })
}

pub fn load_and_resolve(
    path: &Path,
    bind_override: Option<&str>,
) -> Result<ResolvedConfig, CliError> {
    load_and_resolve_with_grpc(path, bind_override, None, None)
}

pub fn load_and_resolve_with_grpc(
    path: &Path,
    bind_override: Option<&str>,
    grpc_bind_override: Option<&str>,
    proto_lock_override: Option<&Path>,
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

    resolve(
        parse(path, &content)?,
        bind_override,
        grpc_bind_override,
        proto_lock_override,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_full(
    driver: String,
    url: String,
    schemas: Vec<String>,
    bind: &str,
    grpc_bind: Option<&str>,
    proto_lock: Option<&Path>,
    namespace: Option<String>,
    database: Option<String>,
    api: ServerSettings,
) -> Result<ResolvedConfig, CliError> {
    resolve(
        RawConfig {
            server: RawServerSection::default(),
            database: RawDatabaseSection {
                driver,
                url: Some(url),
                schemas: Some(schemas),
                namespace,
                database,
                ..Default::default()
            },
            api,
        },
        Some(bind),
        grpc_bind,
        proto_lock,
    )
}

fn resolve(
    raw: RawConfig,
    bind_override: Option<&str>,
    grpc_bind_override: Option<&str>,
    proto_lock_override: Option<&Path>,
) -> Result<ResolvedConfig, CliError> {
    // Resolve socket address (`--bind` wins over `[server].bind`, defaulting to 127.0.0.1:3000).
    let bind_str = bind_override
        .or(raw.server.bind.as_deref())
        .unwrap_or(DEFAULT_BIND);
    let bind: SocketAddr = bind_str.parse().map_err(|err| {
        CliError::operational(format!(
            "invalid bind address `{bind_str}` (expected IP:PORT such as 127.0.0.1:3000): {err}"
        ))
    })?;

    let _grpc_bind = match grpc_bind_override.or(raw.server.grpc_bind.as_deref()) {
        Some(raw_addr) => {
            if cfg!(not(feature = "grpc")) {
                return Err(CliError::operational(
                    "gRPC server is not enabled in this build; rebuild with `--features grpc`",
                ));
            }
            let addr: SocketAddr = raw_addr.parse().map_err(|err| {
                CliError::operational(format!(
                    "invalid grpc_bind address `{raw_addr}` (expected IP:PORT such as 127.0.0.1:50051): {err}"
                ))
            })?;
            Some(addr)
        }
        None => None,
    };

    let _proto_lock = proto_lock_override
        .map(Path::to_path_buf)
        .or(raw.server.proto_lock);
    if _proto_lock.is_some() && cfg!(not(feature = "grpc")) {
        return Err(CliError::operational(
            "gRPC server is not enabled in this build; rebuild with `--features grpc`",
        ));
    }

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
        #[cfg(feature = "grpc")]
        grpc_bind: _grpc_bind,
        #[cfg(feature = "grpc")]
        proto_lock: _proto_lock,
        driver,
        url,
        schemas,
        #[cfg(feature = "surrealql")]
        surreal_ns_db: _surreal_ns_db,
        api: raw.api,
    })
}
