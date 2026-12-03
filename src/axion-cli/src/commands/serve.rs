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
    use std::io::{self, Write};

    let cfg = load_and_resolve(&args.config, args.bind.as_deref())?;

    // Initialize tracing to stderr so stdout remains clean.
    let filter = args
        .log_level
        .clone()
        .or_else(|| std::env::var("RUST_LOG").ok())
        .unwrap_or_else(|| "info".to_owned());
    // The SQL Server client repeats a certificate warning per connection; the driver gives it once.
    let filter = if filter.contains("tiberius") {
        filter
    } else {
        format!("{filter},tiberius=error")
    };
    let filter = tracing_subscriber::EnvFilter::try_new(&filter)
        .map_err(|err| CliError::operational(format!("invalid log filter `{filter}`: {err}")))?;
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
    let (ready_json, details, summary) = (args.ready_json, args.details, args.summary);
    let language: axion::Language = args.types.parse().map_err(CliError::operational)?;

    runtime.block_on(async move {
        let options = cfg.api.apply(GeneratedOptions::default());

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

        // A launcher reads the two streams independently, so what it should show in order goes
        // to one of them, and it only gets what it asks for: its address may be private.
        // Otherwise stdout stays clean and the counts and links go to stderr.
        let mut out: Box<dyn Write> = if ready_json {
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
            let ready = serde_json::json!({
                "event": "ready",
                "url": base_url,
                "version": env!("CARGO_PKG_VERSION"),
                "driver": cfg.driver.as_str(),
            });
            let mut stdout = io::stdout().lock();
            let _ = writeln!(stdout, "{ready}").and_then(|()| stdout.flush());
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

/// Resolve when standard input reaches end of file. Connections that do not drain, or a startup
/// that is still connecting, are cut off a few seconds later.
#[cfg(feature = "serve")]
fn watch_stdin() -> tokio::sync::oneshot::Receiver<()> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        let _ = sender.send(());
        std::thread::sleep(std::time::Duration::from_secs(5));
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
