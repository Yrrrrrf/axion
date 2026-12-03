//! One Turso transaction behind [`BackendTransaction`].

use crate::{
    error::map_error,
    query::{read, traverse, write},
};
use async_trait::async_trait;
use axion_db::{
    contract::{Operation, Relationship, Resource, Traverse},
    engine::{BackendResult, BackendTransaction, EngineError},
    sql::{quote_ident, table},
};
use serde_json::Value;
use turso::Connection;

pub(crate) struct TursoTransaction {
    pub(crate) conn: Connection,
}

#[async_trait]
impl BackendTransaction for TursoTransaction {
    async fn lock(&mut self, r: &Resource, _: &[(String, Value)]) -> Result<(), EngineError> {
        // A write matching no row takes the database write lock, so a concurrent writer
        // cannot change the record between the following read and write.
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
