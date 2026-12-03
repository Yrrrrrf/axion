//! `axion serve` — standalone HTTP API server driven by `axion.toml`.

use crate::{CliError, args::ServeArgs};

#[cfg(not(feature = "serve"))]
pub fn run(_args: ServeArgs) -> Result<(), CliError> {
    Err(CliError::operational(
        "`axion serve` is not enabled in this build; rebuild with a driver feature such as `--features sqlite` or `--features postgres`",
    ))
}

#[cfg(feature = "serve")]
pub fn run(args: ServeArgs) -> Result<(), CliError> {
    use crate::config::load_and_resolve;
    use axion::api::GeneratedOptions;
    use std::{
        io::{self, Write},
        sync::Arc,
    };

    let cfg = load_and_resolve(&args.config, args.bind.as_deref())?;

    // Initialize tracing to stderr so stdout remains clean.
    let _ = tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_target(false)
        .try_init();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| {
            CliError::operational(format!("failed to start async runtime for server: {err}"))
        })?;

    runtime.block_on(async move {
        let mut options = GeneratedOptions::default()
            .with_metadata(cfg.metadata)
            .with_health(cfg.health)
            .with_compression(cfg.compression)
            .with_etag(cfg.etag)
            .with_metrics(cfg.metrics);
        if let Some(title) = cfg.title.clone() {
            options = options.title(title);
        }
        if cfg.read_only {
            options = options.read_only();
            options.exposure.routine = Arc::new(|_| false);
        }

        tracing::debug!(pool = ?cfg.pool, "connection pool settings");
        let api = connect_api(&cfg, options).await?;

        let listener = tokio::net::TcpListener::bind(cfg.bind)
            .await
            .map_err(|err| {
                CliError::operational(format!("failed to bind listener on `{}`: {err}", cfg.bind))
            })?;
        let local_addr = listener.local_addr().map_err(|err| {
            CliError::operational(format!("failed to determine bound socket address: {err}"))
        })?;
        let base_url = format!("http://{local_addr}");

        let mut stderr = io::stderr().lock();
        let _ = writeln!(stderr, "Axion listening on {base_url}");
        let _ = api.write_summary(&mut stderr, &base_url);
        let _ = stderr.flush();
        drop(stderr);

        api.serve_listener_quiet(listener)
            .await
            .map_err(|err| CliError::operational(format!("server terminated with error: {err}")))
    })
}

#[cfg(feature = "serve")]
async fn connect_api(
    cfg: &crate::config::ResolvedConfig,
    options: axion::api::GeneratedOptions,
) -> Result<axion::api::GeneratedApi, CliError> {
    use crate::config::DriverKind;
    #[cfg(any(feature = "turso", feature = "surrealql"))]
    use axion::GeneratedApiConnectExt;

    let result = match cfg.driver {
        DriverKind::Sqlite => {
            #[cfg(feature = "sqlite")]
            {
                let driver =
                    axion::drivers::sqlite::SqliteDriver::default().pool_config(cfg.pool.clone());
                axion::api::GeneratedApi::connect_driver(
                    &driver,
                    &cfg.url,
                    cfg.schemas.clone(),
                    options,
                )
                .await
            }
            #[cfg(not(feature = "sqlite"))]
            {
                unreachable!("validated compiled-in driver before connect")
            }
        }
        DriverKind::Postgres => {
            #[cfg(feature = "postgres")]
            {
                let driver = axion::drivers::postgresql::PostgresDriver::default()
                    .pool_config(cfg.pool.clone());
                axion::api::GeneratedApi::connect_driver(
                    &driver,
                    &cfg.url,
                    cfg.schemas.clone(),
                    options,
                )
                .await
            }
            #[cfg(not(feature = "postgres"))]
            {
                unreachable!("validated compiled-in driver before connect")
            }
        }
        DriverKind::Turso => {
            #[cfg(feature = "turso")]
            {
                axion::api::GeneratedApi::connect_turso_with_options(
                    &cfg.url,
                    cfg.schemas.clone(),
                    options,
                )
                .await
            }
            #[cfg(not(feature = "turso"))]
            {
                unreachable!("validated compiled-in driver before connect")
            }
        }
        DriverKind::Surrealql => {
            #[cfg(feature = "surrealql")]
            {
                let (ns, db) = cfg
                    .surreal_ns_db
                    .as_ref()
                    .expect("validated surrealql namespace/database");
                axion::api::GeneratedApi::connect_surreal_with_options(
                    &cfg.url,
                    ns,
                    db,
                    cfg.schemas.clone(),
                    options,
                )
                .await
            }
            #[cfg(not(feature = "surrealql"))]
            {
                unreachable!("validated compiled-in driver before connect")
            }
        }
        DriverKind::Mssql => {
            #[cfg(feature = "mssql")]
            {
                let driver =
                    axion::drivers::mssql::MssqlDriver::default().pool_config(cfg.pool.clone());
                axion::api::GeneratedApi::connect_driver(
                    &driver,
                    &cfg.url,
                    cfg.schemas.clone(),
                    options,
                )
                .await
            }
            #[cfg(not(feature = "mssql"))]
            {
                unreachable!("validated compiled-in driver before connect")
            }
        }
    };

    result.map_err(|err| {
        // Avoid echoing connection strings/credentials that some drivers include in raw errors.
        let safe_err = sanitize_error(&err.to_string(), &cfg.url);
        CliError::operational(format!(
            "failed to connect or discover schema with driver `{}`: {safe_err}",
            cfg.driver.as_str()
        ))
    })
}

#[cfg(feature = "serve")]
fn sanitize_error(message: &str, secret_url: &str) -> String {
    if !secret_url.is_empty() && message.contains(secret_url) {
        message.replace(secret_url, "<redacted-url>")
    } else {
        message.to_owned()
    }
}
