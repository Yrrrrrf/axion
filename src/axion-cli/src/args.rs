//! Clap argument definitions for the `axion` executable.

use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

/// Native Axion command-line interface.
#[derive(Debug, Parser)]
#[command(
    name = "axion",
    version,
    about = "Axion CLI — generate consumer types, export schema graphs, and serve databases",
    propagate_version = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Generate consumer declarations from a saved Axion schema snapshot (offline)
    Generate(GenerateArgs),

    /// Inspect or export published Axion schema snapshots
    #[command(about = schema_about())]
    Schema(SchemaArgs),

    /// Start a standalone Axion HTTP API server from a TOML config file
    #[command(about = serve_about())]
    Serve(ServeArgs),

    /// Serve a database using the environment and the full example defaults
    Full(FullArgs),

    /// Check database connectivity or inspect discovered schema metadata
    #[command(about = db_about())]
    Db(DbArgs),
}

fn schema_about() -> &'static str {
    if cfg!(feature = "remote") {
        "Export published schema snapshots from a running Axion server"
    } else {
        "Export published schema snapshots [unavailable: rebuild with --features remote]"
    }
}

fn serve_about() -> &'static str {
    if cfg!(feature = "serve") {
        "Start a standalone Axion HTTP API server from a TOML config file"
    } else {
        "Start a standalone Axion HTTP API server [unavailable: rebuild with a driver feature such as --features sqlite]"
    }
}

fn db_about() -> &'static str {
    if cfg!(feature = "serve") {
        "Check database connectivity or inspect discovered schema metadata"
    } else {
        "Check database connectivity or inspect metadata [unavailable: rebuild with a driver feature such as --features sqlite]"
    }
}

#[derive(Debug, Args)]
#[command(after_help = "\
Examples:
  axion generate --graph axion.schema.json --out src/lib/generated/axion.d.ts
  axion generate --graph axion.schema.json --out src/lib/generated/axion.d.ts --check
  axion generate --graph - --target typescript < axion.schema.json
  axion generate --graph axion.schema.json --target client --out src/lib/axion-client.ts
  axion generate --graph axion.schema.json --target csharp --out Data/Axion.g.cs
  axion generate --graph axion.schema.json --target proto --out proto/schema.proto --proto-lock proto/axion-proto.lock.json

The settings-schema, csharp-options and launcher-contract targets take no --graph.")]
pub struct GenerateArgs {
    /// Path to a saved Axion schema snapshot JSON file, or `-` to read from stdin
    #[arg(long, value_name = "PATH|-")]
    pub graph: Option<PathBuf>,

    /// Output target: `typescript`, `client`, `csharp`, `proto`, `settings-schema`, `csharp-options` or `launcher-contract`
    #[arg(long, default_value = "typescript", value_name = "TARGET")]
    pub target: String,

    /// Destination file path, or `-` for stdout (default: stdout)
    #[arg(long, value_name = "PATH|-")]
    pub out: Option<PathBuf>,

    /// Optional Protobuf field-number lockfile path (only valid with `--target proto`)
    #[arg(long, value_name = "PATH")]
    pub proto_lock: Option<PathBuf>,

    /// Verify that `--out` already matches the generated output (exits 3 if missing or stale)
    #[arg(long)]
    pub check: bool,
}

#[derive(Debug, Args)]
pub struct SchemaArgs {
    #[command(subcommand)]
    pub command: SchemaCommands,
}

#[derive(Debug, Subcommand)]
pub enum SchemaCommands {
    /// Fetch and validate GET /dt/graph from a running Axion server
    #[command(after_help = "\
Examples:
  axion schema export --url http://127.0.0.1:3000 --out axion.schema.json
  axion schema export --url https://example.net/internal/axion --token-env AXION_ACCESS_TOKEN")]
    Export(SchemaExportArgs),
}

#[derive(Debug, Args)]
pub struct SchemaExportArgs {
    /// Base URL of the Axion API (e.g. http://127.0.0.1:3000 or https://host/prefix)
    #[arg(long, value_name = "BASE_URL")]
    pub url: String,

    /// Destination file path, or `-` for stdout (default: stdout)
    #[arg(long, value_name = "PATH|-")]
    pub out: Option<PathBuf>,

    /// Name of an environment variable holding a Bearer token for Authorization
    #[arg(long, value_name = "NAME")]
    pub token_env: Option<String>,

    /// Request and body timeout in seconds
    #[arg(long, default_value_t = 15, value_name = "SECONDS")]
    pub timeout: u64,
}

#[derive(Debug, Args)]
#[command(after_help = "\
The config file is TOML, or JSON when its name ends in `.json`.

Examples:
  axion serve
  axion serve --config axion.toml --bind 127.0.0.1:3000")]
pub struct ServeArgs {
    /// Path to the TOML server configuration file (default: ./axion.toml)
    #[arg(long, default_value = "axion.toml", value_name = "PATH")]
    pub config: PathBuf,

    /// Override the `[server] bind` socket address (e.g. 127.0.0.1:3000 or 127.0.0.1:0)
    #[arg(long, value_name = "IP:PORT")]
    pub bind: Option<String>,

    /// Override `[server] grpc_bind` to also serve gRPC alongside HTTP (requires `--features grpc`)
    #[arg(long, value_name = "IP:PORT")]
    pub grpc_bind: Option<String>,

    /// Path to a Protobuf field/enum tag lockfile loaded at startup and updated on ReloadCache (requires `--features grpc`)
    #[arg(long, value_name = "PATH")]
    pub proto_lock: Option<PathBuf>,

    /// Log filter such as `info`, `warn` or `info,tower_http=warn` (default: `RUST_LOG`, else `info`)
    #[arg(long, value_name = "FILTER")]
    pub log_level: Option<String>,

    #[command(flatten)]
    pub launcher: LauncherArgs,

    /// Print the discovered enums, tables, views, routines, routes and counts before serving
    #[arg(long)]
    pub details: bool,

    /// With --ready-json, also print the counts and endpoint links (always printed without it)
    #[arg(long)]
    pub summary: bool,
}

#[derive(Debug, Args)]
pub struct LauncherArgs {
    /// Emit a launcher JSON line on stdout when the server is ready or startup fails
    #[arg(long)]
    pub ready_json: bool,

    /// Shut down when standard input closes, so the server never outlives the process that started it
    #[arg(long)]
    pub exit_on_stdin_close: bool,

    /// Language whose type names --details shows: rust, csharp, typescript, python, go or kotlin
    #[arg(long, default_value = "rust")]
    pub types: String,
}

#[derive(Debug, Args)]
pub struct FullArgs {
    /// Load database settings from this .env file
    #[arg(value_name = "ENV_FILE", conflicts_with = "env_file")]
    pub env_path: Option<PathBuf>,

    /// Load database settings from this .env file
    #[arg(short, long, value_name = "PATH")]
    pub env_file: Option<PathBuf>,

    /// Database driver (default: AXION_DRIVER or postgres)
    #[arg(long)]
    pub driver: Option<String>,

    #[arg(long, hide = true, default_value = "postgres")]
    pub default_driver: String,

    /// Comma-separated schemas (default: AXION_SCHEMAS or all non-system schemas)
    #[arg(short, long, value_name = "CSV")]
    pub schemas: Option<String>,

    /// Listener address (default: AXION_LISTEN or 127.0.0.1:8000, falling back to :3000)
    #[arg(short, long, value_name = "IP:PORT")]
    pub listen: Option<String>,

    /// Also serve gRPC on this socket address (default: AXION_GRPC_BIND; requires `--features grpc`)
    #[arg(long, value_name = "IP:PORT")]
    pub grpc_bind: Option<String>,

    /// Path to a Protobuf field/enum tag lockfile (default: AXION_PROTO_LOCK; requires `--features grpc`)
    #[arg(long, value_name = "PATH")]
    pub proto_lock: Option<PathBuf>,

    /// SurrealDB namespace (default: AXION_SURREAL_NAMESPACE or SURREAL_NS)
    #[arg(long, value_name = "NAME")]
    pub namespace: Option<String>,

    /// SurrealDB database (default: AXION_SURREAL_DATABASE or SURREAL_DB)
    #[arg(long, value_name = "NAME")]
    pub database: Option<String>,

    /// Mount only Scalar and OpenAPI
    #[arg(long, overrides_with = "no_docs")]
    pub scalar_only: bool,

    /// Disable documentation endpoints
    #[arg(long, overrides_with = "scalar_only")]
    pub no_docs: bool,

    /// List every column and route in the startup report
    #[arg(long)]
    pub full: bool,

    /// Skip the column and route details
    #[arg(short = 'q', long)]
    pub summary_only: bool,

    #[command(flatten)]
    pub launcher: LauncherArgs,
}

#[derive(Debug, Args)]
pub struct DbArgs {
    #[command(subcommand)]
    pub command: DbCommands,
}

#[derive(Debug, Subcommand)]
pub enum DbCommands {
    /// Validate config, connect to the configured database, and run a liveness ping
    #[command(after_help = "\
Examples:
  axion db check
  axion db check --config axion.toml")]
    Check(DbCheckArgs),

    /// Connect and run schema discovery without starting an HTTP server
    #[command(after_help = "\
Examples:
  axion db inspect
  axion db inspect --config axion.toml --json")]
    Inspect(DbInspectArgs),
}

#[derive(Debug, Args)]
pub struct DbCheckArgs {
    /// Path to the TOML server configuration file (default: ./axion.toml)
    #[arg(long, default_value = "axion.toml", value_name = "PATH")]
    pub config: PathBuf,
}

#[derive(Debug, Args)]
pub struct DbInspectArgs {
    /// Path to the TOML server configuration file (default: ./axion.toml)
    #[arg(long, default_value = "axion.toml", value_name = "PATH")]
    pub config: PathBuf,

    /// Emit the discovered schema graph (contract 1.1) as pretty-printed JSON
    #[arg(long)]
    pub json: bool,
}
