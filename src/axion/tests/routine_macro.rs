//! Consumer tests for `#[axion_routine]` and the `AxionResource` column metadata.

#![cfg(feature = "macros")]

use async_trait::async_trait;
use axion::{
    AxionResource, axion_routine,
    contract::{
        Capabilities, LogicalType, Operation, Resource, Routine, RoutineParameter, SchemaGraph,
    },
    engine::{
        BackendAdapter, BackendResult, BackendTransaction, Engine, EngineError, ExecutionContext,
    },
    resource::AxionResource as _,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

/// Name and arguments of every routine call the backend received.
type Calls = Arc<Mutex<Vec<(String, Value)>>>;

struct Adapter(Calls);
struct Tx(Calls);

#[async_trait]
impl BackendTransaction for Tx {
    async fn execute(
        &mut self,
        _resource: &Resource,
        _operation: &Operation,
    ) -> Result<BackendResult, EngineError> {
        Err(EngineError::Missing)
    }
    async fn invoke(&mut self, routine: &Routine, arguments: Value) -> Result<Value, EngineError> {
        self.0
            .lock()
            .unwrap()
            .push((routine.name.clone(), arguments));
        Ok(json!(240))
    }
    async fn commit(self: Box<Self>) -> Result<(), EngineError> {
        Ok(())
    }
    async fn rollback(self: Box<Self>) -> Result<(), EngineError> {
        Ok(())
    }
}

#[async_trait]
impl BackendAdapter for Adapter {
    async fn discover(
        &self,
        _namespaces: &[String],
        source: &str,
    ) -> Result<SchemaGraph, EngineError> {
        let integer = LogicalType {
            kind: "integer".into(),
            nullable: false,
            ..LogicalType::default()
        };
        Ok(SchemaGraph {
            source: source.to_owned(),
            namespaces: vec!["academic".into()],
            routines: vec![Routine {
                schema: "academic".into(),
                name: "calculate_program_credits".into(),
                parameters: vec![RoutineParameter {
                    name: "program_id".into(),
                    logical_type: integer.clone(),
                    ..RoutineParameter::default()
                }],
                result_type: integer,
                supported: true,
                ..Routine::default()
            }],
            capabilities: Capabilities {
                operations: vec!["invoke".into()],
                ..Capabilities::default()
            },
            ..SchemaGraph::default()
        })
    }
    async fn begin(&self) -> Result<Box<dyn BackendTransaction>, EngineError> {
        Ok(Box::new(Tx(self.0.clone())))
    }
    async fn ping(&self) -> bool {
        true
    }
    fn fork(&self) -> Result<Arc<dyn BackendAdapter>, EngineError> {
        Ok(Arc::new(Adapter(self.0.clone())))
    }
}

#[axion_routine(schema = "academic", name = "calculate_program_credits")]
pub async fn calc_credits(program_id: i64) -> i64 {}

#[derive(Serialize, Deserialize, AxionResource)]
#[axion(schema = "academic", table = "programs")]
struct Program {
    #[axion(pk)]
    id: i64,
    name: String,
    #[serde(rename = "total_credits")]
    #[axion(rename = "total_credits")]
    credits: i64,
}

#[tokio::test]
async fn routine_wrappers_invoke_the_named_routine_with_typed_values() {
    let calls = Calls::default();
    let engine = Engine::discover(Arc::new(Adapter(calls.clone())), vec![], "default")
        .await
        .unwrap();

    assert_eq!(calc_credits(&engine, 7).await.unwrap(), 240);
    let ctx = ExecutionContext::default();
    let with_context = calc_credits_with_context(&engine, &ctx, 8);
    assert_eq!(with_context.await.unwrap(), 240);

    let expected = |id| {
        (
            "calculate_program_credits".to_owned(),
            json!({"program_id": id}),
        )
    };
    assert_eq!(*calls.lock().unwrap(), [expected(7), expected(8)]);
}

#[test]
fn derived_resource_projects_exactly_its_columns() {
    assert_eq!(Program::COLUMNS, ["id", "name", "total_credits"]);
    assert!(Program::query().projection.is_empty());
    assert_eq!(
        Program::query_projected().projection,
        [["id"], ["name"], ["total_credits"]]
    );
}
