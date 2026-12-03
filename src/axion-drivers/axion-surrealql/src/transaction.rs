//! One SurrealDB transaction behind [`BackendTransaction`].

use crate::{
    error::map_surreal_error,
    query::{
        builder::QueryRunner,
        execute_operation,
        traverse::{execute_traverse, execute_traverse_batch},
    },
};
use async_trait::async_trait;
use axion_db::{
    contract::{Operation, Relationship, Resource, Traverse},
    engine::{BackendResult, BackendTransaction, EngineError},
};
use serde_json::Value as JsonValue;
use std::sync::Arc;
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
