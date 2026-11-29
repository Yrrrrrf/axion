//! Minimal embedded Turso Database (v0.7.2) example with STRICT tables & F32_BLOB vectors.
//!
//! Run:
//!   cargo run --example turso --features turso
use axion::prelude::*;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let db = turso::Builder::new_local(":memory:").build().await?;
    let conn = db.connect()?;
    conn.execute_batch(
        "CREATE TABLE authors (
             id INTEGER PRIMARY KEY,
             name TEXT NOT NULL
         ) STRICT;
         CREATE TABLE articles (
             id INTEGER PRIMARY KEY,
             author_id INTEGER NOT NULL REFERENCES authors(id),
             title TEXT NOT NULL,
             embedding F32_BLOB(3)
         ) STRICT;
         INSERT INTO authors (id, name) VALUES (1, 'Ana');
         INSERT INTO articles (id, author_id, title) VALUES (1, 1, 'Axion + Turso');",
    )
    .await?;

    let engine = Engine::turso(db, vec![]).await?;
    let options = GeneratedOptions::new().title("Axion Turso").with_cors(true);

    GeneratedApi::with_options(engine, options)?
        .serve("127.0.0.1:3000")
        .await?;
    Ok(())
}
