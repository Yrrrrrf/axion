//! SurrealDB 4.0.1 schema introspection (`INFO FOR DB` / `INFO FOR TABLE`).

use std::collections::{BTreeMap, HashSet};

use surrealdb::{Surreal, engine::any::Any, types::Value as SurrealValue};

use axion_db::{
    contract::{
        CONTRACT_VERSION, Capabilities, Column, ColumnReference, Constraint, FieldBehavior,
        IdentityComponent, IdentitySpec, LogicalType, Relationship, Resource, ResourceId,
        SchemaGraph,
    },
    engine::EngineError,
};

use super::{map_surreal_error, query::escape_ident};

pub(crate) fn id_logical_type() -> LogicalType {
    LogicalType {
        kind: "string".into(),
        nullable: false,
        native: Some("record".into()),
        ..Default::default()
    }
}

pub(crate) fn record_logical_type(
    nullable: bool,
    target: Option<&ResourceId>,
    native: String,
) -> LogicalType {
    LogicalType {
        kind: "string".into(),
        nullable,
        native: Some(native),
        reference: target.cloned(),
        ..Default::default()
    }
}

pub(crate) fn capabilities() -> Capabilities {
    Capabilities {
        operations: ["read", "create", "update", "delete"]
            .map(str::to_owned)
            .to_vec(),
        filter_operators: [
            "eq", "ne", "neq", "gt", "gte", "lt", "lte", "in", "notin", "isnull", "like", "ilike",
        ]
        .map(str::to_owned)
        .to_vec(),
        relationships: ["foreign_key", "edge"].map(str::to_owned).to_vec(),
        transactions: true,
        native_queries: true,
        sorting: true,
        projection: true,
        expansion: true,
        unset_fields: true,
        // Record ids are not comparable through the shared filter path yet.
        keyset_types: Vec::new(),
    }
}

#[derive(Debug, Default)]
struct TableMeta {
    is_relation: bool,
    relation_in: Vec<String>,
    relation_out: Vec<String>,
    relation_enforced: bool,
    is_view: bool,
}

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

    Ok(SchemaGraph {
        source: source.to_owned(),
        namespaces: graph_namespaces,
        resources,
        relationships,
        routines: vec![],
        enums: vec![],
        triggers: vec![],
        capabilities: capabilities(),
        diagnostics: vec![],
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
            return Err(EngineError::Invalid(
                "Duplicate or invalid namespaces".into(),
            ));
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

fn format_record_native(tables: &[String]) -> String {
    if tables.is_empty() {
        "record".into()
    } else {
        format!("record<{}>", tables.join(" | "))
    }
}

fn parse_table_ddl(ddl: &str) -> TableMeta {
    let mut meta = TableMeta::default();
    let tokens = tokenize_ddl(ddl);
    let upper: Vec<String> = tokens.iter().map(|t| t.to_ascii_uppercase()).collect();

    let mut i = 0;
    while i < tokens.len() {
        if upper[i] == "TYPE" && i + 1 < tokens.len() && upper[i + 1] == "RELATION" {
            meta.is_relation = true;
            i += 2;
            continue;
        }
        if meta.is_relation && matches!(upper[i].as_str(), "IN" | "FROM") {
            let (list, next) = collect_table_union(&tokens, &upper, i + 1);
            meta.relation_in = list;
            i = next;
            continue;
        }
        if meta.is_relation && matches!(upper[i].as_str(), "OUT" | "TO") {
            let (list, next) = collect_table_union(&tokens, &upper, i + 1);
            meta.relation_out = list;
            i = next;
            continue;
        }
        if meta.is_relation && upper[i] == "ENFORCED" {
            meta.relation_enforced = true;
            i += 1;
            continue;
        }
        if upper[i] == "AS" && i + 1 < tokens.len() && upper[i + 1] == "SELECT" {
            meta.is_view = true;
            break;
        }
        i += 1;
    }
    meta
}

fn collect_table_union(tokens: &[String], upper: &[String], start: usize) -> (Vec<String>, usize) {
    let mut tables = Vec::new();
    let mut i = start;
    while i < tokens.len() {
        let u = upper[i].as_str();
        if matches!(
            u,
            "OUT"
                | "TO"
                | "IN"
                | "FROM"
                | "ENFORCED"
                | "SCHEMAFULL"
                | "SCHEMALESS"
                | "DROP"
                | "PERMISSIONS"
                | "CHANGEFEED"
                | "COMMENT"
                | "AS"
        ) {
            break;
        }
        if tokens[i] != "|" {
            for part in tokens[i].split('|') {
                let cleaned = unquote_ident(part.trim());
                if !cleaned.is_empty() {
                    tables.push(cleaned);
                }
            }
        }
        i += 1;
    }
    (tables, i)
}

fn parse_field_ddl(
    name: &str,
    ddl: &str,
    source: &str,
    ns: &str,
    known_tables: &HashSet<String>,
    is_relation_table: bool,
) -> Column {
    let raw_type = extract_type_clause(ddl);
    let upper_ddl = ddl.to_ascii_uppercase();
    let has_readonly = has_keyword(&upper_ddl, "READONLY");
    let has_computed = has_keyword(&upper_ddl, "COMPUTED");
    let has_default = has_keyword(&upper_ddl, "DEFAULT");
    let has_default_always = upper_ddl.contains("DEFAULT ALWAYS ");
    let is_flexible = has_keyword(&upper_ddl, "FLEXIBLE");

    let (mut logical_type, single_record_target, is_optional) = match &raw_type {
        Some(ty_str) => parse_surreal_type(ty_str, source, ns, known_tables),
        None => (
            LogicalType {
                kind: "json".into(),
                nullable: true,
                ..Default::default()
            },
            None,
            true,
        ),
    };

    if is_flexible && logical_type.kind == "object" {
        logical_type.open = Some(true);
    }

    let is_nullable = logical_type.nullable || is_optional;
    logical_type.nullable = is_nullable;

    let foreign_key = if is_relation_table && matches!(name, "in" | "out") {
        None
    } else {
        single_record_target.map(|table| ColumnReference {
            schema: ns.to_owned(),
            table,
            column: "id".into(),
        })
    };

    let behavior = if has_computed {
        FieldBehavior {
            create_allowed: false,
            update_allowed: false,
            required_on_create: Some(false),
            required_on_read: false,
            unset_allowed: false,
            immutable: true,
            default_on: None,
            derived_on: Some("read".into()),
            stored: false,
            expression: None,
        }
    } else {
        let immutable = has_readonly || (is_relation_table && matches!(name, "in" | "out"));
        let update_allowed = !immutable;
        let unset_allowed = update_allowed && is_nullable;
        FieldBehavior {
            create_allowed: true,
            update_allowed,
            required_on_create: Some(!has_default && !is_nullable),
            required_on_read: !is_nullable,
            unset_allowed,
            immutable,
            default_on: if has_default_always {
                Some("missing".into())
            } else if has_default {
                Some("create".into())
            } else {
                None
            },
            derived_on: None,
            stored: true,
            expression: None,
        }
    };

    Column {
        name: name.to_owned(),
        sql_type: raw_type.clone().unwrap_or_else(|| "any".into()),
        is_nullable,
        is_pk: false,
        default_value: has_default.then(|| "DEFAULT".into()),
        comment: None,
        max_length: logical_type.max_length,
        foreign_key,
        enum_info: None,
        logical_type,
        generated: has_computed,
        read_only: has_readonly || has_computed,
        identity: None,
        native: raw_type,
        behavior: Some(behavior),
    }
}

fn parse_index_ddl(name: &str, ddl: &str) -> Option<Constraint> {
    let tokens = tokenize_ddl(ddl);
    let upper: Vec<String> = tokens.iter().map(|t| t.to_ascii_uppercase()).collect();
    if !upper.iter().any(|t| t == "UNIQUE") {
        return None;
    }
    let fields_pos = upper.iter().position(|t| t == "FIELDS" || t == "COLUMNS")?;
    let mut fields = Vec::new();
    for (tok, u) in tokens[fields_pos + 1..]
        .iter()
        .zip(&upper[fields_pos + 1..])
    {
        if matches!(
            u.as_str(),
            "UNIQUE" | "SEARCH" | "MTREE" | "HNSW" | "FULLTEXT" | "COMMENT" | "CONCURRENTLY"
        ) {
            break;
        }
        for part in tok.split(',') {
            let cleaned = unquote_ident(part.trim());
            if !cleaned.is_empty() {
                fields.push(cleaned);
            }
        }
    }
    if fields.is_empty() {
        return None;
    }
    Some(Constraint {
        name: name.to_owned(),
        kind: "unique".into(),
        fields,
        expression: None,
        native: Some(ddl.to_owned()),
    })
}

/// Extract the `<type_expr>` after `TYPE ` in a `DEFINE FIELD` DDL string, respecting `<...>` nesting.
fn extract_type_clause(ddl: &str) -> Option<String> {
    let bytes = ddl.as_bytes();
    let upper = ddl.to_ascii_uppercase();
    let mut search_from = 0;
    let type_start = loop {
        let rel = upper[search_from..].find("TYPE ")?;
        let idx = search_from + rel;
        let boundary_ok = idx == 0 || bytes[idx - 1].is_ascii_whitespace();
        if boundary_ok {
            break idx + 5;
        }
        search_from = idx + 5;
    };

    let rest = ddl[type_start..].trim_start();
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut end = rest.len();
    let chars: Vec<(usize, char)> = rest.char_indices().collect();

    let mut idx = 0;
    while idx < chars.len() {
        let (byte_pos, ch) = chars[idx];
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            idx += 1;
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            }
            idx += 1;
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            '<' | '(' | '[' | '{' => depth += 1,
            '>' | ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ';' if depth == 0 => {
                end = byte_pos;
                break;
            }
            c if c.is_ascii_whitespace() && depth == 0 => {
                let tail = rest[byte_pos..].trim_start();
                let next_word = tail
                    .split(|w: char| w.is_ascii_whitespace() || w == ';')
                    .next()
                    .unwrap_or("")
                    .to_ascii_uppercase();
                if matches!(
                    next_word.as_str(),
                    "FLEXIBLE"
                        | "DEFAULT"
                        | "VALUE"
                        | "ASSERT"
                        | "READONLY"
                        | "REFERENCE"
                        | "COMPUTED"
                        | "PERMISSIONS"
                        | "COMMENT"
                ) {
                    end = byte_pos;
                    break;
                }
            }
            _ => {}
        }
        idx += 1;
    }

    let extracted = rest[..end].trim().trim_end_matches(';').trim();
    if extracted.is_empty() {
        None
    } else {
        Some(extracted.to_owned())
    }
}

/// Parse a SurrealQL type expression into `(LogicalType, Option<single_fk_target>, is_optional)`.
pub(crate) fn parse_surreal_type(
    raw: &str,
    source: &str,
    ns: &str,
    known_tables: &HashSet<String>,
) -> (LogicalType, Option<String>, bool) {
    let trimmed = raw.trim();

    // Unwrap `option<T>`.
    if let Some(inner) = strip_generic(trimmed, "option") {
        let (mut lt, fk, _) = parse_surreal_type(inner, source, ns, known_tables);
        lt.nullable = true;
        return (lt, fk, true);
    }

    // Handle top-level unions (`string | null`, `'draft' | 'live'`, etc.).
    let union_parts = split_top_level(trimmed, '|');
    if union_parts.len() > 1 {
        let mut nullable = false;
        let mut non_null = Vec::new();
        for part in union_parts {
            let p = part.trim();
            if p.eq_ignore_ascii_case("null") || p.eq_ignore_ascii_case("none") {
                nullable = true;
            } else {
                non_null.push(p);
            }
        }
        if non_null.len() == 1 {
            let (mut lt, fk, _) = parse_surreal_type(non_null[0], source, ns, known_tables);
            lt.nullable = lt.nullable || nullable;
            return (lt, fk, nullable);
        }
        // Check if all non-null members are string literals (`'draft' | 'live'`).
        let literals: Option<Vec<String>> = non_null
            .iter()
            .map(|p| {
                p.strip_prefix('\'')
                    .and_then(|s| s.strip_suffix('\''))
                    .or_else(|| p.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
                    .map(str::to_owned)
            })
            .collect();
        if let Some(values) = literals {
            return (
                LogicalType {
                    kind: "enum".into(),
                    nullable,
                    values,
                    native: Some(trimmed.to_owned()),
                    ..Default::default()
                },
                None,
                nullable,
            );
        }
        let variants: Vec<LogicalType> = non_null
            .iter()
            .map(|p| parse_surreal_type(p, source, ns, known_tables).0)
            .collect();
        return (
            LogicalType {
                kind: "union".into(),
                nullable,
                variants,
                native: Some(trimmed.to_owned()),
                ..Default::default()
            },
            None,
            nullable,
        );
    }

    // Parameterized `array<T>` or `array<T, N>`.
    if let Some(inner) = strip_generic(trimmed, "array") {
        let parts = split_top_level(inner, ',');
        let elem = parts
            .first()
            .map(|p| parse_surreal_type(p, source, ns, known_tables).0)
            .unwrap_or_default();
        let max_length = parts.get(1).and_then(|n| n.trim().parse::<u64>().ok());
        return (
            LogicalType {
                kind: "array".into(),
                nullable: false,
                element: Some(Box::new(elem)),
                max_length,
                native: Some(trimmed.to_owned()),
                ..Default::default()
            },
            None,
            false,
        );
    }

    // Parameterized `set<T>` or `set<T, N>`.
    if let Some(inner) = strip_generic(trimmed, "set") {
        let parts = split_top_level(inner, ',');
        let elem = parts
            .first()
            .map(|p| parse_surreal_type(p, source, ns, known_tables).0)
            .unwrap_or_default();
        let max_length = parts.get(1).and_then(|n| n.trim().parse::<u64>().ok());
        return (
            LogicalType {
                kind: "set".into(),
                nullable: false,
                element: Some(Box::new(elem)),
                max_length,
                native: Some(trimmed.to_owned()),
                ..Default::default()
            },
            None,
            false,
        );
    }

    // Parameterized `record<target>` or `record<a | b>`.
    if let Some(inner) = strip_generic(trimmed, "record") {
        let targets: Vec<String> = split_top_level(inner, '|')
            .into_iter()
            .map(|t| unquote_ident(t.trim()))
            .filter(|t| !t.is_empty())
            .collect();
        let single_fk = if targets.len() == 1 && known_tables.contains(&targets[0]) {
            Some(targets[0].clone())
        } else {
            None
        };
        let target_res = single_fk.as_ref().map(|t| ResourceId {
            source: source.to_owned(),
            namespace: ns.to_owned(),
            name: t.clone(),
            kind: "table".into(),
        });
        return (
            record_logical_type(false, target_res.as_ref(), trimmed.to_owned()),
            single_fk,
            false,
        );
    }

    let lower = trimmed.to_ascii_lowercase();
    let lt = match lower.as_str() {
        "string" => LogicalType {
            kind: "string".into(),
            nullable: false,
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "int" | "i8" | "i16" | "i32" | "i64" | "u8" | "u16" | "u32" | "u64" => LogicalType {
            kind: "integer".into(),
            nullable: false,
            // The narrowest signed width that holds every value; `int` is 64-bit.
            bits: Some(match trimmed {
                "i8" | "u8" | "i16" => 16,
                "u16" | "i32" => 32,
                _ => 64,
            }),
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "float" | "f16" | "f32" | "f64" | "number" => LogicalType {
            kind: "number".into(),
            nullable: false,
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "decimal" | "bigdecimal" => LogicalType {
            kind: "decimal".into(),
            nullable: false,
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "bool" => LogicalType {
            kind: "boolean".into(),
            nullable: false,
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "datetime" | "timestamp" => LogicalType {
            kind: "datetime".into(),
            nullable: false,
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "date" => LogicalType {
            kind: "date".into(),
            nullable: false,
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "time" => LogicalType {
            kind: "time".into(),
            nullable: false,
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "uuid" => LogicalType {
            kind: "uuid".into(),
            nullable: false,
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "duration" | "interval" => LogicalType {
            kind: "duration".into(),
            nullable: false,
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "bytes" => LogicalType {
            kind: "binary".into(),
            nullable: false,
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "record" => record_logical_type(false, None, "record".into()),
        "object" => LogicalType {
            kind: "object".into(),
            nullable: false,
            open: Some(true),
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "array" => LogicalType {
            kind: "array".into(),
            nullable: false,
            element: Some(Box::new(LogicalType::default())),
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        "set" => LogicalType {
            kind: "set".into(),
            nullable: false,
            element: Some(Box::new(LogicalType::default())),
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
        _ => LogicalType {
            kind: "json".into(),
            nullable: false,
            native: Some(trimmed.to_owned()),
            ..Default::default()
        },
    };
    (lt, None, false)
}

fn strip_generic<'a>(input: &'a str, wrapper: &str) -> Option<&'a str> {
    let lower = input.to_ascii_lowercase();
    let prefix = format!("{wrapper}<");
    if !lower.starts_with(&prefix) || !input.ends_with('>') {
        return None;
    }
    let interior = &input[prefix.len()..input.len() - 1];
    let mut depth = 1usize;
    let mut in_single = false;
    let mut in_double = false;
    for ch in interior.chars() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            }
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            '<' => depth += 1,
            '>' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return None;
                }
            }
            _ => {}
        }
    }
    (depth == 1).then_some(interior)
}

fn split_top_level(input: &str, sep: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut start = 0usize;
    for (idx, ch) in input.char_indices() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            }
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            '<' | '(' | '[' | '{' => depth += 1,
            '>' | ')' | ']' | '}' => depth = depth.saturating_sub(1),
            c if c == sep && depth == 0 => {
                parts.push(input[start..idx].trim());
                start = idx + c.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(input[start..].trim());
    parts
}

fn tokenize_ddl(ddl: &str) -> Vec<String> {
    ddl.split_whitespace()
        .map(|s| s.trim_end_matches(';').to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

fn has_keyword(upper_ddl: &str, kw: &str) -> bool {
    upper_ddl
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|tok| tok == kw)
}

fn unquote_ident(s: &str) -> String {
    let trimmed = s.trim().trim_end_matches(';');
    if let Some(inner) = trimmed.strip_prefix('`').and_then(|t| t.strip_suffix('`')) {
        inner.replace("\\`", "`")
    } else {
        trimmed.to_owned()
    }
}
