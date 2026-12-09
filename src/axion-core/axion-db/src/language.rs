//! How column types are written in each language Axion serves.
//!
//! The terminal report uses these names, and code generators reuse the mappings for their targets.

use crate::{
    contract::{Column, LogicalType},
    validation::column_type,
};
use std::str::FromStr;

/// A language that consumes an Axion API.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Language {
    #[default]
    Rust,
    CSharp,
    TypeScript,
    Python,
    Go,
    Kotlin,
}

impl FromStr for Language {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        match name.to_ascii_lowercase().as_str() {
            "rust" | "rs" => Ok(Self::Rust),
            "csharp" | "cs" => Ok(Self::CSharp),
            "typescript" | "ts" => Ok(Self::TypeScript),
            "python" | "py" => Ok(Self::Python),
            "go" | "golang" => Ok(Self::Go),
            "kotlin" | "kt" => Ok(Self::Kotlin),
            other => Err(format!(
                "unknown language `{other}` (expected rust, csharp, typescript, python, go or kotlin)"
            )),
        }
    }
}

impl Language {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Rust => "Rust",
            Self::CSharp => "C#",
            Self::TypeScript => "TypeScript",
            Self::Python => "Python",
            Self::Go => "Go",
            Self::Kotlin => "Kotlin",
        }
    }

    /// The type of a value as read from the API. `sql_hint` is the database's own type name.
    pub fn type_name(
        self,
        ty: &LogicalType,
        sql_hint: Option<&str>,
        enum_name: Option<&str>,
    ) -> String {
        let base = match self {
            Self::CSharp => csharp_type_of(ty, sql_hint).0.to_owned(),
            Self::TypeScript => typescript_type(ty),
            Self::Python => python_type(ty),
            Self::Go => return go_type(ty),
            Self::Kotlin => kotlin_type(ty),
            Self::Rust => return rust_type_name(ty, sql_hint, enum_name),
        };
        match self {
            _ if !ty.nullable => base,
            Self::CSharp | Self::Kotlin => format!("{base}?"),
            Self::Python if base == "Any" => base,
            Self::Python => format!("{base} | None"),
            _ if base == "unknown" => base,
            _ => format!("{base} | null"),
        }
    }

    /// The type of a column in a row.
    pub fn column_type_name(self, column: &Column) -> String {
        // Rust refines by SQL type; the others follow the generators, which fall back to
        // inferring from it only when discovery reported nothing.
        let mut ty = if self == Self::Rust {
            column.logical_type.clone()
        } else {
            column_type(column).into_owned()
        };
        ty.nullable = column.is_nullable;
        self.type_name(
            &ty,
            Some(column.sql_type.as_str()),
            column.enum_info.as_ref().map(|e| e.name.as_str()),
        )
    }
}

/// C# type for a kind, and whether it is a reference type. Decimal, date, time, duration and
/// binary values stay strings, so no precision or format is lost.
pub fn csharp_type(kind: &str) -> (&'static str, bool) {
    match kind {
        "string" | "enum" | "duration" | "binary" => ("string", true),
        "boolean" => ("bool", false),
        "integer" => ("long", false),
        "number" => ("double", false),
        "decimal" => ("decimal", false),
        "uuid" => ("Guid", false),
        "date" => ("DateOnly", false),
        "time" => ("TimeOnly", false),
        "datetime" => ("DateTimeOffset", false),
        _ => ("JsonElement", false),
    }
}

/// [`csharp_type`] refined by what the database reported: an integer's width, and whether a
/// timestamp carries its offset. `sql_hint` is the database's own type name.
pub fn csharp_type_of(ty: &LogicalType, sql_hint: Option<&str>) -> (&'static str, bool) {
    match ty.kind.as_str() {
        "integer" => match ty.bits {
            Some(bits) if bits <= 16 => ("short", false),
            Some(32) => ("int", false),
            _ => ("long", false),
        },
        "datetime" if !has_offset(ty, sql_hint) => ("DateTime", false),
        kind => csharp_type(kind),
    }
}

/// Whether a timestamp type keeps its UTC offset (`timestamptz`, `datetimeoffset`).
fn has_offset(ty: &LogicalType, sql_hint: Option<&str>) -> bool {
    let sql = sql_hint
        .or(ty.native.as_deref())
        .unwrap_or_default()
        .to_ascii_lowercase();
    sql.contains("with time zone") || sql.contains("timestamptz") || sql.contains("offset")
}

/// TypeScript type of a scalar kind, as read.
pub fn typescript_scalar(kind: &str) -> Option<&'static str> {
    match kind {
        "string" | "decimal" | "uuid" | "date" | "time" | "datetime" | "duration" | "binary" => {
            Some("string")
        }
        "boolean" => Some("boolean"),
        "number" | "integer" => Some("number"),
        _ => None,
    }
}

fn typescript_type(ty: &LogicalType) -> String {
    if let Some(scalar) = typescript_scalar(&ty.kind) {
        return scalar.to_owned();
    }
    match ty.kind.as_str() {
        "enum" if ty.values.is_empty() => "string".to_owned(),
        "enum" => ty
            .values
            .iter()
            .map(|value| format!("\"{value}\""))
            .collect::<Vec<_>>()
            .join(" | "),
        "array" | "set" => format!(
            "Array<{}>",
            ty.element
                .as_deref()
                .map_or_else(|| "unknown".to_owned(), typescript_type)
        ),
        "json" => "AxionJson".to_owned(),
        _ => "unknown".to_owned(),
    }
}

/// Python uses the decoded JSON types. Values encoded as strings retain that type.
fn python_type(ty: &LogicalType) -> String {
    match ty.kind.as_str() {
        "integer" => "int".into(),
        "number" => "float".into(),
        "boolean" => "bool".into(),
        "string" | "enum" | "decimal" | "uuid" | "date" | "time" | "datetime" | "duration"
        | "binary" => "str".into(),
        "array" | "set" => {
            let element = ty.element.as_deref().map_or_else(
                || "Any".into(),
                |el| Language::Python.type_name(el, None, None),
            );
            format!("list[{element}]")
        }
        "object" => "dict[str, Any]".into(),
        _ => "Any".into(),
    }
}

/// Go types of the decoded JSON values.
fn go_type(ty: &LogicalType) -> String {
    let scalar = match ty.kind.as_str() {
        "integer" => match ty.bits {
            Some(bits) if bits <= 16 => "int16",
            Some(32) => "int32",
            _ => "int64",
        },
        "number" => "float64",
        "boolean" => "bool",
        "string" | "enum" | "decimal" | "uuid" | "date" | "time" | "datetime" | "duration"
        | "binary" => "string",
        "array" | "set" => {
            let element = ty.element.as_deref().map_or_else(|| "any".into(), go_type);
            return format!("[]{element}");
        }
        "object" => return "map[string]any".into(),
        _ => return "any".into(),
    };
    if ty.nullable {
        format!("*{scalar}")
    } else {
        scalar.into()
    }
}

/// Kotlin types of the JSON values, including nullable list elements.
fn kotlin_type(ty: &LogicalType) -> String {
    match ty.kind.as_str() {
        "integer" => match ty.bits {
            Some(bits) if bits <= 16 => "Short",
            Some(32) => "Int",
            _ => "Long",
        },
        "number" => "Double",
        "boolean" => "Boolean",
        "string" | "enum" | "decimal" | "uuid" | "date" | "time" | "datetime" | "duration"
        | "binary" => "String",
        "array" | "set" => {
            let element = ty.element.as_deref().map_or_else(
                || "JsonElement".into(),
                |el| Language::Kotlin.type_name(el, None, None),
            );
            return format!("List<{element}>");
        }
        "object" => "JsonObject",
        _ => "JsonElement",
    }
    .into()
}

/// Maps a [`LogicalType`] (with optional SQL type hint and enum name) to its Rust equivalent.
pub fn rust_type_name(ty: &LogicalType, sql_hint: Option<&str>, enum_name: Option<&str>) -> String {
    let base = if let Some(name) = enum_name {
        name.to_owned()
    } else {
        let sql = sql_hint
            .or(ty.native.as_deref())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        match ty.kind.as_str() {
            "integer" => match (ty.bits, sql.as_str()) {
                (Some(bits), _) if bits <= 16 => "i16".into(),
                (Some(32), _) => "i32".into(),
                (Some(_), _) => "i64".into(),
                // Graphs from before the width was reported.
                (None, "smallint" | "int2" | "smallserial") => "i16".into(),
                (None, "integer" | "int" | "int4" | "serial") => "i32".into(),
                (None, _) => "i64".into(),
            },
            "number" => match sql.as_str() {
                "real" | "float4" => "f32".into(),
                _ => "f64".into(),
            },
            "decimal" => "Decimal".into(),
            "boolean" => "bool".into(),
            "string" => "String".into(),
            "uuid" => "Uuid".into(),
            "date" => "NaiveDate".into(),
            "time" => "NaiveTime".into(),
            "datetime" => {
                if sql.contains("without time zone") {
                    "NaiveDateTime".into()
                } else {
                    "DateTime<Utc>".into()
                }
            }
            "duration" => "PgInterval".into(),
            "binary" => "Vec<u8>".into(),
            "json" | "object" => "Value".into(),
            "enum" => ty
                .native
                .as_deref()
                .map(|s| {
                    s.rsplit('.')
                        .next()
                        .unwrap_or(s)
                        .trim_matches('"')
                        .to_owned()
                })
                .unwrap_or_else(|| "Enum".into()),
            "array" => {
                let inner = ty
                    .element
                    .as_deref()
                    .map(|el| rust_type_name(el, None, None))
                    .unwrap_or_else(|| "Value".into());
                format!("Vec<{inner}>")
            }
            _ => "Value".into(),
        }
    };

    if ty.nullable {
        format!("Option<{base}>")
    } else {
        base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn integer(bits: Option<u8>, native: &str) -> LogicalType {
        LogicalType {
            kind: "integer".into(),
            bits,
            nullable: false,
            native: Some(native.into()),
            ..LogicalType::default()
        }
    }

    #[test]
    fn integers_follow_their_width_not_their_name() {
        // `INTEGER` is 32 bits in PostgreSQL and 64 in SQLite; `int` is 32 in SQL Server, 64 in SurrealDB.
        for (bits, native, csharp, rust) in [
            (Some(16), "smallint", "short", "i16"),
            (Some(32), "INTEGER", "int", "i32"),
            (Some(64), "INTEGER", "long", "i64"),
            (Some(64), "int", "long", "i64"),
            (None, "anything", "long", "i64"),
        ] {
            let ty = integer(bits, native);
            assert_eq!(csharp_type_of(&ty, None).0, csharp, "{bits:?} {native}");
            assert_eq!(rust_type_name(&ty, None, None), rust, "{bits:?} {native}");
        }
        // Snapshots from before the width was reported keep their name-based Rust type.
        assert_eq!(rust_type_name(&integer(None, "int4"), None, None), "i32");
    }

    #[test]
    fn csharp_timestamps_keep_an_offset_only_when_the_database_does() {
        let ty = LogicalType::new("datetime", false);
        for (sql, expected) in [
            ("TIMESTAMP WITH TIME ZONE", "DateTimeOffset"),
            ("timestamptz", "DateTimeOffset"),
            ("datetimeoffset", "DateTimeOffset"),
            ("TIMESTAMP WITHOUT TIME ZONE", "DateTime"),
            ("datetime2", "DateTime"),
            ("DATETIME", "DateTime"),
        ] {
            assert_eq!(csharp_type_of(&ty, Some(sql)).0, expected, "{sql}");
        }
        for (kind, expected) in [
            ("decimal", "decimal"),
            ("date", "DateOnly"),
            ("time", "TimeOnly"),
        ] {
            assert_eq!(
                csharp_type_of(&LogicalType::new(kind, false), None).0,
                expected
            );
        }
    }
}
