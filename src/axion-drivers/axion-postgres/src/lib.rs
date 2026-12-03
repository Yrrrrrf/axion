//! PostgreSQL driver for Axion (`postgres://`), on sqlx.

mod adapter;
mod cache;
mod decode;
mod discover;
mod driver;
mod error;
mod query;
mod routine;
#[cfg(test)]
mod tests;
mod transaction;

pub use adapter::PostgresAdapter;
pub use driver::{PostgresDriver, PostgresEngineExt};
