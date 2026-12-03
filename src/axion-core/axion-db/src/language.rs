//! How column types are written in each language Axion serves.
//!
//! The terminal report and the code generators both ask here, so what the log shows is what
//! the generated types declare.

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
}

impl FromStr for Language {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        match name.to_ascii_lowercase().as_str() {
            "rust" | "rs" => Ok(Self::Rust),
            "csharp" | "cs" => Ok(Self::CSharp),
            "typescript" | "ts" => Ok(Self::TypeScript),
            other => Err(format!(
                "unknown language `{other}` (expected rust, csharp or typescript)"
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
        }
    }

    /// The type of a value as read from the API. `sql_hint` is the database's own type name.
    pub fn type_name(
        self,
        ty: &LogicalType,
        sql_hint: Option<&str>,
        enum_name: Option<&str>,
    ) -> String {
        if self == Self::Rust {
            return rust_type_name(ty, sql_hint, enum_name);
        }
        let base = match self {
            Self::CSharp => csharp_type(&ty.kind).0.to_owned(),
            _ => typescript_type(ty),
        };
        match self {
            _ if !ty.nullable => base,
            Self::CSharp => format!("{base}?"),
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
        "string" | "enum" | "decimal" | "date" | "time" | "datetime" | "duration" | "binary" => {
            ("string", true)
        }
        "boolean" => ("bool", false),
        "integer" => ("long", false),
        "number" => ("double", false),
        "uuid" => ("Guid", false),
        _ => ("JsonElement", false),
    }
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
            "integer" => match sql.as_str() {
                "smallint" | "int2" | "smallserial" => "i16".into(),
                "integer" | "int" | "int4" | "serial" => "i32".into(),
                _ => "i64".into(),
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
