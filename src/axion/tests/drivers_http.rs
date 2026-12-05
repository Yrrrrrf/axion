//! End-to-end HTTP integration tests for SQLite, Turso, and SurrealQL drivers through `GeneratedApi`.
#[cfg(any(feature = "sqlite", feature = "turso", feature = "surrealql-mem"))]
use axion::prelude::*;
#[cfg(any(feature = "sqlite", feature = "turso", feature = "surrealql-mem"))]
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
#[cfg(any(feature = "sqlite", feature = "turso", feature = "surrealql-mem"))]
use serde_json::Value;
#[cfg(any(feature = "turso", feature = "surrealql-mem"))]
use serde_json::json;
#[cfg(any(feature = "sqlite", feature = "turso", feature = "surrealql-mem"))]
use tower::ServiceExt;

#[cfg(any(feature = "sqlite", feature = "turso", feature = "surrealql-mem"))]
async fn send(app: &Router, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    let body = if let Some(payload) = body {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        Body::from(serde_json::to_vec(&payload).expect("serialize request body"))
    } else {
        Body::empty()
    };
    let response = app
        .clone()
        .oneshot(builder.body(body).expect("build request"))
        .await
        .expect("oneshot request");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("read response body");
    let parsed = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("parse response json")
    };
    (status, parsed)
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_openapi_native_sql_and_modular_docs_work() {
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    sqlx::query("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")
        .execute(&pool)
        .await
        .unwrap();

    let engine = Engine::sqlite(pool, vec![]).await.unwrap();
    assert!(engine.sqlite_pool().is_some());

    let affected = engine
        .exec_raw_sql("INSERT INTO items (id, name) VALUES (1, 'alpha')")
        .await
        .unwrap();
    assert_eq!(affected, 1);

    let count: i64 = engine
        .sqlite_transaction(|tx| {
            Box::pin(async move {
                sqlx::query("INSERT INTO items (id, name) VALUES (2, 'beta')")
                    .execute(&mut **tx)
                    .await
                    .map_err(EngineError::backend)?;
                let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM items")
                    .fetch_one(&mut **tx)
                    .await
                    .map_err(EngineError::backend)?;
                Ok(n)
            })
        })
        .await
        .unwrap();
    assert_eq!(count, 2);

    // OpenAPI metadata populated from Cargo.toml
    let api = GeneratedApi::new(engine.clone()).unwrap();
    let app = api.router();
    let (status, openapi) = send(&app, Method::GET, "/openapi.json", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(openapi["info"]["title"], "Axion");
    assert_eq!(openapi["info"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(openapi["info"]["contact"]["name"], "Yrrrrrf");
    assert_eq!(openapi["info"]["license"]["name"], "MIT");

    // Modular docs & route-group toggles
    let minimal = GeneratedApi::with_options(
        engine.clone(),
        GeneratedOptions::new()
            .without_docs()
            .with_metadata(false)
            .with_health(false)
            .with_query_routes(false)
            .read_only()
            .with_cors(true),
    )
    .unwrap()
    .router();
    for path in [
        "/scalar",
        "/docs",
        "/redoc",
        "/openapi.json",
        "/dt/schemas",
        "/health/ping",
    ] {
        let (code, _) = send(&minimal, Method::GET, path, None).await;
        assert_eq!(code, StatusCode::NOT_FOUND, "expected 404 for {path}");
    }

    let scalar_only = GeneratedApi::with_options(engine, GeneratedOptions::new().scalar_only())
        .unwrap()
        .router();
    let scalar_resp = scalar_only
        .clone()
        .oneshot(
            Request::builder()
                .uri("/scalar")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(scalar_resp.status(), StatusCode::OK);
    assert_eq!(
        send(&scalar_only, Method::GET, "/docs", None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(&scalar_only, Method::GET, "/redoc", None).await.0,
        StatusCode::NOT_FOUND
    );
}

#[cfg(feature = "turso")]
#[tokio::test]
async fn turso_generated_api_end_to_end() {
    let db = ::turso::Builder::new_local(":memory:")
        .build()
        .await
        .expect("open turso memory db");
    let conn = db.connect().expect("connect");
    conn.execute_batch(
        "CREATE TABLE authors (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL,
            email TEXT UNIQUE NOT NULL
        ) STRICT;
        CREATE TABLE posts (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            author_id INTEGER NOT NULL REFERENCES authors(id) ON DELETE CASCADE,
            title TEXT NOT NULL
        );",
    )
    .await
    .expect("create schema");

    let engine = Engine::turso(db, vec![]).await.expect("discover turso");
    assert!(engine.turso_db().is_some());
    let rel_id = engine.graph().relationships[0].id.clone();
    let api = GeneratedApi::new(engine.clone()).expect("build api");
    let app = api.router();

    // Metadata & OpenAPI
    let (status, graph) = send(&app, Method::GET, "/dt/graph", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(graph["namespaces"], json!(["main"]));

    let (status, openapi) = send(&app, Method::GET, "/openapi.json", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(openapi["paths"]["/main/authors"].is_object());
    assert!(openapi["paths"]["/main/authors/$query"].is_object());
    assert!(openapi["paths"]["/main/authors/$prism/query"].is_null());

    // Create author
    let (status, alice) = send(
        &app,
        Method::POST,
        "/main/authors",
        Some(json!({ "name": "Alice", "email": "alice@example.com" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let alice_id = alice["id"].as_i64().expect("alice id");

    // Duplicate email -> 409 Conflict
    let (status, _) = send(
        &app,
        Method::POST,
        "/main/authors",
        Some(json!({ "name": "Alice 2", "email": "alice@example.com" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Create post
    let (status, _) = send(
        &app,
        Method::POST,
        "/main/posts",
        Some(json!({ "author_id": alice_id, "title": "Hello Turso" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // Collection GET + item GET
    let (status, rows) = send(&app, Method::GET, "/main/authors", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(rows.as_array().unwrap().len(), 1);

    let (status, item) = send(
        &app,
        Method::GET,
        &format!("/main/authors/{alice_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item["name"], "Alice");

    // Record lookup + mutation + structured query with expansion
    let author_res_id = engine.graph().resources[0].resource_id("default");
    let author_ref = engine
        .reference(author_res_id, vec![("id".into(), json!(alice_id))])
        .expect("author ref");
    let (status, looked_up) = send(
        &app,
        Method::POST,
        "/main/authors/$lookup",
        Some(serde_json::to_value(&author_ref).unwrap()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(looked_up["id"], json!(alice_id));

    // The paths of earlier versions still answer, marked deprecated, and stay out of OpenAPI.
    let legacy = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/main/authors/$prism/lookup")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&author_ref).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(legacy.status(), StatusCode::OK);
    assert_eq!(legacy.headers()["deprecation"], "true");
    let current = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/main/authors/$lookup")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_vec(&author_ref).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(current.headers().get("deprecation").is_none());

    // A reference to a missing record answers 404 on every record route, as the route tree says.
    let missing = engine
        .reference(
            engine.graph().resources[0].resource_id("default"),
            vec![("id".into(), json!(999_999))],
        )
        .expect("missing ref");
    let missing = serde_json::to_value(&missing).unwrap();
    for (method, path, body) in [
        (Method::POST, "/main/authors/$lookup", missing.clone()),
        (
            Method::PATCH,
            "/main/authors/$record",
            json!({"ref": missing, "values": {"name": "x"}}),
        ),
        (Method::DELETE, "/main/authors/$record", missing.clone()),
    ] {
        let (status, _) = send(&app, method.clone(), path, Some(body)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
    }

    let (status, mutated) = send(
        &app,
        Method::PATCH,
        "/main/authors/$record",
        Some(json!({
            "ref": author_ref,
            "values": { "name": "Alice Updated" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(mutated["name"], "Alice Updated");

    let (status, queried) = send(
        &app,
        Method::POST,
        "/main/authors/$query",
        Some(json!({
            "expand": [{
                "alias": "posts",
                "relationship": rel_id,
                "direction": "in",
                "query": {}
            }]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(queried[0]["posts"][0]["title"], "Hello Turso");

    // Delete
    let (status, _) = send(
        &app,
        Method::DELETE,
        &format!("/main/authors/{alice_id}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[cfg(feature = "surrealql-mem")]
#[test]
fn surreal_generated_api_end_to_end() {
    std::thread::Builder::new()
        .name("surreal-http-test".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build tokio runtime");
            rt.block_on(async {
                let db = ::surrealdb::engine::any::connect("mem://")
                    .await
                    .expect("connect mem");
                db.use_ns("test_ns")
                    .use_db("app_db")
                    .await
                    .expect("use ns/db");
                db.query(
                    r#"
                    DEFINE TABLE author SCHEMAFULL;
                    DEFINE FIELD name ON author TYPE string;
                    DEFINE FIELD bio ON author TYPE option<string>;

                    DEFINE TABLE post SCHEMAFULL;
                    DEFINE FIELD title ON post TYPE string;
                    DEFINE FIELD author ON post TYPE record<author>;

                    DEFINE TABLE likes SCHEMAFULL TYPE RELATION IN author OUT post ENFORCED;
                    DEFINE FIELD weight ON likes TYPE int DEFAULT 1;

                    DEFINE FUNCTION fn::greet($name: string, $times: option<int>) -> string {
                        RETURN string::repeat('hi ' + $name, $times ?? 1);
                    };
                    DEFINE FUNCTION fn::stats::authors() -> int { RETURN count(SELECT * FROM author) };
                    "#,
                )
                .await
                .expect("apply schema")
                .check()
                .expect("check schema");

                let engine = Engine::surreal(db, "test_ns", "app_db", vec![])
                    .await
                    .expect("discover surreal");
                assert!(engine.surreal_client().is_some());
                let api = GeneratedApi::new(engine.clone()).expect("build api");
                let app = api.router();

                // Functions are served under /{db}/fn/{name}, nested names included.
                let (status, out) = send(
                    &app,
                    Method::POST,
                    "/app_db/fn/greet",
                    Some(json!({"name": "bo", "times": 2})),
                )
                .await;
                assert_eq!((status, out), (StatusCode::OK, json!("hi bohi bo")));
                let (status, out) =
                    send(&app, Method::POST, "/app_db/fn/stats::authors", Some(json!({}))).await;
                assert_eq!((status, out), (StatusCode::OK, json!(0)));
                // The generated client percent-encodes the name.
                let (status, _) = send(
                    &app,
                    Method::POST,
                    "/app_db/fn/stats%3A%3Aauthors",
                    Some(json!({})),
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                let (status, _) =
                    send(&app, Method::POST, "/app_db/fn/greet", Some(json!({}))).await;
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
                let (_, openapi) = send(&app, Method::GET, "/openapi.json", None).await;
                assert!(openapi["paths"].get("/app_db/fn/greet").is_some());

                // Metadata & OpenAPI
                let (status, graph) = send(&app, Method::GET, "/dt/graph", None).await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(graph["namespaces"], json!(["app_db"]));
                assert_eq!(graph["capabilities"]["unset_fields"], json!(true));

                let (status, openapi) = send(&app, Method::GET, "/openapi.json", None).await;
                assert_eq!(status, StatusCode::OK);
                assert!(openapi["paths"]["/app_db/author"].is_object());
                assert!(openapi["paths"]["/app_db/author/$lookup"].is_object());
                assert!(openapi["paths"]["/app_db/author/$record"].is_object());
                assert!(openapi["paths"]["/app_db/author/$query"].is_object());

                // POST /app_db/author
                let (status, ana) = send(
                    &app,
                    Method::POST,
                    "/app_db/author",
                    Some(json!({ "id": "author:ana", "name": "Ana", "bio": "Graph hacker" })),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED);
                assert_eq!(ana["id"], "author:ana");
                assert_eq!(ana["bio"], "Graph hacker");

                // POST /app_db/post + edge
                let (status, post) = send(
                    &app,
                    Method::POST,
                    "/app_db/post",
                    Some(json!({ "id": "post:p1", "title": "Surreal 4", "author": "author:ana" })),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED);
                assert_eq!(post["id"], "post:p1");

                let (status, _) = send(
                    &app,
                    Method::POST,
                    "/app_db/likes",
                    Some(json!({ "in": "author:ana", "out": "post:p1", "weight": 5 })),
                )
                .await;
                assert_eq!(status, StatusCode::CREATED);

                // GET /app_db/author & GET /app_db/author/author:ana
                let (status, list) = send(&app, Method::GET, "/app_db/author", None).await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(list.as_array().unwrap().len(), 1);

                let (status, one) =
                    send(&app, Method::GET, "/app_db/author/author:ana", None).await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(one["name"], "Ana");

                // POST /app_db/author/$lookup
                let author_id = axion::contract::ResourceId {
                    source: "default".into(),
                    namespace: "app_db".into(),
                    name: "author".into(),
                    kind: "table".into(),
                };
                let author_ref = engine
                    .reference(author_id, vec![("id".into(), json!("author:ana"))])
                    .expect("author ref");

                let (status, looked_up) = send(
                    &app,
                    Method::POST,
                    "/app_db/author/$lookup",
                    Some(serde_json::to_value(&author_ref).unwrap()),
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(looked_up["id"], "author:ana");

                // PATCH /app_db/author/$record with `unset: ["bio"]`
                let (status, patched) = send(
                    &app,
                    Method::PATCH,
                    "/app_db/author/$record",
                    Some(json!({
                        "ref": author_ref,
                        "values": { "name": "Ana M." },
                        "unset": ["bio"]
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(patched["name"], "Ana M.");
                assert!(patched.get("bio").is_none());

                // POST /app_db/author/$query with graph edge expansion + with_edge
                let (status, queried) = send(
                    &app,
                    Method::POST,
                    "/app_db/author/$query",
                    Some(json!({
                        "expand": [{
                            "alias": "liked_posts",
                            "relationship": "edge:app_db.likes",
                            "direction": "out",
                            "with_edge": true,
                            "query": {}
                        }]
                    })),
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(queried[0]["liked_posts"][0]["record"]["id"], "post:p1");
                assert_eq!(queried[0]["liked_posts"][0]["edge"]["weight"], 5);

                // DELETE /app_db/author/author:ana
                let (status, _) =
                    send(&app, Method::DELETE, "/app_db/author/author:ana", None).await;
                assert_eq!(status, StatusCode::NO_CONTENT);
            });
        })
        .expect("spawn surreal http test thread")
        .join()
        .expect("surreal http test panicked");
}

#[cfg(all(feature = "sqlite", feature = "compression", feature = "metrics"))]
#[tokio::test]
async fn sqlite_etags_cursors_metrics_compression_and_studio() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query("CREATE TABLE items (id INTEGER NOT NULL PRIMARY KEY, name TEXT NOT NULL)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100) \
         INSERT INTO items SELECT i, 'item ' || i FROM n",
    )
    .execute(&pool)
    .await
    .unwrap();
    let engine = Engine::sqlite(pool, vec![]).await.unwrap();
    let options = GeneratedOptions::default()
        .with_etag(true)
        .with_metrics(true)
        .with_compression(true);
    let app = GeneratedApi::with_options(engine, options)
        .unwrap()
        .router();
    let call = |method: Method, uri: &str, headers: &[(header::HeaderName, &str)], body: &str| {
        let mut request = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            request = request.header(name, *value);
        }
        let request = request.body(Body::from(body.to_owned())).unwrap();
        app.clone().oneshot(request)
    };
    let json_type = (header::CONTENT_TYPE, "application/json");

    let first = call(Method::GET, "/main/items/1", &[], "").await.unwrap();
    let tag = first.headers()[header::ETAG].to_str().unwrap().to_owned();
    let cached = call(
        Method::GET,
        "/main/items/1",
        &[(header::IF_NONE_MATCH, &tag)],
        "",
    )
    .await
    .unwrap();
    assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);

    let guarded = [json_type, (header::IF_MATCH, tag.as_str())];
    let change = r#"{"name":"changed"}"#;
    let written = call(Method::PATCH, "/main/items/1", &guarded, change)
        .await
        .unwrap();
    assert_eq!(written.status(), StatusCode::OK);
    assert_ne!(written.headers()[header::ETAG], tag.as_str());
    let stale = call(Method::PATCH, "/main/items/1", &guarded, change)
        .await
        .unwrap();
    assert_eq!(stale.status(), StatusCode::PRECONDITION_FAILED);

    let page = call(Method::GET, "/main/items?limit=60&cursor=", &[], "")
        .await
        .unwrap();
    let cursor = page.headers()["x-next-cursor"].to_str().unwrap().to_owned();
    let rest = call(
        Method::GET,
        &format!("/main/items?limit=60&cursor={cursor}"),
        &[],
        "",
    )
    .await
    .unwrap();
    assert!(!rest.headers().contains_key("x-next-cursor"));
    let rest = to_bytes(rest.into_body(), 1024 * 1024).await.unwrap();
    let rest: Value = serde_json::from_slice(&rest).unwrap();
    assert_eq!(rest.as_array().unwrap().len(), 40);
    assert_eq!(rest[0]["id"], 61);

    let large = call(
        Method::GET,
        "/main/items?limit=100",
        &[(header::ACCEPT_ENCODING, "gzip")],
        "",
    )
    .await
    .unwrap();
    assert_eq!(large.headers()[header::CONTENT_ENCODING], "gzip");

    let metrics = call(Method::GET, "/metrics", &[], "").await.unwrap();
    let metrics = to_bytes(metrics.into_body(), 1024 * 1024).await.unwrap();
    let metrics = String::from_utf8(metrics.to_vec()).unwrap();
    assert!(metrics.contains(r#"route="/main/items/{id}",status="4xx"} 1"#));
    assert!(metrics.contains(r#"axion_pool_connections{state="idle"}"#));

    let studio = call(Method::GET, "/studio", &[], "").await.unwrap();
    assert_eq!(studio.status(), StatusCode::OK);
}

#[cfg(all(feature = "sqlite", feature = "display"))]
#[tokio::test]
async fn route_report_follows_the_mounted_routes() {
    use axion::api::{GeneratedApi, GeneratedOptions};

    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    for n in 0..11 {
        let table = format!("CREATE TABLE t{n:02} (id INTEGER PRIMARY KEY, name TEXT)");
        sqlx::query(&table).execute(&pool).await.unwrap();
    }
    let engine = Engine::sqlite(pool, vec![]).await.unwrap();
    let report = |options: GeneratedOptions| {
        let api = GeneratedApi::with_options(engine.clone(), options).unwrap();
        let mut out = Vec::new();
        api.write_routes(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    };

    // Past ten resources each gets one line.
    let compact = report(GeneratedOptions::default());
    assert!(compact.contains("set full_report"), "{compact}");
    assert!(!compact.contains("/main/t00"), "{compact}");

    let all = GeneratedOptions {
        full_report: true,
        ..GeneratedOptions::default()
    };
    let full = report(all.clone());
    assert!(full.contains("/main/t00/{id}"), "{full}");
    assert!(full.contains("201 row"), "{full}");

    // What is not mounted is not shown.
    let read_only = report(all.read_only());
    assert!(read_only.contains("/main/t00/{id}"), "{read_only}");
    assert!(!read_only.contains("201 row"), "{read_only}");
    assert!(!read_only.contains("204"), "{read_only}");
}

/// CORS answers listed origins only, and an origin that could never match is refused up front.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn cors_origins_allow_only_the_listed_origins() {
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    sqlx::query("CREATE TABLE items (id INTEGER PRIMARY KEY)")
        .execute(&pool)
        .await
        .unwrap();
    let engine = Engine::sqlite(pool, vec![]).await.unwrap();
    let allow_origin = |app: Router, origin: &'static str| async move {
        let request = Request::builder()
            .method(Method::OPTIONS)
            .uri("/main/items/")
            .header(header::ORIGIN, origin)
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .body(Body::empty())
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .map(|v| v.to_str().unwrap().to_owned())
    };

    let listed = GeneratedOptions::new().cors_origins(["https://app.example.com"]);
    let app = GeneratedApi::with_options(engine.clone(), listed)
        .unwrap()
        .router();
    assert_eq!(
        allow_origin(app.clone(), "https://app.example.com")
            .await
            .as_deref(),
        Some("https://app.example.com")
    );
    assert_eq!(allow_origin(app, "https://evil.example.com").await, None);

    let any = GeneratedOptions::new().with_cors(true);
    let app = GeneratedApi::with_options(engine.clone(), any)
        .unwrap()
        .router();
    assert_eq!(
        allow_origin(app, "https://evil.example.com")
            .await
            .as_deref(),
        Some("*")
    );

    for bad in ["https://app.example.com/", "app.example.com", "https://"] {
        let options = GeneratedOptions::new().cors_origins([bad]);
        assert!(
            GeneratedApi::with_options(engine.clone(), options).is_err(),
            "{bad} should be refused"
        );
    }

    // The config file form turns CORS on by listing origins.
    let settings: axion::api::ServerSettings =
        serde_json::from_value(serde_json::json!({"cors_origins": ["http://localhost:5173"]}))
            .unwrap();
    let options = settings.apply(GeneratedOptions::new());
    assert!(options.enable_cors);
    assert_eq!(options.cors_origins, ["http://localhost:5173"]);
}

/// Readiness reuses its last check for `ready_cache_ms`; `0` checks the database every time.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn readiness_reuses_a_recent_database_check() {
    let ready_status = |cache_ms: u64| async move {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        let engine = Engine::sqlite(pool.clone(), vec![]).await.unwrap();
        let mut options = GeneratedOptions::new();
        options.ready_cache_ms = cache_ms;
        let app = GeneratedApi::with_options(engine, options)
            .unwrap()
            .router();
        let first = send(&app, Method::GET, "/health/ready", None).await.0;
        pool.close().await;
        let after_close = send(&app, Method::GET, "/health/ready", None).await.0;
        (first, after_close)
    };
    assert_eq!(
        ready_status(60_000).await,
        (StatusCode::OK, StatusCode::OK),
        "a fresh check is reused"
    );
    assert_eq!(
        ready_status(0).await,
        (StatusCode::OK, StatusCode::SERVICE_UNAVAILABLE),
        "without a cache every probe asks the database"
    );
}

#[tokio::test]
async fn error_envelope_carries_canonical_code_and_detail() {
    use serde_json::json;
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    sqlx::query("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")
        .execute(&pool)
        .await
        .unwrap();
    let engine = Engine::sqlite(pool, vec![]).await.unwrap();
    let app = GeneratedApi::new(engine).unwrap().router();

    let (status, body) = send(&app, Method::GET, "/main/items/999", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "not_found");
    assert_eq!(body["detail"], "Record not found");

    let (status, body) = send(&app, Method::POST, "/main/items", Some(json!({}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "invalid_argument");
    assert!(body["detail"].is_array() || body["detail"].is_string());

    let (status, body) = send(&app, Method::DELETE, "/main/items", None).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(body["code"], "method_not_allowed");
    assert_eq!(body["detail"], "Method Not Allowed");

    let (status, spec) = send(&app, Method::GET, "/openapi.json", None).await;
    assert_eq!(status, StatusCode::OK);
    let http_err = &spec["components"]["schemas"]["HTTPError"];
    assert_eq!(http_err["required"], json!(["code", "detail"]));
    assert!(
        http_err["properties"]["code"]["enum"]
            .as_array()
            .is_some_and(|codes| codes.contains(&json!("not_found"))
                && codes.contains(&json!("invalid_argument")))
    );
}

#[cfg(feature = "surrealql-mem")]
#[tokio::test]
async fn surrealql_restricted_routines_are_excluded_by_default() {
    use serde_json::json;
    let db = surrealdb::engine::any::connect("mem://").await.unwrap();
    db.use_ns("test").use_db("app").await.unwrap();
    db.query(
        "DEFINE FUNCTION fn::public_ping() -> string { RETURN 'pong' } PERMISSIONS FULL;
         DEFINE FUNCTION fn::internal_only() -> string { RETURN 'secret' } PERMISSIONS NONE;",
    )
    .await
    .unwrap()
    .check()
    .unwrap();

    let engine = Engine::surreal(db, "test", "app", vec![]).await.unwrap();
    let restricted = engine
        .graph()
        .routines
        .iter()
        .find(|r| r.name == "internal_only")
        .expect("discovered in graph");
    assert_eq!(restricted.permissions.as_deref(), Some("none"));
    assert!(restricted.is_restricted());

    let default_app = GeneratedApi::new(engine.clone()).unwrap().router();
    let (status, body) = send(&default_app, Method::POST, "/app/fn/public_ping", Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!("pong"));

    let (status, body) = send(&default_app, Method::POST, "/app/fn/internal_only", Some(json!({}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "not_found");

    let opted_in = GeneratedApi::with_options(
        engine,
        GeneratedOptions::new().with_restricted_routines(true),
    )
    .unwrap()
    .router();
    let (status, body) = send(&opted_in, Method::POST, "/app/fn/internal_only", Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!("secret"));
}
