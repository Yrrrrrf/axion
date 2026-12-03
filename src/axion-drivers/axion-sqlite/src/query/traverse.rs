//! Relationship traversal, one parent or a batch of them.

use crate::{
    decode::decode,
    error::{bad, sqlx_err},
    query::{
        builder::bind,
        filter::{MAX_STATEMENT_PARAMS, check_bind_count, order, page, predicate},
    },
};
use axion_db::{
    contract::{Relationship, Resource, Traverse},
    engine::EngineError,
    sql::{order_keys, quote_ident, table},
};
use serde_json::{Value, json};
use sqlx::{QueryBuilder, Row, Sqlite, SqliteConnection};

/// Bind budget of one batched traversal; beyond it the engine falls back to per-parent reads.
const MAX_SQLITE_PARAMS: usize = 900;

/// One statement for the children of every parent: the parent keys become a `VALUES` CTE and
/// `ROW_NUMBER()` applies the per-parent offset and limit. `None` when this shape is unsupported.
fn traverse_batch_query(
    source: &Resource,
    target: &Resource,
    backing: Option<&Resource>,
    rel: &Relationship,
    parent_keys: &[Vec<(String, Value)>],
    op: &Traverse,
) -> Result<Option<QueryBuilder<'static, Sqlite>>, EngineError> {
    if rel.kind != "foreign_key" || backing.is_some() || op.with_edge || !op.edge_filters.is_empty()
    {
        return Ok(None);
    }
    let (from, to) = match op.direction.as_str() {
        "out" => (&rel.source_fields, &rel.target_fields),
        "in" => (&rel.target_fields, &rel.source_fields),
        _ => return Err(bad("Invalid traversal direction")),
    };
    if from.is_empty()
        || from.len() != to.len()
        || from.iter().any(|f| source.column(f).is_none())
        || to.iter().any(|f| target.column(f).is_none())
    {
        return Err(bad("Invalid relationship join fields"));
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
    if check_bind_count(binds, &[&op.query.filters], MAX_SQLITE_PARAMS).is_err() {
        return Ok(None);
    }

    let key_names = (0..keys.len())
        .map(|i| format!("__axion_k{i}"))
        .collect::<Vec<_>>();
    let mut q = QueryBuilder::<Sqlite>::new("WITH __axion_parents(__axion_parent_idx,");
    q.push(key_names.join(",")).push(") AS (VALUES ");
    for (index, identity) in parent_keys.iter().enumerate() {
        axion_db::driver::complete_identity(source, identity)?;
        q.push(if index == 0 { "(" } else { ",(" });
        q.push_bind(i64::try_from(index).map_err(|_| bad("Batch too large"))?);
        for key in keys {
            let (_, value) = identity
                .iter()
                .find(|(name, _)| name == key)
                .ok_or_else(|| bad("Complete identity required"))?;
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

    let offset = i64::try_from(op.query.offset).map_err(|_| bad("Invalid offset"))?;
    let limit = i64::try_from(op.query.limit).map_err(|_| bad("Invalid limit"))?;
    q.push(") WHERE __axion_rn > ");
    q.push_bind(offset);
    q.push(" AND __axion_rn <= ");
    q.push_bind(offset.saturating_add(limit));
    q.push(" ORDER BY __axion_parent_idx ASC, __axion_rn ASC");
    Ok(Some(q))
}

/// The related records of one parent.
pub(crate) async fn traverse(
    conn: &mut SqliteConnection,
    source: &Resource,
    target: &Resource,
    backing: Option<&Resource>,
    rel: &Relationship,
    op: &Traverse,
) -> Result<Vec<Value>, EngineError> {
    check_bind_count(
        op.identity.len().saturating_add(2),
        &[&op.query.filters, &op.edge_filters],
        MAX_STATEMENT_PARAMS,
    )?;
    if !matches!(rel.kind.as_str(), "foreign_key" | "edge") {
        return Err(EngineError::Unsupported(
            "Relationship traversal unsupported".into(),
        ));
    }
    let (from, to, ef, et) = if op.direction == "out" {
        (
            &rel.source_fields,
            &rel.target_fields,
            &rel.backing_source_fields,
            &rel.backing_target_fields,
        )
    } else {
        (
            &rel.target_fields,
            &rel.source_fields,
            &rel.backing_target_fields,
            &rel.backing_source_fields,
        )
    };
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
    let mut q = QueryBuilder::new(format!("SELECT {}", select(target, "b")));
    if op.with_edge {
        q.push(",").push(select(
            backing.ok_or_else(|| bad("Missing edge resource"))?,
            "e",
        ));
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
    q.build()
        .fetch_all(&mut *conn)
        .await
        .map_err(sqlx_err)?
        .iter()
        .map(|row| {
            let record = decode(target, row, Some("b"))?;
            if let Some(edge) = backing.filter(|_| op.with_edge) {
                Ok(json!({"record":record,"edge":decode(edge,row,Some("e"))?}))
            } else {
                Ok(record)
            }
        })
        .collect()
}

/// The related records of many parents in one statement, bucketed by parent; `None` when
/// [`traverse_batch_query`] cannot express the request.
pub(crate) async fn traverse_batch(
    conn: &mut SqliteConnection,
    source: &Resource,
    target: &Resource,
    backing: Option<&Resource>,
    rel: &Relationship,
    parent_keys: &[Vec<(String, Value)>],
    op: &Traverse,
) -> Result<Option<Vec<Vec<Value>>>, EngineError> {
    if parent_keys.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let Some(q) = traverse_batch_query(source, target, backing, rel, parent_keys, op)? else {
        return Ok(None);
    };
    let mut buckets: Vec<Vec<Value>> = parent_keys.iter().map(|_| Vec::new()).collect();
    let rows = { q }
        .build()
        .fetch_all(&mut *conn)
        .await
        .map_err(sqlx_err)?;
    for row in &rows {
        let parent: i64 = row.try_get("__axion_parent_idx").map_err(sqlx_err)?;
        usize::try_from(parent)
            .ok()
            .and_then(|i| buckets.get_mut(i))
            .ok_or_else(|| bad("Batched traversal parent index out of range"))?
            .push(decode(target, row, Some("b"))?);
    }
    Ok(Some(buckets))
}

#[cfg(test)]
mod batch_tests {
    use super::*;

    use axion_db::{
        contract::{Filter, QuerySpec, Relationship, Traverse},
        driver::Driver,
        engine::BackendAdapter,
    };

    use serde_json::{Value, json};
    use sqlx::{QueryBuilder, Sqlite};
    use std::sync::Arc;

    use crate::driver::SqliteDriver;
    use axion_db::contract::Sort;

    const SCHEMA: [&str; 4] = [
        "CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
        "CREATE TABLE books (id INTEGER PRIMARY KEY, author_id INTEGER REFERENCES authors(id), title TEXT NOT NULL)",
        "INSERT INTO authors VALUES (1, 'a'), (2, 'b'), (3, 'none')",
        "INSERT INTO books VALUES (1, 1, 'e'), (2, 1, 'd'), (3, 2, 'c'), (4, 1, 'b'), (5, 2, 'a'), (6, NULL, 'z')",
    ];

    fn request(relation: &Relationship, direction: &str, offset: u64, limit: u64) -> Traverse {
        Traverse {
            relationship: relation.id.clone(),
            query: QuerySpec {
                filters: vec![Filter {
                    field: if direction == "in" { "title" } else { "name" }.into(),
                    operator: "ne".into(),
                    value: json!("c"),
                }],
                sort: vec![Sort {
                    field: "id".into(),
                    descending: true,
                }],
                offset,
                limit,
                ..QuerySpec::default()
            },
            identity: Vec::new(),
            direction: direction.into(),
            edge_filters: Vec::new(),
            with_edge: false,
        }
    }

    fn keys(ids: &[i64]) -> Vec<Vec<(String, Value)>> {
        ids.iter()
            .map(|id| vec![("id".to_owned(), json!(id))])
            .collect()
    }

    #[tokio::test]
    async fn batched_traversal_matches_per_parent_traversal() {
        let adapter = adapter_with(&SCHEMA).await;
        let graph = adapter.discover(&[], "default").await.unwrap();
        let table = |name: &str| graph.resources.iter().find(|r| r.name == name).unwrap();
        let relation = &graph.relationships[0];
        let mut tx = adapter.begin().await.unwrap();
        // "in" reads join keys from the parent identity; "out" has to join the parent table.
        for (direction, source, target, parents) in [
            ("in", table("authors"), table("books"), keys(&[1, 2, 3])),
            ("out", table("books"), table("authors"), keys(&[1, 3, 6])),
        ] {
            for (offset, limit) in [(0, 10), (1, 1), (5, 2)] {
                let mut op = request(relation, direction, offset, limit);
                let batched = tx
                    .traverse_batch(source, target, None, relation, &parents, &op)
                    .await
                    .unwrap()
                    .expect("foreign keys batch");
                let mut single = Vec::new();
                for parent in &parents {
                    op.identity = parent.clone();
                    single.push(
                        tx.traverse(source, target, None, relation, &op)
                            .await
                            .unwrap(),
                    );
                }
                assert_eq!(batched, single, "{direction} offset {offset} limit {limit}");
            }
        }
        tx.rollback().await.unwrap();
    }

    #[tokio::test]
    async fn batched_query_shape_and_fallbacks() {
        let adapter = adapter_with(&SCHEMA).await;
        let graph = adapter.discover(&[], "default").await.unwrap();
        let table = |name: &str| graph.resources.iter().find(|r| r.name == name).unwrap();
        let (authors, books) = (table("authors"), table("books"));
        let relation = &graph.relationships[0];
        let mut op = request(relation, "in", 0, 5);
        let build = |op: &Traverse, parents: &[Vec<(String, Value)>]| {
            traverse_batch_query(authors, books, None, relation, parents, op).unwrap()
        };

        let sql = sql_text(build(&op, &keys(&[1, 2])).unwrap());
        assert!(
            sql.starts_with("WITH __axion_parents(__axion_parent_idx,__axion_k0) AS (VALUES (")
        );
        assert!(sql.contains(
            "ROW_NUMBER() OVER (PARTITION BY p.__axion_parent_idx ORDER BY b.\"id\" DESC)"
        ));
        assert!(sql.contains("JOIN \"main\".\"books\" b ON b.\"author_id\"=p.__axion_k0"));
        assert!(
            !sql.contains("\"authors\""),
            "direct keys skip the parent table"
        );
        assert!(sql.ends_with("ORDER BY __axion_parent_idx ASC, __axion_rn ASC"));

        // Two binds per parent: 450 parents no longer fit the 900 parameter budget.
        let many: Vec<i64> = (0..450).collect();
        assert!(build(&op, &keys(&many)).is_none());
        op.with_edge = true;
        assert!(build(&op, &keys(&[1])).is_none());
    }

    async fn adapter_with(statements: &[&str]) -> Arc<dyn BackendAdapter> {
        let adapter = SqliteDriver::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        for statement in statements {
            adapter.exec_raw(statement, Value::Null).await.unwrap();
        }
        adapter
    }

    fn sql_text(q: QueryBuilder<'static, Sqlite>) -> String {
        q.sql().to_owned()
    }
}
