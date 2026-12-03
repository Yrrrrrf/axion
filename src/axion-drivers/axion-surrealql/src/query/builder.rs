//! Running statements, quoting identifiers and naming bound parameters.

use crate::error::map_surreal_error;
use axion_db::engine::EngineError;
use surrealdb::{
    IndexedResults, Surreal, engine::any::Any, method::Transaction, types::Object as SurrealObject,
};

/// Abstraction over a standalone [`Surreal<Any>`] client or an active [`Transaction<Any>`].
pub(crate) enum QueryRunner<'a> {
    Client(&'a Surreal<Any>),
    Tx(&'a Transaction<Any>),
}

impl QueryRunner<'_> {
    pub(crate) async fn query_checked(
        &self,
        sql: &str,
        params: SurrealObject,
    ) -> Result<IndexedResults, EngineError> {
        let res = match self {
            Self::Client(db) => {
                if params.is_empty() {
                    db.query(sql).await
                } else {
                    db.query(sql).bind(params).await
                }
            }
            Self::Tx(tx) => {
                if params.is_empty() {
                    tx.query(sql).await
                } else {
                    tx.query(sql).bind(params).await
                }
            }
        }
        .map_err(map_surreal_error)?;

        res.check().map_err(map_surreal_error)
    }
}

/// Backtick-escape a SurrealQL identifier safely (matching SurrealDB's lexer escape rules).
pub(crate) fn escape_ident(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 2);
    out.push('`');
    for ch in name.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '`' => out.push_str("\\`"),
            '\0' => out.push_str("\\0"),
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('`');
    out
}

pub(crate) fn alloc_param(counter: &mut usize) -> String {
    let id = *counter;
    *counter += 1;
    format!("p{id}")
}
