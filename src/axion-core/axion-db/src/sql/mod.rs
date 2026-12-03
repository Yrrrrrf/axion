//! Helpers shared by the SQL drivers (PostgreSQL, SQL Server, SQLite, Turso): ANSI quoting,
//! ordering keys, bind budgets, catalog ids, and names read back out of DDL text.
//!
//! SQL Server quotes with brackets, so it keeps its own quoting and uses the rest.

pub mod ddl;

use crate::contract::{Filter, QuerySpec, Resource};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// An ANSI-quoted identifier: `"name"`, with embedded quotes doubled.
pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `"schema"."name"`.
pub fn qualified(schema: &str, name: &str) -> String {
    format!("{}.{}", quote_ident(schema), quote_ident(name))
}

/// A resource's qualified name.
pub fn table(resource: &Resource) -> String {
    qualified(&resource.schema, &resource.name)
}

/// A quoted column, behind `alias` unless it is empty.
pub fn field(alias: &str, name: &str) -> String {
    if alias.is_empty() {
        quote_ident(name)
    } else {
        format!("{alias}.{}", quote_ident(name))
    }
}

/// `ORDER BY` keys: the edge's primary key first (alias `e`), then the requested sort, or the
/// primary key when none is requested, so pages are stable.
pub fn order_keys(
    resource: &Resource,
    edge: Option<&Resource>,
    spec: &QuerySpec,
    alias: &str,
) -> Vec<String> {
    let mut keys = edge
        .into_iter()
        .flat_map(|e| e.primary_key_columns.iter())
        .map(|n| field("e", n))
        .collect::<Vec<_>>();
    if spec.sort.is_empty() {
        keys.extend(resource.primary_key_columns.iter().map(|n| field(alias, n)));
    } else {
        keys.extend(spec.sort.iter().map(|s| {
            format!(
                "{} {}",
                field(alias, &s.field),
                if s.descending { "DESC" } else { "ASC" }
            )
        }));
    }
    keys
}

/// Bound parameters a statement needs: `base` plus what each filter binds. Lists bind each
/// item; `isnull`, and equality with null (written `IS NULL`), bind nothing.
pub fn bind_count(base: usize, filter_sets: &[&[Filter]]) -> usize {
    filter_sets
        .iter()
        .flat_map(|set| set.iter())
        .map(|f| match f.operator.as_str() {
            "in" | "notin" => f.value.as_array().map_or(0, Vec::len),
            "isnull" => 0,
            "eq" | "ne" | "neq" if f.value.is_null() => 0,
            _ => 1,
        })
        .fold(base, usize::saturating_add)
}

/// The first `length` hex digits of the SHA-256 of `input`: stable ids for catalog objects.
pub fn hash_prefix(input: &str, length: usize) -> String {
    format!("{:x}", Sha256::digest(input.as_bytes()))[..length].to_owned()
}

/// `parts` as Python prints a tuple of strings, e.g. `('a',)`: part of relationship id seeds,
/// so ids match the other Axion implementations.
pub fn tuple_repr(parts: &[String]) -> String {
    let fields: Vec<String> = parts.iter().map(|x| python_string(x)).collect();
    let suffix = if parts.len() == 1 { "," } else { "" };
    format!("({}{suffix})", fields.join(", "))
}

fn python_string(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut result = String::from(quote);
    for c in s.chars() {
        match c {
            '\\' => result.push_str("\\\\"),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            c if c == quote => {
                result.push('\\');
                result.push(c);
            }
            c if c.is_control() || matches!(c, '\u{00a0}' | '\u{2028}' | '\u{2029}') => {
                let n = c as u32;
                if n < 0x100 {
                    result.push_str(&format!("\\x{n:02x}"));
                } else if n < 0x10000 {
                    result.push_str(&format!("\\u{n:04x}"));
                } else {
                    result.push_str(&format!("\\U{n:08x}"));
                }
            }
            c => result.push(c),
        }
    }
    result.push(quote);
    result
}

/// A session setting's value as text: strings as they are, null as empty, the rest as JSON.
pub fn session_value(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Owned copies of string literals, for capability lists.
pub fn names(values: &[&str]) -> Vec<String> {
    values.iter().map(|&value| value.to_owned()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn quoting_doubles_embedded_quotes() {
        assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(qualified("main", "t"), "\"main\".\"t\"");
        assert_eq!(field("", "id"), "\"id\"");
        assert_eq!(field("b", "id"), "b.\"id\"");
    }

    #[test]
    fn null_equality_and_isnull_bind_nothing() {
        let filter = |operator: &str, value: Value| Filter {
            field: "x".into(),
            operator: operator.into(),
            value,
        };
        let filters = [
            filter("eq", json!(1)),
            filter("eq", Value::Null),
            filter("isnull", json!(true)),
            filter("in", json!([1, 2, 3])),
        ];
        assert_eq!(bind_count(2, &[&filters]), 2 + 1 + 3);
    }

    #[test]
    fn tuple_repr_matches_python() {
        assert_eq!(tuple_repr(&["b".into()]), "('b',)");
        assert_eq!(tuple_repr(&["B'".into(), "a.".into()]), "(\"B'\", 'a.')");
        assert_eq!(tuple_repr(&["\u{2028}".into()]), "('\\u2028',)");
    }
}
