//! Whole-driver tests on an in-memory SurrealDB.

use crate::adapter::SurrealAdapter;
use axion_db::{
    contract::{Filter, Operation, QuerySpec, ResourceId, Routine, Sort, Traverse},
    engine::{BackendAdapter, Engine, EngineError},
};
use serde_json::{Value, json};
use std::sync::Arc;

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

#[test]
fn discovers_and_invokes_functions() {
    run_surreal_test(async {
        let adapter = SurrealAdapter::connect_mem("test_ns", "test_db")
            .await
            .expect("connect_mem");
        adapter
            .exec_raw(
                r#"
                DEFINE TABLE author SCHEMAFULL;
                DEFINE FIELD name ON author TYPE string;
                CREATE author:ana SET name = 'Ana';
                DEFINE FUNCTION fn::greet($name: string, $times: option<int>, $suffix: option<string>) -> string {
                    RETURN string::repeat('hi ' + $name, $times ?? 1) + ($suffix ?? '');
                } COMMENT 'Say hi';
                DEFINE FUNCTION fn::stats::authors() -> int { RETURN count(SELECT * FROM author) };
                DEFINE FUNCTION fn::name_of($who: record<author>) -> string { RETURN $who.name };
                DEFINE FUNCTION fn::touch() { RETURN NONE };
                "#,
                Value::Null,
            )
            .await
            .expect("apply schema");
        let engine = Engine::discover(Arc::new(adapter), vec![], "surreal")
            .await
            .expect("discover");
        let graph = engine.graph();
        assert!(graph.capabilities.operations.iter().any(|o| o == "invoke"));
        let routine = |name: &str| {
            graph
                .routines
                .iter()
                .find(|r| r.name == name)
                .unwrap_or_else(|| panic!("routine {name}"))
                .clone()
        };
        let greet = routine("greet");
        assert_eq!(greet.schema, "test_db");
        assert_eq!(greet.description.as_deref(), Some("Say hi"));

        let call = |r: Routine, args: Value| {
            let engine = engine.clone();
            async move { engine.invoke(&r, args).await }
        };
        assert_eq!(
            call(greet.clone(), json!({"name": "bo"})).await.unwrap(),
            json!("hi bo")
        );
        assert_eq!(
            call(greet.clone(), json!({"name": "bo", "times": 2}))
                .await
                .unwrap(),
            json!("hi bohi bo")
        );
        // A gap in the optional arguments is passed as NONE.
        assert_eq!(
            call(greet.clone(), json!({"name": "bo", "suffix": "!"}))
                .await
                .unwrap(),
            json!("hi bo!")
        );
        assert!(matches!(
            call(greet.clone(), json!({})).await,
            Err(EngineError::Invalid(_))
        ));
        assert!(matches!(
            call(greet, json!({"name": "bo", "nope": 1})).await,
            Err(EngineError::Invalid(_))
        ));
        assert_eq!(
            call(routine("stats::authors"), json!({})).await.unwrap(),
            json!(1)
        );
        assert_eq!(
            call(routine("name_of"), json!({"who": "author:ana"}))
                .await
                .unwrap(),
            json!("Ana")
        );
        assert_eq!(
            call(routine("touch"), json!({})).await.unwrap(),
            Value::Null
        );
    });
}
