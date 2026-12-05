//! `DEFINE FUNCTION fn::…` statements, as `INFO FOR DB` prints them, as [`Routine`]s.
//!
//! SurrealDB re-renders each definition from its syntax tree:
//! `DEFINE FUNCTION fn::greet($name: string, $times: none | int) -> string { … } COMMENT '…'
//! PERMISSIONS FULL`. An optional parameter shows as a union with `none` (or `option<T>`), and
//! a call may leave it out.

use crate::discover::types::parse_surreal_type;
use axion_db::{
    contract::{LogicalType, Routine, RoutineParameter},
    sql::hash_prefix,
};
use std::collections::HashSet;

/// The routine for the function `name` (without `fn::`), or `None` when `ddl` is not a
/// function definition this parser understands; the caller records that as a diagnostic.
pub(crate) fn parse_function(
    name: &str,
    ddl: &str,
    source: &str,
    ns: &str,
    known_tables: &HashSet<String>,
) -> Option<Routine> {
    let head = format!("fn::{name}");
    let after_name = &ddl[ddl.find(&head)? + head.len()..];
    let args = after_name.trim_start().strip_prefix('(')?;
    let close = closing(args, '(', ')')?;
    let (arg_list, rest) = (&args[..close], args[close + 1..].trim_start());

    let mut parameters = Vec::new();
    for raw in split_top_level(arg_list) {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let (param, ty) = raw.split_once(':').unwrap_or((raw, "any"));
        let param = param.trim().strip_prefix('$')?.to_owned();
        let ty = ty.trim();
        let (logical_type, _, optional) = parse_surreal_type(ty, source, ns, known_tables);
        parameters.push(RoutineParameter {
            name: param.clone(),
            r#type: ty.to_owned(),
            mode: "IN".into(),
            has_default: optional,
            default_value: None,
            logical_type,
            native_name: Some(param),
        });
    }

    let (return_type, rest) = match rest.strip_prefix("->") {
        Some(after) => {
            let after = after.trim_start();
            // An object literal type (`-> { a: int }`) is itself in braces; the body follows it.
            let end = if let Some(object) = after.strip_prefix('{') {
                closing(object, '{', '}')? + 2
            } else {
                top_level(after, '{')?
            };
            (
                Some(after[..end].trim().to_owned()),
                after[end..].trim_start(),
            )
        }
        None => (None, rest),
    };
    let body = rest.strip_prefix('{')?;
    let tail = body[closing(body, '{', '}')? + 1..].trim();
    let (description, permissions) = parse_tail(tail);

    let result_type = match return_type.as_deref() {
        None => LogicalType {
            kind: "json".into(),
            nullable: true,
            ..Default::default()
        },
        Some(ty) => parse_surreal_type(ty, source, ns, known_tables).0,
    };
    let types: Vec<&str> = parameters.iter().map(|p| p.r#type.as_str()).collect();
    // SurrealDB names are letters, digits and `_` in `::`-separated parts; anything else could
    // not be written back into a call.
    let callable = name
        .split("::")
        .all(|part| !part.is_empty() && part.chars().all(|c| c.is_alphanumeric() || c == '_'));
    Some(Routine {
        schema: ns.to_owned(),
        name: name.to_owned(),
        r#type: "scalar".into(),
        object_type: "function".into(),
        return_type: match return_type.as_deref() {
            Some("none" | "null") => Some("void".into()),
            other => other.map(str::to_owned),
        },
        description,
        signature_id: hash_prefix(&format!("{ns}.fn::{name}:{}", types.join(",")), 16),
        identity_arguments: types.join(", "),
        parameters,
        result_type,
        supported: callable,
        permissions,
        ..Routine::default()
    })
}

/// Extract optional `COMMENT '...'` and `PERMISSIONS NONE | FULL | WHERE ...` clauses in any order.
fn parse_tail(mut tail: &str) -> (Option<String>, Option<String>) {
    let mut description = None;
    let mut permissions = None;
    loop {
        tail = tail.trim_start().trim_end_matches(';').trim_start();
        if tail.is_empty() {
            break;
        }
        if let Some(after) = strip_keyword(tail, "COMMENT") {
            let after = after.trim_start();
            if let Some((text, rest)) = quoted_with_rest(after) {
                description = Some(text);
                tail = rest;
                continue;
            }
            break;
        }
        if let Some(after) = strip_keyword(tail, "PERMISSIONS") {
            let after = after.trim_start();
            if let Some(rest) = strip_keyword(after, "NONE") {
                permissions = Some("none".into());
                tail = rest;
                continue;
            }
            if let Some(rest) = strip_keyword(after, "FULL") {
                permissions = None;
                tail = rest;
                continue;
            }
            if let Some(rest) = strip_keyword(after, "WHERE") {
                permissions = Some("where".into());
                // `WHERE` expression runs until a trailing `COMMENT` keyword (if any) or end.
                if let Some(idx) = find_top_level_keyword(rest, "COMMENT") {
                    tail = &rest[idx..];
                    continue;
                }
                break;
            }
            break;
        }
        break;
    }
    (description, permissions)
}

fn strip_keyword<'a>(text: &'a str, keyword: &str) -> Option<&'a str> {
    if text.len() < keyword.len() {
        return None;
    }
    let (head, rest) = text.split_at(keyword.len());
    if !head.eq_ignore_ascii_case(keyword) {
        return None;
    }
    if rest
        .chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || c == '_')
    {
        return None;
    }
    Some(rest)
}

fn find_top_level_keyword(text: &str, keyword: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut prev_ident = false;
    scan(text, |i, c| {
        if depth == 0 && !prev_ident && strip_keyword(&text[i..], keyword).is_some() {
            return Some(i);
        }
        match c {
            '(' | '<' | '[' | '{' => depth += 1,
            ')' | '>' | ']' | '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        prev_ident = c.is_alphanumeric() || c == '_';
        None
    })
}

/// Index of the bracket closing an already opened `open`, skipping quoted text.
fn closing(text: &str, open: char, close: char) -> Option<usize> {
    let mut depth = 0usize;
    scan(text, |i, c| {
        if c == open {
            depth += 1;
        } else if c == close {
            if depth == 0 {
                return Some(i);
            }
            depth -= 1;
        }
        None
    })
}

/// Index of the first `target` outside brackets and quotes.
fn top_level(text: &str, target: char) -> Option<usize> {
    let mut depth = 0usize;
    scan(text, |i, c| {
        match c {
            c if c == target && depth == 0 => return Some(i),
            '(' | '<' | '[' | '{' => depth += 1,
            ')' | '>' | ']' | '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        None
    })
}

/// Comma-separated parts outside brackets and quotes (`$a: array<int, 3>, $b: string`).
fn split_top_level(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut rest = text;
    while let Some(i) = top_level(rest, ',') {
        parts.push(&rest[..i]);
        rest = &rest[i + 1..];
    }
    parts.push(rest);
    parts
}

/// Feed `visit` each character outside `'…'`, `"…"` and `` `…` ``, until it returns an index.
fn scan(text: &str, mut visit: impl FnMut(usize, char) -> Option<usize>) -> Option<usize> {
    let mut quote = None;
    let mut escaped = false;
    for (i, c) in text.char_indices() {
        match quote {
            Some(_) if escaped => escaped = false,
            Some(_) if c == '\\' => escaped = true,
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if matches!(c, '\'' | '"' | '`') => quote = Some(c),
            None => {
                if let Some(found) = visit(i, c) {
                    return Some(found);
                }
            }
        }
    }
    None
}

/// The text of a leading `'…'` or `"…"` literal, unescaped, plus the remaining slice.
fn quoted_with_rest(text: &str) -> Option<(String, &str)> {
    let quote = text.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
    let mut out = String::new();
    let mut chars = text[1..].char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => match chars.next()?.1 {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                other => out.push(other),
            },
            c if c == quote => return Some((out, &text[1 + i + c.len_utf8()..])),
            c => out.push(c),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(name: &str, ddl: &str) -> Routine {
        parse_function(name, ddl, "surreal", "db", &HashSet::new()).expect("parses")
    }

    #[test]
    fn parameters_return_type_and_comment() {
        let r = parse(
            "greet",
            "DEFINE FUNCTION fn::greet($name: string, $times: none | int) -> string { RETURN string::repeat('hi (' + $name + '}', $times ?? 1) } COMMENT 'Say \\'hi\\'' PERMISSIONS FULL",
        );
        let params: Vec<_> = r
            .parameters
            .iter()
            .map(|p| {
                (
                    p.name.as_str(),
                    p.r#type.as_str(),
                    p.has_default,
                    p.logical_type.kind.as_str(),
                )
            })
            .collect();
        assert_eq!(
            params,
            [
                ("name", "string", false, "string"),
                ("times", "none | int", true, "integer")
            ]
        );
        assert_eq!(r.return_type.as_deref(), Some("string"));
        assert_eq!(r.result_type.kind, "string");
        assert_eq!(r.description.as_deref(), Some("Say 'hi'"));
        assert!(r.supported);
        assert_eq!(r.object_type, "function");
    }

    #[test]
    fn no_arguments_no_return_type_nested_names_and_generics() {
        let r = parse(
            "nothing",
            "DEFINE FUNCTION fn::nothing() { RETURN NONE } PERMISSIONS FULL",
        );
        assert!(r.parameters.is_empty());
        assert_eq!(r.return_type, None);
        assert_eq!(r.result_type.kind, "json");

        let r = parse(
            "stats::count",
            "DEFINE FUNCTION fn::stats::count($xs: array<int, 3>, $o: option<object>) -> { total: int } { RETURN { total: 1 } } PERMISSIONS NONE",
        );
        assert_eq!(r.name, "stats::count");
        assert_eq!(r.parameters.len(), 2);
        assert_eq!(r.parameters[0].logical_type.kind, "array");
        assert!(r.parameters[1].has_default);
        assert_eq!(r.return_type.as_deref(), Some("{ total: int }"));
        assert_eq!(r.description, None);
        assert_eq!(r.permissions.as_deref(), Some("none"));
        assert!(r.is_restricted());

        let void = parse(
            "log",
            "DEFINE FUNCTION fn::log($m: string) -> none { RETURN NONE }",
        );
        assert_eq!(void.return_type.as_deref(), Some("void"));
        assert!(!void.is_restricted());
    }

    #[test]
    fn permissions_and_comment_in_either_order_and_overwrite() {
        let restricted = parse(
            "account::update_profile",
            "DEFINE FUNCTION OVERWRITE fn::account::update_profile($actor: record<user>, $d: object) { RETURN $d } PERMISSIONS NONE COMMENT 'Internal helper';",
        );
        assert_eq!(restricted.permissions.as_deref(), Some("none"));
        assert!(restricted.is_restricted());
        assert_eq!(restricted.description.as_deref(), Some("Internal helper"));

        let scoped = parse(
            "orders::mine",
            "DEFINE FUNCTION fn::orders::mine() -> array<object> { RETURN [] } PERMISSIONS WHERE $auth != NONE COMMENT 'Authenticated only'",
        );
        assert_eq!(scoped.permissions.as_deref(), Some("where"));
        assert!(!scoped.is_restricted());
        assert_eq!(scoped.description.as_deref(), Some("Authenticated only"));
    }

    #[test]
    fn signature_is_stable_and_garbage_is_refused() {
        let a = parse("f", "DEFINE FUNCTION fn::f($a: int) -> int { RETURN $a }");
        let b = parse(
            "f",
            "DEFINE FUNCTION fn::f($a: int) -> int { RETURN $a + 1 }",
        );
        assert_eq!(
            a.signature_id, b.signature_id,
            "the body is not part of the signature"
        );
        assert!(
            parse_function(
                "f",
                "DEFINE FUNCTION fn::f($a: int",
                "s",
                "db",
                &HashSet::new()
            )
            .is_none()
        );
        assert!(parse_function("f", "DEFINE TABLE f", "s", "db", &HashSet::new()).is_none());
    }
}
