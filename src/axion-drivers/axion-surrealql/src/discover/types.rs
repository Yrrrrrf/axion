//! SurrealDB types as [`LogicalType`]s, and the driver's capabilities.

use crate::discover::ddl::unquote_ident;
use axion_db::contract::{Capabilities, LogicalType, ResourceId};
use std::collections::HashSet;

pub(crate) fn id_logical_type() -> LogicalType {
    LogicalType {
        kind: "string".into(),
        nullable: false,
        native: Some("record".into()),
        ..Default::default()
    }
}

pub(crate) fn record_logical_type(
    nullable: bool,
    target: Option<&ResourceId>,
    native: String,
) -> LogicalType {
    LogicalType {
        kind: "string".into(),
        nullable,
        native: Some(native),
        reference: target.cloned(),
        ..Default::default()
    }
}

pub(crate) fn capabilities() -> Capabilities {
    Capabilities {
        operations: ["read", "create", "update", "delete"]
            .map(str::to_owned)
            .to_vec(),
        filter_operators: [
            "eq", "ne", "neq", "gt", "gte", "lt", "lte", "in", "notin", "isnull", "like", "ilike",
        ]
        .map(str::to_owned)
        .to_vec(),
        relationships: ["foreign_key", "edge"].map(str::to_owned).to_vec(),
        transactions: true,
        native_queries: true,
        sorting: true,
        projection: true,
        expansion: true,
        unset_fields: true,
        // Record ids are not comparable through the shared filter path yet.
        keyset_types: Vec::new(),
    }
}

pub(crate) fn format_record_native(tables: &[String]) -> String {
    if tables.is_empty() {
        "record".into()
    } else {
        format!("record<{}>", tables.join(" | "))
    }
}

/// Parse a SurrealQL type expression into `(LogicalType, Option<single_fk_target>, is_optional)`.
pub(crate) fn parse_surreal_type(
    raw: &str,
    source: &str,
    ns: &str,
    known_tables: &HashSet<String>,
) -> (LogicalType, Option<String>, bool) {
    let trimmed = raw.trim();

    // Unwrap `option<T>`.
    if let Some(inner) = strip_generic(trimmed, "option") {
        let (mut lt, fk, _) = parse_surreal_type(inner, source, ns, known_tables);
        lt.nullable = true;
        return (lt, fk, true);
    }

    // Handle top-level unions (`string | null`, `'draft' | 'live'`, etc.).
    let union_parts = split_top_level(trimmed, '|');
    if union_parts.len() > 1 {
        let mut nullable = false;
        let mut non_null = Vec::new();
        for part in union_parts {
            let p = part.trim();
            if p.eq_ignore_ascii_case("null") || p.eq_ignore_ascii_case("none") {
                nullable = true;
            } else {
                non_null.push(p);
            }
        }
        if non_null.len() == 1 {
            let (mut lt, fk, _) = parse_surreal_type(non_null[0], source, ns, known_tables);
            lt.nullable = lt.nullable || nullable;
            return (lt, fk, nullable);
        }
        // Check if all non-null members are string literals (`'draft' | 'live'`).
        let literals: Option<Vec<String>> = non_null
            .iter()
            .map(|p| {
                p.strip_prefix('\'')
                    .and_then(|s| s.strip_suffix('\''))
                    .or_else(|| p.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
                    .map(str::to_owned)
            })
            .collect();
        if let Some(values) = literals {
            return (
                LogicalType {
                    kind: "enum".into(),
                    nullable,
                    values,
                    native: Some(trimmed.to_owned()),
                    ..Default::default()
                },
                None,
                nullable,
            );
        }
        let variants: Vec<LogicalType> = non_null
            .iter()
            .map(|p| parse_surreal_type(p, source, ns, known_tables).0)
            .collect();
        return (
            LogicalType {
                kind: "union".into(),
                nullable,
                variants,
                native: Some(trimmed.to_owned()),
                ..Default::default()
            },
            None,
            nullable,
        );
    }

    // Parameterized `array<T>` or `array<T, N>`.
    if let Some(inner) = strip_generic(trimmed, "array") {
        let parts = split_top_level(inner, ',');
        let elem = parts
            .first()
            .map(|p| parse_surreal_type(p, source, ns, known_tables).0)
            .unwrap_or_default();
        let max_length = parts.get(1).and_then(|n| n.trim().parse::<u64>().ok());
        return (
            LogicalType {
                kind: "array".into(),
                nullable: false,
                element: Some(Box::new(elem)),
                max_length,
                native: Some(trimmed.to_owned()),
                ..Default::default()
            },
            None,
            false,
        );
    }

    // Parameterized `set<T>` or `set<T, N>`.
    if let Some(inner) = strip_generic(trimmed, "set") {
        let parts = split_top_level(inner, ',');
        let elem = parts
            .first()
            .map(|p| parse_surreal_type(p, source, ns, known_tables).0)
            .unwrap_or_default();
        let max_length = parts.get(1).and_then(|n| n.trim().parse::<u64>().ok());
        return (
            LogicalType {
                kind: "set".into(),
                nullable: false,
                element: Some(Box::new(elem)),
                max_length,
                native: Some(trimmed.to_owned()),
                ..Default::default()
            },
            None,
            false,
        );
    }

    // Parameterized `record<target>` or `record<a | b>`.
    if let Some(inner) = strip_generic(trimmed, "record") {
        let targets: Vec<String> = split_top_level(inner, '|')
            .into_iter()
            .map(|t| unquote_ident(t.trim()))
            .filter(|t| !t.is_empty())
            .collect();
        let single_fk = if targets.len() == 1 && known_tables.contains(&targets[0]) {
            Some(targets[0].clone())
        } else {
            None
        };
        let target_res = single_fk.as_ref().map(|t| ResourceId {
            source: source.to_owned(),
            namespace: ns.to_owned(),
            name: t.clone(),
            kind: "table".into(),
        });
        return (
            record_logical_type(false, target_res.as_ref(), trimmed.to_owned()),
            single_fk,
            false,
        );
    }

    let lower = trimmed.to_ascii_lowercase();
    let lt = match lower.as_str() {
        "string" => LogicalType {
            kind: "string".into(),
            nullable: false,
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "int" | "i8" | "i16" | "i32" | "i64" | "u8" | "u16" | "u32" | "u64" => LogicalType {
            kind: "integer".into(),
            nullable: false,
            // The narrowest signed width that holds every value; `int` is 64-bit.
            bits: Some(match trimmed {
                "i8" | "u8" | "i16" => 16,
                "u16" | "i32" => 32,
                _ => 64,
            }),
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "float" | "f16" | "f32" | "f64" | "number" => LogicalType {
            kind: "number".into(),
            nullable: false,
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "decimal" | "bigdecimal" => LogicalType {
            kind: "decimal".into(),
            nullable: false,
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "bool" => LogicalType {
            kind: "boolean".into(),
            nullable: false,
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "datetime" | "timestamp" => LogicalType {
            kind: "datetime".into(),
            nullable: false,
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "date" => LogicalType {
            kind: "date".into(),
            nullable: false,
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "time" => LogicalType {
            kind: "time".into(),
            nullable: false,
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "uuid" => LogicalType {
            kind: "uuid".into(),
            nullable: false,
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "duration" | "interval" => LogicalType {
            kind: "duration".into(),
            nullable: false,
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "bytes" => LogicalType {
            kind: "binary".into(),
            nullable: false,
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "record" => record_logical_type(false, None, "record".into()),
        "object" => LogicalType {
            kind: "object".into(),
            nullable: false,
            open: Some(true),
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "array" => LogicalType {
            kind: "array".into(),
            nullable: false,
            element: Some(Box::new(LogicalType::default())),
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "set" => LogicalType {
            kind: "set".into(),
            nullable: false,
            element: Some(Box::new(LogicalType::default())),
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        _ => LogicalType {
            kind: "json".into(),
            nullable: false,
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
    };
    (lt, None, false)
}

fn strip_generic<'a>(input: &'a str, wrapper: &str) -> Option<&'a str> {
    let lower = input.to_ascii_lowercase();
    let prefix = format!("{wrapper}<");
    if !lower.starts_with(&prefix) || !input.ends_with('>') {
        return None;
    }
    let interior = &input[prefix.len()..input.len() - 1];
    let mut depth = 1usize;
    let mut in_single = false;
    let mut in_double = false;
    for ch in interior.chars() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            }
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            '<' => depth += 1,
            '>' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return None;
                }
            }
            _ => {}
        }
    }
    (depth == 1).then_some(interior)
}

fn split_top_level(input: &str, sep: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut start = 0usize;
    for (idx, ch) in input.char_indices() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            }
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            '<' | '(' | '[' | '{' => depth += 1,
            '>' | ')' | ']' | '}' => depth = depth.saturating_sub(1),
            c if c == sep && depth == 0 => {
                parts.push(input[start..idx].trim());
                start = idx + c.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(input[start..].trim());
    parts
}
