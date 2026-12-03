//! WHERE, keyset seek, ORDER BY, LIMIT and the bind budget.

use crate::{
    error::bad,
    query::builder::{SqlBuilder, bind_value},
};
use axion_db::{
    contract::{Filter, Operation, QuerySpec, Resource},
    engine::EngineError,
    sql::{field, order_keys},
};
use serde_json::Value;
use turso::Value as TursoValue;

/// SQLite's default bound-parameter ceiling for one statement.
pub(crate) const MAX_STATEMENT_PARAMS: usize = 32_766;

pub(crate) fn check_bind_count(
    initial: usize,
    filters: &[&[Filter]],
    max: usize,
) -> Result<(), EngineError> {
    if axion_db::sql::bind_count(initial, filters) > max {
        return Err(bad("Too many query arguments"));
    }
    Ok(())
}

pub(crate) fn predicate(
    q: &mut SqlBuilder,
    r: &Resource,
    keys: &[(String, Value)],
    filters: &[Filter],
    alias: &str,
    prefix: &str,
) -> Result<(), EngineError> {
    for (i, (name, op, v)) in keys
        .iter()
        .map(|(n, v)| (n.as_str(), "eq", v))
        .chain(
            filters
                .iter()
                .map(|f| (f.field.as_str(), f.operator.as_str(), &f.value)),
        )
        .enumerate()
    {
        q.push(if i == 0 { prefix } else { " AND " });
        let col = field(alias, name);
        if op == "ilike" {
            q.push("lower(").push(&col).push(") LIKE lower(");
            bind_value(q, r, name, v)?;
            q.push(")");
            continue;
        }
        if matches!(op, "in" | "notin") {
            let values = v
                .as_array()
                .ok_or_else(|| bad("Membership requires a list"))?;
            if values.is_empty() {
                q.push(if op == "in" { "0" } else { "1" });
                continue;
            }
            q.push(&col)
                .push(if op == "in" { " IN (" } else { " NOT IN (" });
            for (j, item) in values.iter().enumerate() {
                if j > 0 {
                    q.push(",");
                }
                bind_value(q, r, name, item)?;
            }
            q.push(")");
        } else {
            q.push(&col);
            if op == "isnull" || (v.is_null() && matches!(op, "eq" | "ne" | "neq")) {
                q.push(
                    if op == "eq" || (op == "isnull" && v.as_bool() == Some(true)) {
                        " IS NULL"
                    } else {
                        " IS NOT NULL"
                    },
                );
            } else {
                q.push(match op {
                    "eq" => " = ",
                    "ne" | "neq" => " != ",
                    "gt" => " > ",
                    "gte" => " >= ",
                    "lt" => " < ",
                    "lte" => " <= ",
                    "like" => " LIKE ",
                    _ => return Err(bad("Invalid filter operator")),
                });
                bind_value(q, r, name, v)?;
            }
        }
    }
    Ok(())
}

/// Restrict a collection read to the rows after its keyset cursor.
pub(crate) fn seek(q: &mut SqlBuilder, r: &Resource, op: &Operation) -> Result<(), EngineError> {
    let groups = op.query.keyset();
    if groups.is_empty() {
        return Ok(());
    }
    let filtered = !op.identity.is_empty() || !op.query.filters.is_empty();
    q.push(if filtered { " AND (" } else { " WHERE (" });
    for (i, group) in groups.iter().enumerate() {
        q.push(if i == 0 { "(" } else { " OR (" });
        predicate(q, r, &[], group, "", "")?;
        q.push(")");
    }
    q.push(")");
    Ok(())
}

pub(crate) fn order(
    q: &mut SqlBuilder,
    r: &Resource,
    b: Option<&Resource>,
    spec: &QuerySpec,
    alias: &str,
) {
    let keys = order_keys(r, b, spec, alias);
    if !keys.is_empty() {
        q.push(" ORDER BY ").push(&keys.join(","));
    }
}

pub(crate) fn page(q: &mut SqlBuilder, spec: &QuerySpec) -> Result<(), EngineError> {
    let limit = i64::try_from(spec.limit).map_err(|_| bad("Invalid limit"))?;
    let offset = i64::try_from(spec.offset).map_err(|_| bad("Invalid offset"))?;
    q.push(" LIMIT ")
        .push_bind(TursoValue::Integer(limit))
        .push(" OFFSET ")
        .push_bind(TursoValue::Integer(offset));
    Ok(())
}
