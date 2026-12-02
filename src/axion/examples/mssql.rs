//! Minimal Microsoft SQL Server example.
//!
//! Run with:
//!   MSSQL_URL="mssql://sa:YourStrong!Passw0rd@127.0.0.1:1433/master?trust_server_certificate=true" \
//!     cargo run --example mssql --features mssql

use axion::prelude::*;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let url = std::env::var("MSSQL_URL").unwrap_or_else(|_| {
        "mssql://sa:YourStrong!Passw0rd@127.0.0.1:1433/master?trust_server_certificate=true".into()
    });
    let schemas: Vec<String> = std::env::var("AXION_SCHEMAS")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();

    let options = GeneratedOptions::new()
        .title("Axion SQL Server API")
        .with_cors(true);

    GeneratedApi::connect_mssql_with_options(&url, schemas, options)
        .await?
        .serve("127.0.0.1:8000")
        .await?;
    Ok(())
}
