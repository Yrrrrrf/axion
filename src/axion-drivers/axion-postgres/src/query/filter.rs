//! WHERE, keyset seek, ORDER BY, LIMIT and the bind budget.

use crate::{
    error::Result,
    query::builder::{Casts, ROW, bind_col},
};
use axion_db::{
    contract::{Filter, QuerySpec, Resource},
    engine::EngineError,
    sql::qualified,
};
use sqlx::{Postgres, QueryBuilder};

pub(crate) fn filters(
    q: &mut QueryBuilder<'_, Postgres>,
    resource: &Resource,
    casts: &Casts,
    alias: &str,
    filters: &[Filter],
) -> Result<()> {
    for f in filters {
        if resource.column(&f.field).is_none() {
            return Err(EngineError::invalid("Unknown filter field"));
        }
        let selected = qualified(alias, &f.field);
        q.push(" AND ");
        match f.operator.as_str() {
            "isnull" => {
                q.push(selected).push(match f.value.as_bool() {
                    Some(true) => " IS NULL",
                    Some(false) => " IS NOT NULL",
                    None => return Err(EngineError::invalid("isnull requires a boolean")),
                });
            }
            "eq" | "ne" | "neq" if f.value.is_null() => {
                q.push(selected).push(if f.operator == "eq" {
                    " IS NULL"
                } else {
                    " IS NOT NULL"
                });
            }
            "in" | "notin" => {
                let values = f
                    .value
                    .as_array()
                    .ok_or_else(|| EngineError::invalid("Expected membership list"))?;
                let positive = f.operator == "in";
                if values.is_empty() {
                    q.push(if positive { "FALSE" } else { "TRUE" });
                    continue;
                }
                q.push(selected)
                    .push(if positive { " IN (" } else { " NOT IN (" });
                for (i, value) in values.iter().enumerate() {
                    if i != 0 {
                        q.push(", ");
                    }
                    bind_col(q, resource, casts, &f.field, value, false)?;
                }
                q.push(")");
            }
            "like" | "ilike" => {
                let pattern = f
                    .value
                    .as_str()
                    .ok_or_else(|| EngineError::invalid("Expected pattern string"))?;
                q.push(selected)
                    .push(if f.operator == "like" {
                        " LIKE "
                    } else {
                        " ILIKE "
                    })
                    .push_bind(pattern.to_owned());
            }
            operator => {
                let sql = match operator {
                    "eq" => " = ",
                    "ne" | "neq" => " <> ",
                    "gt" => " > ",
                    "gte" => " >= ",
                    "lt" => " < ",
                    "lte" => " <= ",
                    _ => return Err(EngineError::invalid("Unknown filter operator")),
                };
                q.push(selected).push(sql);
                bind_col(q, resource, casts, &f.field, &f.value, false)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn sort_page(
    q: &mut QueryBuilder<'_, Postgres>,
    resource: &Resource,
    query: &QuerySpec,
    mut cols: Vec<String>,
) -> Result<()> {
    if query.sort.is_empty() {
        cols.extend(
            resource
                .primary_key_columns
                .iter()
                .map(|name| qualified(ROW, name)),
        );
    } else {
        for sort in &query.sort {
            if resource.column(&sort.field).is_none() {
                return Err(EngineError::invalid("Unknown sort field"));
            }
            let direction = if sort.descending { "DESC" } else { "ASC" };
            cols.push(format!("{} {direction}", qualified(ROW, &sort.field)));
        }
    }
    if !cols.is_empty() {
        q.push(" ORDER BY ").push(cols.join(", "));
    }
    let limit = i64::try_from(query.limit).map_err(|_| EngineError::invalid("Limit too large"))?;
    let offset =
        i64::try_from(query.offset).map_err(|_| EngineError::invalid("Offset too large"))?;
    q.push(" LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind(offset);
    Ok(())
}

/// Restrict a collection read to the rows after its keyset cursor.
pub(crate) fn seek(
    q: &mut QueryBuilder<'_, Postgres>,
    resource: &Resource,
    casts: &Casts,
    query: &QuerySpec,
) -> Result<()> {
    let groups = query.keyset();
    if groups.is_empty() {
        return Ok(());
    }
    q.push(" AND (FALSE");
    for group in &groups {
        q.push(" OR (TRUE");
        filters(q, resource, casts, ROW, group)?;
        q.push(")");
    }
    q.push(")");
    Ok(())
}

pub(crate) fn check_bind_count(base: usize, filter_sets: &[&[Filter]]) -> Result<()> {
    let count = axion_db::sql::bind_count(base, filter_sets);
    if count > usize::from(u16::MAX) {
        return Err(EngineError::invalid("PostgreSQL parameter limit exceeded"));
    }
    Ok(())
}
