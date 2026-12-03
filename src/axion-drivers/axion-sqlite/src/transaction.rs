//! One SQLite transaction behind [`BackendTransaction`].

use crate::{
    error::sqlx_err,
    query::{read, traverse, write},
};
use async_trait::async_trait;
use axion_db::{
    contract::{Operation, Relationship, Resource, Traverse},
    engine::{BackendResult, BackendTransaction, EngineError},
    sql::{quote_ident, table},
};
use serde_json::Value;
use sqlx::{Sqlite, Transaction};

pub(crate) struct Unit(pub(crate) Transaction<'static, Sqlite>);

#[async_trait]
impl BackendTransaction for Unit {
    async fn lock(&mut self, r: &Resource, _: &[(String, Value)]) -> Result<(), EngineError> {
        // SQLite locks the whole database: a write matching no row takes that lock, so a
        // concurrent writer waits here instead of reading a record about to change.
        let Some(key) = r.primary_key_columns.first() else {
            return Err(EngineError::Unsupported(
                "Resource has no primary key".into(),
            ));
        };
        let sql = format!(
            "UPDATE {} SET {key} = {key} WHERE 0",
            table(r),
            key = quote_ident(key)
        );
        sqlx::query(&sql)
            .execute(&mut *self.0)
            .await
            .map_err(sqlx_err)?;
        Ok(())
    }
    async fn execute(
        &mut self,
        r: &Resource,
        op: &Operation,
    ) -> Result<BackendResult, EngineError> {
        if op.kind == "read" {
            return read::read_rows(&mut self.0, r, op).await;
        }
        write::execute(&mut self.0, r, op).await
    }
    async fn traverse(
        &mut self,
        source: &Resource,
        target: &Resource,
        backing: Option<&Resource>,
        rel: &Relationship,
        op: &Traverse,
    ) -> Result<Vec<Value>, EngineError> {
        traverse::traverse(&mut self.0, source, target, backing, rel, op).await
    }
    async fn traverse_batch(
        &mut self,
        source: &Resource,
        target: &Resource,
        backing: Option<&Resource>,
        rel: &Relationship,
        parent_keys: &[Vec<(String, Value)>],
        op: &Traverse,
    ) -> Result<Option<Vec<Vec<Value>>>, EngineError> {
        traverse::traverse_batch(&mut self.0, source, target, backing, rel, parent_keys, op).await
    }
    async fn commit(self: Box<Self>) -> Result<(), EngineError> {
        Ok(self.0.commit().await.map_err(sqlx_err)?)
    }
    async fn rollback(self: Box<Self>) -> Result<(), EngineError> {
        Ok(self.0.rollback().await.map_err(sqlx_err)?)
    }
}
