//! Statements in the SQLite dialect, shared by the SQLite (sqlx) and Turso drivers: a builder
//! that numbers its placeholders (`?1`, `?2`, …), values that depend on no SDK, and the WHERE,
//! keyset seek, ORDER BY and LIMIT clauses. Each driver converts [`SqlValue`]s to its own type.

use super::{field, order_keys, quote_ident, table};
use crate::{
    contract::{Filter, LogicalType, Operation, QuerySpec, Relationship, Resource, Traverse},
    engine::EngineError,
    validation::decode_binary,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE};
use serde_json::{Value, json};
use std::fmt::Write;

/// SQLite's default bound-parameter ceiling for one statement.
pub const MAX_STATEMENT_PARAMS: usize = 32_766;

/// A bound value, in SQLite's storage classes.
#[derive(Clone, Debug, PartialEq)]
pub enum SqlValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl SqlValue {
    /// A JSON value as SQLite stores it: booleans as 0 or 1, arrays and objects as JSON text.
    pub fn from_json(value: Value) -> Result<Self, EngineError> {
        Ok(match value {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Integer(i64::from(b)),
            Value::Number(n) => number(&n)?,
            Value::String(s) => Self::Text(s),
            other => Self::Text(other.to_string()),
        })
    }
}

fn number(n: &serde_json::Number) -> Result<SqlValue, EngineError> {
    if let Some(i) = n.as_i64() {
        Ok(SqlValue::Integer(i))
    } else if let Some(f) = n.as_f64() {
        Ok(SqlValue::Real(f))
    } else {
        Err(EngineError::invalid("Number outside SQLite range"))
    }
}

/// SQL text and the values bound to its numbered placeholders.
#[derive(Debug, Default)]
pub struct SqlBuilder {
    sql: String,
    params: Vec<SqlValue>,
}

impl SqlBuilder {
    pub fn new(initial: impl Into<String>) -> Self {
        Self {
            sql: initial.into(),
            params: Vec::new(),
        }
    }

    pub fn push(&mut self, fragment: impl std::fmt::Display) -> &mut Self {
        let _ = write!(self.sql, "{fragment}");
        self
    }

    /// Append the next placeholder, `?N`, bound to `value`.
    pub fn push_bind(&mut self, value: SqlValue) -> &mut Self {
        self.params.push(value);
        let _ = write!(self.sql, "?{}", self.params.len());
        self
    }

    pub fn sql(&self) -> &str {
        &self.sql
    }

    pub fn into_parts(self) -> (String, Vec<SqlValue>) {
        (self.sql, self.params)
    }
}

/// Bind `value` for column `name` of `r`: JSON columns as text, binary columns decoded from
/// their text form.
pub fn bind(
    q: &mut SqlBuilder,
    r: &Resource,
    name: &str,
    value: &Value,
) -> Result<(), EngineError> {
    let kind = r
        .column(name)
        .ok_or_else(|| EngineError::invalid("Unknown column"))?
        .logical_type
        .kind
        .as_str();
    let bound = match (kind, value) {
        ("json", _) => SqlValue::Text(value.to_string()),
        ("binary", Value::String(s)) => SqlValue::Blob(
            decode_binary(s).ok_or_else(|| EngineError::invalid("Invalid binary value"))?,
        ),
        (_, Value::Number(n)) => number(n)?,
        (_, other) => SqlValue::from_json(other.clone())?,
    };
    q.push_bind(bound);
    Ok(())
}

/// Fail when a statement would bind more than `max` parameters.
pub fn check_bind_count(
    initial: usize,
    filters: &[&[Filter]],
    max: usize,
) -> Result<(), EngineError> {
    if super::bind_count(initial, filters) > max {
        return Err(EngineError::invalid("Too many query arguments"));
    }
    Ok(())
}

/// Identity equalities, then filters, joined by AND after `prefix` (`" WHERE "`, `" AND "`).
pub fn predicate(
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
            q.push("lower(").push(col).push(") LIKE lower(");
            bind(q, r, name, v)?;
            q.push(")");
            continue;
        }
        if matches!(op, "in" | "notin") {
            let values = v
                .as_array()
                .ok_or_else(|| EngineError::invalid("Membership requires a list"))?;
            if values.is_empty() {
                q.push(if op == "in" { "0" } else { "1" });
                continue;
            }
            q.push(col)
                .push(if op == "in" { " IN (" } else { " NOT IN (" });
            for (j, item) in values.iter().enumerate() {
                if j > 0 {
                    q.push(",");
                }
                bind(q, r, name, item)?;
            }
            q.push(")");
        } else {
            q.push(col);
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
                    _ => return Err(EngineError::invalid("Invalid filter operator")),
                });
                bind(q, r, name, v)?;
            }
        }
    }
    Ok(())
}

/// Restrict a collection read to the rows after its keyset cursor.
pub fn seek(q: &mut SqlBuilder, r: &Resource, op: &Operation) -> Result<(), EngineError> {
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

/// ` ORDER BY` the [`order_keys`], when there are any.
pub fn order(
    q: &mut SqlBuilder,
    r: &Resource,
    b: Option<&Resource>,
    spec: &QuerySpec,
    alias: &str,
) {
    let keys = order_keys(r, b, spec, alias);
    if !keys.is_empty() {
        q.push(" ORDER BY ").push(keys.join(","));
    }
}

/// ` LIMIT ? OFFSET ?`.
pub fn page(q: &mut SqlBuilder, spec: &QuerySpec) -> Result<(), EngineError> {
    let limit = i64::try_from(spec.limit).map_err(|_| EngineError::invalid("Invalid limit"))?;
    let offset = i64::try_from(spec.offset).map_err(|_| EngineError::invalid("Invalid offset"))?;
    q.push(" LIMIT ")
        .push_bind(SqlValue::Integer(limit))
        .push(" OFFSET ")
        .push_bind(SqlValue::Integer(offset));
    Ok(())
}

/// Bind budget of one batched traversal; beyond it the engine falls back to per-parent reads.
pub const MAX_BATCH_PARAMS: usize = 900;

/// One statement for the children of every parent: the parent keys become a `VALUES` CTE and
/// `ROW_NUMBER()` applies the per-parent offset and limit. `None` when this shape is unsupported.
pub fn traverse_batch_query(
    source: &Resource,
    target: &Resource,
    backing: Option<&Resource>,
    rel: &Relationship,
    parent_keys: &[Vec<(String, Value)>],
    op: &Traverse,
) -> Result<Option<SqlBuilder>, EngineError> {
    if rel.kind != "foreign_key" || backing.is_some() || op.with_edge || !op.edge_filters.is_empty()
    {
        return Ok(None);
    }
    let [from, to, ..] = rel.oriented(&op.direction)?;
    if from.is_empty()
        || from.len() != to.len()
        || from.iter().any(|f| source.column(f).is_none())
        || to.iter().any(|f| target.column(f).is_none())
    {
        return Err(EngineError::invalid("Invalid relationship join fields"));
    }
    if source.primary_key_columns.is_empty() {
        return Ok(None);
    }
    // Join keys that are part of the parent identity come straight from VALUES; otherwise
    // the parent table is joined on its primary key to read them.
    let direct = from.iter().all(|f| source.primary_key_columns.contains(f));
    let keys: &[String] = if direct {
        from
    } else {
        &source.primary_key_columns
    };
    let binds = parent_keys.len().saturating_mul(keys.len() + 1) + 2;
    if check_bind_count(binds, &[&op.query.filters], MAX_BATCH_PARAMS).is_err() {
        return Ok(None);
    }

    let key_names = (0..keys.len())
        .map(|i| format!("__axion_k{i}"))
        .collect::<Vec<_>>();
    let mut q = SqlBuilder::new("WITH __axion_parents(__axion_parent_idx,");
    q.push(key_names.join(",")).push(") AS (VALUES ");
    for (index, identity) in parent_keys.iter().enumerate() {
        crate::driver::complete_identity(source, identity)?;
        q.push(if index == 0 { "(" } else { ",(" });
        q.push_bind(SqlValue::Integer(
            i64::try_from(index).map_err(|_| EngineError::invalid("Batch too large"))?,
        ));
        for key in keys {
            let (_, value) = identity
                .iter()
                .find(|(name, _)| name == key)
                .ok_or_else(|| EngineError::invalid("Complete identity required"))?;
            q.push(",");
            bind(&mut q, source, key, value)?;
        }
        q.push(")");
    }

    let columns = target
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| format!("b.{} AS b{i}", quote_ident(&c.name)))
        .collect::<Vec<_>>()
        .join(",");
    let order = order_keys(target, None, &op.query, "b");
    let order = if order.is_empty() {
        String::new()
    } else {
        format!(" ORDER BY {}", order.join(","))
    };
    q.push(") SELECT * FROM (SELECT p.__axion_parent_idx AS __axion_parent_idx,")
        .push(columns)
        .push(",ROW_NUMBER() OVER (PARTITION BY p.__axion_parent_idx")
        .push(order)
        .push(") AS __axion_rn FROM __axion_parents p");
    let on = |alias: &str, fields: &[String]| {
        key_names
            .iter()
            .zip(fields)
            .map(|(key, field)| format!("{alias}.{}=p.{key}", quote_ident(field)))
            .collect::<Vec<_>>()
            .join(" AND ")
    };
    if direct {
        q.push(" JOIN ")
            .push(table(target))
            .push(" b ON ")
            .push(on("b", to));
    } else {
        let join = from
            .iter()
            .zip(to)
            .map(|(a, b)| format!("a.{}=b.{}", quote_ident(a), quote_ident(b)))
            .collect::<Vec<_>>()
            .join(" AND ");
        q.push(" JOIN ")
            .push(table(source))
            .push(" a ON ")
            .push(on("a", keys));
        q.push(" JOIN ")
            .push(table(target))
            .push(" b ON ")
            .push(join);
    }
    predicate(&mut q, target, &[], &op.query.filters, "b", " WHERE ")?;

    let offset =
        i64::try_from(op.query.offset).map_err(|_| EngineError::invalid("Invalid offset"))?;
    let limit = i64::try_from(op.query.limit).map_err(|_| EngineError::invalid("Invalid limit"))?;
    q.push(") WHERE __axion_rn > ");
    q.push_bind(SqlValue::Integer(offset));
    q.push(" AND __axion_rn <= ");
    q.push_bind(SqlValue::Integer(offset.saturating_add(limit)));
    q.push(" ORDER BY __axion_parent_idx ASC, __axion_rn ASC");
    Ok(Some(q))
}

/// The statement for the related records of one parent: target columns aliased `b0`, `b1`, …,
/// and the edge's `e0`, … when the edge is requested.
pub fn traverse_query(
    source: &Resource,
    target: &Resource,
    backing: Option<&Resource>,
    rel: &Relationship,
    op: &Traverse,
) -> Result<SqlBuilder, EngineError> {
    check_bind_count(
        op.identity.len().saturating_add(2),
        &[&op.query.filters, &op.edge_filters],
        MAX_STATEMENT_PARAMS,
    )?;
    if !matches!(rel.kind.as_str(), "foreign_key" | "edge") {
        return Err(EngineError::unsupported(
            "Relationship traversal unsupported",
        ));
    }
    let [from, to, ef, et] = rel.oriented(&op.direction)?;
    let pair = |l: &str, r: &str, a: &[String], b: &[String]| {
        a.iter()
            .zip(b)
            .map(|(a, b)| format!("{l}.{}={r}.{}", quote_ident(a), quote_ident(b)))
            .collect::<Vec<_>>()
            .join(" AND ")
    };
    let select = |r: &Resource, alias: &str| {
        r.columns
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{alias}.{} AS {alias}{i}", quote_ident(&c.name)))
            .collect::<Vec<_>>()
            .join(",")
    };
    let mut q = SqlBuilder::new(format!("SELECT {}", select(target, "b")));
    if op.with_edge {
        let edge = backing.ok_or_else(|| EngineError::invalid("Missing edge resource"))?;
        q.push(",").push(select(edge, "e"));
    }
    q.push(" FROM ").push(table(source)).push(" a");
    if let Some(edge) = backing {
        let f = pair("a", "e", from, ef);
        let t = pair("b", "e", to, et);
        q.push(" JOIN ").push(table(edge)).push(" e ON ");
        if !rel.directed && rel.source == rel.target {
            let rf = pair("a", "e", to, et);
            let rt = pair("b", "e", from, ef);
            q.push(format!(
                "({f}) OR ({rf}) JOIN {} b ON (({f}) AND ({t})) OR (({rf}) AND ({rt}))",
                table(target)
            ));
        } else {
            q.push(f)
                .push(" JOIN ")
                .push(table(target))
                .push(" b ON ")
                .push(t);
        }
    } else {
        q.push(" JOIN ")
            .push(table(target))
            .push(" b ON ")
            .push(pair("a", "b", from, to));
    }
    predicate(&mut q, source, &op.identity, &[], "a", " WHERE ")?;
    predicate(&mut q, target, &[], &op.query.filters, "b", " AND ")?;
    if let Some(edge) = backing {
        predicate(&mut q, edge, &[], &op.edge_filters, "e", " AND ")?;
    }
    order(&mut q, target, backing, &op.query, "b");
    page(&mut q, &op.query)?;
    Ok(q)
}

/// The statement that creates, updates or deletes one record; creates and updates return the
/// row (`RETURNING *`), deletes their row count.
pub fn write_query(r: &Resource, op: &Operation) -> Result<SqlBuilder, EngineError> {
    check_bind_count(
        op.identity
            .len()
            .saturating_add(op.values.len())
            .saturating_add(2),
        &[&op.query.filters],
        MAX_STATEMENT_PARAMS,
    )?;
    let mut q = SqlBuilder::new(match op.kind.as_str() {
        "create" => format!("INSERT INTO {}", table(r)),
        "update" if !op.values.is_empty() => format!("UPDATE {} SET ", table(r)),
        "update" => format!("SELECT * FROM {}", table(r)),
        "delete" => format!("DELETE FROM {}", table(r)),
        _ => return Err(EngineError::unsupported("Operation unsupported")),
    });
    match op.kind.as_str() {
        "create" if op.values.is_empty() => {
            q.push(" DEFAULT VALUES");
        }
        "create" => {
            q.push(" (")
                .push(
                    op.values
                        .iter()
                        .map(|(n, _)| quote_ident(n))
                        .collect::<Vec<_>>()
                        .join(","),
                )
                .push(") VALUES (");
            for (i, (n, v)) in op.values.iter().enumerate() {
                if i > 0 {
                    q.push(",");
                }
                bind(&mut q, r, n, v)?;
            }
            q.push(")");
        }
        "update" => {
            for (i, (n, v)) in op.values.iter().enumerate() {
                if i > 0 {
                    q.push(",");
                }
                q.push(quote_ident(n)).push("=");
                bind(&mut q, r, n, v)?;
            }
        }
        _ => (),
    }
    if op.kind != "create" {
        if op.identity.is_empty() {
            return Err(EngineError::invalid("Complete identity required"));
        }
        predicate(&mut q, r, &op.identity, &[], "", " WHERE ")?;
    }
    if op.kind == "create" || (op.kind == "update" && !op.values.is_empty()) {
        q.push(" RETURNING *");
    }
    Ok(q)
}

/// A write that matches no row, which takes SQLite's database write lock: a concurrent writer
/// waits instead of changing a record between a read and the write that follows it.
pub fn lock_query(r: &Resource) -> Result<String, EngineError> {
    let Some(key) = r.primary_key_columns.first() else {
        return Err(EngineError::unsupported("Resource has no primary key"));
    };
    Ok(format!(
        "UPDATE {} SET {key} = {key} WHERE 0",
        table(r),
        key = quote_ident(key)
    ))
}

/// A result cell, borrowed from the driver's row.
#[derive(Clone, Copy, Debug)]
pub enum Cell<'a> {
    Null,
    Integer(i64),
    Real(f64),
    Text(&'a str),
    Blob(&'a [u8]),
}

/// A cell as the JSON value of a column of type `ty`: integers as booleans or decimal text when
/// the column says so, reals as decimal text at the column's scale, blobs as URL-safe base64,
/// JSON columns parsed.
pub fn decode_cell(cell: Cell<'_>, ty: &LogicalType) -> Result<Value, EngineError> {
    let kind = ty.kind.as_str();
    Ok(match cell {
        Cell::Null => Value::Null,
        Cell::Integer(n) if kind == "boolean" => Value::Bool(n != 0),
        Cell::Integer(n) if kind == "decimal" => Value::String(n.to_string()),
        Cell::Integer(n) => Value::from(n),
        Cell::Real(f) if kind == "decimal" => Value::String(format!(
            "{:.*}",
            ty.scale.unwrap_or(10).clamp(0, 64) as usize,
            f
        )),
        Cell::Real(f) => json!(f),
        Cell::Blob(bytes) => Value::String(URL_SAFE.encode(bytes)),
        Cell::Text(s) if kind == "json" => serde_json::from_str(s)
            .map_err(|_| EngineError::invalid_record("Invalid JSON value"))?,
        Cell::Text(s) => Value::String(s.to_owned()),
    })
}

/// The statement for one page of a collection: `SELECT *` with identity and filters, the
/// keyset seek, ORDER BY and LIMIT.
pub fn read_query(r: &Resource, op: &Operation) -> Result<SqlBuilder, EngineError> {
    check_bind_count(
        op.identity
            .len()
            .saturating_add(op.values.len())
            .saturating_add(2),
        &[&op.query.filters],
        MAX_STATEMENT_PARAMS,
    )?;
    let mut q = SqlBuilder::new(format!("SELECT * FROM {}", table(r)));
    predicate(&mut q, r, &op.identity, &op.query.filters, "", " WHERE ")?;
    seek(&mut q, r, op)?;
    order(&mut q, r, None, &op.query, "");
    page(&mut q, &op.query)?;
    Ok(q)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_are_numbered_in_bind_order() {
        let mut q = SqlBuilder::new("SELECT 1 WHERE a = ");
        q.push_bind(SqlValue::Text("x".into()))
            .push(" AND b = ")
            .push_bind(SqlValue::Integer(2));
        page(
            &mut q,
            &QuerySpec {
                limit: 5,
                offset: 1,
                ..Default::default()
            },
        )
        .unwrap();
        let (sql, params) = q.into_parts();
        assert_eq!(sql, "SELECT 1 WHERE a = ?1 AND b = ?2 LIMIT ?3 OFFSET ?4");
        assert_eq!(params[2..], [SqlValue::Integer(5), SqlValue::Integer(1)]);
    }

    #[test]
    fn json_values_take_sqlite_storage_classes() {
        let value = |v| SqlValue::from_json(v).unwrap();
        assert_eq!(value(serde_json::json!(true)), SqlValue::Integer(1));
        assert_eq!(value(serde_json::json!(1.5)), SqlValue::Real(1.5));
        assert_eq!(value(serde_json::json!([1])), SqlValue::Text("[1]".into()));
        assert_eq!(value(Value::Null), SqlValue::Null);
    }
}
