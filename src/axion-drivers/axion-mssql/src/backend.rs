//! T-SQL query builder, parameter binding, row decoding, CRUD execution, and traversal.

use crate::{
    MssqlClient,
    catalog::{qualified, quote_ident},
    tiberius_err,
};
use axion_db::{
    contract::{Filter, LogicalType, Operation, QuerySpec, Relationship, Resource, Traverse},
    engine::{BackendResult, EngineError},
};
use base64::{
    Engine as _,
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
};
use serde_json::{Map, Number, Value};
use tiberius::{ColumnData, Query, Row};
use uuid::Uuid;

type Result<T> = std::result::Result<T, EngineError>;
type Fields<'a> = &'a [(String, Value)];

const ROW: &str = "axion_row";
const SOURCE: &str = "axion_source";
const EDGE: &str = "axion_edge";
/// SQL Server allows at most 2,100 parameters per RPC / batch.
const MAX_MSSQL_PARAMS: usize = 2_099;

fn invalid(message: impl Into<String>) -> EngineError {
    EngineError::Invalid(message.into())
}

fn unsupported(message: impl Into<String>) -> EngineError {
    EngineError::Unsupported(message.into())
}

fn bad_row(message: impl Into<String>) -> EngineError {
    EngineError::InvalidRecord(message.into())
}

/// Owned parameter values bound positionally (`@P1`, `@P2`, ...) to a [`tiberius::Query`].
#[derive(Debug, Clone)]
pub(crate) enum BoundParam {
    Null,
    Bool(bool),
    I64(i64),
    F64(f64),
    Str(String),
    Bytes(Vec<u8>),
    Uuid(Uuid),
}

/// Incremental T-SQL query builder producing `@P1`, `@P2`, ... placeholders.
#[derive(Default)]
pub(crate) struct TsqlBuilder {
    sql: String,
    params: Vec<BoundParam>,
}

impl TsqlBuilder {
    pub(crate) fn new(initial: &str) -> Self {
        Self {
            sql: initial.to_owned(),
            params: Vec::new(),
        }
    }

    pub(crate) fn push(&mut self, fragment: &str) -> &mut Self {
        self.sql.push_str(fragment);
        self
    }

    pub(crate) fn push_bind(&mut self, param: BoundParam) -> &mut Self {
        self.params.push(param);
        let idx = self.params.len();
        self.sql.push_str(&format!("@P{idx}"));
        self
    }

    #[cfg(test)]
    pub(crate) fn sql(&self) -> &str {
        &self.sql
    }

    fn build_query(&self) -> Query<'_> {
        let mut query = Query::new(&self.sql);
        for param in &self.params {
            match param {
                BoundParam::Null => query.bind(Option::<&str>::None),
                BoundParam::Bool(b) => query.bind(*b),
                BoundParam::I64(n) => query.bind(*n),
                BoundParam::F64(f) => query.bind(*f),
                BoundParam::Str(s) => query.bind(s.as_str()),
                BoundParam::Bytes(b) => query.bind(b.as_slice()),
                BoundParam::Uuid(u) => query.bind(*u),
            }
        }
        query
    }

    async fn fetch_rows(&self, client: &mut MssqlClient) -> Result<Vec<Row>> {
        self.build_query()
            .query(client)
            .await
            .map_err(tiberius_err)?
            .into_first_result()
            .await
            .map_err(tiberius_err)
    }

    async fn execute(&self, client: &mut MssqlClient) -> Result<u64> {
        Ok(self
            .build_query()
            .execute(client)
            .await
            .map_err(tiberius_err)?
            .total())
    }
}

fn bind_value(value: &Value, tp: &LogicalType) -> Result<BoundParam> {
    if value.is_null() {
        return Ok(BoundParam::Null);
    }
    match tp.kind.as_str() {
        "boolean" => Ok(BoundParam::Bool(
            value
                .as_bool()
                .ok_or_else(|| invalid("Expected boolean value"))?,
        )),
        "integer" => {
            if let Some(n) = value.as_i64() {
                Ok(BoundParam::I64(n))
            } else if let Some(s) = value.as_str() {
                Ok(BoundParam::I64(
                    s.parse().map_err(|_| invalid("Invalid integer value"))?,
                ))
            } else {
                Err(invalid("Expected integer value"))
            }
        }
        "number" => {
            if let Some(f) = value.as_f64() {
                Ok(BoundParam::F64(f))
            } else if let Some(s) = value.as_str() {
                Ok(BoundParam::F64(
                    s.parse().map_err(|_| invalid("Invalid number value"))?,
                ))
            } else {
                Err(invalid("Expected numeric value"))
            }
        }
        "uuid" => {
            let s = value
                .as_str()
                .ok_or_else(|| invalid("Expected UUID string"))?;
            let parsed = Uuid::parse_str(s).map_err(|_| invalid("Invalid UUID value"))?;
            Ok(BoundParam::Uuid(parsed))
        }
        "binary" => {
            let encoded = value
                .as_str()
                .ok_or_else(|| invalid("Expected base64 bytes"))?;
            let decoded = URL_SAFE
                .decode(encoded)
                .or_else(|_| URL_SAFE_NO_PAD.decode(encoded))
                .map_err(|_| invalid("Invalid base64 bytes"))?;
            Ok(BoundParam::Bytes(decoded))
        }
        "decimal" => Ok(BoundParam::Str(
            value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string()),
        )),
        _ => Ok(BoundParam::Str(
            value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string()),
        )),
    }
}

fn check_bind_count(base: usize, filter_sets: &[&[Filter]]) -> Result<()> {
    let count = filter_sets
        .iter()
        .flat_map(|set| set.iter())
        .map(|f| match f.operator.as_str() {
            "in" | "notin" => f.value.as_array().map_or(0, Vec::len),
            "isnull" => 0,
            "eq" | "ne" | "neq" if f.value.is_null() => 0,
            _ => 1,
        })
        .fold(base, usize::saturating_add);
    if count > MAX_MSSQL_PARAMS {
        return Err(invalid("SQL Server parameter limit (2100) exceeded"));
    }
    Ok(())
}

fn complete_identity(resource: &Resource, identity: Fields<'_>) -> Result<()> {
    if resource.primary_key_columns.is_empty()
        || identity.len() != resource.primary_key_columns.len()
        || !resource
            .primary_key_columns
            .iter()
            .all(|pk| identity.iter().any(|(k, v)| k == pk && !v.is_null()))
    {
        return Err(invalid("Complete primary key identity required"));
    }
    Ok(())
}

fn push_identities(
    q: &mut TsqlBuilder,
    resource: &Resource,
    alias: &str,
    identity: Fields<'_>,
) -> Result<()> {
    for (name, value) in identity {
        let col = resource
            .column(name)
            .ok_or_else(|| invalid("Unknown identity field"))?;
        q.push(" AND ")
            .push(&qualified(alias, name))
            .push(" = ")
            .push_bind(bind_value(value, &col.logical_type)?);
    }
    Ok(())
}

fn push_filters(
    q: &mut TsqlBuilder,
    resource: &Resource,
    alias: &str,
    filters: &[Filter],
) -> Result<()> {
    for f in filters {
        let col = resource
            .column(&f.field)
            .ok_or_else(|| invalid("Unknown filter field"))?;
        let selected = qualified(alias, &f.field);
        q.push(" AND ");
        match f.operator.as_str() {
            "isnull" => {
                let is_null = f
                    .value
                    .as_bool()
                    .ok_or_else(|| invalid("isnull filter requires boolean value"))?;
                q.push(&selected)
                    .push(if is_null { " IS NULL" } else { " IS NOT NULL" });
            }
            "eq" if f.value.is_null() => {
                q.push(&selected).push(" IS NULL");
            }
            "ne" | "neq" if f.value.is_null() => {
                q.push(&selected).push(" IS NOT NULL");
            }
            "in" | "notin" => {
                let items = f
                    .value
                    .as_array()
                    .ok_or_else(|| invalid("in/notin filter requires array value"))?;
                if items.is_empty() {
                    q.push(if f.operator == "in" { "1 = 0" } else { "1 = 1" });
                } else {
                    q.push(&selected).push(if f.operator == "in" {
                        " IN ("
                    } else {
                        " NOT IN ("
                    });
                    for (i, item) in items.iter().enumerate() {
                        if i != 0 {
                            q.push(", ");
                        }
                        q.push_bind(bind_value(item, &col.logical_type)?);
                    }
                    q.push(")");
                }
            }
            "like" => {
                let pattern = f
                    .value
                    .as_str()
                    .ok_or_else(|| invalid("Expected pattern string"))?;
                q.push(&selected)
                    .push(" LIKE ")
                    .push_bind(BoundParam::Str(pattern.to_owned()));
            }
            "ilike" => {
                let pattern = f
                    .value
                    .as_str()
                    .ok_or_else(|| invalid("Expected pattern string"))?;
                q.push("LOWER(")
                    .push(&selected)
                    .push(") LIKE LOWER(")
                    .push_bind(BoundParam::Str(pattern.to_owned()))
                    .push(")");
            }
            operator => {
                let sql_op = match operator {
                    "eq" => " = ",
                    "ne" | "neq" => " <> ",
                    "gt" => " > ",
                    "gte" => " >= ",
                    "lt" => " < ",
                    "lte" => " <= ",
                    _ => return Err(invalid("Unknown filter operator")),
                };
                q.push(&selected)
                    .push(sql_op)
                    .push_bind(bind_value(&f.value, &col.logical_type)?);
            }
        }
    }
    Ok(())
}

fn push_sort_page(
    q: &mut TsqlBuilder,
    resource: &Resource,
    query: &QuerySpec,
    mut extra_order: Vec<String>,
) -> Result<()> {
    if query.sort.is_empty() {
        extra_order.extend(
            resource
                .primary_key_columns
                .iter()
                .map(|c| format!("{} ASC", qualified(ROW, c))),
        );
    } else {
        for sort in &query.sort {
            if resource.column(&sort.field).is_none() {
                return Err(invalid("Unknown sort field"));
            }
            let dir = if sort.descending { "DESC" } else { "ASC" };
            extra_order.push(format!("{} {dir}", qualified(ROW, &sort.field)));
        }
    }
    // T-SQL OFFSET ... FETCH NEXT requires an ORDER BY clause (fall back to (SELECT NULL) on keyless views).
    if extra_order.is_empty() {
        q.push(" ORDER BY (SELECT NULL)");
    } else {
        q.push(" ORDER BY ").push(&extra_order.join(", "));
    }
    let offset = i64::try_from(query.offset).map_err(|_| invalid("Offset too large"))?;
    let limit = i64::try_from(query.limit).map_err(|_| invalid("Limit too large"))?;
    q.push(" OFFSET ")
        .push_bind(BoundParam::I64(offset))
        .push(" ROWS FETCH NEXT ")
        .push_bind(BoundParam::I64(limit))
        .push(" ROWS ONLY");
    Ok(())
}

fn decode_row(row: &Row) -> Result<Value> {
    let mut map = Map::with_capacity(row.len());
    for (idx, (col, cell)) in row.cells().enumerate() {
        let val = decode_cell(row, idx, cell)?;
        map.insert(col.name().to_owned(), val);
    }
    Ok(Value::Object(map))
}

fn decode_cell(row: &Row, idx: usize, cell: &ColumnData<'static>) -> Result<Value> {
    match cell {
        ColumnData::U8(v) => Ok(v.map_or(Value::Null, |n| Value::Number(Number::from(n)))),
        ColumnData::I16(v) => Ok(v.map_or(Value::Null, |n| Value::Number(Number::from(n)))),
        ColumnData::I32(v) => Ok(v.map_or(Value::Null, |n| Value::Number(Number::from(n)))),
        ColumnData::I64(v) => Ok(v.map_or(Value::Null, |n| Value::Number(Number::from(n)))),
        ColumnData::F32(v) => Ok(v
            .and_then(|f| Number::from_f64(f64::from(f)))
            .map_or(Value::Null, Value::Number)),
        ColumnData::F64(v) => Ok(v
            .and_then(Number::from_f64)
            .map_or(Value::Null, Value::Number)),
        ColumnData::Bit(v) => Ok(v.map_or(Value::Null, Value::Bool)),
        ColumnData::String(v) => Ok(v
            .as_deref()
            .map_or(Value::Null, |s| Value::String(s.to_owned()))),
        ColumnData::Guid(v) => Ok(v.map_or(Value::Null, |u| Value::String(u.to_string()))),
        ColumnData::Binary(v) => Ok(v
            .as_deref()
            .map_or(Value::Null, |b| Value::String(URL_SAFE.encode(b)))),
        ColumnData::Numeric(v) => Ok(v.map_or(Value::Null, |n| Value::String(n.to_string()))),
        ColumnData::Xml(v) => Ok(v
            .as_deref()
            .map_or(Value::Null, |x| Value::String(x.to_string()))),
        ColumnData::Date(_) => {
            let d: Option<chrono::NaiveDate> = row.try_get(idx).map_err(tiberius_err)?;
            Ok(d.map_or(Value::Null, |v| {
                Value::String(v.format("%Y-%m-%d").to_string())
            }))
        }
        ColumnData::Time(_) => {
            let t: Option<chrono::NaiveTime> = row.try_get(idx).map_err(tiberius_err)?;
            Ok(t.map_or(Value::Null, |v| {
                Value::String(v.format("%H:%M:%S%.f").to_string())
            }))
        }
        ColumnData::DateTime(_) | ColumnData::SmallDateTime(_) | ColumnData::DateTime2(_) => {
            let dt: Option<chrono::NaiveDateTime> = row.try_get(idx).map_err(tiberius_err)?;
            Ok(dt.map_or(Value::Null, |v| {
                Value::String(v.format("%Y-%m-%dT%H:%M:%S%.f").to_string())
            }))
        }
        ColumnData::DateTimeOffset(_) => {
            let dto: Option<chrono::DateTime<chrono::FixedOffset>> =
                row.try_get(idx).map_err(tiberius_err)?;
            Ok(dto.map_or(Value::Null, |v| Value::String(v.to_rfc3339())))
        }
    }
}

/// Format a valid T-SQL column type declaration for a temporary `@__axion_pk` table variable.
fn tsql_pk_column_type(col: &axion_db::contract::Column) -> String {
    let base = col
        .logical_type
        .native
        .as_deref()
        .unwrap_or(&col.sql_type)
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "nvarchar" | "nchar" | "varchar" | "char" | "varbinary" | "binary" => {
            if let Some(len) = col.logical_type.max_length.filter(|&n| n > 0) {
                format!("{base}({len})")
            } else {
                format!("{base}(MAX)")
            }
        }
        "decimal" | "numeric" => {
            let p = col.logical_type.precision.unwrap_or(18);
            let s = col.logical_type.scale.unwrap_or(0);
            format!("{base}({p}, {s})")
        }
        "" => match col.logical_type.kind.as_str() {
            "integer" => "bigint".into(),
            "uuid" => "uniqueidentifier".into(),
            "decimal" => "decimal(38, 10)".into(),
            "boolean" => "bit".into(),
            _ => "nvarchar(450)".into(),
        },
        other => other.to_owned(),
    }
}

pub(crate) async fn execute(
    client: &mut MssqlClient,
    resource: &Resource,
    op: &Operation,
) -> Result<BackendResult> {
    let identity = &op.identity;
    let values = &op.values;
    check_bind_count(
        identity
            .len()
            .saturating_add(values.len())
            .saturating_add(2),
        &[&op.query.filters],
    )?;
    if !op.unset.is_empty() {
        return Err(unsupported("Field removal is unsupported in SQL Server"));
    }
    if matches!(op.kind.as_str(), "update" | "delete") {
        complete_identity(resource, identity)?;
    }
    if !resource.supported_operations.contains(&op.kind) {
        return Err(unsupported("Operation unsupported on resource"));
    }
    for (name, _) in values {
        let field = resource
            .column(name)
            .ok_or_else(|| invalid("Unknown write field"))?;
        if field.read_only || (op.kind == "update" && resource.primary_key_columns.contains(name)) {
            return Err(invalid("Field cannot be written"));
        }
    }

    let tbl = qualified(&resource.schema, &resource.name);
    let alias = quote_ident(ROW);

    match op.kind.as_str() {
        "read" => {
            let mut q = TsqlBuilder::new("SELECT ");
            q.push(&alias)
                .push(".* FROM ")
                .push(&tbl)
                .push(" AS ")
                .push(&alias)
                .push(" WHERE 1 = 1");
            push_identities(&mut q, resource, ROW, identity)?;
            push_filters(&mut q, resource, ROW, &op.query.filters)?;
            push_sort_page(&mut q, resource, &op.query, Vec::new())?;
            let rows = q.fetch_rows(client).await?;
            let decoded: Vec<Value> = rows.iter().map(decode_row).collect::<Result<_>>()?;
            Ok(BackendResult::Rows(decoded))
        }
        "update" if values.is_empty() => {
            let mut q = TsqlBuilder::new("SELECT TOP 1 ");
            q.push(&alias)
                .push(".* FROM ")
                .push(&tbl)
                .push(" AS ")
                .push(&alias)
                .push(" WHERE 1 = 1");
            push_identities(&mut q, resource, ROW, identity)?;
            let rows = q.fetch_rows(client).await?;
            Ok(BackendResult::Record(
                rows.first().map(decode_row).transpose()?,
            ))
        }
        "create" => {
            let pk_cols: Vec<&axion_db::contract::Column> = resource
                .primary_key_columns
                .iter()
                .filter_map(|name| resource.column(name))
                .collect();
            let use_table_var =
                !pk_cols.is_empty() && pk_cols.len() == resource.primary_key_columns.len();

            let mut q = TsqlBuilder::new("");
            if use_table_var {
                q.push("DECLARE @__axion_pk TABLE (");
                for (i, col) in pk_cols.iter().enumerate() {
                    if i != 0 {
                        q.push(", ");
                    }
                    q.push(&quote_ident(&col.name))
                        .push(" ")
                        .push(&tsql_pk_column_type(col));
                }
                q.push("); ");
            }

            q.push("INSERT INTO ").push(&tbl);
            if !values.is_empty() {
                q.push(" (");
                for (i, (name, _)) in values.iter().enumerate() {
                    if i != 0 {
                        q.push(", ");
                    }
                    q.push(&quote_ident(name));
                }
                q.push(")");
            }

            if use_table_var {
                q.push(" OUTPUT ");
                for (i, col) in pk_cols.iter().enumerate() {
                    if i != 0 {
                        q.push(", ");
                    }
                    q.push("INSERTED.").push(&quote_ident(&col.name));
                }
                q.push(" INTO @__axion_pk");
            } else {
                q.push(" OUTPUT INSERTED.*");
            }

            if values.is_empty() {
                q.push(" DEFAULT VALUES");
            } else {
                q.push(" VALUES (");
                for (i, (name, value)) in values.iter().enumerate() {
                    if i != 0 {
                        q.push(", ");
                    }
                    let col = resource
                        .column(name)
                        .ok_or_else(|| invalid("Unknown write field"))?;
                    q.push_bind(bind_value(value, &col.logical_type)?);
                }
                q.push(")");
            }

            if use_table_var {
                q.push("; SELECT ")
                    .push(&alias)
                    .push(".* FROM ")
                    .push(&tbl)
                    .push(" AS ")
                    .push(&alias)
                    .push(" INNER JOIN @__axion_pk AS [__k] ON ");
                for (i, col) in pk_cols.iter().enumerate() {
                    if i != 0 {
                        q.push(" AND ");
                    }
                    let qcol = quote_ident(&col.name);
                    q.push(&alias)
                        .push(".")
                        .push(&qcol)
                        .push(" = [__k].")
                        .push(&qcol);
                }
            }

            let rows = q.fetch_rows(client).await?;
            Ok(BackendResult::Record(
                rows.first().map(decode_row).transpose()?,
            ))
        }
        "update" => {
            // Two-statement update + select inside the transaction so tables with enabled
            // DML triggers work (SQL Server rejects `OUTPUT INSERTED.*` without `INTO`).
            let mut q = TsqlBuilder::new("UPDATE ");
            q.push(&alias).push(" SET ");
            for (i, (name, value)) in values.iter().enumerate() {
                if i != 0 {
                    q.push(", ");
                }
                let col = resource
                    .column(name)
                    .ok_or_else(|| invalid("Unknown write field"))?;
                q.push(&qualified(ROW, name))
                    .push(" = ")
                    .push_bind(bind_value(value, &col.logical_type)?);
            }
            q.push(" FROM ")
                .push(&tbl)
                .push(" AS ")
                .push(&alias)
                .push(" WHERE 1 = 1");
            push_identities(&mut q, resource, ROW, identity)?;
            let affected = q.execute(client).await?;
            if affected == 0 {
                return Ok(BackendResult::Record(None));
            }
            let mut sel = TsqlBuilder::new("SELECT TOP 1 ");
            sel.push(&alias)
                .push(".* FROM ")
                .push(&tbl)
                .push(" AS ")
                .push(&alias)
                .push(" WHERE 1 = 1");
            push_identities(&mut sel, resource, ROW, identity)?;
            let rows = sel.fetch_rows(client).await?;
            Ok(BackendResult::Record(
                rows.first().map(decode_row).transpose()?,
            ))
        }
        "delete" => {
            let mut q = TsqlBuilder::new("DELETE ");
            q.push(&alias)
                .push(" FROM ")
                .push(&tbl)
                .push(" AS ")
                .push(&alias)
                .push(" WHERE 1 = 1");
            push_identities(&mut q, resource, ROW, identity)?;
            let count = q.execute(client).await?;
            Ok(BackendResult::Count(count))
        }
        _ => Err(unsupported("Unsupported relational operation")),
    }
}

fn join_predicate(
    left_alias: &str,
    left: &Resource,
    left_fields: &[String],
    right_alias: &str,
    right: &Resource,
    right_fields: &[String],
) -> Result<String> {
    if left_fields.is_empty() || left_fields.len() != right_fields.len() {
        return Err(invalid("Invalid relationship join fields"));
    }
    let mut parts = Vec::with_capacity(left_fields.len());
    for (lf, rf) in left_fields.iter().zip(right_fields) {
        if left.column(lf).is_none() || right.column(rf).is_none() {
            return Err(invalid("Unknown relationship field"));
        }
        parts.push(format!(
            "{} = {}",
            qualified(left_alias, lf),
            qualified(right_alias, rf)
        ));
    }
    Ok(parts.join(" AND "))
}

pub(crate) async fn traverse(
    client: &mut MssqlClient,
    source: &Resource,
    target: &Resource,
    backing: Option<&Resource>,
    relation: &Relationship,
    request: &Traverse,
) -> Result<Vec<Value>> {
    complete_identity(source, &request.identity)?;
    check_bind_count(
        request.identity.len().saturating_add(2),
        &[&request.query.filters, &request.edge_filters],
    )?;

    let (from, to, edge_from, edge_to) = match request.direction.as_str() {
        "out" => (
            &relation.source_fields,
            &relation.target_fields,
            &relation.backing_source_fields,
            &relation.backing_target_fields,
        ),
        "in" => (
            &relation.target_fields,
            &relation.source_fields,
            &relation.backing_target_fields,
            &relation.backing_source_fields,
        ),
        _ => return Err(invalid("Invalid traversal direction")),
    };

    let source_alias = quote_ident(SOURCE);
    let row_alias = quote_ident(ROW);
    let edge_alias = quote_ident(EDGE);
    let target_col_count = target.columns.len();

    let mut q = TsqlBuilder::new("SELECT ");
    if request.with_edge && backing.is_some() {
        q.push(&row_alias).push(".*, ").push(&edge_alias).push(".*");
    } else {
        q.push(&row_alias).push(".*");
    }
    q.push(" FROM ")
        .push(&qualified(&source.schema, &source.name))
        .push(" AS ")
        .push(&source_alias);

    let edge_order = match (relation.kind.as_str(), backing) {
        ("foreign_key", None) => {
            if request.with_edge || !request.edge_filters.is_empty() {
                return Err(invalid("Relationship has no edge resource"));
            }
            q.push(" JOIN ")
                .push(&qualified(&target.schema, &target.name))
                .push(" AS ")
                .push(&row_alias)
                .push(" ON ")
                .push(&join_predicate(SOURCE, source, from, ROW, target, to)?)
                .push(" WHERE 1 = 1");
            Vec::new()
        }
        ("edge", Some(edge)) => {
            let fwd_source = join_predicate(SOURCE, source, from, EDGE, edge, edge_from)?;
            let fwd_target = join_predicate(ROW, target, to, EDGE, edge, edge_to)?;
            q.push(" JOIN ")
                .push(&qualified(&edge.schema, &edge.name))
                .push(" AS ")
                .push(&edge_alias)
                .push(" ON ");
            if !relation.directed && relation.source == relation.target {
                let rev_source = join_predicate(SOURCE, source, to, EDGE, edge, edge_to)?;
                let rev_target = join_predicate(ROW, target, from, EDGE, edge, edge_from)?;
                q.push(&format!("({fwd_source}) OR ({rev_source})"))
                    .push(" JOIN ")
                    .push(&qualified(&target.schema, &target.name))
                    .push(" AS ")
                    .push(&row_alias)
                    .push(" ON ")
                    .push(&format!(
                        "(({fwd_source}) AND ({fwd_target})) OR (({rev_source}) AND ({rev_target}))"
                    ));
            } else {
                q.push(&fwd_source)
                    .push(" JOIN ")
                    .push(&qualified(&target.schema, &target.name))
                    .push(" AS ")
                    .push(&row_alias)
                    .push(" ON ")
                    .push(&fwd_target);
            }
            q.push(" WHERE 1 = 1");
            push_filters(&mut q, edge, EDGE, &request.edge_filters)?;
            edge.primary_key_columns
                .iter()
                .map(|c| format!("{} ASC", qualified(EDGE, c)))
                .collect()
        }
        _ => return Err(unsupported("Relationship traversal unsupported")),
    };

    push_identities(&mut q, source, SOURCE, &request.identity)?;
    push_filters(&mut q, target, ROW, &request.query.filters)?;
    push_sort_page(&mut q, target, &request.query, edge_order)?;

    let rows = q.fetch_rows(client).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        if request.with_edge && backing.is_some() {
            if row.len() < target_col_count {
                return Err(bad_row("Traversal row shorter than target columns"));
            }
            let mut rec_map = Map::with_capacity(target_col_count);
            let mut edge_map = Map::with_capacity(row.len() - target_col_count);
            for (idx, (col, cell)) in row.cells().enumerate() {
                let val = decode_cell(row, idx, cell)?;
                if idx < target_col_count {
                    rec_map.insert(col.name().to_owned(), val);
                } else {
                    edge_map.insert(col.name().to_owned(), val);
                }
            }
            let mut wrapper = Map::with_capacity(2);
            wrapper.insert("record".into(), Value::Object(rec_map));
            wrapper.insert("edge".into(), Value::Object(edge_map));
            out.push(Value::Object(wrapper));
        } else {
            out.push(decode_row(row)?);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axion_db::contract::{Column, Sort};
    use serde_json::json;

    fn sample_resource() -> Resource {
        Resource {
            name: "users".into(),
            schema: "dbo".into(),
            columns: vec![
                Column {
                    name: "id".into(),
                    logical_type: LogicalType {
                        kind: "integer".into(),
                        nullable: false,
                        ..LogicalType::default()
                    },
                    is_pk: true,
                    ..Column::default()
                },
                Column {
                    name: "email".into(),
                    logical_type: LogicalType {
                        kind: "string".into(),
                        nullable: false,
                        ..LogicalType::default()
                    },
                    ..Column::default()
                },
            ],
            primary_key_columns: vec!["id".into()],
            ..Resource::default()
        }
    }

    #[test]
    fn tsql_builder_generates_filters_ilike_in_and_offset_fetch() {
        let res = sample_resource();
        let mut q =
            TsqlBuilder::new("SELECT [axion_row].* FROM [dbo].[users] AS [axion_row] WHERE 1 = 1");
        let filters = vec![
            Filter {
                field: "email".into(),
                operator: "ilike".into(),
                value: json!("%@example.com"),
            },
            Filter {
                field: "id".into(),
                operator: "in".into(),
                value: json!([1, 2, 3]),
            },
        ];
        push_filters(&mut q, &res, ROW, &filters).unwrap();
        let spec = QuerySpec::new()
            .sort(Sort {
                field: "id".into(),
                descending: true,
            })
            .limit(25)
            .offset(50);
        push_sort_page(&mut q, &res, &spec, Vec::new()).unwrap();

        let sql = q.sql();
        assert!(sql.contains("LOWER([axion_row].[email]) LIKE LOWER(@P1)"));
        assert!(sql.contains("[axion_row].[id] IN (@P2, @P3, @P4)"));
        assert!(
            sql.contains("ORDER BY [axion_row].[id] DESC OFFSET @P5 ROWS FETCH NEXT @P6 ROWS ONLY")
        );
        assert_eq!(q.params.len(), 6);
    }

    #[test]
    fn enforces_mssql_2100_parameter_limit() {
        let big: Vec<Value> = (0..2200).map(|i| json!(i)).collect();
        let filter = Filter {
            field: "id".into(),
            operator: "in".into(),
            value: Value::Array(big),
        };
        let err = check_bind_count(2, &[&[filter]]).unwrap_err();
        assert!(matches!(err, EngineError::Invalid(_)));
    }
}
