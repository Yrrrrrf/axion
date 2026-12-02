//! `axion db check` and `axion db inspect` — pre-flight connectivity and schema inspection.

use crate::{
    CliError,
    args::{DbArgs, DbCommands},
};

pub fn run(args: DbArgs) -> Result<(), CliError> {
    match args.command {
        DbCommands::Check(check_args) => run_check(check_args),
        DbCommands::Inspect(inspect_args) => run_inspect(inspect_args),
    }
}

#[cfg(not(feature = "serve"))]
fn run_check(_args: crate::args::DbCheckArgs) -> Result<(), CliError> {
    Err(CliError::operational(
        "`axion db check` is not enabled in this build; rebuild with a driver feature such as `--features sqlite` or `--features postgres`",
    ))
}

#[cfg(not(feature = "serve"))]
fn run_inspect(_args: crate::args::DbInspectArgs) -> Result<(), CliError> {
    Err(CliError::operational(
        "`axion db inspect` is not enabled in this build; rebuild with a driver feature such as `--features sqlite` or `--features postgres`",
    ))
}

#[cfg(feature = "serve")]
fn run_check(args: crate::args::DbCheckArgs) -> Result<(), CliError> {
    use crate::config::load_and_resolve;
    use std::{
        io::{self, Write},
        time::Instant,
    };

    let cfg = load_and_resolve(&args.config, None)?;
    let runtime = build_runtime()?;

    let (driver_name, elapsed_ms) = runtime.block_on(async move {
        let started = Instant::now();
        let adapter = connect_adapter(&cfg).await?;
        if !adapter.ping().await {
            return Err(CliError::operational(format!(
                "database ping failed for driver `{}`",
                cfg.driver.as_str()
            )));
        }
        Ok::<_, CliError>((cfg.driver.as_str(), started.elapsed().as_millis()))
    })?;

    let mut stdout = io::stdout().lock();
    let _ = writeln!(stdout, "ok: driver={driver_name} latency={elapsed_ms}ms");
    Ok(())
}

#[cfg(feature = "serve")]
fn run_inspect(args: crate::args::DbInspectArgs) -> Result<(), CliError> {
    use crate::config::load_and_resolve;
    use axion::engine::Engine;
    use std::io::{self, Write};

    let cfg = load_and_resolve(&args.config, None)?;
    let runtime = build_runtime()?;

    let graph = runtime.block_on(async move {
        let adapter = connect_adapter(&cfg).await?;
        let engine = Engine::discover(adapter, cfg.schemas.clone(), "default")
            .await
            .map_err(|err| {
                let safe = sanitize_error(&err.to_string(), &cfg.url);
                CliError::operational(format!(
                    "failed to discover schema with driver `{}`: {safe}",
                    cfg.driver.as_str()
                ))
            })?;
        Ok::<_, CliError>(engine.graph().clone())
    })?;

    let mut stdout = io::stdout().lock();
    if args.json {
        let rendered = serde_json::to_string_pretty(&graph.to_wire()).map_err(|err| {
            CliError::operational(format!("failed to serialize discovered graph: {err}"))
        })?;
        writeln!(stdout, "{rendered}")
            .map_err(|err| CliError::operational(format!("failed to write stdout: {err}")))?;
        return Ok(());
    }

    let _ = writeln!(stdout, "Source:     {}", graph.source);
    let _ = writeln!(stdout, "Contract:   {}", graph.contract_version);
    let _ = writeln!(stdout, "Revision:   {}", graph.revision());
    let _ = writeln!(
        stdout,
        "Namespaces: {}",
        if graph.namespaces.is_empty() {
            "(none)".to_owned()
        } else {
            graph.namespaces.join(", ")
        }
    );
    let _ = writeln!(
        stdout,
        "Summary:    {} resources, {} relationships, {} routines",
        graph.resources.len(),
        graph.relationships.len(),
        graph.routines.len()
    );
    if !graph.resources.is_empty() {
        let _ = writeln!(stdout, "\nResources:");
        for r in &graph.resources {
            let kind = if r.is_view && r.kind == "table" {
                "view"
            } else {
                r.kind.as_str()
            };
            let pk = if r.identity_spec.components.is_empty() {
                "none".to_owned()
            } else {
                r.identity_spec
                    .components
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let _ = writeln!(
                stdout,
                "  - {}.{} ({kind}): {} columns, identity=[{pk}]",
                r.schema,
                r.name,
                r.columns.len()
            );
        }
    }
    if !graph.relationships.is_empty() {
        let _ = writeln!(stdout, "\nRelationships:");
        for rel in &graph.relationships {
            let _ = writeln!(
                stdout,
                "  - {}: {}.{} -> {}.{} ({})",
                rel.name,
                rel.source.namespace,
                rel.source.name,
                rel.target.namespace,
                rel.target.name,
                rel.kind
            );
        }
    }
    if !graph.routines.is_empty() {
        let _ = writeln!(stdout, "\nRoutines:");
        for rt in &graph.routines {
            let _ = writeln!(
                stdout,
                "  - {}.{} ({}, supported={})",
                rt.schema, rt.name, rt.object_type, rt.supported
            );
        }
    }
    Ok(())
}

#[cfg(feature = "serve")]
fn build_runtime() -> Result<tokio::runtime::Runtime, CliError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| CliError::operational(format!("failed to start async runtime: {err}")))
}

#[cfg(feature = "serve")]
async fn connect_adapter(
    cfg: &crate::config::ResolvedConfig,
) -> Result<std::sync::Arc<dyn axion::engine::BackendAdapter>, CliError> {
    use crate::config::DriverKind;
    #[cfg(any(
        feature = "sqlite",
        feature = "postgres",
        feature = "turso",
        feature = "surrealql",
        feature = "mssql"
    ))]
    use axion::driver::Driver;

    let result = match cfg.driver {
        DriverKind::Sqlite => {
            #[cfg(feature = "sqlite")]
            {
                axion::drivers::sqlite::SqliteDriver::default()
                    .connect(&cfg.url)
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
                axion::drivers::postgresql::PostgresDriver::default()
                    .connect(&cfg.url)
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
                axion::drivers::turso::TursoDriver.connect(&cfg.url).await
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
                axion::drivers::surrealql::SurrealDriver {
                    namespace: ns.clone(),
                    database: db.clone(),
                }
                .connect(&cfg.url)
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
                axion::drivers::mssql::MssqlDriver::default()
                    .connect(&cfg.url)
                    .await
            }
            #[cfg(not(feature = "mssql"))]
            {
                unreachable!("validated compiled-in driver before connect")
            }
        }
    };

    result.map_err(|err| {
        let safe = sanitize_error(&err.to_string(), &cfg.url);
        CliError::operational(format!(
            "failed to connect with driver `{}`: {safe}",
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
