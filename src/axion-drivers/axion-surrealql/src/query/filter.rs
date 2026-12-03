//! WHERE, ORDER BY and pagination clauses.

use crate::{
    query::builder::{alloc_param, escape_ident},
    value::json_to_surreal_for_column,
};
use axion_db::{
    contract::{Filter, QuerySpec, Resource},
    engine::EngineError,
};
use serde_json::Value as JsonValue;
use surrealdb::types::{
    Array as SurrealArray, Number as SurrealNumber, Object as SurrealObject, Value as SurrealValue,
};

pub(crate) fn append_filters(
    clauses: &mut Vec<String>,
    params: &mut SurrealObject,
    next_param: &mut usize,
    resource: &Resource,
    filters: &[Filter],
    prefix: &str,
) -> Result<(), EngineError> {
    for filter in filters {
        let col = resource.column(&filter.field);
        let field_expr = format!("{prefix}{}", escape_ident(&filter.field));
        match filter.operator.as_str() {
            "eq" | "ne" | "neq" if filter.value.is_null() => {
                if filter.operator == "eq" {
                    clauses.push(format!("({field_expr} IS NONE OR {field_expr} IS NULL)"));
                } else {
                    clauses.push(format!(
                        "({field_expr} IS NOT NONE AND {field_expr} IS NOT NULL)"
                    ));
                }
            }
            "eq" | "ne" | "neq" | "gt" | "gte" | "lt" | "lte" => {
                let op = match filter.operator.as_str() {
                    "eq" => "=",
                    "ne" | "neq" => "!=",
                    "gt" => ">",
                    "gte" => ">=",
                    "lt" => "<",
                    "lte" => "<=",
                    _ => unreachable!(),
                };
                let key = alloc_param(next_param);
                let val = json_to_surreal_for_column(&filter.value, col)?;
                params.insert(key.clone(), val);
                clauses.push(format!("{field_expr} {op} ${key}"));
            }
            "in" | "notin" => {
                let JsonValue::Array(items) = &filter.value else {
                    return Err(EngineError::Invalid(
                        "Membership filter requires a list".into(),
                    ));
                };
                let converted: Vec<SurrealValue> = items
                    .iter()
                    .map(|item| json_to_surreal_for_column(item, col))
                    .collect::<Result<_, _>>()?;
                let key = alloc_param(next_param);
                params.insert(
                    key.clone(),
                    SurrealValue::Array(SurrealArray::from(converted)),
                );
                let kw = if filter.operator == "in" {
                    "IN"
                } else {
                    "NOT IN"
                };
                clauses.push(format!("{field_expr} {kw} ${key}"));
            }
            "isnull" => {
                let is_null = filter
                    .value
                    .as_bool()
                    .ok_or_else(|| EngineError::Invalid("isnull requires a boolean".into()))?;
                if is_null {
                    clauses.push(format!("({field_expr} IS NONE OR {field_expr} IS NULL)"));
                } else {
                    clauses.push(format!(
                        "({field_expr} IS NOT NONE AND {field_expr} IS NOT NULL)"
                    ));
                }
            }
            "like" | "ilike" => {
                let pattern = filter
                    .value
                    .as_str()
                    .ok_or_else(|| EngineError::Invalid("Pattern requires a string".into()))?;
                let regex = if filter.operator == "ilike" {
                    like_to_regex(&pattern.to_lowercase())
                } else {
                    like_to_regex(pattern)
                };
                let key = alloc_param(next_param);
                params.insert(key.clone(), SurrealValue::String(regex));
                if filter.operator == "ilike" {
                    clauses.push(format!(
                        "string::matches(string::lowercase({field_expr}), ${key})"
                    ));
                } else {
                    clauses.push(format!("string::matches({field_expr}, ${key})"));
                }
            }
            other => {
                return Err(EngineError::Unsupported(format!(
                    "Unsupported filter operator: {other}"
                )));
            }
        }
    }
    Ok(())
}

fn like_to_regex(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len() + 4);
    out.push('^');
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                if let Some(next) = chars.next() {
                    out.push_str(&regex::escape(&next.to_string()));
                } else {
                    out.push_str("\\\\");
                }
            }
            '%' => out.push_str(".*"),
            '_' => out.push('.'),
            other => out.push_str(&regex::escape(&other.to_string())),
        }
    }
    out.push('$');
    out
}

pub(crate) fn append_order_by(sql: &mut String, query: &QuerySpec, prefix: &str) {
    let mut parts: Vec<String> = Vec::with_capacity(query.sort.len() + 1);
    let mut has_id = false;
    for sort in &query.sort {
        if sort.field == "id" {
            has_id = true;
        }
        let dir = if sort.descending { "DESC" } else { "ASC" };
        parts.push(format!("{prefix}{} {dir}", escape_ident(&sort.field)));
    }
    if !has_id {
        parts.push(format!("{prefix}id ASC"));
    }
    sql.push_str(" ORDER BY ");
    sql.push_str(&parts.join(", "));
}

pub(crate) fn append_pagination(
    sql: &mut String,
    params: &mut SurrealObject,
    next_param: &mut usize,
    query: &QuerySpec,
) {
    let limit_key = alloc_param(next_param);
    params.insert(
        limit_key.clone(),
        SurrealValue::Number(SurrealNumber::Int(query.limit as i64)),
    );
    sql.push_str(&format!(" LIMIT ${limit_key}"));

    if query.offset > 0 {
        let offset_key = alloc_param(next_param);
        params.insert(
            offset_key.clone(),
            SurrealValue::Number(SurrealNumber::Int(query.offset as i64)),
        );
        sql.push_str(&format!(" START ${offset_key}"));
    }
}
