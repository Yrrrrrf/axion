//! Bracket quoting, the T-SQL builder and binding values.

use crate::{
    connection::MssqlClient,
    error::{Result, invalid, tiberius_err},
};
use axion_db::contract::{LogicalType, Resource};
use base64::{
    Engine as _,
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
};
use serde_json::Value;
use tiberius::{Query, Row};
use uuid::Uuid;

/// Quote a SQL Server identifier using bracket escaping (`]` -> `]]`).
pub(crate) fn quote_ident(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

/// Qualify `[schema].[object]`.
pub(crate) fn qualified(schema: &str, name: &str) -> String {
    format!("{}.{}", quote_ident(schema), quote_ident(name))
}

pub(crate) type Fields<'a> = &'a [(String, Value)];

pub(crate) const ROW: &str = "axion_row";

pub(crate) const SOURCE: &str = "axion_source";

pub(crate) const EDGE: &str = "axion_edge";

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
    pub(crate) sql: String,
    pub(crate) params: Vec<BoundParam>,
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

    pub(crate) async fn fetch_rows(&self, client: &mut MssqlClient) -> Result<Vec<Row>> {
        self.build_query()
            .query(client)
            .await
            .map_err(tiberius_err)?
            .into_first_result()
            .await
            .map_err(tiberius_err)
    }

    pub(crate) async fn execute(&self, client: &mut MssqlClient) -> Result<u64> {
        Ok(self
            .build_query()
            .execute(client)
            .await
            .map_err(tiberius_err)?
            .total())
    }
}

pub(crate) fn bind_value(value: &Value, tp: &LogicalType) -> Result<BoundParam> {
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

pub(crate) fn complete_identity(resource: &Resource, identity: Fields<'_>) -> Result<()> {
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

pub(crate) fn push_identities(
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

/// Format a valid T-SQL column type declaration for a temporary `@__axion_pk` table variable.
pub(crate) fn tsql_pk_column_type(col: &axion_db::contract::Column) -> String {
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
