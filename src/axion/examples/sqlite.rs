//! Minimal in-memory SQLite example (zero external database required).
//!
//! Run:
//!   cargo run --example sqlite
use axion::prelude::*;
use sqlx::SqlitePool;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let pool = SqlitePool::connect("sqlite::memory:").await?;
    sqlx::query(
        "CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
         CREATE TABLE posts (
             id INTEGER PRIMARY KEY,
             author_id INTEGER NOT NULL REFERENCES authors(id),
             title TEXT NOT NULL
         );
         INSERT INTO authors (id, name) VALUES (1, 'Ana'), (2, 'Bea');
         INSERT INTO posts (id, author_id, title) VALUES (1, 1, 'Hello Axion');",
    )
    .execute(&pool)
    .await?;

    let engine = Engine::sqlite(pool, vec![]).await?;
    let options = GeneratedOptions::new()
        .title("Axion SQLite")
        .with_cors(true);

    GeneratedApi::with_options(engine, options)?
        .serve("127.0.0.1:3000")
        .await?;
    Ok(())
}
