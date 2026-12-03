//! Declared SQLite types as [`LogicalType`]s.

use axion_db::contract::{Capabilities, LogicalType};

pub(crate) fn declared(native: &str, nullable: bool) -> (String, LogicalType) {
    let native = native.trim().to_ascii_uppercase();
    let name = native.split('(').next().unwrap_or("").trim();
    let args = native
        .split_once('(')
        .and_then(|(_, args)| args.strip_suffix(')'))
        .map(|args| args.split(',').map(str::trim).collect::<Vec<_>>())
        .unwrap_or_default();
    let (sql, kind) = match name {
        "INTEGER" | "SMALLINT" | "BIGINT" => (name, "integer"),
        "INT" => ("INTEGER", "integer"),
        "TEXT" | "CLOB" | "VARCHAR" | "CHAR" | "NCHAR" | "NVARCHAR" => (name, "string"),
        "REAL" | "FLOAT" | "DOUBLE" | "DOUBLE PRECISION" => (name, "number"),
        "JSON" => ("JSON", "json"),
        "DATE" => ("DATE", "date"),
        "TIME" => ("TIME", "time"),
        "DATETIME" | "TIMESTAMP" => (name, "datetime"),
        "BOOLEAN" => ("BOOLEAN", "boolean"),
        "BLOB" => ("BLOB", "binary"),
        "DECIMAL" | "NUMERIC" => (name, "decimal"),
        _ if name.contains("INT") => ("INTEGER", "integer"),
        _ if ["CHAR", "CLOB", "TEXT"].iter().any(|s| name.contains(s)) => ("TEXT", "string"),
        _ if ["REAL", "FLOA", "DOUB"].iter().any(|s| name.contains(s)) => ("REAL", "number"),
        "" => ("NULL", "unknown"),
        _ if name.contains("BLOB") => ("NULL", "unknown"),
        _ => ("NUMERIC", "decimal"),
    };
    let sql = if args.is_empty() || !matches!(kind, "number" | "decimal" | "string") {
        sql.to_owned()
    } else {
        format!("{sql}({})", args.join(", "))
    };
    let mut ty = LogicalType::new(kind, nullable);
    ty.native = Some(sql.clone());
    // SQLite stores every integer in 64 bits, whatever the declared name.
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
