//! Shared environment and CLI options for the full binding examples.

use crate::{CliError, args::FullArgs};

#[cfg(not(feature = "serve"))]
pub fn run(_args: FullArgs) -> Result<(), CliError> {
    Err(CliError::operational(
        "`axion full` needs a build with a driver feature such as `--features postgres`",
    ))
}

#[cfg(feature = "serve")]
use {
    super::serve::{ServeConfig, run_configured},
    axion::api::{DocsConfig, ServerSettings},
    std::{
        env,
        net::Ipv6Addr,
        path::{Path, PathBuf},
    },
};

#[cfg(feature = "serve")]
pub fn run(args: FullArgs) -> Result<(), CliError> {
    run_configured(&args.launcher, || configure(&args))
}

#[cfg(feature = "serve")]
fn configure(args: &FullArgs) -> Result<ServeConfig, CliError> {
    let log_filter = nonempty(&["RUST_LOG"]).unwrap_or_else(|| "info,tower_http=info".into());
    load_env(args.env_file.as_deref().or(args.env_path.as_deref()))?;
    let driver = args
        .driver
        .clone()
        .or_else(|| nonempty(&["AXION_DRIVER"]))
        .unwrap_or_else(|| args.default_driver.clone());
    let url = database_url(&driver)?;
    let schemas: Vec<_> = args
        .schemas
        .clone()
        .or_else(|| nonempty(&["AXION_SCHEMAS"]))
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect();
    let listen = args.listen.clone().or_else(|| nonempty(&["AXION_LISTEN"]));
    let grpc_bind = args
        .grpc_bind
        .clone()
        .or_else(|| nonempty(&["AXION_GRPC_BIND"]));
    let proto_lock = args
        .proto_lock
        .clone()
        .or_else(|| nonempty(&["AXION_PROTO_LOCK"]).map(PathBuf::from));
    let namespace = args
        .namespace
        .clone()
        .or_else(|| nonempty(&["AXION_SURREAL_NAMESPACE", "SURREAL_NS"]));
    let surreal_db = args
        .database
        .clone()
        .or_else(|| nonempty(&["AXION_SURREAL_DATABASE", "SURREAL_DB"]));
    let docs = if args.no_docs {
        DocsConfig::none()
    } else if args.scalar_only {
        DocsConfig::scalar_only()
    } else {
        DocsConfig::all()
    };

    if schemas.is_empty() {
        let name = match driver.as_str() {
            "postgres" => "PostgreSQL",
            "mssql" => "SQL Server",
            _ => driver.as_str(),
        };
        println!("No AXION_SCHEMAS specified; discovering all non-system {name} schemas");
    } else {
        println!("Discovering schemas: {}", schemas.join(", "));
    }
    let database = crate::config::resolve_full(
        driver,
        url,
        schemas,
        listen.as_deref().unwrap_or("127.0.0.1:8000"),
        grpc_bind.as_deref(),
        proto_lock.as_deref(),
        namespace,
        surreal_db,
        ServerSettings {
            docs: Some(docs),
            cors: Some(true),
            full_report: Some(args.full),
            ..Default::default()
        },
    )?;

    Ok(ServeConfig {
        database,
        fallback: listen.is_none().then(|| ([127, 0, 0, 1], 3000).into()),
        log_filter,
        details: !args.summary_only,
        summary: true,
        report_stdout: true,
    })
}

#[cfg(feature = "serve")]
fn load_env(path: Option<&Path>) -> Result<(), CliError> {
    let loaded = if let Some(path) = path {
        dotenvy::from_path_override(path).map(|()| Some(path.to_owned()))
    } else {
        match dotenvy::dotenv() {
            Ok(path) => Ok(Some(path)),
            Err(err) if err.not_found() => Ok(None),
            Err(err) => Err(err),
        }
    };
    match loaded {
        Ok(Some(path)) => println!("Loaded environment from {}", path.display()),
        Ok(None) => {}
        Err(dotenvy::Error::LineParse(..)) => {
            return Err(CliError::operational("Invalid entry in the .env file"));
        }
        Err(err) => {
            return Err(CliError::operational(format!(
                "Failed to load .env file: {err}"
            )));
        }
    }
    Ok(())
}

#[cfg(feature = "serve")]
fn nonempty(names: &[&str]) -> Option<String> {
    names
        .iter()
        .filter_map(|name| env::var(name).ok())
        .find_map(|value| {
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_owned())
        })
}

#[cfg(feature = "serve")]
fn required(names: &[&str]) -> Result<String, CliError> {
    nonempty(names).ok_or_else(|| {
        CliError::operational(format!("Missing DATABASE_URL or {}", names.join(" / ")))
    })
}

#[cfg(feature = "serve")]
fn host(driver: &str, names: &[&str]) -> String {
    let host = nonempty(names).unwrap_or_else(|| "localhost".into());
    if [
        "db",
        driver,
        "host.docker.internal",
        "host.containers.internal",
    ]
    .contains(&host.as_str())
    {
        eprintln!("DB_HOST='{host}' is a container hostname; connecting to 'localhost' instead");
        return "localhost".into();
    }
    host
}

#[cfg(feature = "serve")]
fn database_url(driver: &str) -> Result<String, CliError> {
    if let Some(url) = nonempty(&["DATABASE_URL"]) {
        return Ok(url);
    }
    match driver {
        "postgres" => {
            let user = required(&["DB_OWNER_ADMIN", "POSTGRES_USER", "DB_USER"])?;
            let password = nonempty(&["DB_OWNER_PWORD", "POSTGRES_PASSWORD", "DB_PASSWORD"]);
            let db = required(&["DB_NAME", "POSTGRES_DB"])?;
            let mut host = host(driver, &["DB_HOST", "POSTGRES_HOST"]);
            if host.parse::<Ipv6Addr>().is_ok() {
                host = format!("[{host}]");
            }
            let port = nonempty(&["DB_PORT", "POSTGRES_PORT"]).unwrap_or_else(|| "5432".into());
            let port: u16 = port
                .parse()
                .map_err(|_| CliError::operational("Invalid PostgreSQL port"))?;
            let invalid = |_| CliError::operational("Invalid PostgreSQL connection settings");
            let mut url = url::Url::parse(&format!("postgresql://{host}:{port}/"))
                .map_err(|_| CliError::operational("Invalid PostgreSQL host"))?;
            url.set_username(&user).map_err(invalid)?;
            url.set_password(password.as_deref()).map_err(invalid)?;
            url.path_segments_mut()
                .map_err(invalid)?
                .pop_if_empty()
                .push(&db);
            Ok(url.into())
        }
        "mssql" => {
            if let Some(url) = nonempty(&["MSSQL_URL"]) {
                return Ok(url);
            }
            let server = nonempty(&["DB_SERVER"]).unwrap_or_else(|| {
                let host = host(driver, &["DB_HOST"]);
                let port = nonempty(&["DB_PORT"]).unwrap_or_else(|| "1433".into());
                format!("{host},{port}")
            });
            let database = required(&["DB_NAME"])?;
            let user = required(&["DB_USER"])?;
            let password = nonempty(&["DB_PASSWORD"]).unwrap_or_default();
            let encrypt = nonempty(&["DB_ENCRYPT"]).unwrap_or_else(|| "true".into());
            let trust = nonempty(&["DB_TRUST_CERTIFICATE"]).unwrap_or_else(|| "false".into());
            let quote = |value: &str| format!("\"{}\"", value.replace('"', "\"\""));
            Ok(format!(
                "Server={server};Database={};User Id={};Password={};Encrypt={encrypt};TrustServerCertificate={trust}",
                quote(&database),
                quote(&user),
                quote(&password)
            ))
        }
        _ => Err(CliError::operational(format!(
            "Set DATABASE_URL to use driver `{driver}` with the full command"
        ))),
    }
}
