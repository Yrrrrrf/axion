//! One PostgreSQL transaction behind [`BackendTransaction`].

use crate::{
    cache::{MetaCache, RoutineCache},
    error::sqlx_err,
    query::{
        execute::{execute_with_cache, lock},
        traverse::{TraverseEndpoints, traverse_batch_with_cache, traverse_with_cache},
    },
    routine::invoke_with_cache,
};
use async_trait::async_trait;
use axion_db::{
    contract::{Operation, Relationship, Resource, Routine, Traverse},
    engine::{BackendResult, BackendTransaction, EngineError},
};
use serde_json::Value;
use sqlx::{Postgres, Transaction};

pub(crate) struct PgUnit {
    pub(crate) tx: Transaction<'static, Postgres>,
    pub(crate) meta: MetaCache,
    pub(crate) routines: RoutineCache,
}

#[async_trait]
impl BackendTransaction for PgUnit {
    async fn lock(
        &mut self,
        r: &Resource,
        identity: &[(String, Value)],
    ) -> Result<(), EngineError> {
        lock(&mut self.tx, r, identity, &self.meta).await
    }
    async fn execute(
        &mut self,
        r: &Resource,
        op: &Operation,
    ) -> Result<BackendResult, EngineError> {
        execute_with_cache(&mut self.tx, r, op, &self.meta, false).await
    }
    async fn execute_raw(
        &mut self,
        r: &Resource,
        op: &Operation,
    ) -> Result<BackendResult, EngineError> {
        execute_with_cache(&mut self.tx, r, op, &self.meta, true).await
    }
    async fn traverse(
        &mut self,
        source: &Resource,
        target: &Resource,
        b: Option<&Resource>,
        rel: &Relationship,
        op: &Traverse,
    ) -> Result<Vec<Value>, EngineError> {
        traverse_with_cache(&mut self.tx, source, target, b, rel, op, &self.meta).await
    }
    async fn traverse_batch(
        &mut self,
        source: &Resource,
        target: &Resource,
        b: Option<&Resource>,
        rel: &Relationship,
        parent_keys: &[Vec<(String, Value)>],
        op: &Traverse,
    ) -> Result<Option<Vec<Vec<Value>>>, EngineError> {
        traverse_batch_with_cache(
            &mut self.tx,
            TraverseEndpoints {
                source,
                target,
                backing: b,
                relation: rel,
            },
            parent_keys,
            op,
            &self.meta,
        )
        .await
    }
    async fn invoke(&mut self, r: &Routine, args: Value) -> Result<Value, EngineError> {
        invoke_with_cache(&mut self.tx, r, args, &self.routines).await
    }
    async fn commit(self: Box<Self>) -> Result<(), EngineError> {
        self.tx.commit().await.map_err(sqlx_err)
    }
    async fn rollback(self: Box<Self>) -> Result<(), EngineError> {
        self.tx.rollback().await.map_err(sqlx_err)
    }
}
