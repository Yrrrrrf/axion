//! Binding values with their PostgreSQL casts, and record identities.

use crate::error::{Result, invalid};
use axion_db::{
    contract::{LogicalType, Resource},
    sql::qualified,
};
use base64::{
    Engine as _,
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
};
use serde_json::Value;
use sqlx::{Postgres, QueryBuilder};
use std::collections::HashMap;

pub(crate) type Fields<'a> = &'a [(String, Value)];

pub(crate) type Casts = HashMap<String, (String, char)>;

pub(crate) const ROW: &str = "axion_row";

pub(crate) const SOURCE: &str = "axion_source";

pub(crate) const EDGE: &str = "axion_edge";

pub(crate) fn sql_value(
    value: &Value,
    tp: &LogicalType,
    json_null: bool,
    delim: char,
) -> Result<Option<String>> {
    if value.is_null() {
        return Ok((json_null && tp.kind == "json").then(|| "null".into()));
    }
    Ok(Some(match tp.kind.as_str() {
        "binary" => {
            let encoded = value
                .as_str()
                .ok_or_else(|| invalid("Expected base64 bytes"))?;
            let data = URL_SAFE
                .decode(encoded)
                .or_else(|_| URL_SAFE_NO_PAD.decode(encoded))
                .map_err(|_| invalid("Invalid base64 bytes"))?;
            let mut hex = String::from("\\x");
            use std::fmt::Write;
            for byte in data {
                write!(hex, "{byte:02x}").expect("writing to String cannot fail");
            }
            hex
        }
        "array" => array_literal(value, tp, json_null, delim)?,
        "duration" => {
            let micros = axion_db::validation::duration_to_micros(value)
                .ok_or_else(|| invalid("Invalid interval value"))?;
            format!(
                "{} days {} microseconds",
                micros / 86_400_000_000,
                micros % 86_400_000_000
            )
        }
        "json" | "object" => value.to_string(),
        _ => value
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| value.to_string()),
    }))
}

pub(crate) fn array_literal(
    value: &Value,
    tp: &LogicalType,
    json_null: bool,
    delim: char,
) -> Result<String> {
    let items = value.as_array().ok_or_else(|| invalid("Expected array"))?;
    let element = tp
        .element
        .as_deref()
        .ok_or_else(|| invalid("Missing array element type"))?;
    let mut out = String::from("{");
    for (i, value) in items.iter().enumerate() {
        if i != 0 {
            out.push(delim);
        }
        if element.kind == "array" {
            out.push_str(&array_literal(value, element, json_null, delim)?);
        } else if let Some(value) = sql_value(value, element, json_null, delim)? {
            out.push('"');
            for c in value.chars() {
                if c == '\\' || c == '"' {
                    out.push('\\');
                }
                out.push(c);
            }
            out.push('"');
        } else {
            out.push_str("NULL");
        }
    }
    out.push('}');
    Ok(out)
}

pub(crate) fn bind_typed(q: &mut QueryBuilder<'_, Postgres>, native: &str, value: Option<String>) {
    q.push("CAST(")
        .push_bind(value)
        .push(" AS ")
        .push(native)
        .push(")");
}

pub(crate) fn bind_col(
    q: &mut QueryBuilder<'_, Postgres>,
    resource: &Resource,
    casts: &Casts,
    field: &str,
    value: &Value,
    json_null: bool,
) -> Result<()> {
    let tp = &resource
        .column(field)
        .ok_or_else(|| invalid("Unknown field"))?
        .logical_type;
    let (cast, delimiter) = casts
        .get(field)
        .ok_or_else(|| invalid("Unknown PostgreSQL field"))?;
    bind_typed(q, cast, sql_value(value, tp, json_null, *delimiter)?);
    Ok(())
}

pub(crate) fn identities(
    q: &mut QueryBuilder<'_, Postgres>,
    resource: &Resource,
    casts: &Casts,
    alias: &str,
    identity: Fields<'_>,
) -> Result<()> {
    for (field, value) in identity {
        q.push(" AND ").push(qualified(alias, field)).push(" = ");
        bind_col(q, resource, casts, field, value, false)?;
    }
    Ok(())
}

pub(crate) fn complete_identity(resource: &Resource, identity: Fields<'_>) -> Result<()> {
    if identity.is_empty()
        || identity.len() != resource.primary_key_columns.len()
        || resource
            .primary_key_columns
            .iter()
            .any(|k| !identity.iter().any(|(name, v)| name == k && !v.is_null()))
    {
        return Err(invalid("Complete identity required"));
    }
    Ok(())
}
