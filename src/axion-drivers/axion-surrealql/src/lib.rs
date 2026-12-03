//! SurrealDB 4.0.1 (SurrealQL) database driver implementing [`BackendAdapter`] and [`BackendTransaction`].

mod query;
mod schema;

use std::{
    any::Any,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use serde_json::Value as JsonValue;
use surrealdb::{
    Surreal,
    engine::any::Any as SurrealAny,
    method::Transaction as SurrealTx,
    types::{ErrorDetails, Object as SurrealObject, QueryError, ToSql, Value as SurrealValue},
};

use axion_db::{
    contract::{Operation, Relationship, Resource, SchemaGraph, Traverse},
    driver::{Driver, FlatReadPlan},
    engine::{
        BackendAdapter, BackendResult, BackendTransaction, Engine, EngineError, ExecutionContext,
    },
};

use self::query::{
    QueryRunner, execute_operation, execute_read_raw, execute_traverse, execute_traverse_batch,
    json_to_surreal_untyped, parse_record_id, surreal_value_to_json,
};

const DEFAULT_POOL_SIZE: usize = 8;

/// SurrealDB 4.0.1 implementation of [`BackendAdapter`].
#[derive(Clone)]
pub struct SurrealAdapter {
    pool: Arc<Vec<Surreal<SurrealAny>>>,
    next: Arc<AtomicUsize>,
    namespace: String,
    database: String,
}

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

impl SurrealAdapter {
    /// Wrap an already-connected [`Surreal<Any>`] client scoped to `namespace` and `database`.
    pub fn new(
        db: Surreal<SurrealAny>,
        namespace: impl Into<String>,
        database: impl Into<String>,
    ) -> Self {
        Self::with_pool(vec![db], namespace, database)
    }

    /// Wrap a pool of connected [`Surreal<Any>`] clients distributed round-robin across requests.
    pub fn with_pool(
        clients: Vec<Surreal<SurrealAny>>,
        namespace: impl Into<String>,
        database: impl Into<String>,
    ) -> Self {
        assert!(!clients.is_empty(), "SurrealAdapter pool must be non-empty");
        Self {
            pool: Arc::new(clients),
            next: Arc::new(AtomicUsize::new(0)),
            namespace: namespace.into(),
            database: database.into(),
        }
    }

    fn next_client_idx(&self) -> usize {
        self.next.fetch_add(1, Ordering::Relaxed) % self.pool.len()
    }

    fn next_client(&self) -> &Surreal<SurrealAny> {
        &self.pool[self.next_client_idx()]
    }

    /// Connect to an embedded in-memory SurrealDB 4.0.1 instance (`mem://`, requires `mem` feature).
    #[cfg(feature = "mem")]
    pub async fn connect_mem(
        ns: impl Into<String>,
        db_name: impl Into<String>,
    ) -> Result<Self, EngineError> {
        let namespace = ns.into();
        let database = db_name.into();
        let db = surrealdb::engine::any::connect("mem://")
            .await
            .map_err(map_surreal_error)?;
        db.use_ns(&namespace)
            .use_db(&database)
            .await
            .map_err(map_surreal_error)?;
        Ok(Self::new(db, namespace, database))
    }

    /// Borrow the primary underlying [`Surreal<Any>`] handle.
    pub fn client(&self) -> &Surreal<SurrealAny> {
        &self.pool[0]
    }

    /// Configured SurrealDB namespace.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Configured SurrealDB database.
    pub fn database(&self) -> &str {
        &self.database
    }
}

enum TxClient {
    /// References a pre-authenticated pooled client without invoking `Surreal::clone()`,
    /// avoiding SurrealDB 4.0's per-clone `ATTACH`/`DETACH` session RPC overhead.
    Pooled {
        pool: Arc<Vec<Surreal<SurrealAny>>>,
        idx: usize,
    },
    /// Dedicated cloned session used only when `ExecutionContext` overrides ns/db/token/session.
    Scoped(Surreal<SurrealAny>),
}

impl TxClient {
    fn as_client(&self) -> &Surreal<SurrealAny> {
        match self {
            Self::Pooled { pool, idx } => &pool[*idx],
            Self::Scoped(client) => client,
        }
    }
}

struct SurrealTransaction {
    client: TxClient,
    tx: Option<SurrealTx<SurrealAny>>,
}

impl SurrealTransaction {
    fn pooled(pool: Arc<Vec<Surreal<SurrealAny>>>, idx: usize) -> Self {
        Self {
            client: TxClient::Pooled { pool, idx },
            tx: None,
        }
    }

    fn scoped(client: Surreal<SurrealAny>) -> Self {
        Self {
            client: TxClient::Scoped(client),
            tx: None,
        }
    }

    async fn ensure_tx(&mut self) -> Result<&SurrealTx<SurrealAny>, EngineError> {
        if self.tx.is_none() {
            let tx = self
                .client
                .as_client()
                .clone()
                .begin()
                .await
                .map_err(map_surreal_error)?;
            self.tx = Some(tx);
        }
        Ok(self.tx.as_ref().expect("transaction initialized"))
    }
}

#[async_trait]
impl BackendAdapter for SurrealAdapter {
    async fn discover(
        &self,
        namespaces: &[String],
        source: &str,
    ) -> Result<SchemaGraph, EngineError> {
        schema::discover(self.client(), &self.database, namespaces, source).await
    }

    async fn begin(&self) -> Result<Box<dyn BackendTransaction>, EngineError> {
        let idx = self.next_client_idx();
        Ok(Box::new(SurrealTransaction::pooled(
            Arc::clone(&self.pool),
            idx,
        )))
    }

    async fn begin_with(
        &self,
        ctx: &ExecutionContext,
    ) -> Result<Box<dyn BackendTransaction>, EngineError> {
        if ctx.namespace.is_none()
            && ctx.database.is_none()
            && ctx.token.is_none()
            && ctx.session.is_empty()
        {
            return self.begin().await;
        }
        let scoped = self.next_client().clone();
        if let Some(ns) = &ctx.namespace {
            scoped.use_ns(ns).await.map_err(map_surreal_error)?;
        }
        if let Some(db_name) = &ctx.database {
            scoped.use_db(db_name).await.map_err(map_surreal_error)?;
        }
        if let Some(token) = &ctx.token {
            scoped
                .authenticate(token)
                .await
                .map_err(map_surreal_error)?;
        }
        for (key, value) in &ctx.session {
            scoped
                .set(key, json_to_surreal_untyped(value))
                .await
                .map_err(map_surreal_error)?;
        }
        Ok(Box::new(SurrealTransaction::scoped(scoped)))
    }

    async fn execute_direct(
        &self,
        resource: &Resource,
        operation: &Operation,
        ctx: &ExecutionContext,
    ) -> Option<Result<BackendResult, EngineError>> {
        if operation.kind != "read"
            || ctx.namespace.is_some()
            || ctx.database.is_some()
            || ctx.token.is_some()
            || !ctx.session.is_empty()
        {
            return None;
        }
        let runner = QueryRunner::Client(self.next_client());
        Some(execute_operation(&runner, resource, operation).await)
    }

    async fn execute_direct_raw(
        &self,
        resource: &Resource,
        operation: &Operation,
        ctx: &ExecutionContext,
    ) -> Option<Result<BackendResult, EngineError>> {
        if operation.kind != "read"
            || ctx.namespace.is_some()
            || ctx.database.is_some()
            || ctx.token.is_some()
            || !ctx.session.is_empty()
        {
            return None;
        }
        let runner = QueryRunner::Client(self.next_client());
        if let Some(plan) = FlatReadPlan::try_new(resource, operation, ctx, true) {
            return Some(match plan {
                Ok(_) => execute_read_raw(&runner, resource, operation).await,
                Err(err) => Err(err),
            });
        }
        Some(execute_operation(&runner, resource, operation).await)
    }

    async fn exec_raw(&self, query: &str, params: JsonValue) -> Result<JsonValue, EngineError> {
        let bindings = match params {
            JsonValue::Null => SurrealObject::new(),
            JsonValue::Object(map) => {
                let mut obj = SurrealObject::new();
                for (k, v) in map {
                    obj.insert(k, json_to_surreal_untyped(&v));
                }
                obj
            }
            _ => {
                return Err(EngineError::Invalid(
                    "Raw SurrealQL parameters must be a JSON object or null".into(),
                ));
            }
        };

        let runner = QueryRunner::Client(self.next_client());
        let mut response = runner.query_checked(query, bindings).await?;
        let count = response.num_statements();
        if count == 0 {
            return Ok(JsonValue::Null);
        }
        if count == 1 {
            let val: SurrealValue = response.take(0).map_err(map_surreal_error)?;
            return Ok(surreal_value_to_json(val, None));
        }
        let mut results = Vec::with_capacity(count);
        for idx in 0..count {
            let val: SurrealValue = response.take(idx).map_err(map_surreal_error)?;
            results.push(surreal_value_to_json(val, None));
        }
        Ok(JsonValue::Array(results))
    }

    async fn ping(&self) -> bool {
        self.next_client()
            .query("RETURN true;")
            .await
            .and_then(|res| res.check())
            .is_ok()
    }

    fn fork(&self) -> Result<Arc<dyn BackendAdapter>, EngineError> {
        Ok(Arc::new(self.clone()))
    }

    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }

    fn normalize_identity(
        &self,
        resource: &Resource,
        values: Vec<(String, JsonValue)>,
    ) -> Result<Vec<(String, JsonValue)>, EngineError> {
        if values.len() != 1 {
            return Err(EngineError::Invalid(
                "Complete non-null identity required".into(),
            ));
        }
        let (name, val) = values
            .into_iter()
            .next()
            .ok_or_else(|| EngineError::Invalid("Complete non-null identity required".into()))?;
        if name != "id" {
            return Err(EngineError::Invalid(
                "Complete non-null identity required".into(),
            ));
        }
        let raw = val
            .as_str()
            .ok_or_else(|| EngineError::Invalid("Record identity must be a string".into()))?;
        let rid = parse_record_id(raw, Some(&resource.name))?;
        Ok(vec![("id".into(), JsonValue::String(rid.to_sql()))])
    }
}

#[async_trait]
impl BackendTransaction for SurrealTransaction {
    async fn execute(
        &mut self,
        resource: &Resource,
        operation: &Operation,
    ) -> Result<BackendResult, EngineError> {
        if operation.kind == "read" && self.tx.is_none() {
            let runner = QueryRunner::Client(self.client.as_client());
            return execute_operation(&runner, resource, operation).await;
        }
        let tx = self.ensure_tx().await?;
        let runner = QueryRunner::Tx(tx);
        execute_operation(&runner, resource, operation).await
    }

    async fn traverse(
        &mut self,
        source: &Resource,
        target: &Resource,
        backing: Option<&Resource>,
        relationship: &Relationship,
        operation: &Traverse,
    ) -> Result<Vec<JsonValue>, EngineError> {
        let runner = match &self.tx {
            Some(tx) => QueryRunner::Tx(tx),
            None => QueryRunner::Client(self.client.as_client()),
        };
        execute_traverse(&runner, source, target, backing, relationship, operation).await
    }

    async fn traverse_batch(
        &mut self,
        source: &Resource,
        target: &Resource,
        backing: Option<&Resource>,
        relationship: &Relationship,
        parent_keys: &[Vec<(String, JsonValue)>],
        operation: &Traverse,
    ) -> Result<Option<Vec<Vec<JsonValue>>>, EngineError> {
        let runner = match &self.tx {
            Some(tx) => QueryRunner::Tx(tx),
            None => QueryRunner::Client(self.client.as_client()),
        };
        execute_traverse_batch(
            &runner,
            source,
            target,
            backing,
            relationship,
            parent_keys,
            operation,
        )
        .await
    }

    async fn commit(self: Box<Self>) -> Result<(), EngineError> {
        if let Some(tx) = self.tx {
            tx.commit().await.map_err(map_surreal_error)?;
        }
        Ok(())
    }

    async fn rollback(self: Box<Self>) -> Result<(), EngineError> {
        if let Some(tx) = self.tx {
            tx.cancel().await.map_err(map_surreal_error)?;
        }
        Ok(())
    }
}

/// Map a [`surrealdb::Error`] into the appropriate [`EngineError`] variant.
pub(crate) fn map_surreal_error(err: surrealdb::Error) -> EngineError {
    match err.details() {
        ErrorDetails::AlreadyExists(_) => return EngineError::Conflict,
        ErrorDetails::Query(Some(QueryError::TransactionConflict)) => {
            return EngineError::transient(err.message().to_owned());
        }
        _ => {}
    }

    let msg = err.message().to_ascii_lowercase();
    if msg.contains("already exists")
        || msg.contains("already contains")
        || msg.contains("unique index")
    {
        return EngineError::Conflict;
    }
    if msg.contains("transaction conflict")
        || msg.contains("read or write conflict")
        || msg.contains("can be retried")
    {
        return EngineError::transient(err.message().to_owned());
    }
    EngineError::backend(err)
}

#[cfg(all(test, feature = "mem"))]
mod tests {
    use std::sync::Arc;

    use serde_json::{Value, json};

    use super::*;
    use axion_db::{
        contract::{Filter, Operation, QuerySpec, ResourceId, Sort, Traverse},
        engine::{Engine, EngineError},
    };

    const TEST_SCHEMA: &str = r#"
        DEFINE TABLE author SCHEMAFULL;
        DEFINE FIELD name ON author TYPE string;
        DEFINE FIELD bio ON author TYPE option<string>;
        DEFINE FIELD score ON author TYPE int DEFAULT 0;

        DEFINE TABLE post SCHEMAFULL;
        DEFINE FIELD title ON post TYPE string;
        DEFINE FIELD author ON post TYPE record<author>;
        DEFINE FIELD tags ON post TYPE array<string> DEFAULT [];

        DEFINE TABLE likes SCHEMAFULL TYPE RELATION IN author OUT post ENFORCED;
        DEFINE FIELD weight ON likes TYPE int DEFAULT 1;
        DEFINE INDEX likes_pair ON likes FIELDS in, out UNIQUE;
    "#;

    /// Run an async test on a dedicated 16 MiB thread stack because embedded SurrealDB 4.0.1
    /// (`kv-mem`) uses deep async frames in unoptimized debug builds.
    fn run_surreal_test<F>(future: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        std::thread::Builder::new()
            .name("surreal-test".into())
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("build tokio runtime");
                rt.block_on(future);
            })
            .expect("spawn surreal test thread")
            .join()
            .expect("surreal test panicked");
    }

    async fn setup_engine() -> (SurrealAdapter, Engine) {
        let adapter = SurrealAdapter::connect_mem("test_ns", "test_db")
            .await
            .expect("connect_mem");
        adapter
            .exec_raw(TEST_SCHEMA, Value::Null)
            .await
            .expect("apply schema");
        let engine = Engine::discover(Arc::new(adapter.clone()), vec![], "surreal")
            .await
            .expect("discover schema");
        (adapter, engine)
    }

    fn res_id(name: &str) -> ResourceId {
        ResourceId {
            source: "surreal".into(),
            namespace: "test_db".into(),
            name: name.into(),
            kind: "table".into(),
        }
    }

    #[test]
    fn discovers_tables_fields_fks_and_graph_edges() {
        run_surreal_test(async {
            let (_adapter, engine) = setup_engine().await;
            let graph = engine.graph();

            assert_eq!(graph.namespaces, vec!["test_db"]);
            assert!(graph.capabilities.unset_fields);
            assert!(
                graph
                    .capabilities
                    .relationships
                    .contains(&"foreign_key".into())
            );
            assert!(graph.capabilities.relationships.contains(&"edge".into()));

            let author = graph.resource(&res_id("author")).expect("author resource");
            assert_eq!(author.identity_spec.strategy, "native");
            assert_eq!(author.identity_spec.components.len(), 1);
            assert_eq!(author.identity_spec.components[0].name, "id");

            let bio = author.column("bio").expect("bio column");
            assert!(bio.is_nullable);
            assert!(bio.field_behavior().unset_allowed);
            assert_eq!(bio.logical_type.kind, "string");

            let score = author.column("score").expect("score column");
            assert_eq!(score.logical_type.kind, "integer");

            let post = graph.resource(&res_id("post")).expect("post resource");
            let post_author = post.column("author").expect("post.author column");
            assert_eq!(
                post_author.foreign_key.as_ref().map(|fk| fk.table.as_str()),
                Some("author")
            );
            let tags = post.column("tags").expect("post.tags column");
            assert_eq!(tags.logical_type.kind, "array");

            let fk_rel = graph
                .relationship("fk:test_db.post.author")
                .expect("fk relationship");
            assert_eq!(fk_rel.kind, "foreign_key");
            assert_eq!(fk_rel.source, res_id("post"));
            assert_eq!(fk_rel.target, res_id("author"));

            let edge_rel = graph
                .relationship("edge:test_db.likes")
                .expect("edge relationship");
            assert_eq!(edge_rel.kind, "edge");
            assert_eq!(edge_rel.source, res_id("author"));
            assert_eq!(edge_rel.target, res_id("post"));
            assert_eq!(edge_rel.backing_resource, Some(res_id("likes")));
            assert_eq!(edge_rel.unique_endpoints, Some(true));
            assert_eq!(edge_rel.enforced_by, "database");
            assert!(edge_rel.properties.iter().any(|(n, _)| n == "weight"));
        });
    }

    #[test]
    fn full_crud_filters_sort_pagination_and_unset() {
        run_surreal_test(async {
            let (_adapter, engine) = setup_engine().await;

            // Create with explicit IDs.
            let ana = engine
                .execute(Operation {
                    kind: "create".into(),
                    resource: res_id("author"),
                    values: vec![
                        ("id".into(), json!("author:ana")),
                        ("name".into(), json!("Ana")),
                        ("bio".into(), json!("Rustacean")),
                        ("score".into(), json!(10)),
                    ],
                    ..Default::default()
                })
                .await
                .expect("create ana");
            assert_eq!(ana["id"], json!("author:ana"));
            assert_eq!(ana["bio"], json!("Rustacean"));

            let _bea = engine
                .execute(Operation {
                    kind: "create".into(),
                    resource: res_id("author"),
                    values: vec![
                        ("id".into(), json!("author:bea")),
                        ("name".into(), json!("Bea")),
                        ("score".into(), json!(25)),
                    ],
                    ..Default::default()
                })
                .await
                .expect("create bea");

            // Create with auto-generated ID.
            let cara = engine
                .execute(Operation {
                    kind: "create".into(),
                    resource: res_id("author"),
                    values: vec![("name".into(), json!("Cara")), ("score".into(), json!(5))],
                    ..Default::default()
                })
                .await
                .expect("create cara");
            assert!(cara["id"].as_str().unwrap().starts_with("author:"));

            // Duplicate create maps to Conflict.
            let dup = engine
                .execute(Operation {
                    kind: "create".into(),
                    resource: res_id("author"),
                    values: vec![
                        ("id".into(), json!("author:ana")),
                        ("name".into(), json!("Duplicate")),
                    ],
                    ..Default::default()
                })
                .await;
            assert!(matches!(dup, Err(EngineError::Conflict)));

            // Read with filter + sort + pagination.
            let filtered = engine
                .read(
                    res_id("author"),
                    QuerySpec {
                        filters: vec![Filter {
                            field: "score".into(),
                            operator: "gte".into(),
                            value: json!(10),
                        }],
                        sort: vec![Sort {
                            field: "score".into(),
                            descending: true,
                        }],
                        limit: 1,
                        offset: 0,
                        ..Default::default()
                    },
                )
                .await
                .expect("read filtered");
            let rows = filtered.as_array().expect("rows array");
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["name"], json!("Bea"));

            // `ilike` filter.
            let iliked = engine
                .read(
                    res_id("author"),
                    QuerySpec {
                        filters: vec![Filter {
                            field: "name".into(),
                            operator: "ilike".into(),
                            value: json!("a%"),
                        }],
                        ..Default::default()
                    },
                )
                .await
                .expect("read ilike");
            assert_eq!(iliked.as_array().unwrap().len(), 1);
            assert_eq!(iliked[0]["id"], json!("author:ana"));

            // `isnull` filter.
            let no_bio = engine
                .read(
                    res_id("author"),
                    QuerySpec {
                        filters: vec![Filter {
                            field: "bio".into(),
                            operator: "isnull".into(),
                            value: json!(true),
                        }],
                        ..Default::default()
                    },
                )
                .await
                .expect("read isnull");
            assert_eq!(no_bio.as_array().unwrap().len(), 2);

            // Update + UNSET `bio`.
            let updated = engine
                .execute(Operation {
                    kind: "update".into(),
                    resource: res_id("author"),
                    identity: vec![("id".into(), json!("author:ana"))],
                    values: vec![("score".into(), json!(42))],
                    unset: vec!["bio".into()],
                    ..Default::default()
                })
                .await
                .expect("update with unset");
            assert_eq!(updated["score"], json!(42));
            assert!(updated.get("bio").is_none());

            // Delete.
            let deleted = engine
                .execute(Operation {
                    kind: "delete".into(),
                    resource: res_id("author"),
                    identity: vec![("id".into(), json!("author:bea"))],
                    ..Default::default()
                })
                .await
                .expect("delete bea");
            assert_eq!(deleted, json!(1));

            // Deleting again returns 0.
            let deleted_again = engine
                .execute(Operation {
                    kind: "delete".into(),
                    resource: res_id("author"),
                    identity: vec![("id".into(), json!("author:bea"))],
                    ..Default::default()
                })
                .await
                .expect("delete missing");
            assert_eq!(deleted_again, json!(0));
        });
    }

    #[test]
    fn graph_edge_and_fk_traversal() {
        run_surreal_test(async {
            let (adapter, engine) = setup_engine().await;

            adapter
                .exec_raw(
                    r#"
                CREATE author:ana SET name = 'Ana', score = 10;
                CREATE author:bea SET name = 'Bea', score = 20;
                CREATE post:intro SET title = 'SurrealQL 4', author = author:ana, tags = ['db'];
                CREATE post:graph SET title = 'Graph Edges', author = author:ana, tags = ['graph'];
                RELATE author:ana->likes->post:intro SET weight = 5;
                RELATE author:ana->likes->post:graph SET weight = 1;
                RELATE author:bea->likes->post:intro SET weight = 3;
                "#,
                    Value::Null,
                )
                .await
                .expect("seed graph");

            // Outgoing edge traversal (`->likes->post`) without edge payload.
            let liked = engine
                .traverse(Traverse {
                    relationship: "edge:test_db.likes".into(),
                    identity: vec![("id".into(), json!("author:ana"))],
                    direction: "out".into(),
                    query: QuerySpec {
                        sort: vec![Sort {
                            field: "title".into(),
                            descending: false,
                        }],
                        ..Default::default()
                    },
                    ..Default::default()
                })
                .await
                .expect("traverse out");
            let liked_arr = liked.as_array().expect("liked array");
            assert_eq!(liked_arr.len(), 2);
            assert_eq!(liked_arr[0]["id"], json!("post:graph"));
            assert_eq!(liked_arr[1]["id"], json!("post:intro"));

            // Incoming edge traversal (`<-likes<-author`) with edge filter.
            let fans = engine
                .traverse(Traverse {
                    relationship: "edge:test_db.likes".into(),
                    identity: vec![("id".into(), json!("post:intro"))],
                    direction: "in".into(),
                    edge_filters: vec![Filter {
                        field: "weight".into(),
                        operator: "gte".into(),
                        value: json!(4),
                    }],
                    ..Default::default()
                })
                .await
                .expect("traverse in with edge filter");
            let fans_arr = fans.as_array().expect("fans array");
            assert_eq!(fans_arr.len(), 1);
            assert_eq!(fans_arr[0]["id"], json!("author:ana"));

            // Outgoing edge traversal with `with_edge: true`.
            let with_edges = engine
                .traverse(Traverse {
                    relationship: "edge:test_db.likes".into(),
                    identity: vec![("id".into(), json!("author:ana"))],
                    direction: "out".into(),
                    edge_filters: vec![Filter {
                        field: "weight".into(),
                        operator: "gt".into(),
                        value: json!(2),
                    }],
                    with_edge: true,
                    ..Default::default()
                })
                .await
                .expect("traverse with_edge");
            let pairs = with_edges.as_array().expect("pairs array");
            assert_eq!(pairs.len(), 1);
            assert_eq!(pairs[0]["record"]["id"], json!("post:intro"));
            assert_eq!(pairs[0]["edge"]["weight"], json!(5));
            assert!(pairs[0]["ref"].is_object());

            // Foreign-key traversal (`post.author -> author` and inverse `author <- post.author`).
            let post_author = engine
                .traverse(Traverse {
                    relationship: "fk:test_db.post.author".into(),
                    identity: vec![("id".into(), json!("post:intro"))],
                    direction: "out".into(),
                    ..Default::default()
                })
                .await
                .expect("fk traverse out");
            assert_eq!(post_author.as_array().unwrap().len(), 1);
            assert_eq!(post_author[0]["id"], json!("author:ana"));

            let author_posts = engine
                .traverse(Traverse {
                    relationship: "fk:test_db.post.author".into(),
                    identity: vec![("id".into(), json!("author:ana"))],
                    direction: "in".into(),
                    ..Default::default()
                })
                .await
                .expect("fk traverse in");
            assert_eq!(author_posts.as_array().unwrap().len(), 2);
        });
    }

    #[test]
    fn exec_raw_and_ping_work() {
        run_surreal_test(async {
            let (adapter, engine) = setup_engine().await;
            assert!(engine.ping().await);
            assert!(adapter.ping().await);
            assert!(engine.adapter::<SurrealAdapter>().is_some());

            let greeting = engine
                .exec_raw("RETURN $msg;", json!({ "msg": "hello surreal 4" }))
                .await
                .expect("exec_raw with params");
            assert_eq!(greeting, json!("hello surreal 4"));
        });
    }
}
