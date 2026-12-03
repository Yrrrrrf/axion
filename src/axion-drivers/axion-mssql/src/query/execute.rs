//! Every resource operation (read, create, update, delete) and row locks.

use crate::{
    connection::MssqlClient,
    decode::decode_row,
    error::Result,
    query::{
        builder::{
            Fields, ROW, TsqlBuilder, bind_value, push_identities, qualified, quote_ident,
            tsql_pk_column_type,
        },
        filter::{check_bind_count, push_filters, push_seek, push_sort_page},
    },
};
use axion_db::{
    contract::{Operation, Resource},
    driver::complete_identity,
    engine::{BackendResult, EngineError},
};
use serde_json::Value;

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
        return Err(EngineError::unsupported(
            "Field removal is unsupported in SQL Server",
        ));
    }
    if matches!(op.kind.as_str(), "update" | "delete") {
        complete_identity(resource, identity)?;
    }
    if !resource.supported_operations.contains(&op.kind) {
        return Err(EngineError::unsupported(
            "Operation unsupported on resource",
        ));
    }
    for (name, _) in values {
        let field = resource
            .column(name)
            .ok_or_else(|| EngineError::invalid("Unknown write field"))?;
        if field.read_only || (op.kind == "update" && resource.primary_key_columns.contains(name)) {
            return Err(EngineError::invalid("Field cannot be written"));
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
            push_seek(&mut q, resource, &op.query)?;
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
                        .ok_or_else(|| EngineError::invalid("Unknown write field"))?;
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
                    .ok_or_else(|| EngineError::invalid("Unknown write field"))?;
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
        _ => Err(EngineError::unsupported("Unsupported relational operation")),
    }
}

/// Take an update lock on one record, held until the transaction ends.
pub(crate) async fn lock(
    client: &mut MssqlClient,
    resource: &Resource,
    identity: Fields<'_>,
) -> Result<()> {
    complete_identity(resource, identity)?;
    let mut q = TsqlBuilder::new("SELECT 1 FROM ");
    q.push(&qualified(&resource.schema, &resource.name))
        .push(" AS ")
        .push(&quote_ident(ROW))
        .push(" WITH (UPDLOCK, HOLDLOCK) WHERE 1 = 1");
    push_identities(&mut q, resource, ROW, identity)?;
    q.fetch_rows(client).await?;
    Ok(())
}
