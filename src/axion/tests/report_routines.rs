//! The routines in the startup report: overloads, rows, trigger and extension functions.
#![cfg(feature = "display")]

use async_trait::async_trait;
use axion::{
    Language,
    api::{GeneratedApi, GeneratedOptions},
    contract::{
        Capabilities, LogicalType, Operation, Resource, Routine, RoutineParameter, SchemaGraph,
    },
    engine::{BackendAdapter, BackendResult, BackendTransaction, Engine, EngineError},
};
use serde_json::Value;
use std::sync::Arc;

struct Adapter;
struct Tx;

#[async_trait]
impl BackendTransaction for Tx {
    async fn execute(&mut self, _: &Resource, _: &Operation) -> Result<BackendResult, EngineError> {
        Err(EngineError::Missing)
    }
    async fn invoke(&mut self, _: &Routine, _: Value) -> Result<Value, EngineError> {
        Err(EngineError::Missing)
    }
    async fn commit(self: Box<Self>) -> Result<(), EngineError> {
        Ok(())
    }
    async fn rollback(self: Box<Self>) -> Result<(), EngineError> {
        Ok(())
    }
}

fn ty(kind: &str, bits: Option<u8>, native: &str) -> LogicalType {
    LogicalType {
        kind: kind.into(),
        nullable: false,
        bits,
        native: Some(native.into()),
        ..LogicalType::default()
    }
}

fn input(name: &str, ty: LogicalType) -> RoutineParameter {
    RoutineParameter {
        name: name.into(),
        r#type: ty.native.clone().unwrap_or_default(),
        mode: "IN".into(),
        logical_type: ty,
        ..RoutineParameter::default()
    }
}

/// `area(integer)` and `area(numeric)`, as PostgreSQL reports an overloaded name.
fn area(signature: &str, argument: LogicalType) -> Routine {
    let native = argument.native.clone().unwrap_or_default();
    Routine {
        schema: "geo".into(),
        name: "area".into(),
        signature_id: signature.into(),
        identity_arguments: format!("side {native}"),
        parameters: vec![input("side", argument.clone())],
        return_type: Some(native),
        result_type: argument,
        supported: true,
        ..Routine::default()
    }
}

#[async_trait]
impl BackendAdapter for Adapter {
    async fn discover(&self, _: &[String], source: &str) -> Result<SchemaGraph, EngineError> {
        let int4 = ty("integer", Some(32), "integer");
        let numeric = ty("decimal", None, "numeric");
        Ok(SchemaGraph {
            source: source.to_owned(),
            namespaces: vec!["geo".into()],
            routines: vec![
                area("int4", int4.clone()),
                area("numeric", numeric),
                Routine {
                    schema: "geo".into(),
                    name: "nearby".into(),
                    signature_id: "int4".into(),
                    parameters: vec![
                        input("limit", int4.clone()),
                        RoutineParameter {
                            name: "place".into(),
                            mode: "TABLE".into(),
                            ..RoutineParameter::default()
                        },
                        RoutineParameter {
                            name: "distance".into(),
                            mode: "TABLE".into(),
                            ..RoutineParameter::default()
                        },
                    ],
                    returns_set: true,
                    return_type: Some("record".into()),
                    supported: true,
                    ..Routine::default()
                },
                Routine {
                    schema: "geo".into(),
                    name: "touch_updated_at".into(),
                    object_type: "trigger".into(),
                    signature_id: "trigger".into(),
                    supported: true,
                    ..Routine::default()
                },
                Routine {
                    schema: "geo".into(),
                    name: "armor".into(),
                    signature_id: "bytea".into(),
                    parameters: vec![input("data", ty("binary", None, "bytea"))],
                    return_type: Some("text".into()),
                    result_type: ty("string", None, "text"),
                    supported: true,
                    extension: Some("pgcrypto".into()),
                    ..Routine::default()
                },
            ],
            capabilities: Capabilities {
                operations: vec!["invoke".into()],
                ..Capabilities::default()
            },
            ..SchemaGraph::default()
        })
    }
    async fn begin(&self) -> Result<Box<dyn BackendTransaction>, EngineError> {
        Ok(Box::new(Tx))
    }
    async fn ping(&self) -> bool {
        true
    }
    fn fork(&self) -> Result<Arc<dyn BackendAdapter>, EngineError> {
        Ok(Arc::new(Adapter))
    }
}

async fn tree(options: GeneratedOptions, language: Language) -> String {
    let engine = Engine::discover(Arc::new(Adapter), vec![], "default")
        .await
        .unwrap();
    let api = GeneratedApi::with_options(engine, options).unwrap();
    let mut out = Vec::new();
    api.write_routes_as(&mut out, language).unwrap();
    plain(&String::from_utf8(out).unwrap())
}

#[tokio::test]
async fn overloads_rows_and_hidden_routines() {
    let rust = tree(GeneratedOptions::default(), Language::Rust).await;

    // One route picks a signature; each signature has its own, with its arguments.
    assert!(
        rust.contains("POST /geo/fn/area 409 2 overloads, pick one"),
        "{rust}"
    );
    assert!(rust.contains("200 i32 (side integer)"), "{rust}");
    assert!(rust.contains("200 Decimal (side numeric)"), "{rust}");
    // A set-returning function names its columns.
    assert!(
        rust.contains("POST /geo/fn/nearby 200 rows(place, distance)"),
        "{rust}"
    );
    // Trigger functions cannot be called, and extension functions are hidden by default.
    assert!(!rust.contains("touch_updated_at"), "{rust}");
    assert!(!rust.contains("armor"), "{rust}");

    let csharp = tree(GeneratedOptions::default(), Language::CSharp).await;
    assert!(csharp.contains("200 int (side integer)"), "{csharp}");
    assert!(csharp.contains("200 decimal (side numeric)"), "{csharp}");

    let options = GeneratedOptions {
        include_extension_routines: true,
        ..GeneratedOptions::default()
    };
    let with_extensions = tree(options, Language::Rust).await;
    assert!(
        with_extensions.contains("POST /geo/fn/armor 200 String"),
        "{with_extensions}"
    );
}

/// The text without colors, each run of spaces as one.
fn plain(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            chars.by_ref().find(|c| c.is_ascii_alphabetic());
        } else if c != ' ' || !out.ends_with(' ') {
            out.push(c);
        }
    }
    out
}
