//! The Turso driver and the [`Engine`] extension.

use crate::adapter::TursoAdapter;
use async_trait::async_trait;
use axion_db::{
    driver::Driver,
    engine::{BackendAdapter, Engine, EngineError},
};
use std::{sync::Arc, time::Duration};
use turso::Database;

pub(crate) const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_millis(5000);

/// Pluggable [`Driver`] factory for Turso (`turso://` and `libsql://` local paths).
#[derive(Debug, Clone, Copy, Default)]
pub struct TursoDriver;

#[async_trait]
impl Driver for TursoDriver {
    fn name(&self) -> &'static str {
        "turso"
    }
    fn schemes(&self) -> &'static [&'static str] {
        &["turso", "libsql"]
    }
    async fn connect(&self, url: &str) -> Result<Arc<dyn BackendAdapter>, EngineError> {
        let path = url
            .strip_prefix("turso://")
            .or_else(|| url.strip_prefix("libsql://"))
            .unwrap_or(url);
        Ok(Arc::new(TursoAdapter::open_local(path).await?))
    }
}

/// Extension methods adding Turso constructors and handle access onto [`Engine`].
#[async_trait]
pub trait TursoEngineExt {
    async fn turso(db: Database, namespaces: Vec<String>) -> Result<Engine, EngineError>;
    fn turso_db(&self) -> Option<&Database>;
}

#[async_trait]
impl TursoEngineExt for Engine {
    async fn turso(db: Database, namespaces: Vec<String>) -> Result<Engine, EngineError> {
        Engine::discover(Arc::new(TursoAdapter::new(db)), namespaces, "default").await
    }
    fn turso_db(&self) -> Option<&Database> {
        self.adapter::<TursoAdapter>().map(|a| &a.0)
    }
}
