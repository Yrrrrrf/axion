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
    run_configured(&args.launcher, || {
        Ok(ServeConfig {
            database: crate::config::load_and_resolve(&args.config, args.bind.as_deref())?,
            fallback: None,
            log_filter: args
                .log_level
                .or_else(|| std::env::var("RUST_LOG").ok())
                .unwrap_or_else(|| "info".to_owned()),
            details: args.details,
            summary: args.summary,
            report_stdout: false,
        })
    })
}

#[cfg(feature = "serve")]
pub(crate) struct ServeConfig {
    pub database: crate::config::ResolvedConfig,
    pub fallback: Option<std::net::SocketAddr>,
    pub log_filter: String,
    pub details: bool,
    pub summary: bool,
    pub report_stdout: bool,
}

#[cfg(feature = "serve")]
pub(crate) fn run_configured(
    args: &crate::args::LauncherArgs,
    configure: impl FnOnce() -> Result<ServeConfig, CliError>,
) -> Result<(), CliError> {
    use crate::launcher::StartupError;

    let mut announced = false;
    let result = configure()
        .map_err(|err| err.during_startup(StartupError::InvalidConfig))
        .and_then(|cfg| run_server(args, cfg, &mut announced));
    if args.ready_json
        && !announced
        && let Err(error) = &result
    {
        crate::launcher::failure(error);
    }
    result
}

#[cfg(feature = "serve")]
fn run_server(
    args: &crate::args::LauncherArgs,
    server: ServeConfig,
    announced: &mut bool,
) -> Result<(), CliError> {
    use crate::launcher::{self, StartupError};
    use axion::api::GeneratedOptions;
    use std::io::{self, Write};

    let cfg = server.database;

    // Initialize tracing to stderr so stdout remains clean.
    let filter = server.log_filter;
    // The SQL Server client repeats a certificate warning per connection; the driver gives it once.
    let filter = if filter.contains("tiberius") {
        filter
    } else {
        format!("{filter},tiberius=error")
    };
    let filter = tracing_subscriber::EnvFilter::try_new(&filter).map_err(|err| {
        CliError::operational(format!("invalid log filter `{filter}`: {err}"))
            .during_startup(StartupError::InvalidConfig)
    })?;
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .with_target(false)
        .try_init();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| {
            CliError::operational(format!("failed to start async runtime for server: {err}"))
        })?;

    // Watch from the start, so a parent that dies while we are still connecting is noticed.
    let stdin_closed = args.exit_on_stdin_close.then(watch_stdin);
    let (ready_json, details, summary) = (args.ready_json, server.details, server.summary);
    let language: axion::Language = args
        .types
        .parse()
        .map_err(|err| CliError::operational(err).during_startup(StartupError::InvalidConfig))?;

    runtime.block_on(async move {
        let options = cfg.api.apply(GeneratedOptions::default());

        tracing::debug!(pool = ?cfg.pool, "connection pool settings");
        let api = connect_api(&cfg, options)
            .await
            .map_err(|err| err.during_startup(StartupError::DatabaseUnavailable))?;

        let listener = bind(cfg.bind, server.fallback).await?;
        let local_addr = listener.local_addr().map_err(|err| {
            CliError::operational(format!("failed to determine bound socket address: {err}"))
        })?;
        let base_url = format!("http://{local_addr}");

        // A launcher reads the two streams independently, so what it should show in order goes
        // to one of them, and it only gets what it asks for: its address may be private.
        // Otherwise stdout stays clean and the counts and links go to stderr.
        let mut out: Box<dyn Write> = if ready_json || server.report_stdout {
            Box::new(io::stdout())
        } else {
            Box::new(io::stderr())
        };
        if details {
            api.print_details_as(language);
        }
        if !ready_json || details || summary {
            let _ = api.write_counts(&mut out);
        }
        if !ready_json || summary {
            let _ = api.write_summary(&mut out, &base_url);
        }
        let _ = out.flush();

        if ready_json {
            launcher::ready(local_addr, cfg.driver.as_str());
            *announced = true;
        }

        let stop = async move {
            match stdin_closed {
                Some(closed) => {
                    let _ = closed.await;
                }
                None => std::future::pending().await,
            }
        };
        api.serve_listener_until(listener, stop)
            .await
            .map_err(|err| CliError::operational(format!("server terminated with error: {err}")))
    })
}

#[cfg(feature = "serve")]
async fn bind(
    address: std::net::SocketAddr,
    fallback: Option<std::net::SocketAddr>,
) -> Result<tokio::net::TcpListener, CliError> {
    use crate::launcher::StartupError;
    use std::io::ErrorKind;
    use tokio::net::TcpListener;

    let result = TcpListener::bind(address).await;
    let (result, address) = if let (Err(err), Some(fallback)) = (&result, fallback)
        && err.kind() == ErrorKind::AddrInUse
    {
        eprintln!("{address} is already in use; falling back to {fallback}");
        (TcpListener::bind(fallback).await, fallback)
    } else {
        (result, address)
    };
    result.map_err(|err| {
        let code = if err.kind() == ErrorKind::AddrInUse {
            StartupError::AddressInUse
        } else {
            StartupError::BindFailed
        };
        CliError::operational(format!("failed to bind listener on `{address}`: {err}"))
            .during_startup(code)
    })
}

#[cfg(all(test, feature = "serve"))]
#[tokio::test]
async fn occupied_port_falls_back_only_when_configured() {
    let local = ([127, 0, 0, 1], 0).into();
    let occupied = bind(local, None).await.unwrap();
    let address = occupied.local_addr().unwrap();
    assert!(bind(address, None).await.is_err());
    let fallback = bind(address, Some(local)).await.unwrap();
    assert_ne!(fallback.local_addr().unwrap(), address);
}

/// Resolve when standard input reaches end of file. Connections that do not drain, or a startup
/// that is still connecting, are cut off a few seconds later.
#[cfg(feature = "serve")]
fn watch_stdin() -> tokio::sync::oneshot::Receiver<()> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        let _ = sender.send(());
        std::thread::sleep(crate::launcher::SHUTDOWN_GRACE);
        std::process::exit(0);
    });
    receiver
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
        let safe_err = crate::describe_error(&err, &cfg.url);
        CliError::operational(format!(
            "failed to connect or discover schema with driver `{}`: {safe_err}",
            cfg.driver.as_str()
        ))
    })
}
