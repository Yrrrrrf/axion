//! Declared column types as [`LogicalType`]s.

use axion_db::contract::{Capabilities, LogicalType};
use std::collections::HashMap;

pub(super) fn declared(
    native: &str,
    nullable: bool,
    custom_types: &HashMap<String, String>,
) -> (String, LogicalType) {
    let upper = native.trim().to_ascii_uppercase();
    let base_name = upper.split('(').next().unwrap_or("").trim();
    let args = upper
        .split_once('(')
        .and_then(|(_, rest)| rest.strip_suffix(')'))
        .map(|rest| rest.split(',').map(str::trim).collect::<Vec<_>>())
        .unwrap_or_default();

    // Handle Turso vector types (F32_BLOB(N), F64_BLOB(N), F16_BLOB(N), F8_BLOB(N), F1BIT_BLOB(N)).
    if base_name.ends_with("_BLOB") {
        let sql = if args.is_empty() {
            base_name.to_owned()
        } else {
            format!("{base_name}({})", args.join(", "))
        };
        let mut ty = LogicalType::new("binary", nullable);
        ty.native = Some(sql.clone());
        return (sql, ty);
    }

    // Handle Turso array syntax (e.g., TEXT[], INTEGER[]).
    if let Some(elem_sql) = upper.strip_suffix("[]") {
        let (_, elem_ty) = declared(elem_sql, true, custom_types);
        let mut ty = LogicalType::new("array", nullable);
        ty.element = Some(Box::new(elem_ty));
        ty.native = Some(upper.clone());
        return (upper, ty);
    }

    // Check registered custom types (CREATE TYPE foo BASE integer ...).
    if let Some(parent) = custom_types.get(base_name) {
        let (_, mut ty) = declared(parent, nullable, &HashMap::new());
        ty.native = Some(upper.clone());
        return (upper, ty);
    }

    let (sql, kind) = match base_name {
        "INTEGER" | "SMALLINT" | "BIGINT" | "TINYINT" | "MEDIUMINT" => (base_name, "integer"),
        "INT" => ("INTEGER", "integer"),
        "TEXT" | "CLOB" | "VARCHAR" | "CHAR" | "NCHAR" | "NVARCHAR" | "INET" => {
            (base_name, "string")
        }
        "REAL" | "FLOAT" | "DOUBLE" | "DOUBLE PRECISION" => (base_name, "number"),
        "JSON" => ("JSON", "json"),
        "JSONB" => ("JSONB", "binary"),
        "UUID" => ("UUID", "uuid"),
        "DATE" => ("DATE", "date"),
        "TIME" => ("TIME", "time"),
        "DATETIME" | "TIMESTAMP" => (base_name, "datetime"),
        "BOOLEAN" | "BOOL" => ("BOOLEAN", "boolean"),
        "BLOB" | "BYTEA" => (base_name, "binary"),
        "DECIMAL" | "NUMERIC" => (base_name, "decimal"),
        "ANY" => ("ANY", "unknown"),
        "" => ("NULL", "unknown"),
        _ if base_name.contains("INT") => ("INTEGER", "integer"),
        _ if ["CHAR", "CLOB", "TEXT"]
            .iter()
            .any(|s| base_name.contains(s)) =>
        {
            ("TEXT", "string")
        }
        _ if ["REAL", "FLOA", "DOUB"]
            .iter()
            .any(|s| base_name.contains(s)) =>
        {
            ("REAL", "number")
        }
        _ if base_name.contains("BLOB") => ("BLOB", "binary"),
        _ => (base_name, "unknown"),
    };

    let sql = if args.is_empty() || !matches!(kind, "number" | "decimal" | "string") {
        sql.to_owned()
    } else {
        format!("{sql}({})", args.join(", "))
    };
    let mut ty = LogicalType::new(kind, nullable);
    ty.native = Some(sql.clone());
    // Like SQLite, every integer is stored in 64 bits, whatever the declared name.
    if kind == "integer" {
        ty.bits = Some(64);
    }
    if kind == "string" {
        ty.max_length = args.first().and_then(|s| s.parse().ok());
    }
    if kind == "decimal" {
        ty.precision = args.first().and_then(|s| s.parse().ok());
        ty.scale = args.get(1).and_then(|s| s.parse().ok());
    }
    (sql, ty)
}

pub(crate) fn enrich_vector_type(ddl: &str, col_name: &str, native: &str) -> String {
    let upper = native.trim().to_ascii_uppercase();
    if upper.ends_with("_BLOB") && !upper.contains('(') {
        let pattern = format!(
            r#"(?i)[,(]\s*["`\[]?{}["`\]]?\s+{}\s*\(\s*(\d+)\s*\)"#,
            regex::escape(col_name),
            regex::escape(&upper),
        );
        if let Ok(re) = regex::Regex::new(&pattern)
            && let Some(caps) = re.captures(ddl)
            && let Some(dim) = caps.get(1)
        {
            return format!("{upper}({})", dim.as_str());
        }
    }
    native.to_owned()
}

/// What this driver supports, as published in the schema graph.
pub(crate) fn capabilities() -> Capabilities {
    Capabilities {
        operations: ["read", "create", "update", "delete"]
            .map(str::to_owned)
            .into(),
        filter_operators: [
            "eq", "ne", "neq", "gt", "gte", "lt", "lte", "like", "ilike", "in", "notin", "isnull",
        ]
        .map(str::to_owned)
        .into(),
        relationships: ["foreign_key", "edge"].map(str::to_owned).into(),
        transactions: true,
        native_queries: true,
        sorting: true,
        projection: true,
        expansion: true,
        unset_fields: false,
        keyset_types: ["integer", "string", "enum", "uuid"]
            .map(str::to_owned)
            .into(),
    }
}
