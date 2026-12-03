//! SQL Server types as [`LogicalType`]s, and the driver's capabilities.

use axion_db::{
    contract::{Capabilities, LogicalType},
    sql::names,
};

pub(crate) fn mssql_capabilities() -> Capabilities {
    Capabilities {
        operations: names(&["read", "create", "update", "delete"]),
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
        keyset_types: names(&["integer", "string", "uuid", "decimal", "date"]),
    }
}

/// Map a SQL Server base type name and catalog metadata to a contract 1.1 [`LogicalType`].
pub(crate) fn map_sql_type(
    type_name: &str,
    nullable: bool,
    max_length: i16,
    precision: u8,
    scale: u8,
) -> LogicalType {
    let lower = type_name.to_ascii_lowercase();
    let kind = match lower.as_str() {
        "bit" => "boolean",
        "tinyint" | "smallint" | "int" | "bigint" => "integer",
        "real" | "float" => "number",
        "decimal" | "numeric" | "money" | "smallmoney" => "decimal",
        "char" | "nchar" | "varchar" | "nvarchar" | "text" | "ntext" | "xml" | "sysname" => {
            "string"
        }
        "uniqueidentifier" => "uuid",
        "date" => "date",
        "time" => "time",
        "datetime" | "datetime2" | "smalldatetime" | "datetimeoffset" => "datetime",
        "binary" | "varbinary" | "image" | "timestamp" | "rowversion" => "binary",
        _ => "unknown",
    };

    let char_max = match lower.as_str() {
        "nchar" | "nvarchar" if max_length > 0 => Some((max_length as u64) / 2),
        "char" | "varchar" if max_length > 0 => Some(max_length as u64),
        _ => None,
    };

    let (prec, sc) = if kind == "decimal" {
        (Some(i32::from(precision)), Some(i32::from(scale)))
    } else {
        (None, None)
    };

    LogicalType {
        kind: kind.into(),
        nullable,
        max_length: char_max,
        precision: prec,
        scale: sc,
        bits: match lower.as_str() {
            "tinyint" => Some(8),
            "smallint" => Some(16),
            "int" => Some(32),
            "bigint" => Some(64),
            _ => None,
        },
        native: Some(lower),
        ..LogicalType::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::builder::qualified;
    use crate::query::builder::quote_ident;

    #[test]
    fn quotes_mssql_identifiers_and_escapes_brackets() {
        assert_eq!(quote_ident("users"), "[users]");
        assert_eq!(quote_ident("a]b"), "[a]]b]");
        assert_eq!(qualified("dbo", "order]items"), "[dbo].[order]]items]");
    }

    #[test]
    fn maps_sql_server_types_to_logical_types() {
        assert_eq!(map_sql_type("bit", false, 1, 0, 0).kind, "boolean");
        assert_eq!(map_sql_type("int", false, 4, 10, 0).kind, "integer");
        assert_eq!(map_sql_type("bigint", false, 8, 19, 0).kind, "integer");
        assert_eq!(map_sql_type("float", true, 8, 53, 0).kind, "number");

        let dec = map_sql_type("decimal", false, 9, 18, 4);
        assert_eq!(dec.kind, "decimal");
        assert_eq!(dec.precision, Some(18));
        assert_eq!(dec.scale, Some(4));

        let nv = map_sql_type("nvarchar", true, 200, 0, 0);
        assert_eq!(nv.kind, "string");
        assert_eq!(nv.max_length, Some(100));

        let nv_max = map_sql_type("nvarchar", true, -1, 0, 0);
        assert_eq!(nv_max.max_length, None);

        assert_eq!(
            map_sql_type("uniqueidentifier", false, 16, 0, 0).kind,
            "uuid"
        );
        assert_eq!(map_sql_type("date", false, 3, 0, 0).kind, "date");
        assert_eq!(map_sql_type("time", false, 5, 0, 0).kind, "time");
        assert_eq!(map_sql_type("datetime2", false, 8, 0, 0).kind, "datetime");
        assert_eq!(
            map_sql_type("datetimeoffset", false, 10, 0, 0).kind,
            "datetime"
        );
        assert_eq!(map_sql_type("varbinary", true, 64, 0, 0).kind, "binary");
    }
}
