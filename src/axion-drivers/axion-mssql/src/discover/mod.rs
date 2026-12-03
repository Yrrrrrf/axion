//! Schema discovery from the `sys` catalog views.

pub(crate) mod queries;
pub(crate) mod types;

use crate::{
    connection::MssqlClient,
    discover::{
        queries::{
            CHECKS_SQL, COLUMNS_SQL, FOREIGN_KEYS_SQL, INDEXES_SQL, OBJECTS_SQL,
            SYSTEM_SCHEMAS_FILTER, TRIGGERS_SQL, col_bool, col_i16, col_i32, col_opt_str, col_str,
            col_u8,
        },
        types::{map_sql_type, mssql_capabilities},
    },
    error::tiberius_err,
};
use axion_db::{
    contract::{
        Column, ColumnReference, Constraint, FieldBehavior, Relationship, Resource, ResourceId,
        SchemaGraph, Trigger,
    },
    engine::EngineError,
    sql::hash_prefix,
};
use std::collections::{BTreeMap, HashMap};
use tiberius::Query;

/// Introspect the live SQL Server database into a contract 1.1 [`SchemaGraph`].
pub(crate) async fn discover(
    client: &mut MssqlClient,
    namespaces: &[String],
    source: &str,
) -> Result<SchemaGraph, EngineError> {
    if source.is_empty() || namespaces.iter().any(|n| n.is_empty() || n.contains('\0')) {
        return Err(EngineError::invalid(
            "Invalid SQL Server discovery source or namespace",
        ));
    }

    let selected: Vec<String> = if namespaces.is_empty() {
        let sql = format!(
            "SELECT s.name FROM sys.schemas s WHERE {SYSTEM_SCHEMAS_FILTER} ORDER BY s.name"
        );
        let rows = Query::new(sql)
            .query(client)
            .await
            .map_err(tiberius_err)?
            .into_first_result()
            .await
            .map_err(tiberius_err)?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(col_str(row, 0)?);
        }
        out
    } else {
        let mut s = namespaces.to_vec();
        s.sort_unstable();
        if s.windows(2).any(|p| p[0] == p[1]) {
            return Err(EngineError::invalid("Duplicate namespace requested"));
        }
        s
    };

    let obj_rows = Query::new(OBJECTS_SQL)
        .query(client)
        .await
        .map_err(tiberius_err)?
        .into_first_result()
        .await
        .map_err(tiberius_err)?;

    let mut objects: Vec<(i32, String, String, bool)> = Vec::new();
    let mut object_map: HashMap<i32, usize> = HashMap::new();
    for row in &obj_rows {
        let schema = col_str(row, 0)?;
        if !selected.contains(&schema) {
            continue;
        }
        let name = col_str(row, 1)?;
        let obj_type = col_str(row, 2)?;
        let object_id = col_i32(row, 3)?;
        let is_view = obj_type.trim() == "V";
        let idx = objects.len();
        objects.push((object_id, schema, name, is_view));
        object_map.insert(object_id, idx);
    }

    let col_rows = Query::new(COLUMNS_SQL)
        .query(client)
        .await
        .map_err(tiberius_err)?
        .into_first_result()
        .await
        .map_err(tiberius_err)?;

    let mut columns_by_obj: HashMap<i32, Vec<Column>> = HashMap::new();
    for row in &col_rows {
        let object_id = col_i32(row, 0)?;
        if !object_map.contains_key(&object_id) {
            continue;
        }
        let name = col_str(row, 1)?;
        let type_name = col_str(row, 2)?;
        let is_nullable = col_bool(row, 3)?;
        let is_identity = col_bool(row, 4)?;
        let is_computed = col_bool(row, 5)?;
        let max_length = col_i16(row, 6)?;
        let precision = col_u8(row, 7)?;
        let scale = col_u8(row, 8)?;
        let default_expr = col_opt_str(row, 9)?;
        let computed_expr = col_opt_str(row, 10)?;

        let logical_type = map_sql_type(&type_name, is_nullable, max_length, precision, scale);
        let is_rowversion = matches!(
            type_name.to_ascii_lowercase().as_str(),
            "timestamp" | "rowversion"
        );
        let generated = is_identity || is_computed || is_rowversion;
        let read_only = is_computed || is_rowversion;
        let behavior = FieldBehavior {
            create_allowed: !read_only && !is_identity,
            update_allowed: !read_only && !is_identity,
            required_on_create: Some(!generated && default_expr.is_none() && !is_nullable),
            required_on_read: true,
            immutable: is_identity || read_only,
            default_on: if default_expr.is_some() || is_identity {
                Some("create".into())
            } else {
                None
            },
            ..FieldBehavior::default()
        };

        columns_by_obj.entry(object_id).or_default().push(Column {
            name,
            sql_type: type_name.clone(),
            is_nullable,
            is_pk: false,
            default_value: default_expr.or(computed_expr),
            comment: None,
            max_length: logical_type.max_length,
            foreign_key: None,
            enum_info: None,
            logical_type,
            generated,
            read_only,
            identity: is_identity.then(|| "identity".into()),
            native: Some(type_name),
            behavior: Some(behavior),
        });
    }

    let idx_rows = Query::new(INDEXES_SQL)
        .query(client)
        .await
        .map_err(tiberius_err)?
        .into_first_result()
        .await
        .map_err(tiberius_err)?;

    let mut pks_by_obj: HashMap<i32, Vec<String>> = HashMap::new();
    let mut uniques_by_obj: HashMap<i32, BTreeMap<String, Vec<String>>> = HashMap::new();
    for row in &idx_rows {
        let object_id = col_i32(row, 0)?;
        if !object_map.contains_key(&object_id) {
            continue;
        }
        let idx_name = col_str(row, 1)?;
        let is_pk = col_bool(row, 2)?;
        let col_name = col_str(row, 4)?;
        if is_pk {
            pks_by_obj.entry(object_id).or_default().push(col_name);
        } else {
            uniques_by_obj
                .entry(object_id)
                .or_default()
                .entry(idx_name)
                .or_default()
                .push(col_name);
        }
    }

    let check_rows = Query::new(CHECKS_SQL)
        .query(client)
        .await
        .map_err(tiberius_err)?
        .into_first_result()
        .await
        .map_err(tiberius_err)?;
    let mut checks_by_obj: HashMap<i32, Vec<Constraint>> = HashMap::new();
    for row in &check_rows {
        let object_id = col_i32(row, 0)?;
        if !object_map.contains_key(&object_id) {
            continue;
        }
        checks_by_obj
            .entry(object_id)
            .or_default()
            .push(Constraint {
                name: col_str(row, 1)?,
                kind: "check".into(),
                fields: Vec::new(),
                expression: col_opt_str(row, 2)?,
                native: Some("check".into()),
            });
    }

    // Foreign keys grouped by (parent_schema, parent_table, fk_name)
    struct FkGroup {
        parent_schema: String,
        parent_table: String,
        ref_schema: String,
        ref_table: String,
        source_fields: Vec<String>,
        target_fields: Vec<String>,
        on_delete: Option<String>,
        on_update: Option<String>,
    }
    let fk_rows = Query::new(FOREIGN_KEYS_SQL)
        .query(client)
        .await
        .map_err(tiberius_err)?
        .into_first_result()
        .await
        .map_err(tiberius_err)?;
    let mut fk_groups: BTreeMap<(String, String, String), FkGroup> = BTreeMap::new();
    for row in &fk_rows {
        let fk_name = col_str(row, 0)?;
        let parent_schema = col_str(row, 1)?;
        if !selected.contains(&parent_schema) {
            continue;
        }
        let parent_table = col_str(row, 2)?;
        let parent_col = col_str(row, 3)?;
        let ref_schema = col_str(row, 4)?;
        let ref_table = col_str(row, 5)?;
        let ref_col = col_str(row, 6)?;
        let on_delete = fk_action(&col_str(row, 7)?);
        let on_update = fk_action(&col_str(row, 8)?);

        let entry = fk_groups
            .entry((parent_schema.clone(), parent_table.clone(), fk_name))
            .or_insert_with(|| FkGroup {
                parent_schema,
                parent_table,
                ref_schema,
                ref_table,
                source_fields: Vec::new(),
                target_fields: Vec::new(),
                on_delete,
                on_update,
            });
        entry.source_fields.push(parent_col);
        entry.target_fields.push(ref_col);
    }

    let mut resources = Vec::with_capacity(objects.len());
    for (object_id, schema, name, is_view) in objects {
        let pk_cols = pks_by_obj.remove(&object_id).unwrap_or_default();
        let mut columns = columns_by_obj.remove(&object_id).unwrap_or_default();
        for col in &mut columns {
            if pk_cols.contains(&col.name) {
                col.is_pk = true;
                if let Some(ref mut behavior) = col.behavior {
                    behavior.immutable = true;
                    behavior.update_allowed = false;
                }
            }
        }
        let mut constraints = checks_by_obj.remove(&object_id).unwrap_or_default();
        if !pk_cols.is_empty() {
            constraints.push(Constraint {
                name: format!("pk_{name}"),
                kind: "primary_key".into(),
                fields: pk_cols.clone(),
                expression: None,
                native: Some("primary_key".into()),
            });
        }
        if let Some(uniques) = uniques_by_obj.remove(&object_id) {
            for (uname, ufields) in uniques {
                constraints.push(Constraint {
                    name: uname,
                    kind: "unique".into(),
                    fields: ufields,
                    expression: None,
                    native: Some("unique".into()),
                });
            }
        }
        constraints
            .sort_by(|a, b| (&a.kind, &a.name, &a.fields).cmp(&(&b.kind, &b.name, &b.fields)));

        let supported_operations = if is_view || pk_cols.is_empty() {
            vec!["read".into()]
        } else {
            vec![
                "read".into(),
                "create".into(),
                "update".into(),
                "delete".into(),
            ]
        };

        let mut resource = Resource {
            name,
            schema,
            columns,
            primary_key_columns: pk_cols,
            is_view,
            comment: None,
            kind: if is_view {
                "view".into()
            } else {
                "table".into()
            },
            constraints,
            supported_operations,
            ..Resource::default()
        };
        resource
            .infer_identity()
            .map_err(|e| EngineError::invalid(e.to_string()))?;
        resources.push(resource);
    }

    // Attach FK column references & build Relationship list
    let mut relationships = Vec::with_capacity(fk_groups.len());
    for ((_, _, fk_name), group) in fk_groups {
        if group.source_fields.len() == 1
            && let Some(res) = resources
                .iter_mut()
                .find(|r| r.schema == group.parent_schema && r.name == group.parent_table)
            && let Some(col) = res
                .columns
                .iter_mut()
                .find(|c| c.name == group.source_fields[0])
        {
            col.foreign_key = Some(ColumnReference {
                schema: group.ref_schema.clone(),
                table: group.ref_table.clone(),
                column: group.target_fields[0].clone(),
            });
        }
        let id_seed = format!(
            "{source}:{}.{}:{fk_name}",
            group.parent_schema, group.parent_table
        );
        relationships.push(Relationship {
            id: format!("fk_{}", hash_prefix(&id_seed, 16)),
            name: fk_name,
            kind: "foreign_key".into(),
            source: ResourceId {
                source: source.to_owned(),
                namespace: group.parent_schema,
                name: group.parent_table,
                kind: "table".into(),
            },
            target: ResourceId {
                source: source.to_owned(),
                namespace: group.ref_schema,
                name: group.ref_table,
                kind: "table".into(),
            },
            source_fields: group.source_fields,
            target_fields: group.target_fields,
            directed: true,
            backing_resource: None,
            backing_source_fields: Vec::new(),
            backing_target_fields: Vec::new(),
            on_delete: group.on_delete,
            on_update: group.on_update,
            ..Relationship::default()
        });
    }

    let trig_rows = Query::new(TRIGGERS_SQL)
        .query(client)
        .await
        .map_err(tiberius_err)?
        .into_first_result()
        .await
        .map_err(tiberius_err)?;
    let mut triggers = Vec::new();
    for row in &trig_rows {
        let schema = col_str(row, 0)?;
        if !selected.contains(&schema) {
            continue;
        }
        let resource = col_str(row, 1)?;
        let name = col_str(row, 2)?;
        let disabled = col_bool(row, 3)?;
        // Shaped like PostgreSQL's definition, so both read the same.
        let timing = col_str(row, 4)?;
        let events: Option<&str> = row.get(5);
        let native = format!(
            "CREATE TRIGGER {name} {timing} {} ON {schema}.{resource}",
            events.unwrap_or_default()
        );
        triggers.push(Trigger {
            native,
            schema,
            resource,
            name,
            routine_id: 0,
            enabled: if disabled {
                "disabled".into()
            } else {
                "enabled".into()
            },
        });
    }

    let mut active_namespaces: Vec<String> = selected
        .into_iter()
        .filter(|ns| !namespaces.is_empty() || resources.iter().any(|r| &r.schema == ns))
        .collect();
    if active_namespaces.is_empty() && !namespaces.is_empty() {
        active_namespaces = namespaces.to_vec();
    }

    let graph = SchemaGraph {
        source: source.to_owned(),
        namespaces: active_namespaces,
        resources,
        relationships,
        routines: Vec::new(),
        enums: Vec::new(),
        triggers,
        capabilities: mssql_capabilities(),
        diagnostics: Vec::new(),
        ..SchemaGraph::default()
    };
    graph
        .validate()
        .map_err(|e| EngineError::invalid(e.to_string()))?;
    Ok(graph)
}

fn fk_action(desc: &str) -> Option<String> {
    match desc {
        "NO_ACTION" => None,
        "CASCADE" => Some("CASCADE".into()),
        "SET_NULL" => Some("SET NULL".into()),
        "SET_DEFAULT" => Some("SET DEFAULT".into()),
        other => Some(other.to_owned()),
    }
}
