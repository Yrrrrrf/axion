//! Catalog and pragma reads, and typed access to their cells.

use crate::{error::map_error, query::read::collect_rows};
use axion_db::{engine::EngineError, sql::quote_ident};
use std::collections::{BTreeMap, HashMap};
use turso::{Connection, Value as TursoValue, params::Params};

pub(crate) async fn list_databases(conn: &Connection) -> Result<Vec<String>, EngineError> {
    let (cols, rows) = match collect_rows(conn, "PRAGMA database_list", Params::None).await {
        Ok(res) => res,
        Err(_) => return Ok(vec!["main".into()]),
    };
    if rows.is_empty() {
        return Ok(vec!["main".into()]);
    }
    let idx = cols
        .iter()
        .position(|c| c.eq_ignore_ascii_case("name"))
        .unwrap_or(1);
    let mut names = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(val) = row.get(idx)
            && let Some(name) = as_opt_string(val)
        {
            names.push(name);
        }
    }
    if names.is_empty() {
        names.push("main".into());
    }
    Ok(names)
}

pub(crate) async fn load_custom_types(conn: &Connection) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok((cols, rows)) = collect_rows(conn, "PRAGMA list_types", Params::None).await else {
        return map;
    };
    let Some(t_idx) = cols
        .iter()
        .position(|c| c.eq_ignore_ascii_case("type") || c.eq_ignore_ascii_case("name"))
    else {
        return map;
    };
    let Some(p_idx) = cols
        .iter()
        .position(|c| c.eq_ignore_ascii_case("parent") || c.eq_ignore_ascii_case("base"))
    else {
        return map;
    };
    for row in rows {
        if let (Some(t), Some(p)) = (
            row.get(t_idx).and_then(as_opt_string),
            row.get(p_idx).and_then(as_opt_string),
        ) {
            map.insert(t.to_ascii_uppercase(), p.to_ascii_uppercase());
        }
    }
    map
}

pub(crate) async fn table_columns_pragma(
    conn: &Connection,
    schema: &str,
    table_name: &str,
) -> Result<(Vec<String>, Vec<Vec<TursoValue>>), EngineError> {
    let xinfo = format!(
        "PRAGMA {}.table_xinfo({})",
        quote_ident(schema),
        quote_ident(table_name)
    );
    if let Ok(res) = collect_rows(conn, &xinfo, Params::None).await
        && !res.1.is_empty()
    {
        return Ok(res);
    }
    let info = format!(
        "PRAGMA {}.table_info({})",
        quote_ident(schema),
        quote_ident(table_name)
    );
    collect_rows(conn, &info, Params::None).await
}

pub(crate) async fn target_primary_keys(
    conn: &Connection,
    schema: &str,
    table_name: &str,
) -> Result<Vec<String>, EngineError> {
    let (cols, rows) = table_columns_pragma(conn, schema, table_name).await?;
    let c_name = col_idx(&cols, "name")?;
    let c_pk = col_idx(&cols, "pk")?;
    let mut pk_map: BTreeMap<i64, String> = BTreeMap::new();
    for row in rows {
        let pos = as_i64(&row[c_pk])?;
        if pos > 0 {
            pk_map.insert(pos, as_string(&row[c_name])?);
        }
    }
    Ok(pk_map.into_values().collect())
}

pub(crate) fn col_idx(cols: &[String], target: &str) -> Result<usize, EngineError> {
    cols.iter()
        .position(|c| c.eq_ignore_ascii_case(target))
        .ok_or_else(|| {
            map_error(turso::Error::ConversionFailure(format!(
                "Missing column '{target}' in pragma result"
            )))
        })
}

pub(crate) fn as_string(val: &TursoValue) -> Result<String, EngineError> {
    match val {
        TursoValue::Text(s) => Ok(s.clone()),
        TursoValue::Integer(i) => Ok(i.to_string()),
        TursoValue::Real(f) => Ok(f.to_string()),
        TursoValue::Null => Ok(String::new()),
        TursoValue::Blob(_) => Err(map_error(turso::Error::ConversionFailure(
            "Expected text column, got blob".into(),
        ))),
    }
}

pub(crate) fn as_opt_string(val: &TursoValue) -> Option<String> {
    match val {
        TursoValue::Null => None,
        TursoValue::Text(s) => Some(s.clone()),
        TursoValue::Integer(i) => Some(i.to_string()),
        TursoValue::Real(f) => Some(f.to_string()),
        TursoValue::Blob(_) => None,
    }
}

pub(crate) fn as_i64(val: &TursoValue) -> Result<i64, EngineError> {
    match val {
        TursoValue::Integer(i) => Ok(*i),
        TursoValue::Text(s) => s.parse::<i64>().map_err(|_| {
            map_error(turso::Error::ConversionFailure(format!(
                "Expected integer, got '{s}'"
            )))
        }),
        TursoValue::Null => Ok(0),
        other => Err(map_error(turso::Error::ConversionFailure(format!(
            "Expected integer, got {other:?}"
        )))),
    }
}
