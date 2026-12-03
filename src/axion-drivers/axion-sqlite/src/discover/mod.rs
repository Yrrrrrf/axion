//! Schema discovery from `sqlite_schema` and the table pragmas.

pub(crate) mod types;

use crate::{
    discover::types::{capabilities, declared},
    error::{bad, sqlx_err},
};
use axion_db::{
    contract::{
        Column, ColumnReference, Constraint, FieldBehavior, Relationship, Resource, SchemaGraph,
    },
    engine::EngineError,
    sql::{
        ddl::{
            check_constraints, computed_sql, constraint_name, fk_constraint_name, reflected_unique,
        },
        quote_ident, tuple_repr,
    },
};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqlitePool, sqlite::SqliteRow};
use std::collections::BTreeMap;

pub(crate) async fn discover(
    pool: &SqlitePool,
    namespaces: &[String],
    source: &str,
) -> Result<SchemaGraph, EngineError> {
    let mut tx = pool.begin().await.map_err(sqlx_err)?;
    let available: Vec<String> = sqlx::query("PRAGMA database_list")
        .fetch_all(&mut *tx)
        .await
        .map_err(sqlx_err)?
        .iter()
        .map(|row| row.try_get("name"))
        .collect::<Result<_, _>>()
        .map_err(sqlx_err)?;
    let mut ns = if namespaces.is_empty() {
        available
            .iter()
            .filter(|n| n.as_str() != "temp")
            .cloned()
            .collect::<Vec<_>>()
    } else {
        namespaces.to_vec()
    };
    ns.sort();
    if ns.windows(2).any(|p| p[0] == p[1]) || ns.iter().any(|n| !available.contains(n)) {
        return Err(bad("Invalid SQLite namespaces"));
    }
    let mut graph = SchemaGraph {
        source: source.into(),
        namespaces: ns,
        capabilities: capabilities(),
        ..Default::default()
    };
    for schema in &graph.namespaces {
        let list=sqlx::query(&format!("SELECT name,type,coalesce(sql,'') AS ddl FROM {}.sqlite_schema WHERE type IN ('table','view') AND name NOT LIKE 'sqlite!_%' ESCAPE '!' ORDER BY name",quote_ident(schema))).fetch_all(&mut *tx).await.map_err(sqlx_err)?;
        for entity in list {
            let name: String = entity.try_get("name").map_err(sqlx_err)?;
            let kind: String = entity.try_get("type").map_err(sqlx_err)?;
            let ddl: String = entity.try_get("ddl").map_err(sqlx_err)?;
            let rows=sqlx::query("SELECT name,type,\"notnull\",dflt_value,pk,hidden FROM pragma_table_xinfo(?,?) ORDER BY cid").bind(&name).bind(schema).fetch_all(&mut *tx).await.map_err(sqlx_err)?;
            let mut pk: BTreeMap<i64, String> = BTreeMap::new();
            for row in &rows {
                let position: i64 = row.try_get("pk").map_err(sqlx_err)?;
                if position > 0 {
                    pk.insert(position, row.try_get("name").map_err(sqlx_err)?);
                }
            }
            let pk: Vec<_> = pk.into_values().collect();
            let mut columns = Vec::new();
            for row in rows {
                let hidden: i64 = row.try_get("hidden").map_err(sqlx_err)?;
                if hidden == 1 {
                    continue;
                }
                let name: String = row.try_get("name").map_err(sqlx_err)?;
                let is_pk = pk.contains(&name);
                let is_nullable = row.try_get::<i64, _>("notnull").map_err(sqlx_err)? == 0;
                let native: String = row.try_get("type").map_err(sqlx_err)?;
                let (sql_type, logical_type) = declared(&native, is_nullable);
                let computed = hidden >= 2;
                let generated = computed
                    || (is_pk
                        && pk.len() == 1
                        && logical_type.kind == "integer"
                        && kind == "table");
                let default_value: Option<String> = row.try_get("dflt_value").map_err(sqlx_err)?;
                let behavior = FieldBehavior {
                    create_allowed: !computed,
                    update_allowed: !computed && !is_pk,
                    required_on_create: Some(!generated && default_value.is_none() && !is_nullable),
                    immutable: is_pk,
                    default_on: (default_value.is_some() && !computed).then(|| "create".into()),
                    derived_on: computed.then(|| "write".into()),
                    expression: computed.then(|| computed_sql(&ddl, &name)).flatten(),
                    ..Default::default()
                };
                columns.push(Column {
                    name,
                    sql_type,
                    is_nullable,
                    is_pk,
                    default_value,
                    max_length: logical_type.max_length,
                    logical_type,
                    generated,
                    read_only: computed,
                    behavior: Some(behavior),
                    ..Default::default()
                });
            }
            let is_view = kind == "view";
            let supported_operations = if is_view || pk.is_empty() {
                vec!["read".into()]
            } else {
                graph.capabilities.operations.clone()
            };
            let mut r = Resource {
                name,
                schema: schema.clone(),
                kind,
                is_view,
                columns,
                primary_key_columns: pk,
                supported_operations,
                ..Default::default()
            };
            r.infer_identity().map_err(|e| bad(e.to_string()))?;
            r.constraints.push(Constraint {
                name: constraint_name(&ddl, "PRIMARY KEY").unwrap_or_default(),
                kind: "primary_key".into(),
                fields: r.primary_key_columns.clone(),
                ..Default::default()
            });
            let indexes=sqlx::query("SELECT name,origin,partial FROM pragma_index_list(?,?) WHERE \"unique\"=1 AND origin!='pk' ORDER BY name").bind(&r.name).bind(schema).fetch_all(&mut *tx).await.map_err(sqlx_err)?;
            for index in indexes {
                let name: String = index.try_get("name").map_err(sqlx_err)?;
                let origin: String = index.try_get("origin").map_err(sqlx_err)?;
                let partial = index.try_get::<i64, _>("partial").map_err(sqlx_err)? != 0;
                let fields: Vec<Option<String>> =
                    sqlx::query_scalar("SELECT name FROM pragma_index_info(?,?) ORDER BY seqno")
                        .bind(&name)
                        .bind(schema)
                        .fetch_all(&mut *tx)
                        .await
                        .map_err(sqlx_err)?;
                let Some(fields) = fields.into_iter().collect::<Option<Vec<_>>>() else {
                    continue;
                };
                let expression = if partial {
                    let ddl: Option<String> = sqlx::query_scalar(&format!(
                        "SELECT sql FROM {}.sqlite_schema WHERE name=?",
                        quote_ident(schema)
                    ))
                    .bind(&name)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(sqlx_err)?
                    .flatten();
                    ddl.and_then(|ddl| {
                        regex::Regex::new(r"(?i)\bwhere\b")
                            .ok()?
                            .find(&ddl)
                            .map(|m| ddl[m.end()..].trim().into())
                    })
                } else {
                    None
                };
                let name = if origin == "u" {
                    let Some(name) = reflected_unique(&ddl, &fields) else {
                        continue;
                    };
                    name
                } else {
                    name
                };
                r.constraints.push(Constraint {
                    name,
                    kind: if partial { "unique_partial" } else { "unique" }.into(),
                    fields,
                    expression,
                    native: (origin != "u").then(|| "index".into()),
                });
            }
            for (name, expression) in check_constraints(&ddl) {
                r.constraints.push(Constraint {
                    name,
                    kind: "check".into(),
                    expression: Some(expression),
                    ..Default::default()
                });
            }
            let fks=sqlx::query("SELECT id,seq,\"table\",\"from\",\"to\",on_update,on_delete FROM pragma_foreign_key_list(?,?) ORDER BY id,seq").bind(&r.name).bind(schema).fetch_all(&mut *tx).await.map_err(sqlx_err)?;
            let mut groups: BTreeMap<i64, Vec<SqliteRow>> = BTreeMap::new();
            for fk in fks {
                groups
                    .entry(fk.try_get("id").map_err(sqlx_err)?)
                    .or_default()
                    .push(fk);
            }
            let mut relationships = Vec::new();
            for group in groups.values() {
                let name: String = group[0].try_get("table").map_err(sqlx_err)?;
                let fields: Vec<String> = group
                    .iter()
                    .map(|f| f.try_get("from"))
                    .collect::<Result<_, _>>()
                    .map_err(sqlx_err)?;
                let constraint = fk_constraint_name(&ddl, &fields).unwrap_or_default();
                let mut targets: Vec<Option<String>> = group
                    .iter()
                    .map(|f| f.try_get("to"))
                    .collect::<Result<_, _>>()
                    .map_err(sqlx_err)?;
                if targets.iter().any(Option::is_none) {
                    let keys: Vec<String> = sqlx::query_scalar(
                        "SELECT name FROM pragma_table_xinfo(?,?) WHERE pk>0 ORDER BY pk",
                    )
                    .bind(&name)
                    .bind(schema)
                    .fetch_all(&mut *tx)
                    .await
                    .map_err(sqlx_err)?;
                    for (i, col) in targets.iter_mut().enumerate() {
                        if col.is_none() {
                            *col = keys.get(i).cloned();
                        }
                    }
                }
                let targets: Vec<String> = targets
                    .into_iter()
                    .collect::<Option<_>>()
                    .ok_or_else(|| bad("Unresolved foreign key"))?;
                let source = r.resource_id(source);
                let target = axion_db::contract::ResourceId {
                    name: name.clone(),
                    kind: "table".into(),
                    ..source.clone()
                };
                let relname = if constraint.is_empty() {
                    format!("fk_{}", fields.join("_"))
                } else {
                    constraint.clone()
                };
                let seed = format!(
                    "{}{}{}{}",
                    source.key(),
                    relname,
                    tuple_repr(&fields),
                    target.key()
                );
                let digest = format!("{:x}", Sha256::digest(seed));
                let single = r.constraints.iter().any(|c| {
                    matches!(c.kind.as_str(), "primary_key" | "unique")
                        && !c.fields.is_empty()
                        && c.fields.iter().all(|n| fields.contains(n))
                });
                let action = |n| {
                    group[0]
                        .try_get::<String, _>(n)
                        .ok()
                        .filter(|s| s != "NO ACTION")
                };
                for (from, to) in fields.iter().zip(&targets) {
                    if let Some(col) = r.columns.iter_mut().find(|c| c.name == *from) {
                        col.foreign_key.get_or_insert(ColumnReference {
                            schema: schema.clone(),
                            table: name.clone(),
                            column: to.clone(),
                        });
                    }
                }
                r.constraints.push(Constraint {
                    name: constraint.clone(),
                    kind: "foreign_key".into(),
                    fields: fields.clone(),
                    ..Default::default()
                });
                relationships.push((
                    constraint,
                    Relationship {
                        id: digest[..24].into(),
                        name: relname,
                        source,
                        target,
                        source_fields: fields,
                        target_fields: targets,
                        kind: "foreign_key".into(),
                        cardinality: if single { "one_to_one" } else { "many_to_one" }.into(),
                        enforced_by: "database".into(),
                        provenance: "catalog".into(),
                        on_update: action("on_update"),
                        on_delete: action("on_delete"),
                        ..Default::default()
                    },
                ));
            }
            r.constraints
                .sort_by(|a, b| (&a.kind, &a.name, &a.fields).cmp(&(&b.kind, &b.name, &b.fields)));
            relationships
                .sort_by(|(an, a), (bn, b)| (an, &a.source_fields).cmp(&(bn, &b.source_fields)));
            graph
                .relationships
                .extend(relationships.into_iter().map(|(_, r)| r));
            graph.resources.push(r);
        }
    }
    tx.commit().await.map_err(sqlx_err)?;
    Ok(graph)
}
