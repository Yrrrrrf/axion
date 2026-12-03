//! Calling functions and procedures, and decoding what they return.

use crate::{
    cache::RoutineCache,
    decode::{decode_column, duration_json},
    discover::routines::routine_arg_casts,
    error::{Result, sqlx_err},
    query::{
        builder::{bind_typed, sql_value},
        read::{fetch_json, fetch_one},
    },
};
use axion_db::{
    contract::{LogicalType, Routine},
    engine::EngineError,
    sql::{qualified, quote_ident},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE};
use serde_json::{Map, Value};
use sqlx::{PgConnection, QueryBuilder, Row, ValueRef, postgres::PgRow, types::Json};
use std::sync::Arc;

#[tracing::instrument(skip_all, fields(routine = %routine.name))]
pub(crate) async fn invoke_with_cache(
    conn: &mut PgConnection,
    routine: &Routine,
    arguments: Value,
    cache: &RoutineCache,
) -> Result<Value> {
    if !routine.supported || routine.object_type == "trigger" {
        return Err(EngineError::unsupported("Routine invocation unsupported"));
    }
    let id = routine
        .native_id
        .ok_or_else(|| EngineError::invalid("Routine has no PostgreSQL identity"))?;
    let casts = if let Some(cached) = cache
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&id)
        .cloned()
    {
        cached
    } else {
        let fresh = Arc::new(routine_arg_casts(conn, id, &routine.schema, &routine.name).await?);
        cache
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, fresh.clone());
        fresh
    };
    if casts.len() != routine.parameters.len() {
        return Err(EngineError::invalid_record(
            "PostgreSQL routine signature changed",
        ));
    }
    let args = arguments
        .as_object()
        .ok_or_else(|| EngineError::invalid("Expected routine arguments object"))?;
    if args.keys().any(|arg| {
        !routine
            .parameters
            .iter()
            .any(|p| p.name == *arg && matches!(p.mode.as_str(), "IN" | "INOUT"))
    }) {
        return Err(EngineError::invalid("Unknown routine argument"));
    }
    let proc = routine.object_type == "procedure";
    let many = routine.returns_set;
    let result = if many {
        routine
            .result_type
            .element
            .as_deref()
            .ok_or_else(|| EngineError::invalid_record("Missing set result type"))?
    } else {
        &routine.result_type
    };
    let object = result.kind == "object";
    let void = routine.return_type.as_deref() == Some("void") && !object;
    let mut q = QueryBuilder::new(if proc {
        "CALL "
    } else if void {
        "SELECT "
    } else if object {
        "SELECT pg_catalog.to_jsonb(axion_result.*) FROM "
    } else if many {
        "SELECT COALESCE(pg_catalog.to_jsonb(axion_result.value), 'null'::jsonb) FROM "
    } else {
        "SELECT COALESCE(pg_catalog.to_jsonb("
    });
    q.push(qualified(&routine.schema, &routine.name)).push("(");
    let mut omitted = false;
    let mut first = true;
    for (p, native) in routine.parameters.iter().zip(casts.iter()) {
        let value = match p.mode.as_str() {
            "OUT" | "TABLE" if proc => None,
            "OUT" | "TABLE" => continue,
            "IN" | "INOUT" => match args.get(&p.name) {
                Some(value) => Some(value),
                None if p.has_default => {
                    omitted = true;
                    continue;
                }
                None => return Err(EngineError::invalid(format!("Missing argument {}", p.name))),
            },
            _ => {
                return Err(EngineError::unsupported(
                    "Routine parameter mode unsupported",
                ));
            }
        };
        if !first {
            q.push(", ");
        }
        first = false;
        if omitted {
            let name = p
                .native_name
                .as_deref()
                .filter(|name| !name.is_empty())
                .ok_or_else(|| {
                    EngineError::invalid("Cannot skip an unnamed positional argument")
                })?;
            q.push(quote_ident(name)).push(" => ");
        }
        let mut leaf = &p.logical_type;
        while let Some(tp) = leaf.element.as_deref().filter(|_| leaf.kind == "array") {
            leaf = tp
        }
        let delim = if leaf.native.as_deref() == Some("box") {
            ';'
        } else {
            ','
        };
        let value = value
            .map(|v| sql_value(v, &p.logical_type, false, delim))
            .transpose()?
            .flatten();
        bind_typed(&mut q, native, value);
    }
    q.push(")");

    if proc {
        let row = q
            .build()
            .persistent(false)
            .fetch_optional(conn)
            .await
            .map_err(sqlx_err)?;
        if routine.output_fields.is_empty() {
            return Ok(Value::Null);
        }
        let row = row.ok_or_else(|| EngineError::invalid_record("Missing procedure result"))?;
        return proc_result(&row, result);
    }
    if void {
        q.build()
            .persistent(false)
            .execute(conn)
            .await
            .map_err(sqlx_err)?;
        return Ok(Value::Null);
    }
    if object {
        q.push(" AS axion_result");
    } else if many {
        q.push(" AS axion_result(value)");
    } else {
        q.push("), 'null'::jsonb)");
    }
    if many {
        Ok(Value::Array(
            fetch_json(&mut q, conn)
                .await?
                .into_iter()
                .map(|row| decode_column(row, result))
                .collect::<Result<_>>()?,
        ))
    } else {
        decode_column(
            fetch_one(&mut q, conn).await?.unwrap_or(Value::Null),
            result,
        )
    }
}

fn proc_result(row: &PgRow, result: &LogicalType) -> Result<Value> {
    let mut values = Map::new();
    for (index, (name, tp)) in result.fields.iter().enumerate() {
        values.insert(name.clone(), proc_cell(row, index, tp)?);
    }
    Ok(Value::Object(values))
}

fn proc_cell(row: &PgRow, index: usize, tp: &LogicalType) -> Result<Value> {
    let raw = row.try_get_raw(index).map_err(sqlx_err)?;
    if raw.is_null() {
        return Ok(Value::Null);
    }
    let bytes = raw
        .as_bytes()
        .map_err(|_| EngineError::invalid_record("Invalid procedure result"))?;
    macro_rules! get {
        ($t:ty) => {
            row.try_get_unchecked::<$t, _>(index).map_err(sqlx_err)?
        };
    }
    Ok(match tp.kind.as_str() {
        "boolean" => Value::from(get!(bool)),
        "integer" => match bytes.len() {
            2 => Value::from(get!(i16)),
            4 => Value::from(get!(i32)),
            8 => Value::from(get!(i64)),
            _ => {
                return Err(EngineError::invalid_record(
                    "Unexpected PostgreSQL integer width",
                ));
            }
        },
        "number" => match bytes.len() {
            4 => Value::from(f64::from(get!(f32))),
            8 => Value::from(get!(f64)),
            _ => {
                return Err(EngineError::invalid_record(
                    "Unexpected PostgreSQL float width",
                ));
            }
        },
        "decimal" => Value::String(get!(sqlx::types::BigDecimal).to_string()),
        "uuid" => Value::String(get!(uuid::Uuid).to_string()),
        "date" => Value::String(get!(chrono::NaiveDate).to_string()),
        "time" => Value::String(get!(chrono::NaiveTime).format("%H:%M:%S%.6f").to_string()),
        "datetime" => {
            if tp
                .native
                .as_deref()
                .is_some_and(|native| native == "timestamptz" || native.contains("with time zone"))
            {
                Value::String(get!(chrono::DateTime<chrono::Utc>).to_rfc3339())
            } else {
                Value::String(
                    get!(chrono::NaiveDateTime)
                        .format("%Y-%m-%dT%H:%M:%S%.6f")
                        .to_string(),
                )
            }
        }
        "binary" => Value::String(URL_SAFE.encode(get!(Vec<u8>))),
        "json" => get!(Json<Value>).0,
        "duration" => {
            let i = get!(sqlx::postgres::types::PgInterval);
            duration_json(i64::from(i.months), i64::from(i.days), i.microseconds)?
        }
        "array" => Value::Array(proc_array(row, index, tp)?),
        "object" => {
            return Err(EngineError::unsupported(
                "Composite procedure output requires a PostgreSQL codec",
            ));
        }
        _ => Value::String(get!(String)),
    })
}

fn proc_array(row: &PgRow, index: usize, tp: &LogicalType) -> Result<Vec<Value>> {
    let element = tp
        .element
        .as_deref()
        .ok_or_else(|| EngineError::invalid_record("Missing array element type"))?;
    let native = element.native.as_deref().unwrap_or_default();
    macro_rules! get {
        ($t:ty, $f:expr) => {
            row.try_get_unchecked::<Vec<Option<$t>>, _>(index)
                .map_err(sqlx_err)?
                .into_iter()
                .map(|v| v.map($f).unwrap_or(Value::Null))
                .collect()
        };
    }
    Ok(match element.kind.as_str() {
        "boolean" => get!(bool, Value::from),
        "integer" if matches!(native, "smallint" | "int2") => get!(i16, Value::from),
        "integer" if matches!(native, "bigint" | "int8") => get!(i64, Value::from),
        "integer" => get!(i32, Value::from),
        "number" if matches!(native, "real" | "float4") => get!(f32, |v| Value::from(f64::from(v))),
        "number" => get!(f64, Value::from),
        "decimal" => get!(sqlx::types::BigDecimal, |v| Value::String(v.to_string())),
        "json" => get!(Json<Value>, |v| v.0),
        "uuid" => get!(uuid::Uuid, |v| Value::String(v.to_string())),
        "binary" => get!(Vec<u8>, |v| Value::String(URL_SAFE.encode(v))),
        "string" => get!(String, Value::from),
        _ => {
            return Err(EngineError::unsupported(
                "Unsupported procedure output array element",
            ));
        }
    })
}
