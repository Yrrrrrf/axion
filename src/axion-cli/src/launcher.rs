//! Protocol used by bindings that run the CLI as a child process.

use axion::api::DocsConfig;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

const PROTOCOL_VERSION: u32 = 1;
const READY: &str = "ready";
const STARTUP_ERROR: &str = "startup_error";
const ADDRESS_IN_USE: &str = "address_in_use";
const EXIT_ON_STDIN_CLOSE: &str = "--exit-on-stdin-close";
const SHUTDOWN_GRACE_MS: u64 = 5_000;
pub const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_millis(SHUTDOWN_GRACE_MS);

#[derive(Debug, Clone, Copy)]
pub enum StartupError {
    InvalidConfig,
    DatabaseUnavailable,
    AddressInUse,
    BindFailed,
    Internal,
}

impl StartupError {
    fn code(self) -> &'static str {
        match self {
            Self::InvalidConfig => "invalid_config",
            Self::DatabaseUnavailable => "database_unavailable",
            Self::AddressInUse => ADDRESS_IN_USE,
            Self::BindFailed => "bind_failed",
            Self::Internal => "internal",
        }
    }
}

#[derive(Serialize)]
struct Ready<'a> {
    event: &'static str,
    protocol_version: u32,
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    grpc_url: Option<String>,
    version: &'static str,
    driver: &'a str,
}

#[derive(Serialize)]
struct Failure<'a> {
    event: &'static str,
    protocol_version: u32,
    code: &'static str,
    message: &'a str,
}

fn write_event(event: impl Serialize) {
    let mut stdout = io::stdout().lock();
    if serde_json::to_writer(&mut stdout, &event).is_ok() {
        let _ = stdout.write_all(b"\n").and_then(|()| stdout.flush());
    }
}

fn normalize_local(mut address: SocketAddr) -> SocketAddr {
    if address.ip().is_unspecified() {
        address.set_ip(match address.ip() {
            IpAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
            IpAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
        });
    }
    address
}

pub fn ready(address: SocketAddr, grpc_address: Option<SocketAddr>, driver: &str) {
    let address = normalize_local(address);
    let grpc_url = grpc_address.map(|addr| format!("http://{}", normalize_local(addr)));
    write_event(Ready {
        event: READY,
        protocol_version: PROTOCOL_VERSION,
        url: format!("http://{address}"),
        grpc_url,
        version: env!("CARGO_PKG_VERSION"),
        driver,
    });
}

pub fn failure(error: &crate::CliError) {
    write_event(Failure {
        event: STARTUP_ERROR,
        protocol_version: PROTOCOL_VERSION,
        code: error.startup_error.unwrap_or(StartupError::Internal).code(),
        message: &error.message,
    });
}

pub fn docs_presets() -> [(&'static str, DocsConfig); 4] {
    [
        ("all", DocsConfig::all()),
        ("none", DocsConfig::none()),
        ("scalar_only", DocsConfig::scalar_only()),
        ("swagger_only", DocsConfig::swagger_only()),
    ]
}

pub fn contract() -> Value {
    use axion::api::ServerSettings;

    let docs: std::collections::BTreeMap<_, _> = docs_presets().into_iter().collect();
    json!({
        "protocol_version": PROTOCOL_VERSION,
        "events": {"ready": READY, "startup_error": STARTUP_ERROR},
        "startup_errors": [
            StartupError::InvalidConfig.code(),
            StartupError::DatabaseUnavailable.code(),
            StartupError::AddressInUse.code(),
            StartupError::BindFailed.code(),
            StartupError::Internal.code(),
        ],
        "address_in_use": ADDRESS_IN_USE,
        "executable": {
            "args": ["serve", "--ready-json", EXIT_ON_STDIN_CLOSE],
            "full": "full",
            "stdin_close": EXIT_ON_STDIN_CLOSE,
            "config": "--config",
            "grpc_bind": "--grpc-bind",
            "language": "--types",
            "log_filter": "--log-level",
            "details": "--details",
            "summary": "--summary",
        },
        "database_url_env": "AXION_DATABASE_URL",
        "default_bind": "127.0.0.1:0",
        "default_log_filter": "warn",
        "startup_timeout_ms": 60_000,
        "shutdown_timeout_ms": SHUTDOWN_GRACE_MS + 1_000,
        "docs_presets": docs,
        "api_schema": ServerSettings::json_schema(),
    })
}
