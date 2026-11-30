//! Real consumer tests for `axion-macros`:
//! - `#[axion_authorizer]` (stateless + stateful)
//! - `#[axion_context]` (HTTP -> `ExecutionContext` propagation to `BackendAdapter`)
//! - `#[derive(AxionResource)]` (typed SQLite CRUD, `#[axion(readonly)]`, `#[axion(rename = "...")]`)
//! - `trybuild` compile-fail UI tests

#![cfg(feature = "macros")]

use async_trait::async_trait;
use axion::prelude::*;
use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

#[axion_authorizer]
async fn require_bearer(parts: &Parts) -> Result<(), Response> {
    if parts.headers.contains_key("authorization") {
        Ok(())
    } else {
        Err(StatusCode::UNAUTHORIZED.into_response())
    }
}

#[axion_authorizer]
async fn require_secret(expected: Arc<String>, parts: &Parts) -> Result<(), Response> {
    let provided = parts
        .headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if provided == expected.as_str() {
        Ok(())
    } else {
        Err(StatusCode::FORBIDDEN.into_response())
    }
}

#[axion_context]
async fn tenant_context(parts: &Parts) -> Result<ExecutionContext, Response> {
    let Some(tenant) = parts
        .headers
        .get("x-tenant-id")
        .and_then(|v| v.to_str().ok())
    else {
        return Err(StatusCode::BAD_REQUEST.into_response());
    };
    Ok(ExecutionContext::new().with_var("app.tenant_id", json!(tenant)))
}

struct RecordingAdapter {
    seen_contexts: Arc<Mutex<Vec<ExecutionContext>>>,
}

struct RecordingTx;

#[async_trait]
impl BackendTransaction for RecordingTx {
    async fn execute(
        &mut self,
        _resource: &Resource,
        _operation: &Operation,
    ) -> Result<BackendResult, EngineError> {
        Ok(BackendResult::Rows(vec![json!({"id": 1, "name": "ok"})]))
    }

    async fn commit(self: Box<Self>) -> Result<(), EngineError> {
        Ok(())
    }

    async fn rollback(self: Box<Self>) -> Result<(), EngineError> {
        Ok(())
    }
}

#[async_trait]
impl BackendAdapter for RecordingAdapter {
    async fn discover(
        &self,
        _namespaces: &[String],
        source: &str,
    ) -> Result<SchemaGraph, EngineError> {
        let mut id_col = Column {
            name: "id".into(),
            sql_type: "integer".into(),
            is_nullable: false,
            is_pk: true,
            logical_type: LogicalType {
                kind: "integer".into(),
                nullable: false,
                ..LogicalType::default()
            },
            ..Column::default()
        };
        id_col.read_only = false;

        let name_col = Column {
            name: "name".into(),
            sql_type: "text".into(),
            is_nullable: false,
            is_pk: false,
            logical_type: LogicalType {
                kind: "string".into(),
                nullable: false,
                ..LogicalType::default()
            },
            ..Column::default()
        };

        let resource = Resource {
            name: "widgets".into(),
            schema: "public".into(),
            columns: vec![id_col, name_col],
            primary_key_columns: vec!["id".into()],
            identity_spec: axion::contract::IdentitySpec {
                strategy: "columns".into(),
                components: vec![axion::contract::IdentityComponent {
                    name: "id".into(),
                    r#type: LogicalType {
                        kind: "integer".into(),
                        nullable: false,
                        ..LogicalType::default()
                    },
                    generated: false,
                    native: None,
                }],
                equality: "canonical".into(),
            },
            supported_operations: vec!["read".into()],
            ..Resource::default()
        };

        Ok(SchemaGraph {
            source: source.to_owned(),
            namespaces: vec!["public".into()],
            resources: vec![resource],
            capabilities: Capabilities {
                operations: vec!["read".into()],
                ..Capabilities::default()
            },
            ..SchemaGraph::default()
        })
    }

    async fn begin(&self) -> Result<Box<dyn BackendTransaction>, EngineError> {
        Ok(Box::new(RecordingTx))
    }

    async fn begin_with(
        &self,
        ctx: &ExecutionContext,
    ) -> Result<Box<dyn BackendTransaction>, EngineError> {
        self.seen_contexts
            .lock()
            .expect("lock contexts")
            .push(ctx.clone());
        Ok(Box::new(RecordingTx))
    }

    async fn execute_direct(
        &self,
        _resource: &Resource,
        _operation: &Operation,
        ctx: &ExecutionContext,
    ) -> Option<Result<BackendResult, EngineError>> {
        self.seen_contexts
            .lock()
            .expect("lock contexts")
            .push(ctx.clone());
        Some(Ok(BackendResult::Rows(vec![
            json!({"id": 1, "name": "ok"}),
        ])))
    }

    async fn ping(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn authorizer_and_context_extractor_flow_to_adapter() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let adapter = Arc::new(RecordingAdapter {
        seen_contexts: seen.clone(),
    });
    let engine = Engine::discover(adapter, vec!["public".into()], "default")
        .await
        .expect("discover");

    // 1. Stateless authorizer + context extractor
    let api = GeneratedApi::with_options(
        engine.clone(),
        GeneratedOptions::new()
            .without_docs()
            .authorize(require_bearer())
            .context_extractor(tenant_context()),
    )
    .expect("build api");
    let app = api.router();

    // Missing Authorization -> 401
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/public/widgets")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Authorized, missing x-tenant-id -> 400 from context extractor
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/public/widgets")
                .header("authorization", "Bearer tok")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // Authorized + x-tenant-id -> 200 and context propagated to adapter
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/public/widgets")
                .header("authorization", "Bearer tok")
                .header("x-tenant-id", "acme")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let recorded = seen.lock().expect("lock").clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0].session.get("app.tenant_id"),
        Some(&json!("acme"))
    );

    // 2. Stateful authorizer capturing Arc<String> + OpenAPI securitySchemes
    let api2 = GeneratedApi::with_options(
        engine,
        GeneratedOptions::new()
            .authorize(require_secret(Arc::new("top-secret".into())))
            .with_bearer_auth()
            .with_api_key_header("x-api-key"),
    )
    .expect("build api2");
    let app2 = api2.router();

    let openapi_resp = app2
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/openapi.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(openapi_resp.status(), StatusCode::OK);
    let openapi_bytes = axum::body::to_bytes(openapi_resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let openapi: Value = serde_json::from_slice(&openapi_bytes).unwrap();
    assert_eq!(
        openapi["components"]["securitySchemes"]["bearerAuth"]["scheme"],
        "bearer"
    );
    assert_eq!(
        openapi["components"]["securitySchemes"]["apiKeyAuth"]["name"],
        "x-api-key"
    );
    assert_eq!(
        openapi["security"],
        json!([{"bearerAuth": []}, {"apiKeyAuth": []}])
    );

    let denied = app2
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/public/widgets")
                .header("x-api-key", "wrong")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);

    let allowed = app2
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/public/widgets")
                .header("x-api-key", "top-secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(allowed.status(), StatusCode::OK);
}

#[cfg(feature = "sqlite")]
#[derive(AxionResource, serde::Serialize, serde::Deserialize, Debug, Clone, PartialEq)]
#[axion(schema = "main", table = "users")]
struct UserRecord {
    #[axion(pk)]
    id: i64,
    email: String,
    #[axion(rename = "type")]
    #[serde(rename = "type")]
    r#type: String,
    #[axion(readonly)]
    created_at: String,
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn axion_resource_typed_sqlite_crud_readonly_and_rename() {
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    sqlx::query(
        "CREATE TABLE users (
            id INTEGER PRIMARY KEY,
            email TEXT NOT NULL,
            \"type\" TEXT NOT NULL,
            created_at TEXT NOT NULL DEFAULT '2026-01-01'
        )",
    )
    .execute(&pool)
    .await
    .unwrap();

    let engine = Engine::sqlite(pool, vec![]).await.unwrap();

    assert_eq!(UserRecord::SCHEMA, "main");
    assert_eq!(UserRecord::TABLE, "users");
    assert_eq!(UserRecord::PRIMARY_KEY, &["id"]);
    assert_eq!(UserRecord::READONLY_FIELDS, &["created_at"]);

    let draft = UserRecord {
        id: 7,
        email: "ada@example.com".into(),
        r#type: "admin".into(),
        created_at: "should-be-stripped".into(),
    };

    // Write values must strip readonly `created_at`
    let write_map = draft.to_write_values().unwrap();
    assert!(!write_map.contains_key("created_at"));
    assert_eq!(write_map.get("type"), Some(&Value::String("admin".into())));

    // Create -> DB default populates `created_at`
    let created = engine.create_typed(&draft).await.unwrap();
    assert_eq!(created.id, 7);
    assert_eq!(created.email, "ada@example.com");
    assert_eq!(created.r#type, "admin");
    assert_eq!(created.created_at, "2026-01-01");

    // Get by RecordRef
    let fetched = engine
        .get_typed::<UserRecord>(created.record_ref().unwrap())
        .await
        .unwrap();
    assert_eq!(fetched, Some(created.clone()));

    // Update via update_typed (strips PK and readonly fields)
    let mut edited = created.clone();
    edited.email = "ada.lovelace@example.com".into();
    edited.created_at = "still-ignored".into();
    let updated = engine.update_typed(&edited).await.unwrap().unwrap();
    assert_eq!(updated.email, "ada.lovelace@example.com");
    assert_eq!(updated.created_at, "2026-01-01");

    // List with fluent QuerySpec builder
    let listed: Vec<UserRecord> = engine
        .list_typed(QuerySpec::new().limit(10).offset(0))
        .await
        .unwrap();
    assert_eq!(listed, vec![updated.clone()]);

    // Delete
    engine.delete_typed(&updated).await.unwrap();
    let after = engine
        .get_typed::<UserRecord>(updated.record_ref().unwrap())
        .await
        .unwrap();
    assert_eq!(after, None);
    let missing_update = engine.update_typed(&updated).await.unwrap();
    assert_eq!(missing_update, None);
}

#[test]
fn trybuild_ui_compile_fail() {
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/ui/*.rs");
}
