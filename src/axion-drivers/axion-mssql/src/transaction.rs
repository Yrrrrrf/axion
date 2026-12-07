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
    /// Commit or roll back, then clear the session context; the connection goes back to the
    /// pool clean only when both succeed.
    async fn finish(&mut self, sql: &str) -> Result<(), EngineError> {
        let res = match self.conn.client.simple_query(sql).await {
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
        self.finish("COMMIT TRANSACTION").await
    }

    async fn rollback(mut self: Box<Self>) -> Result<(), EngineError> {
        // A failing trigger can already have rolled back the transaction.
        self.finish("IF XACT_STATE() <> 0 ROLLBACK TRANSACTION")
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection::parse_config;

    #[tokio::test]
    #[ignore = "requires a disposable SQL Server set via AXION_TEST_MSSQL_URL"]
    async fn rollback_reuses_connection_after_server_ends_transaction() {
        let url = std::env::var("AXION_TEST_MSSQL_URL").expect("set AXION_TEST_MSSQL_URL");
        let manager = MssqlConnectionManager::new(parse_config(&url).unwrap());
        let pool = bb8::Pool::builder()
            .max_size(1)
            .build(manager)
            .await
            .unwrap();

        for server_rolled_back in [false, true] {
            let mut conn = pool.get_owned().await.unwrap();
            conn.dirty = true;
            let row = conn
                .client
                .simple_query(
                    "BEGIN TRANSACTION; \
                     EXEC sys.sp_set_session_context @key = N'axion_test', @value = N'set'; \
                     SELECT CAST(@@SPID AS int) AS session_id",
                )
                .await
                .unwrap()
                .into_row()
                .await
                .unwrap()
                .unwrap();
            let session_id = row.get::<i32, _>("session_id").unwrap();
            if server_rolled_back {
                conn.client
                    .simple_query("ROLLBACK TRANSACTION")
                    .await
                    .unwrap()
                    .into_results()
                    .await
                    .unwrap();
            }
            Box::new(MssqlUnit {
                conn,
                session_keys: vec!["axion_test".into()],
            })
            .rollback()
            .await
            .unwrap();

            let mut conn = pool.get().await.unwrap();
            let row = conn
                .client
                .simple_query(
                    "SELECT CAST(@@SPID AS int) AS session_id, @@TRANCOUNT AS tx_count, \
                     CAST(SESSION_CONTEXT(N'axion_test') AS nvarchar(10)) AS context_value",
                )
                .await
                .unwrap()
                .into_row()
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.get::<i32, _>("session_id"), Some(session_id));
            assert_eq!(row.get::<i32, _>("tx_count"), Some(0));
            assert_eq!(row.get::<&str, _>("context_value"), None);
        }
    }
}
