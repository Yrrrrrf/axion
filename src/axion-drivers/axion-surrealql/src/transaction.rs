//! One SurrealDB transaction behind [`BackendTransaction`].

use crate::{
    error::map_surreal_error,
    query::{
        builder::QueryRunner,
        execute_operation,
        traverse::{execute_traverse, execute_traverse_batch},
    },
    value::{json_to_surreal_for_type, surreal_value_to_json},
};
use async_trait::async_trait;
use axion_db::{
    contract::{Operation, Relationship, Resource, Routine, Traverse},
    engine::{BackendResult, BackendTransaction, EngineError},
};
use serde_json::Value as JsonValue;
use std::sync::Arc;
use surrealdb::types::{Object as SurrealObject, Value as SurrealValue};
use surrealdb::{Surreal, engine::any::Any as SurrealAny, method::Transaction as SurrealTx};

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

pub(crate) struct SurrealTransaction {
    client: TxClient,
    tx: Option<SurrealTx<SurrealAny>>,
}

impl SurrealTransaction {
    pub(crate) fn pooled(pool: Arc<Vec<Surreal<SurrealAny>>>, idx: usize) -> Self {
        Self {
            client: TxClient::Pooled { pool, idx },
            tx: None,
        }
    }

    pub(crate) fn scoped(client: Surreal<SurrealAny>) -> Self {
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

    async fn invoke(
        &mut self,
        routine: &Routine,
        arguments: JsonValue,
    ) -> Result<JsonValue, EngineError> {
        if !routine.supported || routine.object_type != "function" {
            return Err(EngineError::unsupported("Routine invocation unsupported"));
        }
        let (sql, bindings) = function_call(routine, &arguments)?;
        let runner = match &self.tx {
            Some(tx) => QueryRunner::Tx(tx),
            None => QueryRunner::Client(self.client.as_client()),
        };
        let mut response = runner.query_checked(&sql, bindings).await?;
        let value: SurrealValue = response.take(0).map_err(map_surreal_error)?;
        Ok(surreal_value_to_json(value, Some(&routine.result_type)))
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

/// `RETURN fn::name($a0, …);` with the arguments bound in parameter order. An omitted optional
/// argument is passed as `NONE`, or left off when nothing after it is given.
fn function_call(
    routine: &Routine,
    arguments: &JsonValue,
) -> Result<(String, SurrealObject), EngineError> {
    let args = arguments
        .as_object()
        .ok_or_else(|| EngineError::invalid("Routine arguments must be an object"))?;
    let given = routine
        .parameters
        .iter()
        .rposition(|p| args.get(&p.name).is_some_and(|v| !v.is_null()))
        .map_or(0, |last| last + 1);
    let mut bindings = SurrealObject::new();
    let mut call = Vec::with_capacity(given);
    for (i, parameter) in routine.parameters[..given].iter().enumerate() {
        match args.get(&parameter.name).filter(|v| !v.is_null()) {
            Some(value) => {
                let name = format!("axion_arg_{i}");
                bindings.insert(
                    name.clone(),
                    json_to_surreal_for_type(value, &parameter.logical_type, None)?,
                );
                call.push(format!("${name}"));
            }
            // Null and absent both mean NONE: an optional SurrealDB parameter rejects NULL.
            None if parameter.has_default || parameter.logical_type.nullable => {
                call.push("NONE".into());
            }
            None => {
                return Err(EngineError::invalid(format!(
                    "Missing argument: {}",
                    parameter.name
                )));
            }
        }
    }
    Ok((
        format!("RETURN fn::{}({});", routine.name, call.join(", ")),
        bindings,
    ))
}
