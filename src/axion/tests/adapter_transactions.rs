//! Portable adapter transaction behavior pinned by the Prism-Py v0.1.0 probes.
use async_trait::async_trait;
use axion::{
    api::GeneratedApi,
    contract::{Capabilities, Column, LogicalType, Operation, Resource, SchemaGraph},
    engine::{BackendAdapter, BackendResult, BackendTransaction, Engine, EngineError},
};
use axum::{
    body::Body,
    http::{Request, header},
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tower::ServiceExt;

#[derive(Default)]
struct Effects {
    committed: AtomicUsize,
    rolled_back: AtomicUsize,
    row_exists: AtomicBool,
}
struct AdversarialAdapter {
    outcome: Value,
    effects: Arc<Effects>,
}
struct Transaction {
    outcome: Value,
    effects: Arc<Effects>,
    staged_write: Option<bool>,
}

#[async_trait]
impl BackendTransaction for Transaction {
    async fn execute(
        &mut self,
        _: &Resource,
        op: &Operation,
    ) -> Result<BackendResult, EngineError> {
        match op.kind.as_str() {
            "delete" => {
                self.staged_write = Some(false);
                Ok(BackendResult::DeleteValue(self.outcome.clone()))
            }
            "create" => {
                self.staged_write = Some(true);
                Ok(BackendResult::Record(Some(self.outcome.clone())))
            }
            _ => panic!("unexpected operation: {}", op.kind),
        }
    }
    async fn commit(self: Box<Self>) -> Result<(), EngineError> {
        if let Some(exists) = self.staged_write {
            self.effects.row_exists.store(exists, Ordering::SeqCst);
        }
        self.effects.committed.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn rollback(self: Box<Self>) -> Result<(), EngineError> {
        self.effects.rolled_back.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[async_trait]
impl BackendAdapter for AdversarialAdapter {
    async fn discover(&self, _: &[String], source: &str) -> Result<SchemaGraph, EngineError> {
        let mut resource = Resource {
            name: "items".into(),
            schema: "demo".into(),
            columns: vec![Column {
                name: "id".into(),
                sql_type: "INTEGER".into(),
                is_pk: true,
                logical_type: LogicalType::new("integer", false),
                ..Default::default()
            }],
            primary_key_columns: vec!["id".into()],
            ..Default::default()
        };
        resource.infer_identity().expect("valid fixture identity");
        Ok(SchemaGraph {
            source: source.into(),
            namespaces: vec!["demo".into()],
            capabilities: Capabilities {
                operations: resource.supported_operations.clone(),
                transactions: true,
                ..Default::default()
            },
            resources: vec![resource],
            ..Default::default()
        })
    }
    async fn begin(&self) -> Result<Box<dyn BackendTransaction>, EngineError> {
        Ok(Box::new(Transaction {
            outcome: self.outcome.clone(),
            effects: Arc::clone(&self.effects),
            staged_write: None,
        }))
    }
    async fn ping(&self) -> bool {
        true
    }
}

async fn fixture(outcome: Value, row_exists: bool) -> (Engine, Arc<Effects>) {
    let effects = Arc::new(Effects {
        row_exists: AtomicBool::new(row_exists),
        ..Default::default()
    });
    let adapter = Arc::new(AdversarialAdapter {
        outcome,
        effects: Arc::clone(&effects),
    });
    let engine = Engine::discover(adapter, vec!["demo".into()], "default")
        .await
        .expect("create fixture runtime");
    (engine, effects)
}

fn assert_effect(effects: &Effects, commit: bool, row_exists: bool) {
    assert_eq!(
        effects.committed.load(Ordering::SeqCst),
        usize::from(commit)
    );
    assert_eq!(
        effects.rolled_back.load(Ordering::SeqCst),
        usize::from(!commit)
    );
    assert_eq!(effects.row_exists.load(Ordering::SeqCst), row_exists);
}

#[tokio::test]
async fn malformed_delete_output_matches_distinct_embedded_and_http_profiles() {
    for (native, embedded_commit, http_commit) in [
        (json!(-1), false, true),
        (json!(true), false, true),
        (json!("1"), false, true),
        (Value::Null, false, false),
        (json!(false), false, false),
        (json!(0), true, false),
        (json!(1), true, true),
    ] {
        let (engine, effects) = fixture(native.clone(), true).await;
        let resource = engine.graph().resources[0].resource_id("default");
        let outcome = engine
            .execute(Operation {
                kind: "delete".into(),
                resource,
                identity: vec![("id".into(), json!(1))],
                ..Default::default()
            })
            .await;
        if embedded_commit {
            assert_eq!(outcome.expect("valid count"), native);
        } else {
            assert!(
                matches!(outcome, Err(EngineError::InvalidRecord(_))),
                "{native}: {outcome:?}"
            );
        }
        assert_effect(&effects, embedded_commit, !embedded_commit);
        for structured in [false, true] {
            let (engine, effects) = fixture(native.clone(), true).await;
            let api = GeneratedApi::new(engine).expect("mount fixture API");
            let request = Request::builder().method("DELETE");
            let request = if structured {
                let reference = json!({
                    "resource":{"namespace":"demo","name":"items","kind":"table","source":"default"},
                    "identity":[{"name":"id","value":{"type":"integer","value":"1"}}],
                });
                request
                    .uri("/demo/items/$prism/record")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(reference.to_string()))
                    .expect("valid request")
            } else {
                request
                    .uri("/demo/items/1")
                    .body(Body::empty())
                    .expect("valid request")
            };
            let response = api
                .router()
                .oneshot(request)
                .await
                .expect("Axum is infallible");
            assert_eq!(
                response.status(),
                if http_commit { 204 } else { 404 },
                "native result {native}"
            );
            assert_effect(&effects, http_commit, !http_commit);
        }
    }
}

#[tokio::test]
async fn invalid_created_record_is_rolled_back_before_publication() {
    let (engine, effects) = fixture(json!({"id": null}), false).await;
    let api = GeneratedApi::new(engine).expect("mount fixture API");
    let res = api
        .router()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/demo/items")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"id":1}"#))
                .expect("valid request"),
        )
        .await
        .expect("Axum is infallible");
    assert_eq!(res.status(), 500);
    assert_effect(&effects, false, false);
}
