//! PostgreSQL types as [`LogicalType`]s, and the driver's capabilities.

use crate::{discover::queries::TypeRow, error::invalid};
use axion_db::{
    contract::{Capabilities, LogicalType},
    engine::EngineError,
    sql::{names, qualified},
};
use std::collections::HashMap;

pub(crate) fn relational_capabilities(postgres: bool) -> Capabilities {
    let mut operations = names(&["read", "create", "update", "delete"]);
    if postgres {
        operations.push("invoke".into());
    }
    Capabilities {
        operations,
        filter_operators: names(&[
            "eq", "ne", "neq", "gt", "gte", "lt", "lte", "like", "ilike", "in", "notin", "isnull",
        ]),
        relationships: names(&["foreign_key", "edge"]),
        transactions: true,
        native_queries: true,
        sorting: true,
        projection: true,
        expansion: true,
        unset_fields: false,
        keyset_types: names(&[
            "integer", "string", "enum", "uuid", "decimal", "date", "datetime", "time", "boolean",
        ]),
    }
}

#[derive(Default)]
pub(crate) struct Types {
    pub(crate) rows: HashMap<i64, TypeRow>,
    pub(crate) enum_values: HashMap<i64, Vec<String>>,
    pub(crate) fields: HashMap<i64, Vec<(String, i64)>>,
}

fn modifiers(native: &str) -> Vec<i32> {
    native
        .split_once('(')
        .and_then(|(_, tail)| tail.split_once(')'))
        .map(|(values, _)| {
            values
                .split(',')
                .filter_map(|n| n.trim().parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Bits of a PostgreSQL integer type, by its name.
fn integer_bits(name: &str) -> Option<u8> {
    match name.to_ascii_lowercase().as_str() {
        "int2" | "smallint" | "smallserial" => Some(16),
        "int4" | "integer" | "int" | "serial" => Some(32),
        "int8" | "bigint" | "bigserial" => Some(64),
        _ => None,
    }
}

fn scalar_kind(native: &str) -> &'static str {
    let native = native.to_ascii_lowercase();
    match native.as_str() {
        "smallint" | "integer" | "bigint" | "int2" | "int4" | "int8" | "int" | "serial"
        | "bigserial" => "integer",
        "real" | "double precision" | "float4" | "float8" => "number",
        "text" => "string",
        "boolean" | "bool" => "boolean",
        "date" => "date",
        "interval" => "duration",
        "uuid" => "uuid",
        "json" | "jsonb" => "json",
        "bytea" => "binary",
        s if s.starts_with("numeric") || s.starts_with("decimal") => "decimal",
        s if s.starts_with("character") || s.starts_with("char") || s.starts_with("varchar") => {
            "string"
        }
        s if s.starts_with("timestamp") => "datetime",
        s if s.starts_with("time") => "time",
        _ => "unknown",
    }
}

fn reflected_native(row: &TypeRow, formatted: &str) -> String {
    // This mirrors reflected DDL spelling for graph compatibility. It is display metadata,
    // and is never reused as a free-form cast fragment by the executor.
    let args = modifiers(formatted);
    let len = args.first();
    let with_len = |name: &str| len.map_or_else(|| name.to_owned(), |n| format!("{name}({n})"));
    match row.name.as_str() {
        "varchar" => with_len("VARCHAR"),
        "name" => "VARCHAR".into(),
        "bpchar" => with_len("CHAR"),
        "numeric" if args.len() == 2 => format!("NUMERIC({}, {})", args[0], args[1]),
        "numeric" => "NUMERIC".into(),
        "timestamp" => format!("{} WITHOUT TIME ZONE", with_len("TIMESTAMP")),
        "timestamptz" => format!("{} WITH TIME ZONE", with_len("TIMESTAMP")),
        "time" => format!("{} WITHOUT TIME ZONE", with_len("TIME")),
        "timetz" => format!("{} WITH TIME ZONE", with_len("TIME")),
        "interval" => {
            let suffix = formatted.strip_prefix("interval").unwrap_or_default();
            match suffix.split_once('(') {
                Some((head, tail)) => format!("INTERVAL{} ({tail}", head.trim_end()),
                None => format!("INTERVAL{suffix}"),
            }
        }
        "bit" => format!("BIT({})", len.copied().unwrap_or(1)),
        "varbit" => with_len("BIT VARYING"),
        "citext" => "CITEXT".into(),
        _ if row.schema != "pg_catalog" => formatted.to_owned(),
        _ => formatted.to_ascii_uppercase(),
    }
}

impl Types {
    pub(crate) fn get(&self, oid: i64) -> Result<&TypeRow, EngineError> {
        self.rows
            .get(&oid)
            .ok_or_else(|| invalid(format!("Unknown PostgreSQL type OID {oid}")))
    }
    pub(crate) fn cast(&self, oid: i64) -> Result<String, EngineError> {
        let t = self.get(oid)?;
        if t.array() {
            Ok(format!("{}[]", self.cast(t.element)?))
        } else if t.schema == "pg_catalog" {
            Ok(t.native.clone())
        } else {
            Ok(qualified(&t.schema, &t.name))
        }
    }
    pub(crate) fn column(
        &self,
        oid: i64,
        display: &str,
        nullable: bool,
    ) -> Result<LogicalType, EngineError> {
        let t = self.get(oid)?;
        if t.kind == "e" {
            return Ok(LogicalType {
                kind: "enum".into(),
                nullable,
                values: self.enum_values.get(&oid).cloned().unwrap_or_default(),
                native: Some(display.into()),
                native_namespace: (!t.visible).then(|| t.schema.clone()),
                ..Default::default()
            });
        }
        if t.kind == "d" && t.base != 0 {
            // Domain typemods are enforced by PostgreSQL; the graph reflects the base
            // logical kind without publishing the domain's size constraints.
            let mut base = self.column(t.base, &self.get(t.base)?.native, nullable)?;
            base.native = Some(display.into());
            base.native_namespace = (!t.visible).then(|| t.schema.clone());
            return Ok(base);
        }
        if t.array() {
            let display = display
                .strip_suffix("[]")
                .unwrap_or(&self.get(t.element)?.native);
            let inner = self.column(t.element, display, true)?;
            let native = Some(format!("{}[]", inner.native.as_deref().unwrap_or(display)));
            return Ok(LogicalType {
                kind: "array".into(),
                nullable,
                element: Some(Box::new(inner)),
                native,
                ..Default::default()
            });
        }
        let native = reflected_native(t, display);
        let args = modifiers(display);
        Ok(LogicalType {
            kind: if t.name == "citext" {
                "string"
            } else {
                scalar_kind(&native)
            }
            .into(),
            nullable,
            max_length: if matches!(t.name.as_str(), "varchar" | "bpchar") {
                args.first().and_then(|&n| u64::try_from(n).ok())
            } else {
                None
            },
            precision: if t.name == "numeric" {
                args.first().copied()
            } else {
                None
            },
            scale: if t.name == "numeric" {
                args.get(1).copied()
            } else {
                None
            },
            bits: integer_bits(&t.name),
            native: Some(native),
            ..Default::default()
        })
    }
    pub(crate) fn routine(
        &self,
        oid: i64,
        seen: &mut Vec<i64>,
    ) -> Result<LogicalType, EngineError> {
        let t = self.get(oid)?;
        if seen.contains(&oid) {
            return Ok(LogicalType {
                native: Some(t.native.clone()),
                native_namespace: Some(t.schema.clone()),
                ..Default::default()
            });
        }
        seen.push(oid);
        let result = if t.kind == "e" {
            LogicalType {
                kind: "enum".into(),
                values: self.enum_values.get(&oid).cloned().unwrap_or_default(),
                native: Some(self.cast(oid)?),
                native_namespace: Some(t.schema.clone()),
                ..Default::default()
            }
        } else if t.kind == "d" && t.base != 0 {
            let mut result = self.routine(t.base, seen)?;
            result.native = Some(self.cast(oid)?);
            result.native_namespace = Some(t.schema.clone());
            result
        } else if t.array() {
            LogicalType {
                kind: "array".into(),
                element: Some(Box::new(self.routine(t.element, seen)?)),
                native: Some(t.native.clone()),
                ..Default::default()
            }
        } else if t.relation != 0 {
            let fields = self
                .fields
                .get(&t.relation)
                .into_iter()
                .flatten()
                .map(|(name, oid)| Ok((name.clone(), self.routine(*oid, seen)?)))
                .collect::<Result<Vec<_>, EngineError>>()?;
            LogicalType {
                kind: "object".into(),
                fields,
                native: Some(self.cast(oid)?),
                ..Default::default()
            }
        } else {
            LogicalType {
                kind: scalar_kind(&t.native).into(),
                bits: integer_bits(&t.native),
                native: Some(t.native.clone()),
                ..Default::default()
            }
        };
        seen.pop();
        Ok(result)
    }
}
