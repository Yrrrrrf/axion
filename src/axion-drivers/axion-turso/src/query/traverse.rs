//! Relationship traversal, one parent or a batch of them.

use crate::{
    decode::RowDecoder,
    query::{builder::parts, read::collect_rows},
};
use axion_db::{
    contract::{Relationship, Resource, Traverse},
    engine::EngineError,
    sql::lite::{traverse_batch_query, traverse_query},
};
use serde_json::{Value, json};
use turso::{Connection, Value as TursoValue};

/// The related records of one parent.
pub(crate) async fn traverse(
    conn: &Connection,
    source: &Resource,
    target: &Resource,
    backing: Option<&Resource>,
    rel: &Relationship,
    op: &Traverse,
) -> Result<Vec<Value>, EngineError> {
    let q = traverse_query(source, target, backing, rel, op)?;

    let (sql, params) = parts(q);
    let (col_names, rows) = collect_rows(conn, &sql, params).await?;
    let records = RowDecoder::new(target, &col_names, Some("b"))?;
    let edges = backing
        .filter(|_| op.with_edge)
        .map(|edge| RowDecoder::new(edge, &col_names, Some("e")))
        .transpose()?;
    rows.iter()
        .map(|row| {
            let record = records.decode(row)?;
            if let Some(edges) = &edges {
                Ok(json!({ "record": record, "edge": edges.decode(row)? }))
            } else {
                Ok(record)
            }
        })
        .collect()
}

/// The related records of many parents in one statement, bucketed by parent; `None` when
/// [`traverse_batch_query`] cannot express the request.
pub(crate) async fn traverse_batch(
    conn: &Connection,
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
    let (sql, params) = parts(q);
    let (col_names, rows) = collect_rows(conn, &sql, params).await?;
    let parent_slot = col_names
        .iter()
        .position(|c| c == "__axion_parent_idx")
        .ok_or_else(|| EngineError::invalid("Batched traversal lost its parent index"))?;
    let records = RowDecoder::new(target, &col_names, Some("b"))?;
    for row in &rows {
        let bucket = match row.get(parent_slot) {
            Some(TursoValue::Integer(i)) => {
                usize::try_from(*i).ok().and_then(|i| buckets.get_mut(i))
            }
            _ => None,
        };
        bucket
            .ok_or_else(|| EngineError::invalid("Batched traversal parent index out of range"))?
            .push(records.decode(row)?);
    }
    Ok(Some(buckets))
}

#[cfg(test)]
mod batch_tests {
    use super::*;
    use crate::decode::RowDecoder;
    use crate::driver::TursoDriver;
    use axion_db::contract::{Column, Sort};
    use axion_db::sql::lite::SqlBuilder;
    use axion_db::{
        contract::{Filter, QuerySpec, Relationship, Resource, Traverse},
        driver::Driver,
        engine::BackendAdapter,
    };
    use serde_json::{Value, json};
    use std::sync::Arc;
    use turso::Value as TursoValue;

    #[test]
    fn row_decoder_resolves_columns_by_name_or_alias() {
        let column = |name: &str| Column {
            name: name.into(),
            ..Column::default()
        };
        let resource = Resource {
            columns: vec![column("id"), column("Name")],
            ..Resource::default()
        };
        let names = |n: &[&str]| n.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let row = [TursoValue::Text("x".into()), TursoValue::Integer(7)];

        // Result order differs from column order, and the case does not match.
        let plain = RowDecoder::new(&resource, &names(&["name", "id"]), None).unwrap();
        assert_eq!(plain.decode(&row).unwrap(), json!({"id": 7, "Name": "x"}));
        let aliased = RowDecoder::new(&resource, &names(&["b1", "b0"]), Some("b")).unwrap();
        assert_eq!(aliased.decode(&row).unwrap(), json!({"id": 7, "Name": "x"}));
        assert!(RowDecoder::new(&resource, &names(&["id"]), None).is_err());
    }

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
        let adapter = TursoDriver.connect(":memory:").await.unwrap();
        for statement in statements {
            adapter.exec_raw(statement, Value::Null).await.unwrap();
        }
        adapter
    }

    fn sql_text(q: SqlBuilder) -> String {
        q.into_parts().0
    }
}
