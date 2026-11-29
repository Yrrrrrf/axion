//! Plugin trait for database drivers.
//!
//! External and built-in driver crates (`axion-postgres`, `axion-sqlite`, `axion-turso`,
//! `axion-surrealql`, etc.) depend only on `axion-db` and implement [`Driver`],
//! [`crate::engine::BackendAdapter`], and [`crate::engine::BackendTransaction`].

use crate::engine::{BackendAdapter, EngineError};
use async_trait::async_trait;
use std::sync::Arc;

/// Factory trait for pluggable Axion database drivers.
#[async_trait]
pub trait Driver: Send + Sync {
    /// Human-readable driver identifier (e.g. `"postgresql"`, `"sqlite"`, `"turso"`, `"surrealql"`).
    fn name(&self) -> &'static str;

    /// URL schemes handled by this driver (e.g. `&["postgresql", "postgres"]`).
    fn schemes(&self) -> &'static [&'static str];

    /// Open a connection from a URL/endpoint string and return a boxed [`BackendAdapter`].
    async fn connect(&self, url: &str) -> Result<Arc<dyn BackendAdapter>, EngineError>;
}
