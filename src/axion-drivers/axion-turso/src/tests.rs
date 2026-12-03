//! Whole-driver tests on an in-memory database.

use crate::{adapter::TursoAdapter, error::map_error};
use axion_db::{
    contract::{Filter, Operation, QuerySpec, ResourceId, Sort, Traverse},
    engine::{BackendAdapter, BackendResult, Engine, EngineError, ExecutionContext},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE};
use serde_json::{Value, json};
use std::sync::Arc;
use turso::{Builder, Database};

async fn setup_test_db() -> Database {
    let db = Builder::new_local(":memory:")
        .build()
        .await
        .expect("open in-memory turso db");
    let conn = db.connect().expect("connect");
    conn.execute_batch(
        "CREATE TABLE authors (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            email TEXT UNIQUE NOT NULL,
            active INTEGER NOT NULL DEFAULT 1
        ) STRICT;
        CREATE TABLE articles (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            author_id INTEGER NOT NULL REFERENCES authors(id) ON DELETE CASCADE,
            title TEXT NOT NULL,
            score REAL NOT NULL DEFAULT 0.0,
            embedding F32_BLOB(3)
        );
        CREATE VIEW active_authors AS
            SELECT id, name, email FROM authors WHERE active = 1;",
    )
    .await
    .expect("create schema");
    db
}

fn resource_id(name: &str, kind: &str) -> ResourceId {
    ResourceId {
        source: "default".into(),
        namespace: "main".into(),
        name: name.into(),
        kind: kind.into(),
    }
}

#[tokio::test]
async fn discover_tables_views_pks_fks_strict_and_vector_columns() {
    let db = setup_test_db().await;
    let adapter = Arc::new(TursoAdapter::new(db));
    let engine = Engine::discover(adapter, vec![], "default")
        .await
        .expect("discover");

    let graph = engine.graph();
    assert_eq!(graph.namespaces, vec!["main".to_string()]);

    let authors = graph
        .resource(&resource_id("authors", "table"))
        .expect("authors table");
    assert!(!authors.is_view);
    assert_eq!(authors.primary_key_columns, vec!["id".to_string()]);
    assert_eq!(
        authors.column("name").expect("name").logical_type.kind,
        "string"
    );
    assert!(!authors.column("name").expect("name").is_nullable);

    let articles = graph
        .resource(&resource_id("articles", "table"))
        .expect("articles table");
    assert_eq!(articles.primary_key_columns, vec!["id".to_string()]);
    let emb = articles.column("embedding").expect("embedding col");
    assert_eq!(emb.sql_type, "F32_BLOB(3)");
    assert_eq!(emb.logical_type.kind, "binary");
    let fk_ref = articles
        .column("author_id")
        .expect("author_id")
        .foreign_key
        .as_ref()
        .expect("fk reference");
    assert_eq!(fk_ref.table, "authors");
    assert_eq!(fk_ref.column, "id");

    let view = graph
        .resource(&resource_id("active_authors", "view"))
        .expect("active_authors view");
    assert!(view.is_view);
    assert_eq!(view.supported_operations, vec!["read".to_string()]);

    assert_eq!(graph.relationships.len(), 1);
    let rel = &graph.relationships[0];
    assert_eq!(rel.kind, "foreign_key");
    assert_eq!(rel.source.name, "articles");
    assert_eq!(rel.target.name, "authors");
    assert_eq!(rel.source_fields, vec!["author_id".to_string()]);
    assert_eq!(rel.target_fields, vec!["id".to_string()]);
    assert_eq!(rel.on_delete.as_deref(), Some("CASCADE"));
}

#[tokio::test]
async fn full_crud_filters_sort_pagination_and_conflict() {
    let db = setup_test_db().await;
    let engine = Engine::discover(Arc::new(TursoAdapter(db)), vec![], "default")
        .await
        .expect("discover");

    let authors_id = resource_id("authors", "table");

    // Create records
    let alice = engine
        .execute(Operation {
            kind: "create".into(),
            resource: authors_id.clone(),
            values: vec![
                ("name".into(), json!("Alice")),
                ("email".into(), json!("alice@example.com")),
            ],
            ..Default::default()
        })
        .await
        .expect("create alice");
    assert_eq!(alice["name"], "Alice");
    assert_eq!(alice["active"], 1);
    let alice_id = alice["id"].as_i64().expect("alice id");

    let bob = engine
        .execute(Operation {
            kind: "create".into(),
            resource: authors_id.clone(),
            values: vec![
                ("name".into(), json!("Bob")),
                ("email".into(), json!("bob@example.com")),
                ("active".into(), json!(0)),
            ],
            ..Default::default()
        })
        .await
        .expect("create bob");
    let bob_id = bob["id"].as_i64().expect("bob id");

    let carol = engine
        .execute(Operation {
            kind: "create".into(),
            resource: authors_id.clone(),
            values: vec![
                ("name".into(), json!("Carol")),
                ("email".into(), json!("carol@example.com")),
            ],
            ..Default::default()
        })
        .await
        .expect("create carol");
    assert_eq!(carol["name"], "Carol");

    // Unique constraint violation -> EngineError::Conflict
    let dup_err = engine
        .execute(Operation {
            kind: "create".into(),
            resource: authors_id.clone(),
            values: vec![
                ("name".into(), json!("Alice Clone")),
                ("email".into(), json!("alice@example.com")),
            ],
            ..Default::default()
        })
        .await
        .expect_err("duplicate email must fail");
    assert!(
        matches!(dup_err, EngineError::Conflict),
        "expected Conflict, got {dup_err:?}"
    );

    // Read with ilike filter, sort DESC, limit & offset
    let rows = engine
        .read(
            authors_id.clone(),
            QuerySpec {
                filters: vec![Filter {
                    field: "email".into(),
                    operator: "ilike".into(),
                    value: json!("%@EXAMPLE.COM"),
                }],
                sort: vec![Sort {
                    field: "name".into(),
                    descending: true,
                }],
                limit: 2,
                offset: 1,
                ..Default::default()
            },
        )
        .await
        .expect("filtered read");
    let arr = rows.as_array().expect("rows array");
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["name"], "Bob");
    assert_eq!(arr[1]["name"], "Alice");

    // Read with `in` and `eq` filters
    let active_named = engine
        .read(
            authors_id.clone(),
            QuerySpec {
                filters: vec![
                    Filter {
                        field: "name".into(),
                        operator: "in".into(),
                        value: json!(["Alice", "Bob"]),
                    },
                    Filter {
                        field: "active".into(),
                        operator: "eq".into(),
                        value: json!(1),
                    },
                ],
                ..Default::default()
            },
        )
        .await
        .expect("in + eq read");
    let arr = active_named.as_array().expect("array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["name"], "Alice");

    // Update record
    let updated = engine
        .execute(Operation {
            kind: "update".into(),
            resource: authors_id.clone(),
            identity: vec![("id".into(), json!(alice_id))],
            values: vec![("name".into(), json!("Alice Lovelace"))],
            ..Default::default()
        })
        .await
        .expect("update alice");
    assert_eq!(updated["name"], "Alice Lovelace");

    // Delete record
    let deleted = engine
        .execute(Operation {
            kind: "delete".into(),
            resource: authors_id.clone(),
            identity: vec![("id".into(), json!(bob_id))],
            ..Default::default()
        })
        .await
        .expect("delete bob");
    assert_eq!(deleted, json!(1));

    // Verify remaining count
    let remaining = engine
        .read(authors_id, QuerySpec::default())
        .await
        .expect("read remaining");
    assert_eq!(remaining.as_array().expect("array").len(), 2);
}

#[tokio::test]
async fn direct_read_exec_raw_ping_and_adapter_downcast() {
    let adapter = TursoAdapter::open_local(":memory:")
        .await
        .expect("open_local");
    assert!(adapter.ping().await);

    let raw_ddl = adapter
        .exec_raw(
            "CREATE TABLE kv (id INTEGER PRIMARY KEY, label TEXT NOT NULL) STRICT",
            Value::Null,
        )
        .await
        .expect("create table via exec_raw");
    assert_eq!(raw_ddl["rows_affected"], 0);

    let raw_insert = adapter
        .exec_raw(
            "INSERT INTO kv (id, label) VALUES (?1, ?2)",
            json!([1, "hello"]),
        )
        .await
        .expect("insert via exec_raw");
    assert_eq!(raw_insert["rows_affected"], 1);

    let engine = Engine::discover(Arc::new(adapter), vec![], "default")
        .await
        .expect("discover");
    assert!(engine.ping().await);
    assert!(engine.adapter::<TursoAdapter>().is_some());

    let kv_id = resource_id("kv", "table");
    let resource = engine.graph().resource(&kv_id).expect("kv resource");
    let direct = engine
        .adapter::<TursoAdapter>()
        .expect("turso adapter")
        .execute_direct(
            resource,
            &Operation {
                kind: "read".into(),
                resource: kv_id.clone(),
                query: QuerySpec::default(),
                ..Default::default()
            },
            &ExecutionContext::default(),
        )
        .await
        .expect("direct read should return Some")
        .expect("direct read ok");
    match direct {
        BackendResult::Rows(rows) => {
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["label"], "hello");
        }
        other => panic!("expected BackendResult::Rows, got {other:?}"),
    }

    // Non-read operations must return None from execute_direct
    let non_read = engine
        .adapter::<TursoAdapter>()
        .expect("turso adapter")
        .execute_direct(
            resource,
            &Operation {
                kind: "delete".into(),
                resource: kv_id,
                ..Default::default()
            },
            &ExecutionContext::default(),
        )
        .await;
    assert!(non_read.is_none());
}

#[tokio::test]
async fn foreign_key_traversal_through_engine() {
    let db = setup_test_db().await;
    let engine = Engine::discover(Arc::new(TursoAdapter(db)), vec![], "default")
        .await
        .expect("discover");

    let authors_id = resource_id("authors", "table");
    let articles_id = resource_id("articles", "table");

    let author = engine
        .execute(Operation {
            kind: "create".into(),
            resource: authors_id.clone(),
            values: vec![
                ("name".into(), json!("Ada")),
                ("email".into(), json!("ada@example.com")),
            ],
            ..Default::default()
        })
        .await
        .expect("create author");
    let author_id = author["id"].as_i64().expect("author id");

    let vec_bytes: Vec<u8> = [0.5_f32, -0.25_f32, 1.0_f32]
        .iter()
        .flat_map(|f| f.to_le_bytes())
        .collect();
    let vec_b64 = URL_SAFE.encode(&vec_bytes);

    let art1 = engine
        .execute(Operation {
            kind: "create".into(),
            resource: articles_id.clone(),
            values: vec![
                ("author_id".into(), json!(author_id)),
                ("title".into(), json!("Analytical Engine")),
                ("score".into(), json!(9.5)),
                ("embedding".into(), json!(vec_b64)),
            ],
            ..Default::default()
        })
        .await
        .expect("create article 1");
    let art1_id = art1["id"].as_i64().expect("art1 id");
    assert_eq!(art1["embedding"], json!(vec_b64));

    engine
        .execute(Operation {
            kind: "create".into(),
            resource: articles_id,
            values: vec![
                ("author_id".into(), json!(author_id)),
                ("title".into(), json!("Notes on Babbage")),
                ("score".into(), json!(8.0)),
            ],
            ..Default::default()
        })
        .await
        .expect("create article 2");

    let rel_id = engine.graph().relationships[0].id.clone();

    // Outbound traversal: article -> author
    let out_authors = engine
        .traverse(Traverse {
            relationship: rel_id.clone(),
            direction: "out".into(),
            identity: vec![("id".into(), json!(art1_id))],
            ..Default::default()
        })
        .await
        .expect("traverse out");
    let out_arr = out_authors.as_array().expect("out array");
    assert_eq!(out_arr.len(), 1);
    assert_eq!(out_arr[0]["name"], "Ada");

    // Inbound traversal: author -> articles (sorted by score DESC)
    let in_articles = engine
        .traverse(Traverse {
            relationship: rel_id,
            direction: "in".into(),
            identity: vec![("id".into(), json!(author_id))],
            query: QuerySpec {
                sort: vec![Sort {
                    field: "score".into(),
                    descending: true,
                }],
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .expect("traverse in");
    let in_arr = in_articles.as_array().expect("in array");
    assert_eq!(in_arr.len(), 2);
    assert_eq!(in_arr[0]["title"], "Analytical Engine");
    assert_eq!(in_arr[1]["title"], "Notes on Babbage");
}

#[tokio::test]
async fn filter_operators_rollback_and_rediscover() {
    let db = setup_test_db().await;
    let adapter = Arc::new(TursoAdapter::new(db));
    let engine = Engine::discover(adapter.clone(), vec![], "default")
        .await
        .expect("discover");

    let authors_id = resource_id("authors", "table");
    let articles_id = resource_id("articles", "table");

    let author = engine
        .execute(Operation {
            kind: "create".into(),
            resource: authors_id.clone(),
            values: vec![
                ("name".into(), json!("Grace")),
                ("email".into(), json!("grace@example.com")),
            ],
            ..Default::default()
        })
        .await
        .expect("create author");
    let author_id = author["id"].as_i64().expect("author id");

    for (title, score) in [("Alpha", 1.5), ("Beta", 5.0), ("Gamma", 9.0)] {
        engine
            .execute(Operation {
                kind: "create".into(),
                resource: articles_id.clone(),
                values: vec![
                    ("author_id".into(), json!(author_id)),
                    ("title".into(), json!(title)),
                    ("score".into(), json!(score)),
                ],
                ..Default::default()
            })
            .await
            .expect("create article");
    }

    // Test gte, lt, notin, isnull, neq, like
    let filtered = engine
        .read(
            articles_id.clone(),
            QuerySpec {
                filters: vec![
                    Filter {
                        field: "score".into(),
                        operator: "gte".into(),
                        value: json!(1.5),
                    },
                    Filter {
                        field: "score".into(),
                        operator: "lt".into(),
                        value: json!(9.0),
                    },
                    Filter {
                        field: "title".into(),
                        operator: "notin".into(),
                        value: json!(["Alpha"]),
                    },
                    Filter {
                        field: "embedding".into(),
                        operator: "isnull".into(),
                        value: json!(true),
                    },
                    Filter {
                        field: "title".into(),
                        operator: "like".into(),
                        value: json!("B%"),
                    },
                ],
                ..Default::default()
            },
        )
        .await
        .expect("filter operators");
    let arr = filtered.as_array().expect("array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["title"], "Beta");

    // Test explicit transaction rollback
    let authors_res = engine.graph().resource(&authors_id).expect("authors");
    let mut tx = adapter.begin().await.expect("begin tx");
    tx.execute(
        authors_res,
        &Operation {
            kind: "create".into(),
            resource: authors_id.clone(),
            values: vec![
                ("name".into(), json!("Rolled Back")),
                ("email".into(), json!("rb@example.com")),
            ],
            ..Default::default()
        },
    )
    .await
    .expect("insert inside tx");
    tx.rollback().await.expect("rollback");

    let after_rb = engine
        .read(authors_id, QuerySpec::default())
        .await
        .expect("read after rollback");
    assert_eq!(after_rb.as_array().expect("array").len(), 1);

    // Test fork + rediscover
    let rediscovered = engine.rediscover().await.expect("rediscover");
    let names: Vec<&str> = rediscovered
        .graph()
        .resources
        .iter()
        .map(|r| r.name.as_str())
        .collect();
    assert_eq!(
        names,
        vec!["active_authors", "articles", "authors"],
        "unexpected resources after rediscover"
    );
}

#[test]
fn error_mapping_covers_conflict_and_transient() {
    assert!(matches!(
        map_error(turso::Error::Constraint("UNIQUE constraint failed".into())),
        EngineError::Conflict
    ));
    assert!(matches!(
        map_error(turso::Error::BusySnapshot("snapshot is stale".into())),
        EngineError::Transient(_)
    ));
    assert!(matches!(
        map_error(turso::Error::Busy("database is locked".into())),
        EngineError::Transient(_)
    ));
    assert!(matches!(
        map_error(turso::Error::Error("Write-write conflict".into())),
        EngineError::Transient(_)
    ));
    assert!(matches!(
        map_error(turso::Error::Error("syntax error".into())),
        EngineError::Backend(_)
    ));
}
