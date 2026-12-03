//! `DEFINE TABLE`, `DEFINE FIELD` and `DEFINE INDEX` statements, parsed.

use crate::discover::{TableMeta, types::parse_surreal_type};
use axion_db::contract::{Column, ColumnReference, Constraint, FieldBehavior, LogicalType};
use std::collections::HashSet;

pub(crate) fn parse_table_ddl(ddl: &str) -> TableMeta {
    let mut meta = TableMeta::default();
    let tokens = tokenize_ddl(ddl);
    let upper: Vec<String> = tokens.iter().map(|t| t.to_ascii_uppercase()).collect();

    let mut i = 0;
    while i < tokens.len() {
        if upper[i] == "TYPE" && i + 1 < tokens.len() && upper[i + 1] == "RELATION" {
            meta.is_relation = true;
            i += 2;
            continue;
        }
        if meta.is_relation && matches!(upper[i].as_str(), "IN" | "FROM") {
            let (list, next) = collect_table_union(&tokens, &upper, i + 1);
            meta.relation_in = list;
            i = next;
            continue;
        }
        if meta.is_relation && matches!(upper[i].as_str(), "OUT" | "TO") {
            let (list, next) = collect_table_union(&tokens, &upper, i + 1);
            meta.relation_out = list;
            i = next;
            continue;
        }
        if meta.is_relation && upper[i] == "ENFORCED" {
            meta.relation_enforced = true;
            i += 1;
            continue;
        }
        if upper[i] == "AS" && i + 1 < tokens.len() && upper[i + 1] == "SELECT" {
            meta.is_view = true;
            break;
        }
        i += 1;
    }
    meta
}

fn collect_table_union(tokens: &[String], upper: &[String], start: usize) -> (Vec<String>, usize) {
    let mut tables = Vec::new();
    let mut i = start;
    while i < tokens.len() {
        let u = upper[i].as_str();
        if matches!(
            u,
            "OUT"
                | "TO"
                | "IN"
                | "FROM"
                | "ENFORCED"
                | "SCHEMAFULL"
                | "SCHEMALESS"
                | "DROP"
                | "PERMISSIONS"
                | "CHANGEFEED"
                | "COMMENT"
                | "AS"
        ) {
            break;
        }
        if tokens[i] != "|" {
            for part in tokens[i].split('|') {
                let cleaned = unquote_ident(part.trim());
                if !cleaned.is_empty() {
                    tables.push(cleaned);
                }
            }
        }
        i += 1;
    }
    (tables, i)
}

pub(crate) fn parse_field_ddl(
    name: &str,
    ddl: &str,
    source: &str,
    ns: &str,
    known_tables: &HashSet<String>,
    is_relation_table: bool,
) -> Column {
    let raw_type = extract_type_clause(ddl);
    let upper_ddl = ddl.to_ascii_uppercase();
    let has_readonly = has_keyword(&upper_ddl, "READONLY");
    let has_computed = has_keyword(&upper_ddl, "COMPUTED");
    let has_default = has_keyword(&upper_ddl, "DEFAULT");
    let has_default_always = upper_ddl.contains("DEFAULT ALWAYS ");
    let is_flexible = has_keyword(&upper_ddl, "FLEXIBLE");

    let (mut logical_type, single_record_target, is_optional) = match &raw_type {
        Some(ty_str) => parse_surreal_type(ty_str, source, ns, known_tables),
        None => (
            LogicalType {
                kind: "json".into(),
                nullable: true,
                ..Default::default()
            },
            None,
            true,
        ),
    };

    if is_flexible && logical_type.kind == "object" {
        logical_type.open = Some(true);
    }

    let is_nullable = logical_type.nullable || is_optional;
    logical_type.nullable = is_nullable;

    let foreign_key = if is_relation_table && matches!(name, "in" | "out") {
        None
    } else {
        single_record_target.map(|table| ColumnReference {
            schema: ns.to_owned(),
            table,
            column: "id".into(),
        })
    };

    let behavior = if has_computed {
        FieldBehavior {
            create_allowed: false,
            update_allowed: false,
            required_on_create: Some(false),
            required_on_read: false,
            unset_allowed: false,
            immutable: true,
            default_on: None,
            derived_on: Some("read".into()),
            stored: false,
            expression: None,
        }
    } else {
        let immutable = has_readonly || (is_relation_table && matches!(name, "in" | "out"));
        let update_allowed = !immutable;
        let unset_allowed = update_allowed && is_nullable;
        FieldBehavior {
            create_allowed: true,
            update_allowed,
            required_on_create: Some(!has_default && !is_nullable),
            required_on_read: !is_nullable,
            unset_allowed,
            immutable,
            default_on: if has_default_always {
                Some("missing".into())
            } else if has_default {
                Some("create".into())
            } else {
                None
            },
            derived_on: None,
            stored: true,
            expression: None,
        }
    };

    Column {
        name: name.to_owned(),
        sql_type: raw_type.clone().unwrap_or_else(|| "any".into()),
        is_nullable,
        is_pk: false,
        default_value: has_default.then(|| "DEFAULT".into()),
        comment: None,
        max_length: logical_type.max_length,
        foreign_key,
        enum_info: None,
        logical_type,
        generated: has_computed,
        read_only: has_readonly || has_computed,
        identity: None,
        native: raw_type,
        behavior: Some(behavior),
    }
}

pub(crate) fn parse_index_ddl(name: &str, ddl: &str) -> Option<Constraint> {
    let tokens = tokenize_ddl(ddl);
    let upper: Vec<String> = tokens.iter().map(|t| t.to_ascii_uppercase()).collect();
    if !upper.iter().any(|t| t == "UNIQUE") {
        return None;
    }
    let fields_pos = upper.iter().position(|t| t == "FIELDS" || t == "COLUMNS")?;
    let mut fields = Vec::new();
    for (tok, u) in tokens[fields_pos + 1..]
        .iter()
        .zip(&upper[fields_pos + 1..])
    {
        if matches!(
            u.as_str(),
            "UNIQUE" | "SEARCH" | "MTREE" | "HNSW" | "FULLTEXT" | "COMMENT" | "CONCURRENTLY"
        ) {
            break;
        }
        for part in tok.split(',') {
            let cleaned = unquote_ident(part.trim());
            if !cleaned.is_empty() {
                fields.push(cleaned);
            }
        }
    }
    if fields.is_empty() {
        return None;
    }
    Some(Constraint {
        name: name.to_owned(),
        kind: "unique".into(),
        fields,
        expression: None,
        native: Some(ddl.to_owned()),
    })
}

/// Extract the `<type_expr>` after `TYPE ` in a `DEFINE FIELD` DDL string, respecting `<...>` nesting.
fn extract_type_clause(ddl: &str) -> Option<String> {
    let bytes = ddl.as_bytes();
    let upper = ddl.to_ascii_uppercase();
    let mut search_from = 0;
    let type_start = loop {
        let rel = upper[search_from..].find("TYPE ")?;
        let idx = search_from + rel;
        let boundary_ok = idx == 0 || bytes[idx - 1].is_ascii_whitespace();
        if boundary_ok {
            break idx + 5;
        }
        search_from = idx + 5;
    };

    let rest = ddl[type_start..].trim_start();
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut end = rest.len();
    let chars: Vec<(usize, char)> = rest.char_indices().collect();

    let mut idx = 0;
    while idx < chars.len() {
        let (byte_pos, ch) = chars[idx];
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            idx += 1;
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            }
            idx += 1;
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            '<' | '(' | '[' | '{' => depth += 1,
            '>' | ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ';' if depth == 0 => {
                end = byte_pos;
                break;
            }
            c if c.is_ascii_whitespace() && depth == 0 => {
                let tail = rest[byte_pos..].trim_start();
                let next_word = tail
                    .split(|w: char| w.is_ascii_whitespace() || w == ';')
                    .next()
                    .unwrap_or("")
                    .to_ascii_uppercase();
                if matches!(
                    next_word.as_str(),
                    "FLEXIBLE"
                        | "DEFAULT"
                        | "VALUE"
                        | "ASSERT"
                        | "READONLY"
                        | "REFERENCE"
                        | "COMPUTED"
                        | "PERMISSIONS"
                        | "COMMENT"
                ) {
                    end = byte_pos;
                    break;
                }
            }
            _ => {}
        }
        idx += 1;
    }

    let extracted = rest[..end].trim().trim_end_matches(';').trim();
    if extracted.is_empty() {
        None
    } else {
        Some(extracted.to_owned())
    }
}

fn tokenize_ddl(ddl: &str) -> Vec<String> {
    ddl.split_whitespace()
        .map(|s| s.trim_end_matches(';').to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

fn has_keyword(upper_ddl: &str, kw: &str) -> bool {
    upper_ddl
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|tok| tok == kw)
}

pub(crate) fn unquote_ident(s: &str) -> String {
    let trimmed = s.trim().trim_end_matches(';');
    if let Some(inner) = trimmed.strip_prefix('`').and_then(|t| t.strip_suffix('`')) {
        inner.replace("\\`", "`")
    } else {
        trimmed.to_owned()
    }
}
