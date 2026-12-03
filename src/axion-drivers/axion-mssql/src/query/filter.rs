//! WHERE, keyset seek, ORDER BY, OFFSET/FETCH and the 2100-parameter budget.

use crate::{
    error::Result,
    query::builder::{BoundParam, ROW, TsqlBuilder, bind_value, qualified},
};
use axion_db::{
    contract::{Filter, QuerySpec, Resource},
    engine::EngineError,
};

/// SQL Server allows at most 2,100 parameters per RPC / batch.
const MAX_MSSQL_PARAMS: usize = 2_099;

pub(crate) fn check_bind_count(base: usize, filter_sets: &[&[Filter]]) -> Result<()> {
    let count = axion_db::sql::bind_count(base, filter_sets);
    if count > MAX_MSSQL_PARAMS {
        return Err(EngineError::invalid(
            "SQL Server parameter limit (2100) exceeded",
        ));
    }
    Ok(())
}

/// Restrict a collection read to the rows after its keyset cursor.
pub(crate) fn push_seek(q: &mut TsqlBuilder, resource: &Resource, query: &QuerySpec) -> Result<()> {
    let groups = query.keyset();
    if groups.is_empty() {
        return Ok(());
    }
    q.push(" AND (1 = 0");
    for group in &groups {
        q.push(" OR (1 = 1");
        push_filters(q, resource, ROW, group)?;
        q.push(")");
    }
    q.push(")");
    Ok(())
}

pub(crate) fn push_filters(
    q: &mut TsqlBuilder,
    resource: &Resource,
    alias: &str,
    filters: &[Filter],
) -> Result<()> {
    for f in filters {
        let col = resource
            .column(&f.field)
            .ok_or_else(|| EngineError::invalid("Unknown filter field"))?;
        let selected = qualified(alias, &f.field);
        q.push(" AND ");
        match f.operator.as_str() {
            "isnull" => {
                let is_null = f
                    .value
                    .as_bool()
                    .ok_or_else(|| EngineError::invalid("isnull filter requires boolean value"))?;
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
                    .ok_or_else(|| EngineError::invalid("in/notin filter requires array value"))?;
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
                    .ok_or_else(|| EngineError::invalid("Expected pattern string"))?;
                q.push(&selected)
                    .push(" LIKE ")
                    .push_bind(BoundParam::Str(pattern.to_owned()));
            }
            "ilike" => {
                let pattern = f
                    .value
                    .as_str()
                    .ok_or_else(|| EngineError::invalid("Expected pattern string"))?;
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
                    _ => return Err(EngineError::invalid("Unknown filter operator")),
                };
                q.push(&selected)
                    .push(sql_op)
                    .push_bind(bind_value(&f.value, &col.logical_type)?);
            }
        }
    }
    Ok(())
}

pub(crate) fn order_clause(
    resource: &Resource,
    query: &QuerySpec,
    mut extra_order: Vec<String>,
) -> Result<String> {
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
                return Err(EngineError::invalid("Unknown sort field"));
            }
            let dir = if sort.descending { "DESC" } else { "ASC" };
            extra_order.push(format!("{} {dir}", qualified(ROW, &sort.field)));
        }
    }
    // T-SQL OFFSET ... FETCH NEXT requires an ORDER BY clause (fall back to (SELECT NULL) on keyless views).
    if extra_order.is_empty() {
        Ok("(SELECT NULL)".to_owned())
    } else {
        Ok(extra_order.join(", "))
    }
}

pub(crate) fn push_sort_page(
    q: &mut TsqlBuilder,
    resource: &Resource,
    query: &QuerySpec,
    extra_order: Vec<String>,
) -> Result<()> {
    let order = order_clause(resource, query, extra_order)?;
    q.push(" ORDER BY ").push(&order);
    let offset =
        i64::try_from(query.offset).map_err(|_| EngineError::invalid("Offset too large"))?;
    let limit = i64::try_from(query.limit).map_err(|_| EngineError::invalid("Limit too large"))?;
    q.push(" OFFSET ")
        .push_bind(BoundParam::I64(offset))
        .push(" ROWS FETCH NEXT ")
        .push_bind(BoundParam::I64(limit))
        .push(" ROWS ONLY");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::builder::ROW;
    use crate::query::builder::TsqlBuilder;
    use crate::query::traverse::build_traverse_batch_query;
    use axion_db::contract::{Column, Sort};
    use axion_db::{
        contract::{Filter, LogicalType, QuerySpec, Relationship, Resource, Traverse},
        engine::EngineError,
    };
    use serde_json::Value;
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

    #[test]
    fn traverse_batch_query_uses_values_and_cross_apply() {
        let building = sample_resource();
        let mut room = sample_resource();
        room.name = "rooms".into();
        room.columns.push(Column {
            name: "building_id".into(),
            logical_type: LogicalType {
                kind: "integer".into(),
                nullable: false,
                ..LogicalType::default()
            },
            ..Column::default()
        });
        let rel = Relationship {
            name: "room_building".into(),
            kind: "foreign_key".into(),
            source_fields: vec!["building_id".into()],
            target_fields: vec!["id".into()],
            ..Relationship::default()
        };
        let req = Traverse {
            direction: "in".into(),
            query: QuerySpec::new().limit(5),
            ..Traverse::default()
        };
        let parents = vec![
            vec![("id".into(), json!(10))],
            vec![("id".into(), json!(20))],
        ];
        let q = build_traverse_batch_query(&building, &room, None, &rel, &parents, &req)
            .unwrap()
            .expect("should build batched query");
        let sql = q.sql();
        assert!(sql.contains("FROM (VALUES (@P1, @P2), (@P3, @P4)) AS [axion_parents]"));
        assert!(sql.contains("CROSS APPLY (SELECT [axion_row].*, ROW_NUMBER() OVER"));
        assert!(sql.contains("OFFSET @P5 ROWS FETCH NEXT @P6 ROWS ONLY"));
        assert!(sql.contains(
            "ORDER BY [axion_parents].[__axion_parent_idx] ASC, [axion_lat].[__axion_child_ord] ASC"
        ));
        assert!(!sql.contains("JOIN [dbo].[users]"));
    }
}
