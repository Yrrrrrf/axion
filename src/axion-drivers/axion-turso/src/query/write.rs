//! Creating, updating and deleting records.

use crate::{
    decode::RowDecoder,
    error::map_error,
    query::{builder::parts, read::collect_rows},
};
use axion_db::{
    contract::{Operation, Resource},
    engine::{BackendResult, EngineError},
    sql::lite::write_query,
};
use turso::Connection;

/// Create, update or delete one record.
pub(crate) async fn execute(
    conn: &Connection,
    r: &Resource,
    op: &Operation,
) -> Result<BackendResult, EngineError> {
    let q = write_query(r, op)?;
    if op.kind == "delete" {
        let (sql, params) = parts(q);
        let count = conn.execute(&sql, params).await.map_err(map_error)?;
        return Ok(BackendResult::Count(count));
    }
    let (sql, params) = parts(q);
    let (col_names, rows) = collect_rows(conn, &sql, params).await?;
    let record = rows
        .first()
        .map(|row| RowDecoder::new(r, &col_names, None)?.decode(row))
        .transpose()?;
    Ok(BackendResult::Record(record))
}
