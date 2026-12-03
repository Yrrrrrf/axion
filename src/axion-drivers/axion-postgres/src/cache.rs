//! Per-resource statement metadata (casts, projections) cached across requests.

use crate::{
    decode::{resource_needs_rust_decode, resource_needs_value_decode},
    error::{Result, sqlx_err},
    query::builder::Casts,
};
use axion_db::{
    contract::Resource,
    sql::{qualified, quote_ident},
};
use sqlx::PgConnection;
use std::{
    collections::HashMap,
    sync::{Arc, RwLock},
};

pub(crate) type CastMap = HashMap<String, (String, char)>;

/// Nested `schema -> table -> ResourceMeta` cache for zero-allocation hot-path lookups.
pub(crate) type MetaCache = Arc<RwLock<HashMap<String, HashMap<String, Arc<ResourceMeta>>>>>;

/// Cached routine argument type casts keyed by PostgreSQL `pg_proc.oid`.
pub(crate) type RoutineCache = Arc<RwLock<HashMap<u64, Arc<Vec<String>>>>>;

/// Cached per-resource PostgreSQL execution metadata built once at discovery time.
pub(crate) struct ResourceMeta {
    pub(crate) casts: CastMap,
    pub(crate) quoted_table: Box<str>,
    pub(crate) quoted_columns: HashMap<String, Box<str>>,
    pub(crate) column_index: HashMap<String, usize>,
    /// Precomputed SQL `SELECT` projection that decodes top-level `decimal` (`::text`) and
    /// `binary` (URL-safe base64) directly inside PostgreSQL for zero-parse `RawJson` passthrough.
    pub(crate) select_list: Box<str>,
    /// True only when `RawJson` SQL-side decoding cannot represent a column (top-level `duration`
    /// or nested `array`/`set`/`object`/`tuple`/`union` containing `decimal`/`binary`/`duration`).
    pub(crate) needs_rust_decode: bool,
    /// True when `to_jsonb` outputs (used by `create`/`update` RETURNING or embedded reads) need
    /// Rust-side `decode_record` (any `decimal`, `binary`, or `duration` column).
    pub(crate) needs_value_decode: bool,
    pub(crate) pk_lookup_raw_sql: Option<Arc<str>>,
    pub(crate) pk_delete_sql: Option<Arc<str>>,
    pub(crate) default_list_raw_sql: Option<Arc<str>>,
}

impl ResourceMeta {
    pub(crate) fn build(resource: &Resource, casts: CastMap) -> Self {
        let quoted_table: Box<str> = qualified(&resource.schema, &resource.name).into_boxed_str();
        let mut quoted_columns = HashMap::with_capacity(resource.columns.len());
        let mut column_index = HashMap::with_capacity(resource.columns.len());
        for (idx, col) in resource.columns.iter().enumerate() {
            quoted_columns.insert(col.name.clone(), quote_ident(&col.name).into_boxed_str());
            column_index.insert(col.name.clone(), idx);
        }
        let needs_rust_decode = resource_needs_rust_decode(resource);
        let needs_value_decode = resource_needs_value_decode(resource);

        let select_list: Box<str> = if resource.columns.is_empty() {
            "*".into()
        } else {
            resource
                .columns
                .iter()
                .map(|col| {
                    let qcol = quoted_columns
                        .get(&col.name)
                        .map(Box::as_ref)
                        .unwrap_or("*");
                    match col.logical_type.kind.as_str() {
                        "decimal" => format!("{qcol}::text AS {qcol}"),
                        "binary" => format!(
                            "translate(replace(encode({qcol}, 'base64'), E'\\n', ''), '+/', '-_') AS {qcol}"
                        ),
                        _ => qcol.to_owned(),
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
                .into_boxed_str()
        };

        let (pk_lookup_raw_sql, pk_delete_sql) = if resource.primary_key_columns.len() == 1 {
            let pk_name = &resource.primary_key_columns[0];
            if let (Some((pk_cast, _)), Some(qpk)) =
                (casts.get(pk_name), quoted_columns.get(pk_name))
            {
                let delete_sql: Arc<str> =
                    format!("DELETE FROM {quoted_table} WHERE {qpk} = $1::{pk_cast}").into();
                let lookup_sql = (!needs_rust_decode).then(|| {
                    Arc::<str>::from(format!(
                        "SELECT pg_catalog.row_to_json(t)::text FROM (SELECT {select_list} FROM {quoted_table} WHERE {qpk} = $1::{pk_cast} LIMIT 1) AS t"
                    ))
                });
                (lookup_sql, Some(delete_sql))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        let default_list_raw_sql = (!needs_rust_decode).then(|| {
            let order_by = if resource.primary_key_columns.is_empty() {
                String::new()
            } else {
                let cols: Vec<String> = resource
                    .primary_key_columns
                    .iter()
                    .map(|c| {
                        let q = quoted_columns
                            .get(c)
                            .map(Box::as_ref)
                            .map(std::borrow::Cow::Borrowed)
                            .unwrap_or_else(|| std::borrow::Cow::Owned(quote_ident(c)));
                        format!("{quoted_table}.{q} ASC")
                    })
                    .collect();
                format!(" ORDER BY {}", cols.join(", "))
            };
            Arc::<str>::from(format!(
                "SELECT coalesce(pg_catalog.json_agg(t), '[]'::json)::text FROM (SELECT {select_list} FROM {quoted_table}{order_by} LIMIT $1 OFFSET $2) AS t"
            ))
        });

        Self {
            casts,
            quoted_table,
            quoted_columns,
            column_index,
            select_list,
            needs_rust_decode,
            needs_value_decode,
            pk_lookup_raw_sql,
            pk_delete_sql,
            default_list_raw_sql,
        }
    }
}

pub(crate) async fn resolve_meta(
    conn: &mut PgConnection,
    resource: &Resource,
    cache: &MetaCache,
) -> Result<Arc<ResourceMeta>> {
    if let Some(meta) = cache
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(resource.schema.as_str())
        .and_then(|tables| tables.get(resource.name.as_str()))
        .cloned()
    {
        return Ok(meta);
    }
    let fresh_casts = casts(conn, resource).await?;
    let meta = Arc::new(ResourceMeta::build(resource, fresh_casts));
    cache
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .entry(resource.schema.clone())
        .or_default()
        .insert(resource.name.clone(), meta.clone());
    Ok(meta)
}

pub(crate) async fn casts(conn: &mut PgConnection, resource: &Resource) -> Result<Casts> {
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT a.attname::text, pn.nspname::text, pt.typname::text, pt.typdelim::text
         FROM pg_catalog.pg_attribute a
         JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
         JOIN pg_catalog.pg_type pt ON pt.oid = a.atttypid
         JOIN pg_catalog.pg_namespace pn ON pn.oid = pt.typnamespace
         WHERE n.nspname = $1 AND c.relname = $2 AND a.attnum > 0 AND NOT a.attisdropped",
    )
    .bind(&resource.schema)
    .bind(&resource.name)
    .fetch_all(conn)
    .await
    .map_err(sqlx_err)?;
    Ok(rows
        .into_iter()
        .map(|(field, namespace, name, delimiter)| {
            (
                field,
                (
                    qualified(&namespace, &name),
                    delimiter.chars().next().unwrap_or(','),
                ),
            )
        })
        .collect())
}
