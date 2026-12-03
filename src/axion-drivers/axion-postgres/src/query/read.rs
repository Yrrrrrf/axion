//! Projections and the JSON fetch helpers reads share.

use crate::{
    cache::ResourceMeta,
    decode::type_needs_value_decode,
    error::{Result, sqlx_err},
};
use axion_db::{contract::Resource, engine::EngineError, sql::quote_ident};
use serde_json::Value;
use sqlx::{PgConnection, Postgres, QueryBuilder, types::Json};

/// Build a SQL `SELECT` list for `RawJson` passthrough (either the full cached `meta.select_list`
/// or a pushed-down top-level `op.query.projection`), along with whether any *selected* column
/// still requires Rust-side `decode_record`.
pub(crate) fn resolve_projection<'a>(
    resource: &Resource,
    meta: &'a ResourceMeta,
    projection: &[Vec<String>],
) -> Result<(std::borrow::Cow<'a, str>, bool)> {
    if projection.is_empty() {
        return Ok((
            std::borrow::Cow::Borrowed(&meta.select_list),
            meta.needs_rust_decode,
        ));
    }
    if !projection.iter().all(|p| p.len() == 1) {
        return Ok((std::borrow::Cow::Borrowed(&meta.select_list), true));
    }
    let mut parts = Vec::with_capacity(projection.len());
    let mut needs_rust = false;
    for path in projection {
        let name = &path[0];
        let col = meta
            .column_index
            .get(name)
            .and_then(|&idx| resource.columns.get(idx))
            .or_else(|| resource.column(name))
            .ok_or_else(|| EngineError::invalid("Unknown projection field"))?;
        let col_needs_rust = match col.logical_type.kind.as_str() {
            "binary" => false,
            "decimal" | "duration" => true,
            _ => type_needs_value_decode(&col.logical_type),
        };
        if col_needs_rust {
            needs_rust = true;
        }
        let qcol = meta
            .quoted_columns
            .get(name)
            .map(Box::as_ref)
            .map(std::borrow::Cow::Borrowed)
            .unwrap_or_else(|| std::borrow::Cow::Owned(quote_ident(name)));
        match col.logical_type.kind.as_str() {
            "decimal" => parts.push(format!("{qcol}::text AS {qcol}")),
            "binary" => parts.push(format!(
                "translate(replace(encode({qcol}, 'base64'), E'\\n', ''), '+/', '-_') AS {qcol}"
            )),
            _ => parts.push(qcol.into_owned()),
        }
    }
    Ok((std::borrow::Cow::Owned(parts.join(", ")), needs_rust))
}

pub(crate) async fn fetch_json(
    q: &mut QueryBuilder<'_, Postgres>,
    conn: &mut PgConnection,
) -> Result<Vec<Value>> {
    Ok(q.build_query_scalar::<Json<Value>>()
        .persistent(false)
        .fetch_all(conn)
        .await
        .map_err(sqlx_err)?
        .into_iter()
        .map(|Json(v)| v)
        .collect())
}

pub(crate) async fn fetch_one(
    q: &mut QueryBuilder<'_, Postgres>,
    conn: &mut PgConnection,
) -> Result<Option<Value>> {
    Ok(q.build_query_scalar::<Json<Value>>()
        .persistent(false)
        .fetch_optional(conn)
        .await
        .map_err(sqlx_err)?
        .map(|Json(v)| v))
}
