//! Schema discovery from `INFO FOR DB` and `INFO FOR TABLE`.

pub(crate) mod ddl;
pub(crate) mod routines;
pub(crate) mod types;

use crate::{
    discover::{
        ddl::{parse_field_ddl, parse_index_ddl, parse_table_ddl},
        routines::parse_function,
        types::{capabilities, format_record_native, id_logical_type, record_logical_type},
    },
    error::map_surreal_error,
    query::builder::escape_ident,
};
use axion_db::{
    contract::{
        CONTRACT_VERSION, Column, FieldBehavior, IdentityComponent, IdentitySpec, LogicalType,
        Relationship, Resource, ResourceId, SchemaGraph,
    },
    engine::EngineError,
};
use std::collections::{BTreeMap, HashSet};
use surrealdb::{Surreal, engine::any::Any, types::Value as SurrealValue};

pub(crate) async fn discover(
    db: &Surreal<Any>,
    default_namespace: &str,
    namespaces: &[String],
    source: &str,
) -> Result<SchemaGraph, EngineError> {
    let (graph_namespaces, active_ns) = resolve_namespaces(default_namespace, namespaces)?;

    let mut db_info_res = db
        .query("INFO FOR DB;")
        .await
        .map_err(map_surreal_error)?
        .check()
        .map_err(map_surreal_error)?;
    let db_info: SurrealValue = db_info_res.take(0).map_err(map_surreal_error)?;

    let tables_map = extract_string_map(&db_info, "tables");
    let known_tables: HashSet<String> = tables_map.keys().cloned().collect();

    let mut resources = Vec::with_capacity(tables_map.len());
    let mut table_metas: BTreeMap<String, TableMeta> = BTreeMap::new();
    let mut relationships = Vec::new();

    for (table_name, table_ddl) in &tables_map {
        let meta = parse_table_ddl(table_ddl);
        let mut tbl_info_res = db
            .query(format!("INFO FOR TABLE {};", escape_ident(table_name)))
            .await
            .map_err(map_surreal_error)?
            .check()
            .map_err(map_surreal_error)?;
        let tbl_info: SurrealValue = tbl_info_res.take(0).map_err(map_surreal_error)?;

        let fields_map = extract_string_map(&tbl_info, "fields");
        let indexes_map = extract_string_map(&tbl_info, "indexes");

        let mut columns = Vec::new();
        columns.push(build_id_column());

        let mut seen_cols: HashSet<String> = HashSet::from(["id".to_owned()]);

        for (field_name, field_ddl) in &fields_map {
            // Skip nested subfields (e.g. `meta.key`) and wildcard element rules (`tags[*]`).
            if field_name.contains('.') || field_name.contains('[') {
                continue;
            }
            if field_name == "id" {
                continue;
            }
            if !seen_cols.insert(field_name.clone()) {
                continue;
            }

            let col = parse_field_ddl(
                field_name,
                field_ddl,
                source,
                &active_ns,
                &known_tables,
                meta.is_relation,
            );
            columns.push(col);
        }

        // Ensure relation tables always expose `in` and `out` columns for edge binding & traversal.
        if meta.is_relation {
            if !seen_cols.contains("in") {
                let target =
                    single_known_target(&meta.relation_in, source, &active_ns, &known_tables);
                let native = format_record_native(&meta.relation_in);
                columns.push(build_relation_endpoint_column(
                    "in",
                    target.as_ref(),
                    native,
                ));
            }
            if !seen_cols.contains("out") {
                let target =
                    single_known_target(&meta.relation_out, source, &active_ns, &known_tables);
                let native = format_record_native(&meta.relation_out);
                columns.push(build_relation_endpoint_column(
                    "out",
                    target.as_ref(),
                    native,
                ));
            }
        }

        let mut constraints = Vec::new();
        for (index_name, index_ddl) in &indexes_map {
            if let Some(constraint) = parse_index_ddl(index_name, index_ddl) {
                constraints.push(constraint);
            }
        }

        let supported_operations = if meta.is_view {
            vec!["read".into()]
        } else {
            ["read", "create", "update", "delete"]
                .map(str::to_owned)
                .to_vec()
        };

        let resource = Resource {
            name: table_name.clone(),
            schema: active_ns.clone(),
            columns,
            primary_key_columns: vec![],
            is_view: meta.is_view,
            comment: None,
            kind: if meta.is_view {
                "view".into()
            } else {
                "table".into()
            },
            constraints,
            supported_operations,
            native: Some(table_ddl.clone()),
            identity_spec: IdentitySpec {
                strategy: "native".into(),
                components: vec![IdentityComponent {
                    name: "id".into(),
                    r#type: id_logical_type(),
                    generated: true,
                    native: Some("record".into()),
                }],
                equality: "backend".into(),
            },
        };

        resources.push(resource);
        table_metas.insert(table_name.clone(), meta);
    }

    // Build foreign_key and edge relationships after all resources are constructed.
    let resource_ids: BTreeMap<String, ResourceId> = resources
        .iter()
        .map(|r| (r.name.clone(), r.resource_id(source)))
        .collect();

    for resource in &resources {
        let meta = &table_metas[&resource.name];
        let src_id = resource_ids[&resource.name].clone();

        // 1. Foreign-key relationships from `record<target>` fields (excluding `in`/`out` on relation tables).
        for col in &resource.columns {
            if meta.is_relation && matches!(col.name.as_str(), "in" | "out") {
                continue;
            }
            if let Some(fk) = &col.foreign_key
                && let Some(target_id) = resource_ids.get(&fk.table)
            {
                relationships.push(Relationship {
                    id: format!("fk:{}.{}.{}", active_ns, resource.name, col.name),
                    name: col.name.clone(),
                    source: src_id.clone(),
                    target: target_id.clone(),
                    source_fields: vec![col.name.clone()],
                    target_fields: vec!["id".into()],
                    kind: "foreign_key".into(),
                    cardinality: "many_to_one".into(),
                    enforced_by: "database".into(),
                    provenance: "declared".into(),
                    properties: vec![],
                    on_delete: None,
                    on_update: None,
                    backing_resource: None,
                    backing_source_fields: vec![],
                    backing_target_fields: vec![],
                    source_role: "source".into(),
                    target_role: "target".into(),
                    directed: true,
                    unique_endpoints: None,
                });
            }
        }

        // 2. Graph edge relationships from `TYPE RELATION IN ... OUT ...` tables.
        if meta.is_relation {
            let pair_count = meta.relation_in.len() * meta.relation_out.len();
            let has_unique_pair = resource.constraints.iter().any(|c| {
                c.kind == "unique"
                    && !c.fields.is_empty()
                    && c.fields.iter().all(|f| f == "in" || f == "out")
            });
            let properties: Vec<(String, LogicalType)> = resource
                .columns
                .iter()
                .filter(|c| !matches!(c.name.as_str(), "id" | "in" | "out"))
                .map(|c| (c.name.clone(), c.logical_type.clone()))
                .collect();

            for in_tbl in &meta.relation_in {
                for out_tbl in &meta.relation_out {
                    let (Some(in_id), Some(out_id)) =
                        (resource_ids.get(in_tbl), resource_ids.get(out_tbl))
                    else {
                        continue;
                    };
                    let rel_id = if pair_count > 1 {
                        format!("edge:{}.{}:{in_tbl}:{out_tbl}", active_ns, resource.name)
                    } else {
                        format!("edge:{}.{}", active_ns, resource.name)
                    };
                    relationships.push(Relationship {
                        id: rel_id,
                        name: resource.name.clone(),
                        source: in_id.clone(),
                        target: out_id.clone(),
                        source_fields: vec!["id".into()],
                        target_fields: vec!["id".into()],
                        kind: "edge".into(),
                        cardinality: "many_to_many".into(),
                        enforced_by: if meta.relation_enforced {
                            "database".into()
                        } else {
                            "application".into()
                        },
                        provenance: "declared".into(),
                        properties: properties.clone(),
                        on_delete: None,
                        on_update: None,
                        backing_resource: Some(src_id.clone()),
                        backing_source_fields: vec!["in".into()],
                        backing_target_fields: vec!["out".into()],
                        source_role: "in".into(),
                        target_role: "out".into(),
                        directed: true,
                        unique_endpoints: if has_unique_pair { Some(true) } else { None },
                    });
                }
            }
        }
    }

    // Functions (`DEFINE FUNCTION fn::…`) become routines served under `/{db}/fn/{name}`.
    let mut routines = Vec::new();
    let mut diagnostics = Vec::new();
    for (name, ddl) in extract_string_map(&db_info, "functions") {
        match parse_function(&name, &ddl, source, &active_ns, &known_tables) {
            Some(routine) => {
                if !routine.supported {
                    diagnostics.push(format!(
                        "Function fn::{name} retained as metadata; invocation unsupported"
                    ));
                }
                routines.push(routine);
            }
            None => diagnostics.push(format!(
                "Function fn::{name} skipped: definition not understood"
            )),
        }
    }
    let mut capabilities = capabilities();
    if !routines.is_empty() {
        capabilities.operations.push("invoke".into());
    }

    Ok(SchemaGraph {
        source: source.to_owned(),
        namespaces: graph_namespaces,
        resources,
        relationships,
        routines,
        enums: vec![],
        triggers: vec![],
        capabilities,
        diagnostics,
        contract_version: CONTRACT_VERSION.into(),
    })
}

fn resolve_namespaces(
    default_namespace: &str,
    namespaces: &[String],
) -> Result<(Vec<String>, String), EngineError> {
    if namespaces.is_empty() {
        let ns = default_namespace.to_owned();
        return Ok((vec![ns.clone()], ns));
    }
    let mut seen = HashSet::new();
    for ns in namespaces {
        if ns.is_empty() || !seen.insert(ns) {
            return Err(EngineError::invalid("Duplicate or invalid namespaces"));
        }
    }
    let active = if namespaces.iter().any(|n| n == default_namespace) {
        default_namespace.to_owned()
    } else {
        namespaces[0].clone()
    };
    Ok((namespaces.to_vec(), active))
}

fn extract_string_map(value: &SurrealValue, key: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let SurrealValue::Object(root) = value else {
        return out;
    };
    let Some(SurrealValue::Object(inner)) = root.get(key) else {
        return out;
    };
    for (k, v) in inner.iter() {
        if let SurrealValue::String(s) = v {
            out.insert(k.clone(), s.clone());
        }
    }
    out
}

#[derive(Debug, Default)]
pub(crate) struct TableMeta {
    is_relation: bool,
    relation_in: Vec<String>,
    relation_out: Vec<String>,
    relation_enforced: bool,
    is_view: bool,
}

fn build_id_column() -> Column {
    Column {
        name: "id".into(),
        sql_type: "record".into(),
        is_nullable: false,
        is_pk: true,
        default_value: None,
        comment: None,
        max_length: None,
        foreign_key: None,
        enum_info: None,
        logical_type: id_logical_type(),
        generated: true,
        read_only: false,
        identity: Some("native".into()),
        native: Some("record".into()),
        behavior: Some(FieldBehavior {
            create_allowed: true,
            update_allowed: false,
            required_on_create: Some(false),
            required_on_read: true,
            unset_allowed: false,
            immutable: true,
            default_on: Some("create".into()),
            derived_on: None,
            stored: true,
            expression: None,
        }),
    }
}

fn build_relation_endpoint_column(
    name: &str,
    target: Option<&ResourceId>,
    native: String,
) -> Column {
    Column {
        name: name.into(),
        sql_type: native.clone(),
        is_nullable: false,
        is_pk: false,
        default_value: None,
        comment: None,
        max_length: None,
        foreign_key: None,
        enum_info: None,
        logical_type: record_logical_type(false, target, native.clone()),
        generated: false,
        read_only: false,
        identity: None,
        native: Some(native),
        behavior: Some(FieldBehavior {
            create_allowed: true,
            update_allowed: false,
            required_on_create: Some(true),
            required_on_read: true,
            unset_allowed: false,
            immutable: true,
            default_on: None,
            derived_on: None,
            stored: true,
            expression: None,
        }),
    }
}

fn single_known_target(
    tables: &[String],
    source: &str,
    ns: &str,
    known_tables: &HashSet<String>,
) -> Option<ResourceId> {
    if tables.len() == 1 && known_tables.contains(&tables[0]) {
        Some(ResourceId {
            source: source.to_owned(),
            namespace: ns.to_owned(),
            name: tables[0].clone(),
            kind: "table".into(),
        })
    } else {
        None
    }
}
