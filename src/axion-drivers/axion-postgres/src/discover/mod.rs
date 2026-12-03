//! Schema discovery from the system catalogs.

pub(crate) mod queries;
pub(crate) mod routines;
pub(crate) mod types;

use crate::{
    discover::{
        queries::{
            ATTRIBUTE_SQL, AttributeRow, BULK_CASTS_SQL, BULK_ROUTINE_CASTS_SQL, BulkCasts,
            BulkRoutineCasts, CONSTRAINT_SQL, ConstraintRow, INDEX_SQL, IndexRow, ROUTINE_SQL,
            RoutineRow, TABLE_SQL, TRIGGER_SQL, TYPE_SQL, TableRow, TriggerRow, TypeRow,
        },
        routines::make_routine,
        types::{Types, relational_capabilities},
    },
    error::{Result, invalid, sqlx_err},
};
use axion_db::{
    contract::{
        Column, ColumnReference, Constraint, EnumInfo, FieldBehavior, LogicalType, Relationship,
        Resource, ResourceId, SchemaGraph, Trigger,
    },
    engine::EngineError,
    sql::{hash_prefix, names, qualified, tuple_repr},
};
use sqlx::PgPool;
use std::collections::{BTreeMap, HashMap};

#[cfg(test)]
pub(crate) async fn discover(
    pool: &PgPool,
    namespaces: &[String],
    source: &str,
) -> Result<SchemaGraph, EngineError> {
    discover_with_casts(pool, namespaces, source)
        .await
        .map(|(graph, _, _)| graph)
}

pub(crate) async fn discover_with_casts(
    pool: &PgPool,
    namespaces: &[String],
    source: &str,
) -> Result<(SchemaGraph, BulkCasts, BulkRoutineCasts), EngineError> {
    if source.is_empty() || namespaces.iter().any(|n| n.is_empty() || n.contains('\0')) {
        return Err(invalid("Invalid PostgreSQL discovery source or namespace"));
    }
    let mut tx = pool.begin().await.map_err(sqlx_err)?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(sqlx_err)?;
    let mut selected = if namespaces.is_empty() {
        sqlx::query_scalar::<_, String>(
            r#"
            SELECT nspname::text FROM pg_catalog.pg_namespace
            WHERE nspname<>'information_schema' AND left(nspname,3)<>'pg_'
        "#,
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(sqlx_err)?
    } else {
        namespaces.to_vec()
    };
    selected.sort_unstable();
    if selected.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(invalid("Duplicate namespaces"));
    }

    let mut types = Types::default();
    for row in sqlx::query_as::<_, TypeRow>(TYPE_SQL)
        .fetch_all(&mut *tx)
        .await
        .map_err(sqlx_err)?
    {
        types.rows.insert(row.oid, row);
    }
    let fields: Vec<(i64, String, i64)> = sqlx::query_as(
        r#"
        SELECT a.attrelid::bigint,a.attname::text,a.atttypid::bigint
        FROM pg_catalog.pg_attribute a
        WHERE a.attnum>0 AND NOT a.attisdropped AND a.attrelid IN (
            SELECT t.typrelid FROM pg_catalog.pg_type t WHERE t.typrelid<>0
        ) ORDER BY a.attrelid,a.attnum
    "#,
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(sqlx_err)?;
    for (relation, name, oid) in fields {
        types.fields.entry(relation).or_default().push((name, oid));
    }
    let enums:Vec<(i64,String)>=sqlx::query_as(r#"
        SELECT enumtypid::bigint,enumlabel::text FROM pg_catalog.pg_enum ORDER BY enumtypid,enumsortorder
    "#).fetch_all(&mut *tx).await.map_err(sqlx_err)?;
    for (oid, label) in enums {
        types.enum_values.entry(oid).or_default().push(label);
    }

    let tables: Vec<TableRow> = sqlx::query_as(TABLE_SQL)
        .bind(&selected)
        .fetch_all(&mut *tx)
        .await
        .map_err(sqlx_err)?;
    let oids: Vec<i64> = tables.iter().map(|t| t.oid).collect();
    let mut attributes: HashMap<i64, Vec<AttributeRow>> = HashMap::new();
    for row in sqlx::query_as::<_, AttributeRow>(ATTRIBUTE_SQL)
        .bind(&oids)
        .fetch_all(&mut *tx)
        .await
        .map_err(sqlx_err)?
    {
        attributes.entry(row.relation).or_default().push(row);
    }
    let mut constraints: HashMap<i64, Vec<ConstraintRow>> = HashMap::new();
    for row in sqlx::query_as::<_, ConstraintRow>(CONSTRAINT_SQL)
        .bind(&oids)
        .fetch_all(&mut *tx)
        .await
        .map_err(sqlx_err)?
    {
        constraints.entry(row.relation).or_default().push(row);
    }
    let mut indexes: HashMap<i64, Vec<IndexRow>> = HashMap::new();
    for row in sqlx::query_as::<_, IndexRow>(INDEX_SQL)
        .bind(&oids)
        .fetch_all(&mut *tx)
        .await
        .map_err(sqlx_err)?
    {
        indexes.entry(row.relation).or_default().push(row);
    }

    let mut graph = SchemaGraph {
        source: source.into(),
        namespaces: selected,
        capabilities: relational_capabilities(true),
        ..Default::default()
    };
    let mut enums = BTreeMap::new();
    for table in tables {
        let constraints = constraints.remove(&table.oid).unwrap_or_default();
        let mut fks: Vec<&ConstraintRow> = constraints.iter().filter(|c| c.kind == "f").collect();
        fks.sort_by(|a, b| (&a.name, &a.fields).cmp(&(&b.name, &b.fields)));
        let pk = constraints
            .iter()
            .find(|c| c.kind == "p")
            .map(|c| c.fields.clone())
            .unwrap_or_default();
        let kind = match table.kind.as_str() {
            "v" => "view",
            "m" => "materialized_view",
            _ => "table",
        };
        let mut resource = Resource {
            name: table.name,
            schema: table.schema,
            is_view: kind != "table",
            comment: table.comment,
            kind: kind.into(),
            supported_operations: if kind == "table" && !pk.is_empty() {
                names(&["read", "create", "update", "delete"])
            } else {
                names(&["read"])
            },
            primary_key_columns: pk,
            ..Default::default()
        };
        let rows = attributes.remove(&table.oid).unwrap_or_default();
        for row in &rows {
            let column = make_column(row, &resource, &types, &fks, &mut graph.diagnostics)?;
            if let Some(info) = column.enum_info.clone() {
                enums.insert((info.schema.clone(), info.name.clone()), info);
            }
            resource.columns.push(column);
        }
        resource
            .infer_identity()
            .map_err(|e| invalid(e.to_string()))?;
        // The reference infers identities from reflection before fixing column array rank.
        for (column, row) in resource.columns.iter_mut().zip(rows) {
            if column.logical_type.kind == "array" {
                for _ in 1..row.dimensions {
                    column.logical_type.element = Some(Box::new(LogicalType {
                        kind: "array".into(),
                        element: column.logical_type.element.take(),
                        ..Default::default()
                    }));
                }
            }
        }
        resource.constraints = constraints
            .iter()
            .map(|c| Constraint {
                name: c.name.clone(),
                kind: match c.kind.as_str() {
                    "p" => "primary_key",
                    "u" => "unique",
                    "f" => "foreign_key",
                    "c" => "check",
                    _ => "unknown",
                }
                .into(),
                fields: if c.kind == "c" {
                    Vec::new()
                } else {
                    c.fields.clone()
                },
                expression: c
                    .expression
                    .as_deref()
                    .map(strip_outer_parenthesis)
                    .map(str::to_owned),
                native: None,
            })
            .collect();
        if resource.primary_key_columns.is_empty() {
            resource.constraints.push(Constraint {
                name: String::new(),
                kind: "primary_key".into(),
                fields: Vec::new(),
                expression: None,
                native: None,
            });
        }
        for index in indexes.remove(&table.oid).unwrap_or_default() {
            resource.constraints.push(Constraint {
                name: index.name,
                kind: if index.predicate.is_some() {
                    "unique_partial"
                } else if index.plain {
                    "unique"
                } else {
                    "unique_expression"
                }
                .into(),
                fields: index.fields,
                expression: index.predicate,
                native: Some("index".into()),
            });
        }
        resource
            .constraints
            .sort_by(|a, b| (&a.kind, &a.name, &a.fields).cmp(&(&b.kind, &b.name, &b.fields)));
        for row in fks {
            graph
                .relationships
                .push(make_relationship(row, &resource, source)?);
        }
        graph.resources.push(resource);
    }
    for (oid, values) in &types.enum_values {
        let t = types.get(*oid)?;
        if graph.namespaces.contains(&t.schema) {
            let info = EnumInfo {
                name: t.name.clone(),
                schema: t.schema.clone(),
                values: values.clone(),
            };
            enums.insert((info.schema.clone(), info.name.clone()), info);
        }
    }
    graph.enums = enums.into_values().collect();
    for row in sqlx::query_as::<_, RoutineRow>(ROUTINE_SQL)
        .bind(&graph.namespaces)
        .fetch_all(&mut *tx)
        .await
        .map_err(sqlx_err)?
    {
        graph
            .routines
            .push(make_routine(row, &types, &mut graph.diagnostics)?);
    }
    for row in sqlx::query_as::<_, TriggerRow>(TRIGGER_SQL)
        .bind(&graph.namespaces)
        .fetch_all(&mut *tx)
        .await
        .map_err(sqlx_err)?
    {
        graph.triggers.push(Trigger {
            schema: row.schema,
            resource: row.resource,
            name: row.name,
            routine_id: row.routine_id as u64,
            native: row.native,
            enabled: row.enabled,
        });
    }
    let cast_rows: Vec<(String, String, String, String, String, String)> =
        sqlx::query_as(BULK_CASTS_SQL)
            .bind(&graph.namespaces)
            .fetch_all(&mut *tx)
            .await
            .map_err(sqlx_err)?;
    let mut casts: BulkCasts = HashMap::new();
    for (schema, rel, field, type_ns, type_name, delim) in cast_rows {
        casts.entry((schema, rel)).or_default().insert(
            field,
            (
                qualified(&type_ns, &type_name),
                delim.chars().next().unwrap_or(','),
            ),
        );
    }
    let routine_cast_rows: Vec<(i64, String, String)> = sqlx::query_as(BULK_ROUTINE_CASTS_SQL)
        .bind(&graph.namespaces)
        .fetch_all(&mut *tx)
        .await
        .map_err(sqlx_err)?;
    let mut routine_casts: BulkRoutineCasts = HashMap::new();
    for (oid, type_ns, type_name) in routine_cast_rows {
        if let Ok(id) = u64::try_from(oid) {
            routine_casts
                .entry(id)
                .or_default()
                .push(qualified(&type_ns, &type_name));
        }
    }
    graph.validate().map_err(|e| invalid(e.to_string()))?;
    tx.commit().await.map_err(sqlx_err)?;
    Ok((graph, casts, routine_casts))
}

fn make_column(
    row: &AttributeRow,
    resource: &Resource,
    types: &Types,
    fks: &[&ConstraintRow],
    diagnostics: &mut Vec<String>,
) -> Result<Column, EngineError> {
    let t = types.get(row.type_oid)?;
    let nullable = !(row.not_null || t.kind == "d" && t.not_null);
    let logical = types.column(row.type_oid, &row.type_format, nullable)?;
    let is_pk = resource.primary_key_columns.contains(&row.name);
    let enum_info = (t.kind == "e" || t.kind == "d" && logical.kind == "enum").then(|| EnumInfo {
        name: t.name.clone(),
        schema: logical
            .native_namespace
            .clone()
            .unwrap_or_else(|| resource.schema.clone()),
        values: logical.values.clone(),
    });
    if logical.kind == "decimal"
        && logical
            .scale
            .is_some_and(|scale| scale < 0 || logical.precision.is_some_and(|p| scale > p))
    {
        diagnostics.push(format!(
            "Native numeric precision/scale enforcement retained: {}.{}.{}",
            resource.schema, resource.name, row.name
        ));
    }
    let foreign_key = fks.iter().find_map(|fk| {
        let i = fk.fields.iter().position(|field| field == &row.name)?;
        Some(ColumnReference {
            schema: fk.target_schema.clone()?,
            table: fk.target_table.clone()?,
            column: fk.target_fields.get(i)?.clone(),
        })
    });
    let computed = !row.generation.is_empty();
    let identity = match row.identity.as_str() {
        "a" => Some("always".into()),
        "d" => Some("by_default".into()),
        _ => None,
    };
    let default_value = if computed || identity.is_some() {
        None
    } else {
        row.default_expr.clone().or_else(|| {
            if t.kind == "d" {
                t.default_expr.clone()
            } else {
                None
            }
        })
    };
    let autoincrement = is_pk
        && resource.primary_key_columns.len() == 1
        && resource.kind == "table"
        && logical.kind == "integer"
        && default_value
            .as_deref()
            .is_none_or(|value| value.starts_with("nextval("))
        && foreign_key.is_none();
    let generated = computed || identity.is_some() || autoincrement;
    let read_only = computed || row.identity == "a";
    Ok(Column {
        name: row.name.clone(),
        sql_type: logical
            .native
            .clone()
            .unwrap_or_else(|| row.type_format.clone()),
        is_nullable: nullable,
        is_pk,
        default_value: default_value.clone(),
        comment: row.comment.clone(),
        max_length: logical.max_length,
        foreign_key,
        enum_info,
        logical_type: logical,
        generated,
        read_only,
        identity,
        native: None,
        behavior: Some(FieldBehavior {
            create_allowed: !read_only,
            update_allowed: !read_only && !is_pk,
            required_on_create: Some(!(generated || default_value.is_some() || nullable)),
            default_on: (default_value.is_some() || !row.identity.is_empty())
                .then(|| "create".into()),
            immutable: is_pk,
            derived_on: computed.then(|| "write".into()),
            expression: if computed {
                row.default_expr.clone()
            } else {
                None
            },
            ..Default::default()
        }),
    })
}

fn make_relationship(
    row: &ConstraintRow,
    resource: &Resource,
    source: &str,
) -> Result<Relationship, EngineError> {
    let source_id = resource.resource_id(source);
    let target_id = ResourceId {
        source: source.into(),
        namespace: row
            .target_schema
            .clone()
            .ok_or_else(|| invalid("Foreign key target schema is absent"))?,
        name: row
            .target_table
            .clone()
            .ok_or_else(|| invalid("Foreign key target resource is absent"))?,
        kind: "table".into(),
    };
    let relname = if row.name.is_empty() {
        format!("fk_{}", row.fields.join("_"))
    } else {
        row.name.clone()
    };
    let identifier = format!(
        "{}{relname}{}{}",
        source_id.key(),
        tuple_repr(&row.fields),
        target_id.key()
    );
    let unique = resource.constraints.iter().any(|c| {
        matches!(c.kind.as_str(), "primary_key" | "unique")
            && !c.fields.is_empty()
            && c.fields.iter().all(|f| row.fields.contains(f))
    });
    Ok(Relationship {
        id: hash_prefix(&identifier, 24),
        name: relname,
        source: source_id,
        target: target_id,
        source_fields: row.fields.clone(),
        target_fields: row.target_fields.clone(),
        kind: "foreign_key".into(),
        cardinality: if unique { "one_to_one" } else { "many_to_one" }.into(),
        enforced_by: "database".into(),
        provenance: "catalog".into(),
        on_delete: actions(&row.on_delete),
        on_update: actions(&row.on_update),
        ..Default::default()
    })
}

fn actions(code: &str) -> Option<String> {
    Some(
        match code {
            "r" => "RESTRICT",
            "c" => "CASCADE",
            "n" => "SET NULL",
            "d" => "SET DEFAULT",
            _ => return None,
        }
        .into(),
    )
}

fn strip_outer_parenthesis(mut expr: &str) -> &str {
    expr = expr.trim();
    loop {
        let Some(inner) = expr.strip_prefix('(').and_then(|s| s.strip_suffix(')')) else {
            return expr;
        };
        let (mut depth, mut quote) = (0, None);
        let balanced = inner.chars().all(|c| {
            if let Some(q) = quote {
                if c == q {
                    quote = None;
                }
            } else {
                match c {
                    '\'' | '"' => quote = Some(c),
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
            }
            depth >= 0
        });
        if !balanced || depth != 0 || quote.is_some() {
            return expr;
        }
        expr = inner.trim();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axion_db::sql::quote_ident;
    use sqlx::PgPool;
    #[test]
    fn catalog_identifiers_and_relationship_keys_are_unambiguous() {
        assert_eq!(qualified("s.x", "t\"y"), "\"s.x\".\"t\"\"y\"");
        assert_eq!(tuple_repr(&["b".into()]), "('b',)");
        assert_eq!(tuple_repr(&["B'".into(), "a.".into()]), "(\"B'\", 'a.')");
        assert_eq!(
            strip_outer_parenthesis("((price > 0) AND (amount < 50))"),
            "(price > 0) AND (amount < 50)"
        );
    }

    #[tokio::test]
    #[ignore = "requires AXION_TEST_DATABASE_URL and a PostgreSQL test database"]
    async fn ordered_keys_array_rank_and_routine_signatures() -> anyhow::Result<()> {
        let pool = PgPool::connect(&std::env::var("AXION_TEST_DATABASE_URL")?).await?;
        let schema = format!("axion_catalog_{}", uuid::Uuid::new_v4().simple());
        let s = quote_ident(&schema);
        sqlx::raw_sql(&format!(
            "CREATE SCHEMA {s};
             CREATE TYPE {s}.mood AS ENUM ('happy', 'sad');
             CREATE TYPE {s}.parts AS (a int);
             CREATE TABLE {s}.parent(a int, b int, PRIMARY KEY(b,a));
             CREATE TABLE {s}.child(
                id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
                a int, b int, mood {s}.mood, matrix int[][],
                weight numeric(5,-2), twice numeric GENERATED ALWAYS AS (weight * 2) STORED,
                CONSTRAINT first_link FOREIGN KEY(a,b) REFERENCES {s}.parent(b,a),
                CONSTRAINT second_link FOREIGN KEY(b,a) REFERENCES {s}.parent(b,a) ON DELETE CASCADE);
             CREATE MATERIALIZED VIEW {s}.matrix_view AS SELECT matrix FROM {s}.child;
             CREATE FUNCTION {s}.probe(v int DEFAULT 5) RETURNS int LANGUAGE sql AS $$ SELECT v $$;
             CREATE FUNCTION {s}.probe(v text) RETURNS text LANGUAGE sql AS $$ SELECT v $$;
             CREATE FUNCTION {s}.parts_only(v {s}.parts[]) RETURNS int LANGUAGE sql AS $$ SELECT cardinality(v) $$;"
        )).execute(&pool).await?;
        let result = discover(&pool, std::slice::from_ref(&schema), "default").await;
        sqlx::raw_sql(&format!("DROP SCHEMA {s} CASCADE"))
            .execute(&pool)
            .await?;
        let graph = result?;
        assert_eq!(graph.resources[2].primary_key_columns, ["b", "a"]);
        assert_eq!(graph.resources[1].kind, "materialized_view");
        assert_eq!(graph.resources[1].supported_operations, ["read"]);
        assert_eq!(graph.relationships[0].source_fields, ["a", "b"]);
        assert_eq!(graph.relationships[0].target_fields, ["b", "a"]);
        assert_eq!(graph.relationships[1].on_delete.as_deref(), Some("CASCADE"));
        let child = &graph.resources[0];
        assert!(!child.column("id").unwrap().field_behavior().create_allowed);
        assert!(
            !child
                .column("twice")
                .unwrap()
                .field_behavior()
                .update_allowed
        );
        assert_eq!(child.column("weight").unwrap().logical_type.scale, Some(-2));
        assert_eq!(
            child.column("mood").unwrap().logical_type.values,
            ["happy", "sad"]
        );
        let matrix = &child.column("matrix").unwrap().logical_type;
        assert_eq!(matrix.element.as_ref().unwrap().kind, "array");
        assert_eq!(
            matrix
                .element
                .as_ref()
                .unwrap()
                .element
                .as_ref()
                .unwrap()
                .kind,
            "integer"
        );
        let probe = graph
            .routines
            .iter()
            .find(|r| r.name == "probe" && r.parameters[0].has_default)
            .unwrap();
        assert_eq!(
            probe.signature_id,
            hash_prefix(&format!("{schema}.probe:integer"), 16)
        );
        assert!(
            !graph
                .routines
                .iter()
                .find(|r| r.name == "parts_only")
                .unwrap()
                .supported
        );
        Ok(())
    }
}
