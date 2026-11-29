//! Exercise generation publication through one router while a request is in flight.
use std::{sync::Arc, time::Duration};

use axion::{
    api::{Authorizer, GeneratedApi, GeneratedOptions},
    engine::Engine,
    prelude::SqliteEngineExt,
};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
};
use serde_json::Value;
use sqlx::sqlite::SqlitePoolOptions;
use tokio::sync::Notify;
use tower::ServiceExt;

async fn get(app: Router, uri: &'static str) -> (StatusCode, Value) {
    let response = app
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, 1_000_000).await.unwrap();
    (parts.status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn refresh_publishes_graph_and_routes_together_and_preserves_failed_generation() {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query("CREATE TABLE original(id INTEGER PRIMARY KEY)")
        .execute(&pool)
        .await
        .unwrap();

    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let pause_auth: Authorizer = Arc::new({
        let entered = entered.clone();
        let release = release.clone();
        move |request| {
            let entered = entered.clone();
            let release = release.clone();
            Box::pin(async move {
                if request.uri.query() == Some("pause=1") {
                    entered.notify_one();
                    release.notified().await;
                }
                Ok(())
            })
        }
    });
    let engine = Engine::sqlite(pool.clone(), vec!["main".into()])
        .await
        .unwrap();
    let api = GeneratedApi::with_options(
        engine,
        GeneratedOptions {
            authorize: Some(pause_auth),
            reserved_routes: vec![(Method::GET, "/main/reserved".into())],
            ..Default::default()
        },
    )
    .unwrap();
    let old_rev = api.engine().graph().revision();
    let router = api.router();
    let in_flight = tokio::spawn(get(router.clone(), "/dt/graph?pause=1"));
    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .unwrap();

    sqlx::query("CREATE TABLE later(id INTEGER PRIMARY KEY)")
        .execute(&pool)
        .await
        .unwrap();
    let new_rev = tokio::time::timeout(Duration::from_secs(3), api.refresh())
        .await
        .unwrap()
        .unwrap();
    assert_ne!(new_rev, old_rev);
    let (_, graph) = get(router.clone(), "/dt/graph").await;
    assert_eq!(graph["revision"], new_rev);
    assert_eq!(get(router.clone(), "/main/later").await.0, StatusCode::OK);
    let (_, spec) = get(router.clone(), "/openapi.json").await;
    assert!(spec["paths"]["/main/later"].get("get").is_some());

    release.notify_one();
    let (_, graph) = tokio::time::timeout(Duration::from_secs(3), in_flight)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(graph["revision"], old_rev);
    assert!(
        graph["resources"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["name"] != "later")
    );

    sqlx::query("CREATE TABLE reserved(id INTEGER PRIMARY KEY)")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        api.refresh().await.is_err(),
        "generated route must not collide with the host"
    );
    assert_eq!(api.engine().graph().revision(), new_rev);
    assert_eq!(
        get(router.clone(), "/main/reserved").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(get(router, "/main/later").await.0, StatusCode::OK);
}
