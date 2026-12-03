//! The SurrealDB driver: endpoints with credentials, the client pool and the [`Engine`]
//! extension.

use crate::{adapter::SurrealAdapter, error::map_surreal_error};
use async_trait::async_trait;
use axion_db::{
    driver::Driver,
    engine::{BackendAdapter, Engine, EngineError},
};
use std::sync::Arc;
use surrealdb::{Surreal, engine::any::Any as SurrealAny};

const DEFAULT_POOL_SIZE: usize = 8;

/// Pluggable [`Driver`] factory for SurrealDB (`ws://`, `wss://`, `http://`, `https://`, `mem://`).
#[derive(Debug, Clone)]
pub struct SurrealDriver {
    pub namespace: String,
    pub database: String,
}

impl Default for SurrealDriver {
    fn default() -> Self {
        Self {
            namespace: "default".into(),
            database: "default".into(),
        }
    }
}

#[async_trait]
impl Driver for SurrealDriver {
    fn name(&self) -> &'static str {
        "surrealql"
    }
    fn schemes(&self) -> &'static [&'static str] {
        &["surreal", "ws", "wss", "http", "https", "mem"]
    }
    async fn connect(&self, url: &str) -> Result<Arc<dyn BackendAdapter>, EngineError> {
        let (endpoint, credentials) = split_endpoint_credentials(url);
        let pool_size = if endpoint.starts_with("mem://") {
            1
        } else {
            DEFAULT_POOL_SIZE
        };
        let endpoint = &endpoint;
        let credentials = &credentials;
        let namespace = &self.namespace;
        let database = &self.database;
        let clients = futures::future::try_join_all((0..pool_size).map(|_| async move {
            let db = surrealdb::engine::any::connect(endpoint)
                .await
                .map_err(map_surreal_error)?;
            if let Some((username, password)) = credentials {
                db.signin(surrealdb::opt::auth::Root {
                    username: username.clone(),
                    password: password.clone(),
                })
                .await
                .map_err(map_surreal_error)?;
            }
            db.use_ns(namespace)
                .use_db(database)
                .await
                .map_err(map_surreal_error)?;
            Ok::<_, EngineError>(db)
        }))
        .await?;
        Ok(Arc::new(SurrealAdapter::with_pool(
            clients,
            self.namespace.clone(),
            self.database.clone(),
        )))
    }
}

/// Split optional `user:pass@` credentials from a SurrealDB endpoint URL
/// (e.g. `http://root:secret@127.0.0.1:8001` -> `("http://127.0.0.1:8001", Some(("root", "secret")))`).
fn split_endpoint_credentials(url: &str) -> (String, Option<(String, String)>) {
    let Some((scheme, rest)) = url.split_once("://") else {
        return (url.to_owned(), None);
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let suffix = &rest[authority_end..];
    let Some((userinfo, host)) = authority.rsplit_once('@') else {
        return (url.to_owned(), None);
    };
    let (user, pass) = match userinfo.split_once(':') {
        Some((u, p)) => (percent_decode(u), percent_decode(p)),
        None => (percent_decode(userinfo), String::new()),
    };
    (format!("{scheme}://{host}{suffix}"), Some((user, pass)))
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_owned())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Extension methods adding SurrealDB constructors and client access onto [`Engine`].
#[async_trait]
pub trait SurrealEngineExt {
    async fn surreal(
        db: Surreal<SurrealAny>,
        namespace: impl Into<String> + Send,
        database: impl Into<String> + Send,
        namespaces: Vec<String>,
    ) -> Result<Engine, EngineError>;
    fn surreal_client(&self) -> Option<&Surreal<SurrealAny>>;
}

#[async_trait]
impl SurrealEngineExt for Engine {
    async fn surreal(
        db: Surreal<SurrealAny>,
        namespace: impl Into<String> + Send,
        database: impl Into<String> + Send,
        namespaces: Vec<String>,
    ) -> Result<Engine, EngineError> {
        Engine::discover(
            Arc::new(SurrealAdapter::new(db, namespace, database)),
            namespaces,
            "default",
        )
        .await
    }
    fn surreal_client(&self) -> Option<&Surreal<SurrealAny>> {
        self.adapter::<SurrealAdapter>().map(|a| a.client())
    }
}
