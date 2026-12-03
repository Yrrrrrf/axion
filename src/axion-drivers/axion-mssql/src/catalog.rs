//! Native Microsoft SQL Server (`sys.*`) catalog introspection into a contract 1.1 [`SchemaGraph`].

use crate::{MssqlClient, tiberius_err};
use axion_db::{
    contract::{
        Capabilities, Column, ColumnReference, Constraint, FieldBehavior, LogicalType,
        Relationship, Resource, ResourceId, SchemaGraph, Trigger,
    },
    engine::EngineError,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use tiberius::{Query, Row};

/// Quote a SQL Server identifier using bracket escaping (`]` -> `]]`).
pub(crate) fn quote_ident(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

/// Qualify `[schema].[object]`.
pub(crate) fn qualified(schema: &str, name: &str) -> String {
    format!("{}.{}", quote_ident(schema), quote_ident(name))
}

fn invalid(message: impl Into<String>) -> EngineError {
    EngineError::Invalid(message.into())
}

fn hash_prefix(input: &str, length: usize) -> String {
    format!("{:x}", Sha256::digest(input.as_bytes()))[..length].to_owned()
}

fn names(values: &[&str]) -> Vec<String> {
    values.iter().map(|&v| v.to_owned()).collect()
}

pub(crate) fn mssql_capabilities() -> Capabilities {
    Capabilities {
        operations: names(&["read", "create", "update", "delete"]),
        filter_operators: names(&[
            "eq", "ne", "neq", "gt", "gte", "lt", "lte", "like", "ilike", "in", "notin", "isnull",
        ]),
        relationships: names(&["foreign_key", "edge"]),
        transactions: true,
        native_queries: true,
        sorting: true,
        projection: true,
        expansion: true,
        unset_fields: false,
        keyset_types: names(&["integer", "string", "uuid", "decimal", "date"]),
    }
}

/// Map a SQL Server base type name and catalog metadata to a contract 1.1 [`LogicalType`].
pub(crate) fn map_sql_type(
    type_name: &str,
    nullable: bool,
    max_length: i16,
    precision: u8,
    scale: u8,
) -> LogicalType {
    let lower = type_name.to_ascii_lowercase();
    let kind = match lower.as_str() {
        "bit" => "boolean",
        "tinyint" | "smallint" | "int" | "bigint" => "integer",
        "real" | "float" => "number",
        "decimal" | "numeric" | "money" | "smallmoney" => "decimal",
        "char" | "nchar" | "varchar" | "nvarchar" | "text" | "ntext" | "xml" | "sysname" => {
            "string"
        }
        "uniqueidentifier" => "uuid",
        "date" => "date",
        "time" => "time",
        "datetime" | "datetime2" | "smalldatetime" | "datetimeoffset" => "datetime",
        "binary" | "varbinary" | "image" | "timestamp" | "rowversion" => "binary",
        _ => "unknown",
    };

    let char_max = match lower.as_str() {
        "nchar" | "nvarchar" if max_length > 0 => Some((max_length as u64) / 2),
        "char" | "varchar" if max_length > 0 => Some(max_length as u64),
        _ => None,
    };

    let (prec, sc) = if kind == "decimal" {
        (Some(i32::from(precision)), Some(i32::from(scale)))
    } else {
        (None, None)
    };

    LogicalType {
        kind: kind.into(),
        nullable,
        max_length: char_max,
        precision: prec,
        scale: sc,
        bits: match lower.as_str() {
            "tinyint" => Some(8),
            "smallint" => Some(16),
            "int" => Some(32),
            "bigint" => Some(64),
            _ => None,
        },
        native: Some(lower),
        ..LogicalType::default()
    }
}

fn col_str(row: &Row, idx: usize) -> Result<String, EngineError> {
    row.try_get::<&str, _>(idx)
        .map_err(tiberius_err)?
        .map(str::to_owned)
        .ok_or_else(|| EngineError::InvalidRecord(format!("Unexpected NULL at column {idx}")))
}

fn col_opt_str(row: &Row, idx: usize) -> Result<Option<String>, EngineError> {
    Ok(row
        .try_get::<&str, _>(idx)
        .map_err(tiberius_err)?
        .map(str::to_owned))
}

fn col_bool(row: &Row, idx: usize) -> Result<bool, EngineError> {
    Ok(row
        .try_get::<bool, _>(idx)
        .map_err(tiberius_err)?
        .unwrap_or(false))
}

fn col_i32(row: &Row, idx: usize) -> Result<i32, EngineError> {
    row.try_get::<i32, _>(idx)
        .map_err(tiberius_err)?
        .ok_or_else(|| EngineError::InvalidRecord(format!("Unexpected NULL i32 at column {idx}")))
}

fn col_i16(row: &Row, idx: usize) -> Result<i16, EngineError> {
    Ok(row
        .try_get::<i16, _>(idx)
        .map_err(tiberius_err)?
        .unwrap_or(0))
}

fn col_u8(row: &Row, idx: usize) -> Result<u8, EngineError> {
    Ok(row
        .try_get::<u8, _>(idx)
        .map_err(tiberius_err)?
        .unwrap_or(0))
}

const SYSTEM_SCHEMAS_FILTER: &str = "\
    s.name NOT IN ('sys', 'INFORMATION_SCHEMA', 'guest') \
    AND s.name NOT LIKE 'db_%'";

const OBJECTS_SQL: &str = r#"
    SELECT s.name AS schema_name, o.name AS object_name, o.type AS object_type, o.object_id
    FROM sys.objects o
    JOIN sys.schemas s ON s.schema_id = o.schema_id
    WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0
    ORDER BY s.name, o.name
"#;

const COLUMNS_SQL: &str = r#"
    SELECT
        c.object_id,
        c.name AS col_name,
        t.name AS type_name,
        c.is_nullable,
        c.is_identity,
        c.is_computed,
        c.max_length,
        c.precision,
        c.scale,
        dc.definition AS default_expr,
        cc.definition AS computed_expr
    FROM sys.columns c
    JOIN sys.objects o ON o.object_id = c.object_id
    JOIN sys.types t ON t.user_type_id = c.user_type_id
    LEFT JOIN sys.default_constraints dc ON dc.parent_object_id = c.object_id AND dc.parent_column_id = c.column_id
    LEFT JOIN sys.computed_columns cc ON cc.object_id = c.object_id AND cc.column_id = c.column_id
    WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0
    ORDER BY c.object_id, c.column_id
"#;

const INDEXES_SQL: &str = r#"
    SELECT
        i.object_id,
        i.name AS index_name,
        i.is_primary_key,
        i.is_unique,
        c.name AS col_name,
        ic.key_ordinal
    FROM sys.indexes i
    JOIN sys.objects o ON o.object_id = i.object_id
    JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id
    JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id
    WHERE o.type IN ('U', 'V')
      AND o.is_ms_shipped = 0
      AND (i.is_primary_key = 1 OR i.is_unique = 1)
      AND ic.is_included_column = 0
    ORDER BY i.object_id, i.index_id, ic.key_ordinal
"#;

const FOREIGN_KEYS_SQL: &str = r#"
    SELECT
        fk.name AS fk_name,
        ps.name AS parent_schema,
        po.name AS parent_table,
        pc.name AS parent_col,
        rs.name AS ref_schema,
        ro.name AS ref_table,
        rc.name AS ref_col,
        fk.delete_referential_action_desc,
        fk.update_referential_action_desc,
        fkc.constraint_column_id
    FROM sys.foreign_keys fk
    JOIN sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id
    JOIN sys.objects po ON po.object_id = fk.parent_object_id
    JOIN sys.schemas ps ON ps.schema_id = po.schema_id
    JOIN sys.columns pc ON pc.object_id = po.object_id AND pc.column_id = fkc.parent_column_id
    JOIN sys.objects ro ON ro.object_id = fk.referenced_object_id
    JOIN sys.schemas rs ON rs.schema_id = ro.schema_id
    JOIN sys.columns rc ON rc.object_id = ro.object_id AND rc.column_id = fkc.referenced_column_id
    ORDER BY ps.name, po.name, fk.name, fkc.constraint_column_id
"#;

const CHECKS_SQL: &str = r#"
    SELECT cc.parent_object_id, cc.name, cc.definition
    FROM sys.check_constraints cc
    JOIN sys.objects o ON o.object_id = cc.parent_object_id
    WHERE o.is_ms_shipped = 0
    ORDER BY cc.parent_object_id, cc.name
"#;

const TRIGGERS_SQL: &str = r#"
    SELECT s.name AS schema_name, o.name AS table_name, tr.name AS trigger_name, tr.is_disabled,
           CASE WHEN tr.is_instead_of_trigger = 1 THEN N'INSTEAD OF' ELSE N'AFTER' END AS timing,
           (SELECT STRING_AGG(te.type_desc, N' OR ') WITHIN GROUP (ORDER BY te.type)
              FROM sys.trigger_events te WHERE te.object_id = tr.object_id) AS events
    FROM sys.triggers tr
    JOIN sys.objects o ON o.object_id = tr.parent_id
    JOIN sys.schemas s ON s.schema_id = o.schema_id
    WHERE tr.parent_class = 1 AND o.is_ms_shipped = 0
    ORDER BY s.name, o.name, tr.name
"#;

fn fk_action(desc: &str) -> Option<String> {
    match desc {
        "NO_ACTION" => None,
        "CASCADE" => Some("CASCADE".into()),
        "SET_NULL" => Some("SET NULL".into()),
        "SET_DEFAULT" => Some("SET DEFAULT".into()),
        other => Some(other.to_owned()),
    }
}

/// Introspect the live SQL Server database into a contract 1.1 [`SchemaGraph`].
pub(crate) async fn discover(
    client: &mut MssqlClient,
    namespaces: &[String],
    source: &str,
) -> Result<SchemaGraph, EngineError> {
    if source.is_empty() || namespaces.iter().any(|n| n.is_empty() || n.contains('\0')) {
        return Err(invalid("Invalid SQL Server discovery source or namespace"));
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
            return Err(invalid("Duplicate namespace requested"));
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
            .map_err(|e| invalid(e.to_string()))?;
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
    graph.validate().map_err(|e| invalid(e.to_string()))?;
    Ok(graph)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_mssql_identifiers_and_escapes_brackets() {
        assert_eq!(quote_ident("users"), "[users]");
        assert_eq!(quote_ident("a]b"), "[a]]b]");
        assert_eq!(qualified("dbo", "order]items"), "[dbo].[order]]items]");
    }

    #[test]
    fn maps_sql_server_types_to_logical_types() {
        assert_eq!(map_sql_type("bit", false, 1, 0, 0).kind, "boolean");
        assert_eq!(map_sql_type("int", false, 4, 10, 0).kind, "integer");
        assert_eq!(map_sql_type("bigint", false, 8, 19, 0).kind, "integer");
        assert_eq!(map_sql_type("float", true, 8, 53, 0).kind, "number");

        let dec = map_sql_type("decimal", false, 9, 18, 4);
        assert_eq!(dec.kind, "decimal");
        assert_eq!(dec.precision, Some(18));
        assert_eq!(dec.scale, Some(4));

        let nv = map_sql_type("nvarchar", true, 200, 0, 0);
        assert_eq!(nv.kind, "string");
        assert_eq!(nv.max_length, Some(100));

        let nv_max = map_sql_type("nvarchar", true, -1, 0, 0);
        assert_eq!(nv_max.max_length, None);

        assert_eq!(
            map_sql_type("uniqueidentifier", false, 16, 0, 0).kind,
            "uuid"
        );
        assert_eq!(map_sql_type("date", false, 3, 0, 0).kind, "date");
        assert_eq!(map_sql_type("time", false, 5, 0, 0).kind, "time");
        assert_eq!(map_sql_type("datetime2", false, 8, 0, 0).kind, "datetime");
        assert_eq!(
            map_sql_type("datetimeoffset", false, 10, 0, 0).kind,
            "datetime"
        );
        assert_eq!(map_sql_type("varbinary", true, 64, 0, 0).kind, "binary");
    }
}
