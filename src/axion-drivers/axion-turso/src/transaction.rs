//! One Turso transaction behind [`BackendTransaction`].

use crate::{
    error::map_error,
    query::{read, traverse, write},
};
use async_trait::async_trait;
use axion_db::{
    contract::{Operation, Relationship, Resource, Traverse},
    engine::{BackendResult, BackendTransaction, EngineError},
    sql::lite::lock_query,
};
use serde_json::Value;
use turso::Connection;

pub(crate) struct TursoTransaction {
    pub(crate) conn: Connection,
}

#[async_trait]
impl BackendTransaction for TursoTransaction {
    async fn lock(&mut self, r: &Resource, _: &[(String, Value)]) -> Result<(), EngineError> {
        // See lock_query: a write matching no row takes the database write lock.
        let sql = lock_query(r)?;
        self.conn.execute(&sql, ()).await.map_err(map_error)?;
        Ok(())
    }
    async fn execute(
        &mut self,
        r: &Resource,
        op: &Operation,
    ) -> Result<BackendResult, EngineError> {
        if op.kind == "read" {
            return read::read_rows(&self.conn, r, op).await;
        }
        write::execute(&self.conn, r, op).await
    }

    async fn traverse(
        &mut self,
        source: &Resource,
        target: &Resource,
        backing: Option<&Resource>,
        rel: &Relationship,
        op: &Traverse,
    ) -> Result<Vec<Value>, EngineError> {
        traverse::traverse(&self.conn, source, target, backing, rel, op).await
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
        traverse::traverse_batch(&self.conn, source, target, backing, rel, parent_keys, op).await
    }
    async fn commit(self: Box<Self>) -> Result<(), EngineError> {
        self.conn.execute("COMMIT", ()).await.map_err(map_error)?;
        Ok(())
    }

    async fn rollback(self: Box<Self>) -> Result<(), EngineError> {
        self.conn.execute("ROLLBACK", ()).await.map_err(map_error)?;
        Ok(())
    }
}
