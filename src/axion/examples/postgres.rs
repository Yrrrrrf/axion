//! Minimal PostgreSQL example.
//!
//! Run:
//!   DATABASE_URL=postgresql://user:pass@localhost:5432/mydb cargo run --example postgres
use axion::prelude::*;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgresql://localhost:5432/postgres".into());
    let schemas = std::env::var("AXION_SCHEMAS")
        .map(|s| {
            s.split(',')
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let options = GeneratedOptions::new()
        .title("Axion PostgreSQL")
        .with_cors(true);

    GeneratedApi::connect_postgres_with_options(&url, schemas, options)
        .await?
        .serve("127.0.0.1:3000")
        .await?;
    Ok(())
}
