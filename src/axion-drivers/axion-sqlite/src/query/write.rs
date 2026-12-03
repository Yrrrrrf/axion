//! Creating, updating and deleting records.

use crate::{decode::decode, error::sqlx_err, query::builder::parts};
use axion_db::{
    contract::{Operation, Resource},
    engine::{BackendResult, EngineError},
    sql::lite::write_query,
};
use sqlx::SqliteConnection;

/// Create, update or delete one record.
pub(crate) async fn execute(
    conn: &mut SqliteConnection,
    r: &Resource,
    op: &Operation,
) -> Result<BackendResult, EngineError> {
    let q = write_query(r, op)?;
    if op.kind == "delete" {
        let (sql, args) = parts(q)?;
        return Ok(BackendResult::Count(
            sqlx::query_with(&sql, args)
                .execute(&mut *conn)
                .await
                .map_err(sqlx_err)?
                .rows_affected(),
        ));
    }
    let (sql, args) = parts(q)?;
    Ok(BackendResult::Record(
        sqlx::query_with(&sql, args)
            .fetch_optional(&mut *conn)
            .await
            .map_err(sqlx_err)?
            .map(|row| decode(r, &row, None))
            .transpose()?,
    ))
}
