//! Functions and procedures as [`Routine`]s.

use crate::{
    discover::{queries::RoutineRow, types::Types},
    error::sqlx_err,
};
use axion_db::{
    contract::{LogicalType, Routine, RoutineParameter},
    engine::EngineError,
    sql::{hash_prefix, qualified},
};
use std::collections::BTreeSet;

pub(crate) fn make_routine(
    row: RoutineRow,
    types: &Types,
    diagnostics: &mut Vec<String>,
) -> Result<Routine, EngineError> {
    fn input_supported(t: &LogicalType) -> bool {
        match t.kind.as_str() {
            "object" => false,
            "array" => t.element.as_deref().is_some_and(input_supported),
            _ => true,
        }
    }
    let arg_mode = |i: usize| {
        row.arg_modes
            .as_ref()
            .and_then(|m| m.get(i))
            .map(String::as_str)
            .unwrap_or("i")
    };
    let default_indices: BTreeSet<usize> = (0..row.arg_oids.len())
        .filter(|&i| matches!(arg_mode(i), "i" | "b" | "v"))
        .rev()
        .take(row.defaults as usize)
        .collect();
    let parameters = row
        .arg_oids
        .iter()
        .enumerate()
        .map(|(i, &oid)| {
            let native_name = row
                .arg_names
                .as_ref()
                .and_then(|names| names.get(i))
                .cloned();
            Ok(RoutineParameter {
                name: native_name
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("arg_{}", i + 1)),
                r#type: types.cast(oid)?,
                mode: match arg_mode(i) {
                    "i" => "IN",
                    "o" => "OUT",
                    "b" => "INOUT",
                    "v" => "VARIADIC",
                    "t" => "TABLE",
                    m => {
                        return Err(EngineError::invalid(format!(
                            "Unknown PostgreSQL routine argument mode {m}"
                        )));
                    }
                }
                .into(),
                has_default: default_indices.contains(&i),
                default_value: None,
                logical_type: types.routine(oid, &mut Vec::new())?,
                native_name,
            })
        })
        .collect::<Result<Vec<_>, EngineError>>()?;
    let mut result = types.routine(row.return_oid, &mut Vec::new())?;
    let return_type = types.get(row.return_oid)?;
    let object_type = match (row.kind.as_str(), return_type.name.as_str()) {
        ("p", _) => "procedure",
        (_, "trigger" | "event_trigger") => "trigger",
        _ => "function",
    };
    let outputs: Vec<RoutineParameter> = parameters
        .iter()
        .filter(|p| matches!(p.mode.as_str(), "OUT" | "INOUT" | "TABLE"))
        .cloned()
        .collect();
    let kind = match row.kind.as_str() {
        "a" => "aggregate",
        "w" => "window",
        _ if !outputs.is_empty() || result.kind == "object" => "table",
        _ if row.returns_set => "set",
        _ => "scalar",
    };
    let casts = row
        .input_oids
        .into_iter()
        .map(|oid| types.cast(oid))
        .collect::<Result<Vec<_>, _>>()?;
    let signature = hash_prefix(
        &format!("{}.{}:{}", row.schema, row.name, casts.join(",")),
        16,
    );
    let supported = matches!(row.kind.as_str(), "f" | "p")
        && object_type != "trigger"
        && (return_type.name != "record" || !outputs.is_empty())
        && parameters.iter().all(|p| {
            p.mode != "VARIADIC"
                && (!matches!(p.mode.as_str(), "IN" | "INOUT") || input_supported(&p.logical_type))
        });
    if !supported {
        diagnostics.push(format!(
            "Routine {}.{}:{signature} retained as metadata; invocation unsupported",
            row.schema, row.name
        ));
    }
    if !outputs.is_empty() {
        result = LogicalType {
            kind: "object".into(),
            fields: outputs
                .iter()
                .map(|p| (p.name.clone(), p.logical_type.clone()))
                .collect(),
            native: result.native,
            ..Default::default()
        };
    }
    if row.returns_set {
        result = LogicalType {
            kind: "array".into(),
            nullable: false,
            native: result.native.clone(),
            element: Some(Box::new(result)),
            ..Default::default()
        };
    }
    Ok(Routine {
        schema: row.schema,
        name: row.name,
        r#type: kind.into(),
        object_type: object_type.into(),
        parameters,
        return_type: Some(return_type.native.clone()),
        is_strict: row.strict,
        description: row.description,
        signature_id: signature,
        identity_arguments: row.identity_arguments,
        result_type: result,
        output_fields: outputs,
        supported,
        volatility: match row.volatility.as_str() {
            "i" => "immutable",
            "s" => "stable",
            "v" => "volatile",
            _ => "unknown",
        }
        .into(),
        native_id: Some(row.oid as u64),
        returns_set: row.returns_set,
        native_defaults: row.native_defaults,
        extension: row.extension,
        permissions: None,
    })
}

/// Resolve the real PostgreSQL arg types by OID and quote each identifier component.
/// Function metadata is never interpolated into executable SQL type syntax.
pub(crate) async fn routine_arg_casts(
    conn: &mut sqlx::PgConnection,
    oid: u64,
    schema: &str,
    name: &str,
) -> Result<Vec<String>, EngineError> {
    let oid =
        i64::try_from(oid).map_err(|_| EngineError::invalid("Invalid PostgreSQL routine OID"))?;
    let args:Vec<(String,String)>=sqlx::query_as(r#"
        SELECT tn.nspname::text,t.typname::text
        FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid=p.pronamespace
        CROSS JOIN LATERAL unnest(COALESCE(p.proallargtypes,p.proargtypes::oid[])) WITH ORDINALITY AS a(type_oid,pos)
        JOIN pg_catalog.pg_type t ON t.oid=a.type_oid
        JOIN pg_catalog.pg_namespace tn ON tn.oid=t.typnamespace
        WHERE p.oid::bigint=$1 AND n.nspname=$2 AND p.proname=$3
        ORDER BY a.pos
    "#).bind(oid).bind(schema).bind(name).fetch_all(conn).await.map_err(sqlx_err)?;
    Ok(args
        .into_iter()
        .map(|(schema, name)| qualified(&schema, &name))
        .collect())
}
