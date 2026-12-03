//! Full-featured PostgreSQL CLI server with `.env` loading, schema/type breakdown, CORS, and HTTP tracing.
//!
//! Examples:
//!   cargo run --example full /path/to/.env
//!   cargo run --example full -- /path/to/.env --listen 127.0.0.1:3000 --scalar-only --summary-only
//!   DATABASE_URL=postgresql://... AXION_SCHEMAS=app cargo run --example full
use std::path::{Path, PathBuf};

use anyhow::Context;
use axion::prelude::*;
use tokio::net::TcpListener;
use tracing::{info, warn};
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

struct CliArgs {
    env_file: Option<PathBuf>,
    schemas: Option<String>,
    listen: Option<String>,
    summary_only: bool,
    all_routes: bool,
    docs: DocsConfig,
}

fn parse_args() -> anyhow::Result<CliArgs> {
    let mut env_file = None;
    let mut schemas = None;
    let mut listen = None;
    let mut summary_only = false;
    let mut all_routes = false;
    let mut docs = DocsConfig::all();

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                println!(
                    "Usage: full [ENV_FILE] [OPTIONS]\n\n\
                     Options:\n\
                       --env-file <PATH>   Load database config from a .env file\n\
                       --schemas <CSV>     Comma-separated schemas (default: all non-system schemas)\n\
                       --listen <ADDR>     Bind address (default: 127.0.0.1:8000, falls back to :3000)\n\
                       --scalar-only       Mount only Scalar docs (/scalar + /openapi.json)\n\
                       --no-docs           Disable all documentation endpoints\n\
                       --all-routes        List every route, however many tables there are\n\
                       -q, --summary-only  Print only the schema summary table (skip column/route details)\n\
                       -h, --help          Show this help message"
                );
                std::process::exit(0);
            }
            "--env-file" | "-e" => {
                let path = args.next().context("--env-file requires a path")?;
                env_file = Some(PathBuf::from(path));
            }
            "--schemas" | "-s" => {
                schemas = Some(
                    args.next()
                        .context("--schemas requires a comma-separated list")?,
                );
            }
            "--listen" | "-l" => {
                listen = Some(args.next().context("--listen requires host:port")?);
            }
            "--scalar-only" => docs = DocsConfig::scalar_only(),
            "--no-docs" => docs = DocsConfig::none(),
            "--all-routes" => all_routes = true,
            "-q" | "--summary-only" => summary_only = true,
            other if !other.starts_with('-') && env_file.is_none() => {
                env_file = Some(PathBuf::from(other));
            }
            other => anyhow::bail!("Unknown argument: {other} (try --help)"),
        }
    }

    Ok(CliArgs {
        env_file,
        schemas,
        listen,
        summary_only,
        all_routes,
        docs,
    })
}

fn env_non_empty(keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| std::env::var(k).ok())
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn resolve_database_url() -> anyhow::Result<String> {
    if let Some(url) = env_non_empty(&["DATABASE_URL"]) {
        return Ok(url);
    }

    let user = env_non_empty(&["DB_OWNER_ADMIN", "POSTGRES_USER", "DB_USER"])
        .context("Missing DATABASE_URL (or DB_OWNER_ADMIN / POSTGRES_USER in .env)")?;
    let password =
        env_non_empty(&["DB_OWNER_PWORD", "POSTGRES_PASSWORD", "DB_PASSWORD"]).unwrap_or_default();
    let raw_host =
        env_non_empty(&["DB_HOST", "POSTGRES_HOST"]).unwrap_or_else(|| "localhost".into());
    let host = if matches!(
        raw_host.as_str(),
        "db" | "postgres" | "host.docker.internal" | "host.containers.internal"
    ) {
        warn!("DB_HOST='{raw_host}' is a container hostname; connecting to 'localhost' instead");
        "localhost".to_owned()
    } else {
        raw_host
    };
    let port = env_non_empty(&["DB_PORT", "POSTGRES_PORT"]).unwrap_or_else(|| "5432".into());
    let db = env_non_empty(&["DB_NAME", "POSTGRES_DB"])
        .context("Missing DB_NAME / POSTGRES_DB in .env")?;

    if password.is_empty() {
        Ok(format!("postgresql://{user}@{host}:{port}/{db}"))
    } else {
        Ok(format!("postgresql://{user}:{password}@{host}:{port}/{db}"))
    }
}

fn load_env_file(path: Option<&Path>) -> anyhow::Result<()> {
    match path {
        Some(p) => {
            dotenvy::from_path_override(p)
                .with_context(|| format!("Failed to load .env file at {}", p.display()))?;
            info!("Loaded environment from {}", p.display());
        }
        None => {
            if let Ok(p) = dotenvy::dotenv() {
                info!("Loaded environment from {}", p.display());
            }
        }
    }
    Ok(())
}

async fn bind_listener(explicit: Option<String>) -> anyhow::Result<TcpListener> {
    if let Some(addr) = explicit.or_else(|| env_non_empty(&["AXION_LISTEN"])) {
        return TcpListener::bind(&addr)
            .await
            .with_context(|| format!("Failed to bind to {addr}"));
    }

    match TcpListener::bind("127.0.0.1:8000").await {
        Ok(listener) => Ok(listener),
        Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
            warn!("127.0.0.1:8000 is already in use; falling back to 127.0.0.1:3000");
            TcpListener::bind("127.0.0.1:3000")
                .await
                .context("Failed to bind to fallback address 127.0.0.1:3000")
        }
        Err(err) => Err(err.into()),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::registry()
        .with(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,tower_http=info")),
        )
        .with(fmt::layer().compact())
        .init();

    let cli = parse_args()?;
    load_env_file(cli.env_file.as_deref())?;

    let database = resolve_database_url()?;
    let namespaces: Vec<String> = cli
        .schemas
        .or_else(|| env_non_empty(&["AXION_SCHEMAS"]))
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    if namespaces.is_empty() {
        info!("No AXION_SCHEMAS specified; discovering all non-system PostgreSQL schemas");
    } else {
        info!("Discovering schemas: {}", namespaces.join(", "));
    }

    let mut options = GeneratedOptions::new().docs(cli.docs).with_cors(true);
    options.list_all_routes = cli.all_routes;
    let api = GeneratedApi::connect_postgres_with_options(&database, namespaces, options)
        .await
        .context("Failed to connect to PostgreSQL and initialize Axion API")?;

    let listener = bind_listener(cli.listen).await?;
    if !cli.summary_only {
        api.print_details();
    }
    api.serve_listener(listener).await?;
    Ok(())
}
