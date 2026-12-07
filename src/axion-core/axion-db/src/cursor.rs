//! Shared keyset pagination cursor codec and collection sort/filter parsing for HTTP and gRPC.
//!
//! A cursor token is opaque to clients: base64url (no padding) JSON of
//! `[[field, descending, value], ...]` for every sort key of the last row returned.

use crate::{
    contract::{Capabilities, Filter, QuerySpec, Resource, Sort},
    engine::{Engine, EngineError, HttpResult},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Map, Value, json, value::RawValue};

/// Operators whose filter value is a comma-separated list of scalars in query/map syntax.
pub fn is_membership_operator(operator: &str) -> bool {
    matches!(operator, "in" | "notin")
}

/// Parse a comma-separated sort specification (`+field`, `-field`, `field:asc`, `field:desc`)
/// while enforcing `capabilities.sorting` and verifying every field exists on `resource`.
pub fn parse_sort_tokens(
    resource: &Resource,
    capabilities: &Capabilities,
    raw: &str,
    default_descending: bool,
) -> Result<Vec<Sort>, EngineError> {
    if !capabilities.sorting {
        return Err(EngineError::invalid("Sorting is not supported by this backend"));
    }
    let mut sorts = Vec::new();
    for token in raw.split(',') {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        let name = token.trim_start_matches(['+', '-']);
        let mut descending = token.starts_with('-') || (!token.starts_with('+') && default_descending);
        let name = if let Some((n, explicit)) = name.rsplit_once(':') {
            if !matches!(explicit, "asc" | "desc") {
                return Err(EngineError::invalid(format!(
                    "Invalid sort direction `{explicit}`"
                )));
            }
            descending = explicit == "desc";
            n
        } else {
            name
        };
        if resource.column(name).is_none() {
            return Err(EngineError::invalid(format!("Unknown sort field `{name}`")));
        }
        sorts.push(Sort {
            field: name.into(),
            descending,
        });
    }
    Ok(sorts)
}

/// Parse a single filter entry (`col`, `col[op]`, or `col__op`) against `resource` and
/// `capabilities`, returning a structured [`Filter`].
pub fn parse_filter_entry(
    resource: &Resource,
    capabilities: &Capabilities,
    key: &str,
    raw: &str,
) -> Result<Filter, EngineError> {
    let (field, op) = if resource.column(key).is_some() {
        (key, "eq")
    } else if let Some((name, op)) = key
        .strip_suffix(']')
        .and_then(|k| k.rsplit_once('['))
        .filter(|(n, o)| {
            !n.is_empty() && !o.is_empty() && o.bytes().all(|b| b.is_ascii_lowercase())
        })
    {
        (name, op)
    } else {
        key.rsplit_once("__").unwrap_or((key, "eq"))
    };
    let col = resource
        .column(field)
        .ok_or_else(|| EngineError::invalid(format!("Unknown filter field `{field}`")))?;
    if !capabilities
        .filter_operators
        .iter()
        .any(|allowed| allowed == op)
    {
        return Err(EngineError::invalid(format!(
            "Unsupported filter operator `{op}`"
        )));
    }
    let value = match op {
        "isnull" => match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => json!(true),
            "false" | "0" => json!(false),
            _ => return Err(EngineError::invalid("isnull filter expects boolean")),
        },
        "like" | "ilike" if !matches!(col.logical_type.kind.as_str(), "string" | "enum") => {
            return Err(EngineError::invalid(format!(
                "Operator `{op}` requires a string or enum column"
            )));
        }
        op if is_membership_operator(op) => {
            Value::Array(raw.split(',').map(|s| json!(s.trim())).collect())
        }
        "like" | "ilike" => json!(raw),
        _ if matches!(col.logical_type.kind.as_str(), "array" | "json" | "object") => {
            serde_json::from_str(raw)
                .map_err(|_| EngineError::invalid("Filter expects valid JSON value"))?
        }
        _ => json!(raw),
    };
    Ok(Filter {
        field: field.into(),
        operator: op.into(),
        value,
    })
}

/// Switch `query` to keyset order and seek past `token`; an empty token requests the first page.
pub fn apply_cursor(
    engine: &Engine,
    resource: &Resource,
    query: &mut QuerySpec,
    token: &str,
) -> Result<(), EngineError> {
    if query.offset != 0 {
        return Err(EngineError::invalid(
            "Cursor pagination cannot be combined with a non-zero offset",
        ));
    }
    query.sort = engine.keyset_sort(resource, std::mem::take(&mut query.sort))?;
    if token.is_empty() {
        return Ok(());
    }
    let keys: Vec<(String, bool, Value)> = URL_SAFE_NO_PAD
        .decode(token)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(|| EngineError::invalid("Invalid cursor token"))?;
    let same_order = keys.len() == query.sort.len()
        && keys
            .iter()
            .zip(&query.sort)
            .all(|((field, descending, _), sort)| {
                field == &sort.field && *descending == sort.descending
            });
    if !same_order {
        return Err(EngineError::invalid("Cursor does not match sort order"));
    }
    query.after = keys.into_iter().map(|(_, _, value)| value).collect();
    Ok(())
}

/// Encode the cursor token for a borrowed JSON array result without cloning it.
pub fn next_cursor_from_value(value: &Value, sort: &[Sort], limit: u64) -> Option<String> {
    if sort.is_empty() {
        return None;
    }
    let Value::Array(rows) = value else {
        return None;
    };
    let last = rows
        .last()
        .filter(|_| u64::try_from(rows.len()).is_ok_and(|len| len == limit))?
        .as_object()?;
    encode_last_row(last, sort)
}

/// Encode the cursor token for the page after `result`, or `None` when `result` was not a full
/// page or any sort key in the last row is null/missing.
pub fn next_cursor(result: &HttpResult, sort: &[Sort], limit: u64) -> Option<String> {
    if sort.is_empty() {
        return None;
    }
    match result {
        HttpResult::RawJson(raw) => {
            // Only the last row is parsed; earlier rows are just delimited.
            let rows: Vec<&RawValue> = serde_json::from_str(raw).ok()?;
            let last = rows
                .last()
                .filter(|_| u64::try_from(rows.len()).is_ok_and(|len| len == limit))?;
            let parsed: Map<String, Value> = serde_json::from_str(last.get()).ok()?;
            encode_last_row(&parsed, sort)
        }
        HttpResult::Json(value) => next_cursor_from_value(value, sort, limit),
    }
}

fn encode_last_row(last: &Map<String, Value>, sort: &[Sort]) -> Option<String> {
    let keys = sort
        .iter()
        .map(|key| {
            let value = last.get(&key.field).filter(|v| !v.is_null())?;
            Some((&key.field, key.descending, value))
        })
        .collect::<Option<Vec<_>>>()?;
    Some(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&keys).ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{Column, LogicalType};

    #[test]
    fn next_cursor_matches_across_json_and_raw_json_and_handles_edge_cases() {
        let sort = vec![
            Sort {
                field: "score".into(),
                descending: true,
            },
            Sort {
                field: "id".into(),
                descending: false,
            },
        ];
        let rows = json!([
            {"id": 1, "score": 90},
            {"id": 2, "score": 80}
        ]);
        let tok_json = next_cursor(&HttpResult::Json(rows.clone()), &sort, 2).unwrap();
        let tok_raw = next_cursor(&HttpResult::RawJson(rows.to_string()), &sort, 2).unwrap();
        let tok_val = next_cursor_from_value(&rows, &sort, 2).unwrap();
        assert_eq!(tok_json, tok_raw);
        assert_eq!(tok_json, tok_val);

        assert_eq!(next_cursor(&HttpResult::Json(rows), &sort, 3), None);
        assert_eq!(next_cursor(&HttpResult::Json(json!([])), &sort, 2), None);
        assert_eq!(
            next_cursor(&HttpResult::Json(json!([{"id": 1, "score": null}])), &sort, 1),
            None
        );
    }

    #[test]
    fn shared_filter_and_sort_parser_handles_dunder_columns_enums_and_json() {
        let res = Resource {
            name: "items".into(),
            columns: vec![
                Column {
                    name: "my__col".into(),
                    logical_type: LogicalType {
                        kind: "string".into(),
                        nullable: false,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                Column {
                    name: "meta".into(),
                    logical_type: LogicalType {
                        kind: "object".into(),
                        nullable: true,
                        ..Default::default()
                    },
                    ..Default::default()
                },
                Column {
                    name: "status".into(),
                    logical_type: LogicalType {
                        kind: "enum".into(),
                        nullable: false,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let caps = Capabilities::complete(&["integer", "string"]);

        let f_dunder = parse_filter_entry(&res, &caps, "my__col", "abc").unwrap();
        assert_eq!(f_dunder.field, "my__col");
        assert_eq!(f_dunder.operator, "eq");

        let f_notin = parse_filter_entry(&res, &caps, "my__col__notin", "a, b").unwrap();
        assert_eq!(f_notin.operator, "notin");
        assert_eq!(f_notin.value, json!(["a", "b"]));

        let f_like = parse_filter_entry(&res, &caps, "status__ilike", "act%").unwrap();
        assert_eq!(f_like.value, json!("act%"));

        let f_json = parse_filter_entry(&res, &caps, "meta", r#"{"k":1}"#).unwrap();
        assert_eq!(f_json.value, json!({"k": 1}));

        let sorts = parse_sort_tokens(&res, &caps, "+my__col,status:desc", false).unwrap();
        assert_eq!(sorts.len(), 2);
        assert!(!sorts[0].descending);
        assert!(sorts[1].descending);
    }
}
