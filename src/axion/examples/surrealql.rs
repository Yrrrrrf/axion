//! Minimal SurrealDB 4.0.1 (SurrealQL) example with typed records & graph relations.
//!
//! Run against a remote SurrealDB server:
//!   SURREAL_URL=ws://127.0.0.1:8000 SURREAL_NS=demo SURREAL_DB=main \
//!     cargo run --example surrealql --features surrealql
//!
//! Or run in-memory (no server required):
//!   cargo run --example surrealql --features surrealql-mem
use axion::prelude::*;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let endpoint = std::env::var("SURREAL_URL").unwrap_or_else(|_| "mem://".into());
    let ns = std::env::var("SURREAL_NS").unwrap_or_else(|_| "demo".into());
    let db_name = std::env::var("SURREAL_DB").unwrap_or_else(|_| "main".into());

    let db = surrealdb::engine::any::connect(&endpoint).await?;
    db.use_ns(&ns).use_db(&db_name).await?;

    if endpoint == "mem://" {
        db.query(
            "DEFINE TABLE author SCHEMAFULL;
             DEFINE FIELD name ON author TYPE string;
             DEFINE TABLE post SCHEMAFULL;
             DEFINE FIELD title ON post TYPE string;
             DEFINE FIELD author ON post TYPE record<author>;
             DEFINE TABLE likes SCHEMAFULL TYPE RELATION IN author OUT post ENFORCED;
             CREATE author:ana SET name = 'Ana';
             CREATE post:intro SET title = 'Axion + SurrealQL', author = author:ana;
             RELATE author:ana->likes->post:intro;",
        )
        .await?
        .check()?;
    }

    let engine = Engine::surreal(db, &ns, &db_name, vec![]).await?;
    let options = GeneratedOptions::new()
        .title("Axion SurrealQL")
        .with_cors(true);

    GeneratedApi::with_options(engine, options)?
        .serve("127.0.0.1:3000")
        .await?;
    Ok(())
}
