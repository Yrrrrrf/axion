//! One SQL Server transaction behind [`BackendTransaction`].

use crate::{
    connection::MssqlConnectionManager,
    error::tiberius_err,
    query::{
        execute::{execute, lock},
        traverse::{traverse, traverse_batch},
    },
};
use async_trait::async_trait;
use axion_db::{
    contract::{Operation, Relationship, Resource, Traverse},
    engine::{BackendResult, BackendTransaction, EngineError},
};
use bb8::PooledConnection;
use serde_json::Value;
use tiberius::Query;

pub(crate) struct MssqlUnit {
    pub(crate) conn: PooledConnection<'static, MssqlConnectionManager>,
    pub(crate) session_keys: Vec<String>,
}

impl MssqlUnit {
    async fn clear_session_context(&mut self) -> bool {
        let mut all_ok = true;
        for key in self.session_keys.drain(..) {
            let mut q = Query::new("EXEC sys.sp_set_session_context @key = @P1, @value = NULL");
            q.bind(key.as_str());
            if q.execute(&mut self.conn.client).await.is_err() {
                all_ok = false;
            }
        }
        all_ok
    }
}

#[async_trait]
impl BackendTransaction for MssqlUnit {
    async fn lock(
        &mut self,
        resource: &Resource,
        identity: &[(String, Value)],
    ) -> Result<(), EngineError> {
        lock(&mut self.conn.client, resource, identity).await
    }
    async fn execute(
        &mut self,
        resource: &Resource,
        operation: &Operation,
    ) -> Result<BackendResult, EngineError> {
        execute(&mut self.conn.client, resource, operation).await
    }

    async fn traverse(
        &mut self,
        source: &Resource,
        target: &Resource,
        backing: Option<&Resource>,
        relationship: &Relationship,
        operation: &Traverse,
    ) -> Result<Vec<Value>, EngineError> {
        traverse(
            &mut self.conn.client,
            source,
            target,
            backing,
            relationship,
            operation,
        )
        .await
    }

    async fn traverse_batch(
        &mut self,
        source: &Resource,
        target: &Resource,
        backing: Option<&Resource>,
        relationship: &Relationship,
        parent_keys: &[Vec<(String, Value)>],
        operation: &Traverse,
    ) -> Result<Option<Vec<Vec<Value>>>, EngineError> {
        traverse_batch(
            &mut self.conn.client,
            source,
            target,
            backing,
            relationship,
            parent_keys,
            operation,
        )
        .await
    }

    async fn commit(mut self: Box<Self>) -> Result<(), EngineError> {
        let res = match self.conn.client.simple_query("COMMIT TRANSACTION").await {
            Ok(stream) => stream
                .into_results()
                .await
                .map(|_| ())
                .map_err(tiberius_err),
            Err(e) => Err(tiberius_err(e)),
        };
        let cleaned = self.clear_session_context().await;
        if res.is_ok() && cleaned {
            self.conn.dirty = false;
        }
        res
    }

    async fn rollback(mut self: Box<Self>) -> Result<(), EngineError> {
        let res = match self.conn.client.simple_query("ROLLBACK TRANSACTION").await {
            Ok(stream) => stream
                .into_results()
                .await
                .map(|_| ())
                .map_err(tiberius_err),
            Err(e) => Err(tiberius_err(e)),
        };
        let cleaned = self.clear_session_context().await;
        if res.is_ok() && cleaned {
            self.conn.dirty = false;
        }
        res
    }
}
