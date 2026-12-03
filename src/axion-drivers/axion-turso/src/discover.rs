use axion_db::{
    contract::{
        Capabilities, Column, ColumnReference, Constraint, FieldBehavior, LogicalType,
        Relationship, Resource, ResourceId, SchemaGraph,
    },
    engine::EngineError,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use turso::{Connection, Value as TursoValue, params::Params};

use super::{bad, collect_rows, ident, map_error};

pub(super) async fn discover(
    conn: &Connection,
    namespaces: &[String],
    source: &str,
) -> Result<SchemaGraph, EngineError> {
    let available = list_databases(conn).await?;
    let mut ns = if namespaces.is_empty() {
        let filtered: Vec<String> = available
            .iter()
            .filter(|n| n.as_str() != "temp")
            .cloned()
            .collect();
        if filtered.is_empty() {
            vec!["main".into()]
        } else {
            filtered
        }
    } else {
        namespaces.to_vec()
    };
    ns.sort();
    if ns.windows(2).any(|p| p[0] == p[1]) || ns.iter().any(|n| !available.contains(n)) {
        return Err(bad("Invalid Turso namespaces"));
    }

    let custom_types = load_custom_types(conn).await;

    let mut graph = SchemaGraph {
        source: source.into(),
        namespaces: ns,
        capabilities: Capabilities {
            operations: ["read", "create", "update", "delete"]
                .map(str::to_owned)
                .into(),
            filter_operators: [
                "eq", "ne", "neq", "gt", "gte", "lt", "lte", "like", "ilike", "in", "notin",
                "isnull",
            ]
            .map(str::to_owned)
            .into(),
            relationships: ["foreign_key", "edge"].map(str::to_owned).into(),
            transactions: true,
            native_queries: true,
            sorting: true,
            projection: true,
            expansion: true,
            unset_fields: false,
            keyset_types: ["integer", "string", "enum", "uuid"]
                .map(str::to_owned)
                .into(),
        },
        ..Default::default()
    };

    for schema in &graph.namespaces {
        let sql = format!(
            "SELECT name, type, coalesce(sql, '') AS ddl \
             FROM {}.sqlite_master \
             WHERE type IN ('table', 'view') \
               AND name NOT LIKE 'sqlite!_%' ESCAPE '!' \
               AND name NOT LIKE '!_!_turso!_internal!_%' ESCAPE '!' \
             ORDER BY name",
            ident(schema)
        );
        let (cols, entities) = collect_rows(conn, &sql, Params::None).await?;
        let idx_name = col_idx(&cols, "name")?;
        let idx_type = col_idx(&cols, "type")?;
        let idx_ddl = col_idx(&cols, "ddl")?;

        for entity in entities {
            let name = as_string(&entity[idx_name])?;
            if name.starts_with("sqlite_") || name.starts_with("__turso_internal_") {
                continue;
            }
            let kind = as_string(&entity[idx_type])?;
            let ddl = as_string(&entity[idx_ddl])?;

            let (tcols, trows) = table_columns_pragma(conn, schema, &name).await?;
            let c_name = col_idx(&tcols, "name")?;
            let c_type = col_idx(&tcols, "type")?;
            let c_notnull = col_idx(&tcols, "notnull")?;
            let c_dflt = col_idx(&tcols, "dflt_value")?;
            let c_pk = col_idx(&tcols, "pk")?;
            let c_hidden = tcols.iter().position(|c| c.eq_ignore_ascii_case("hidden"));

            let mut pk_map: BTreeMap<i64, String> = BTreeMap::new();
            for row in &trows {
                let pos = as_i64(&row[c_pk])?;
                if pos > 0 {
                    pk_map.insert(pos, as_string(&row[c_name])?);
                }
            }
            let pk: Vec<String> = pk_map.into_values().collect();

            let mut columns = Vec::new();
            for row in trows {
                let hidden = match c_hidden {
                    Some(idx) => as_i64(&row[idx]).unwrap_or(0),
                    None => 0,
                };
                if hidden == 1 {
                    continue;
                }
                let col_name = as_string(&row[c_name])?;
                let is_pk = pk.contains(&col_name);
                let is_nullable = as_i64(&row[c_notnull])? == 0;
                let native = as_opt_string(&row[c_type]).unwrap_or_default();
                let native = enrich_vector_type(&ddl, &col_name, &native);
                let (sql_type, logical_type) = declared(&native, is_nullable, &custom_types);
                let computed = hidden >= 2;
                let generated = computed
                    || (is_pk
                        && pk.len() == 1
                        && logical_type.kind == "integer"
                        && kind == "table");
                let default_value = as_opt_string(&row[c_dflt]);
                let behavior = FieldBehavior {
                    create_allowed: !computed,
                    update_allowed: !computed && !is_pk,
                    required_on_create: Some(!generated && default_value.is_none() && !is_nullable),
                    immutable: is_pk,
                    default_on: (default_value.is_some() && !computed).then(|| "create".into()),
                    derived_on: computed.then(|| "write".into()),
                    expression: computed.then(|| computed_sql(&ddl, &col_name)).flatten(),
                    ..Default::default()
                };
                columns.push(Column {
                    name: col_name,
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

            let mut resource = Resource {
                name,
                schema: schema.clone(),
                kind,
                is_view,
                columns,
                primary_key_columns: pk,
                supported_operations,
                ..Default::default()
            };
            resource.infer_identity().map_err(|e| bad(e.to_string()))?;
            if !resource.primary_key_columns.is_empty() {
                resource.constraints.push(Constraint {
                    name: constraint_name(&ddl, "PRIMARY KEY").unwrap_or_default(),
                    kind: "primary_key".into(),
                    fields: resource.primary_key_columns.clone(),
                    ..Default::default()
                });
            }

            collect_unique_constraints(conn, schema, &ddl, &mut resource).await?;

            for (cname, expression) in check_constraints(&ddl) {
                resource.constraints.push(Constraint {
                    name: cname,
                    kind: "check".into(),
                    expression: Some(expression),
                    ..Default::default()
                });
            }

            let relationships =
                collect_foreign_keys(conn, schema, source, &ddl, &mut resource).await?;

            resource
                .constraints
                .sort_by(|a, b| (&a.kind, &a.name, &a.fields).cmp(&(&b.kind, &b.name, &b.fields)));
            graph.relationships.extend(relationships);
            graph.resources.push(resource);
        }
    }

    Ok(graph)
}

async fn list_databases(conn: &Connection) -> Result<Vec<String>, EngineError> {
    let (cols, rows) = match collect_rows(conn, "PRAGMA database_list", Params::None).await {
        Ok(res) => res,
        Err(_) => return Ok(vec!["main".into()]),
    };
    if rows.is_empty() {
        return Ok(vec!["main".into()]);
    }
    let idx = cols
        .iter()
        .position(|c| c.eq_ignore_ascii_case("name"))
        .unwrap_or(1);
    let mut names = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(val) = row.get(idx)
            && let Some(name) = as_opt_string(val)
        {
            names.push(name);
        }
    }
    if names.is_empty() {
        names.push("main".into());
    }
    Ok(names)
}

async fn load_custom_types(conn: &Connection) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok((cols, rows)) = collect_rows(conn, "PRAGMA list_types", Params::None).await else {
        return map;
    };
    let Some(t_idx) = cols
        .iter()
        .position(|c| c.eq_ignore_ascii_case("type") || c.eq_ignore_ascii_case("name"))
    else {
        return map;
    };
    let Some(p_idx) = cols
        .iter()
        .position(|c| c.eq_ignore_ascii_case("parent") || c.eq_ignore_ascii_case("base"))
    else {
        return map;
    };
    for row in rows {
        if let (Some(t), Some(p)) = (
            row.get(t_idx).and_then(as_opt_string),
            row.get(p_idx).and_then(as_opt_string),
        ) {
            map.insert(t.to_ascii_uppercase(), p.to_ascii_uppercase());
        }
    }
    map
}

async fn table_columns_pragma(
    conn: &Connection,
    schema: &str,
    table_name: &str,
) -> Result<(Vec<String>, Vec<Vec<TursoValue>>), EngineError> {
    let xinfo = format!(
        "PRAGMA {}.table_xinfo({})",
        ident(schema),
        ident(table_name)
    );
    if let Ok(res) = collect_rows(conn, &xinfo, Params::None).await
        && !res.1.is_empty()
    {
        return Ok(res);
    }
    let info = format!("PRAGMA {}.table_info({})", ident(schema), ident(table_name));
    collect_rows(conn, &info, Params::None).await
}

async fn collect_unique_constraints(
    conn: &Connection,
    schema: &str,
    ddl: &str,
    resource: &mut Resource,
) -> Result<(), EngineError> {
    let sql = format!(
        "PRAGMA {}.index_list({})",
        ident(schema),
        ident(&resource.name)
    );
    let Ok((cols, rows)) = collect_rows(conn, &sql, Params::None).await else {
        return Ok(());
    };
    let Ok(i_name) = col_idx(&cols, "name") else {
        return Ok(());
    };
    let Ok(i_unique) = col_idx(&cols, "unique") else {
        return Ok(());
    };
    let i_origin = cols.iter().position(|c| c.eq_ignore_ascii_case("origin"));
    let i_partial = cols.iter().position(|c| c.eq_ignore_ascii_case("partial"));

    let mut indexes: Vec<(String, String, bool)> = Vec::new();
    for row in rows {
        if as_i64(&row[i_unique]).unwrap_or(0) == 0 {
            continue;
        }
        let origin = i_origin
            .and_then(|idx| as_opt_string(&row[idx]))
            .unwrap_or_default();
        if origin == "pk" {
            continue;
        }
        let partial = i_partial
            .and_then(|idx| as_i64(&row[idx]).ok())
            .is_some_and(|v| v != 0);
        let idx_name = as_string(&row[i_name])?;
        indexes.push((idx_name, origin, partial));
    }
    indexes.sort_by(|a, b| a.0.cmp(&b.0));

    for (idx_name, origin, partial) in indexes {
        let info_sql = format!("PRAGMA {}.index_info({})", ident(schema), ident(&idx_name));
        let Ok((icols, irows)) = collect_rows(conn, &info_sql, Params::None).await else {
            continue;
        };
        let Ok(c_seqno) = col_idx(&icols, "seqno") else {
            continue;
        };
        let Ok(c_name) = col_idx(&icols, "name") else {
            continue;
        };
        let mut ordered: Vec<(i64, Option<String>)> = Vec::with_capacity(irows.len());
        for irow in irows {
            let seqno = as_i64(&irow[c_seqno]).unwrap_or(0);
            let cname = as_opt_string(&irow[c_name]);
            ordered.push((seqno, cname));
        }
        ordered.sort_by_key(|(s, _)| *s);
        let Some(fields) = ordered
            .into_iter()
            .map(|(_, n)| n)
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };

        let expression = if partial {
            let ddl_sql = format!(
                "SELECT sql FROM {}.sqlite_master WHERE name = ?1",
                ident(schema)
            );
            let (_, ddl_rows) = collect_rows(
                conn,
                &ddl_sql,
                Params::Positional(vec![TursoValue::Text(idx_name.clone())]),
            )
            .await?;
            ddl_rows
                .first()
                .and_then(|r| r.first())
                .and_then(as_opt_string)
                .and_then(|idx_ddl| {
                    regex::Regex::new(r"(?i)\bwhere\b")
                        .ok()?
                        .find(&idx_ddl)
                        .map(|m| idx_ddl[m.end()..].trim().into())
                })
        } else {
            None
        };

        let cname = if origin == "u" {
            let Some(reflected) = reflected_unique(ddl, &fields) else {
                continue;
            };
            reflected
        } else {
            idx_name
        };

        resource.constraints.push(Constraint {
            name: cname,
            kind: if partial { "unique_partial" } else { "unique" }.into(),
            fields,
            expression,
            native: (origin != "u").then(|| "index".into()),
        });
    }

    Ok(())
}

struct FkRow {
    seq: i64,
    table: String,
    from: String,
    to: Option<String>,
    on_update: Option<String>,
    on_delete: Option<String>,
}

async fn collect_foreign_keys(
    conn: &Connection,
    schema: &str,
    source: &str,
    ddl: &str,
    resource: &mut Resource,
) -> Result<Vec<Relationship>, EngineError> {
    let sql = format!(
        "PRAGMA {}.foreign_key_list({})",
        ident(schema),
        ident(&resource.name)
    );
    let Ok((cols, rows)) = collect_rows(conn, &sql, Params::None).await else {
        return Ok(Vec::new());
    };
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let c_id = col_idx(&cols, "id")?;
    let c_seq = col_idx(&cols, "seq")?;
    let c_table = col_idx(&cols, "table")?;
    let c_from = col_idx(&cols, "from")?;
    let c_to = col_idx(&cols, "to")?;
    let c_on_update = cols
        .iter()
        .position(|c| c.eq_ignore_ascii_case("on_update"));
    let c_on_delete = cols
        .iter()
        .position(|c| c.eq_ignore_ascii_case("on_delete"));

    let mut groups: BTreeMap<i64, Vec<FkRow>> = BTreeMap::new();
    for row in rows {
        let id = as_i64(&row[c_id])?;
        groups.entry(id).or_default().push(FkRow {
            seq: as_i64(&row[c_seq])?,
            table: as_string(&row[c_table])?,
            from: as_string(&row[c_from])?,
            to: as_opt_string(&row[c_to]),
            on_update: c_on_update
                .and_then(|i| as_opt_string(&row[i]))
                .filter(|s| !s.eq_ignore_ascii_case("NO ACTION")),
            on_delete: c_on_delete
                .and_then(|i| as_opt_string(&row[i]))
                .filter(|s| !s.eq_ignore_ascii_case("NO ACTION")),
        });
    }

    let mut relationships = Vec::new();
    for group in groups.values_mut() {
        group.sort_by_key(|f| f.seq);
        let target_table = group[0].table.clone();
        let fields: Vec<String> = group.iter().map(|f| f.from.clone()).collect();
        let constraint = fk_constraint_name(ddl, &fields).unwrap_or_default();
        let mut targets: Vec<Option<String>> = group.iter().map(|f| f.to.clone()).collect();

        if targets.iter().any(Option::is_none) {
            let keys = target_primary_keys(conn, schema, &target_table).await?;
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

        let source_id = resource.resource_id(source);
        let target_id = ResourceId {
            name: target_table.clone(),
            kind: "table".into(),
            ..source_id.clone()
        };
        let relname = if constraint.is_empty() {
            format!("fk_{}", fields.join("_"))
        } else {
            constraint.clone()
        };
        let seed = format!(
            "{}{}{}{}",
            source_id.key(),
            relname,
            tuple_repr(&fields),
            target_id.key()
        );
        let digest = format!("{:x}", Sha256::digest(seed));
        let single = resource.constraints.iter().any(|c| {
            matches!(c.kind.as_str(), "primary_key" | "unique")
                && !c.fields.is_empty()
                && c.fields.iter().all(|n| fields.contains(n))
        });

        for (from, to) in fields.iter().zip(&targets) {
            if let Some(col) = resource.columns.iter_mut().find(|c| c.name == *from) {
                col.foreign_key.get_or_insert(ColumnReference {
                    schema: schema.to_owned(),
                    table: target_table.clone(),
                    column: to.clone(),
                });
            }
        }
        resource.constraints.push(Constraint {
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
                source: source_id,
                target: target_id,
                source_fields: fields,
                target_fields: targets,
                kind: "foreign_key".into(),
                cardinality: if single { "one_to_one" } else { "many_to_one" }.into(),
                enforced_by: "database".into(),
                provenance: "catalog".into(),
                on_update: group[0].on_update.clone(),
                on_delete: group[0].on_delete.clone(),
                ..Default::default()
            },
        ));
    }

    relationships.sort_by(|(an, a), (bn, b)| (an, &a.source_fields).cmp(&(bn, &b.source_fields)));
    Ok(relationships.into_iter().map(|(_, r)| r).collect())
}

async fn target_primary_keys(
    conn: &Connection,
    schema: &str,
    table_name: &str,
) -> Result<Vec<String>, EngineError> {
    let (cols, rows) = table_columns_pragma(conn, schema, table_name).await?;
    let c_name = col_idx(&cols, "name")?;
    let c_pk = col_idx(&cols, "pk")?;
    let mut pk_map: BTreeMap<i64, String> = BTreeMap::new();
    for row in rows {
        let pos = as_i64(&row[c_pk])?;
        if pos > 0 {
            pk_map.insert(pos, as_string(&row[c_name])?);
        }
    }
    Ok(pk_map.into_values().collect())
}

fn enrich_vector_type(ddl: &str, col_name: &str, native: &str) -> String {
    let upper = native.trim().to_ascii_uppercase();
    if upper.ends_with("_BLOB") && !upper.contains('(') {
        let pattern = format!(
            r#"(?i)[,(]\s*["`\[]?{}["`\]]?\s+{}\s*\(\s*(\d+)\s*\)"#,
            regex::escape(col_name),
            regex::escape(&upper),
        );
        if let Ok(re) = regex::Regex::new(&pattern)
            && let Some(caps) = re.captures(ddl)
            && let Some(dim) = caps.get(1)
        {
            return format!("{upper}({})", dim.as_str());
        }
    }
    native.to_owned()
}

pub(super) fn declared(
    native: &str,
    nullable: bool,
    custom_types: &HashMap<String, String>,
) -> (String, LogicalType) {
    let upper = native.trim().to_ascii_uppercase();
    let base_name = upper.split('(').next().unwrap_or("").trim();
    let args = upper
        .split_once('(')
        .and_then(|(_, rest)| rest.strip_suffix(')'))
        .map(|rest| rest.split(',').map(str::trim).collect::<Vec<_>>())
        .unwrap_or_default();

    // Handle Turso vector types (F32_BLOB(N), F64_BLOB(N), F16_BLOB(N), F8_BLOB(N), F1BIT_BLOB(N)).
    if base_name.ends_with("_BLOB") {
        let sql = if args.is_empty() {
            base_name.to_owned()
        } else {
            format!("{base_name}({})", args.join(", "))
        };
        let mut ty = LogicalType::new("binary", nullable);
        ty.native = Some(sql.clone());
        return (sql, ty);
    }

    // Handle Turso array syntax (e.g., TEXT[], INTEGER[]).
    if let Some(elem_sql) = upper.strip_suffix("[]") {
        let (_, elem_ty) = declared(elem_sql, true, custom_types);
        let mut ty = LogicalType::new("array", nullable);
        ty.element = Some(Box::new(elem_ty));
        ty.native = Some(upper.clone());
        return (upper, ty);
    }

    // Check registered custom types (CREATE TYPE foo BASE integer ...).
    if let Some(parent) = custom_types.get(base_name) {
        let (_, mut ty) = declared(parent, nullable, &HashMap::new());
        ty.native = Some(upper.clone());
        return (upper, ty);
    }

    let (sql, kind) = match base_name {
        "INTEGER" | "SMALLINT" | "BIGINT" | "TINYINT" | "MEDIUMINT" => (base_name, "integer"),
        "INT" => ("INTEGER", "integer"),
        "TEXT" | "CLOB" | "VARCHAR" | "CHAR" | "NCHAR" | "NVARCHAR" | "INET" => {
            (base_name, "string")
        }
        "REAL" | "FLOAT" | "DOUBLE" | "DOUBLE PRECISION" => (base_name, "number"),
        "JSON" => ("JSON", "json"),
        "JSONB" => ("JSONB", "binary"),
        "UUID" => ("UUID", "uuid"),
        "DATE" => ("DATE", "date"),
        "TIME" => ("TIME", "time"),
        "DATETIME" | "TIMESTAMP" => (base_name, "datetime"),
        "BOOLEAN" | "BOOL" => ("BOOLEAN", "boolean"),
        "BLOB" | "BYTEA" => (base_name, "binary"),
        "DECIMAL" | "NUMERIC" => (base_name, "decimal"),
        "ANY" => ("ANY", "unknown"),
        "" => ("NULL", "unknown"),
        _ if base_name.contains("INT") => ("INTEGER", "integer"),
        _ if ["CHAR", "CLOB", "TEXT"]
            .iter()
            .any(|s| base_name.contains(s)) =>
        {
            ("TEXT", "string")
        }
        _ if ["REAL", "FLOA", "DOUB"]
            .iter()
            .any(|s| base_name.contains(s)) =>
        {
            ("REAL", "number")
        }
        _ if base_name.contains("BLOB") => ("BLOB", "binary"),
        _ => (base_name, "unknown"),
    };

    let sql = if args.is_empty() || !matches!(kind, "number" | "decimal" | "string") {
        sql.to_owned()
    } else {
        format!("{sql}({})", args.join(", "))
    };
    let mut ty = LogicalType::new(kind, nullable);
    ty.native = Some(sql.clone());
    // Like SQLite, every integer is stored in 64 bits, whatever the declared name.
    if kind == "integer" {
        ty.bits = Some(64);
    }
    if kind == "string" {
        ty.max_length = args.first().and_then(|s| s.parse().ok());
    }
    if kind == "decimal" {
        ty.precision = args.first().and_then(|s| s.parse().ok());
        ty.scale = args.get(1).and_then(|s| s.parse().ok());
    }
    (sql, ty)
}

fn col_idx(cols: &[String], target: &str) -> Result<usize, EngineError> {
    cols.iter()
        .position(|c| c.eq_ignore_ascii_case(target))
        .ok_or_else(|| {
            map_error(turso::Error::ConversionFailure(format!(
                "Missing column '{target}' in pragma result"
            )))
        })
}

fn as_string(val: &TursoValue) -> Result<String, EngineError> {
    match val {
        TursoValue::Text(s) => Ok(s.clone()),
        TursoValue::Integer(i) => Ok(i.to_string()),
        TursoValue::Real(f) => Ok(f.to_string()),
        TursoValue::Null => Ok(String::new()),
        TursoValue::Blob(_) => Err(map_error(turso::Error::ConversionFailure(
            "Expected text column, got blob".into(),
        ))),
    }
}

fn as_opt_string(val: &TursoValue) -> Option<String> {
    match val {
        TursoValue::Null => None,
        TursoValue::Text(s) => Some(s.clone()),
        TursoValue::Integer(i) => Some(i.to_string()),
        TursoValue::Real(f) => Some(f.to_string()),
        TursoValue::Blob(_) => None,
    }
}

fn as_i64(val: &TursoValue) -> Result<i64, EngineError> {
    match val {
        TursoValue::Integer(i) => Ok(*i),
        TursoValue::Text(s) => s.parse::<i64>().map_err(|_| {
            map_error(turso::Error::ConversionFailure(format!(
                "Expected integer, got '{s}'"
            )))
        }),
        TursoValue::Null => Ok(0),
        other => Err(map_error(turso::Error::ConversionFailure(format!(
            "Expected integer, got {other:?}"
        )))),
    }
}

fn tuple_repr(fields: &[String]) -> String {
    let parts = fields
        .iter()
        .map(|s| {
            let quote = if s.contains('\'') && !s.contains('"') {
                '"'
            } else {
                '\''
            };
            let mut out = String::from(quote);
            for c in s.chars() {
                match c {
                    '\\' => out.push_str("\\\\"),
                    '\t' => out.push_str("\\t"),
                    '\r' => out.push_str("\\r"),
                    '\n' => out.push_str("\\n"),
                    c if c == quote => {
                        out.push('\\');
                        out.push(c);
                    }
                    c if c.is_control() => {
                        use std::fmt::Write;
                        let _ = write!(out, "\\x{:02x}", c as u32);
                    }
                    c => out.push(c),
                }
            }
            out.push(quote);
            out
        })
        .collect::<Vec<_>>();
    format!(
        "({}{})",
        parts.join(", "),
        if parts.len() == 1 { "," } else { "" }
    )
}

fn captured_name(c: &regex::Captures<'_>) -> Option<String> {
    (1..=4).find_map(|n| c.get(n).map(|m| m.as_str().to_owned()))
}

const CONSTRAINT: &str = r#"\bCONSTRAINT\s+(?:"([^"]+)"|`([^`]+)`|\[([^\]]+)\]|([^\s(]+))\s+"#;

fn constraint_name(ddl: &str, kind: &str) -> Option<String> {
    let re =
        regex::Regex::new(&format!(r"(?i){CONSTRAINT}{}\b", kind.replace(' ', r"\s+"))).ok()?;
    captured_name(&re.captures(ddl)?)
}

fn reflected_unique(ddl: &str, fields: &[String]) -> Option<String> {
    let table = regex::Regex::new(&format!(r"(?i)(?:{CONSTRAINT})?\bUNIQUE\s*\(([^)]*)\)")).ok()?;
    for candidate in table.captures_iter(ddl) {
        if candidate[5]
            .split(',')
            .map(|s| s.trim().trim_matches(['"', '`', '[', ']']))
            .eq(fields.iter().map(String::as_str))
        {
            return Some(captured_name(&candidate).unwrap_or_default());
        }
    }
    let [field] = fields else {
        return None;
    };
    let field = regex::escape(field);
    let pattern = format!(r#"(?i)[,(][\t ]*"?{field}"?[\t ]+\w+(?:[\t ]+\w+)*?[\t ]+UNIQUE\b"#);
    regex::Regex::new(&pattern)
        .ok()?
        .is_match(ddl)
        .then(String::new)
}

fn fk_constraint_name(ddl: &str, fields: &[String]) -> Option<String> {
    let re = regex::Regex::new(&format!(r"(?i){CONSTRAINT}FOREIGN\s+KEY\s*\(([^)]*)\)")).ok()?;
    let c = re.captures_iter(ddl).find(|c| {
        c[5].split(',')
            .map(|s| s.trim().trim_matches(['"', '`', '[', ']']))
            .eq(fields.iter().map(String::as_str))
    })?;
    captured_name(&c)
}

fn computed_sql(ddl: &str, name: &str) -> Option<String> {
    let re = regex::Regex::new(&format!(
        r#"(?i)[,(]\s*"?{}"?\s+[^,]*?\bAS\s*\("#,
        regex::escape(name)
    ))
    .ok()?;
    expression(&ddl[re.find(ddl)?.end()..])
}

fn check_constraints(ddl: &str) -> Vec<(String, String)> {
    let Ok(re) = regex::Regex::new(&format!(r"(?i)(?:{CONSTRAINT})?\bCHECK\s*\(")) else {
        return Vec::new();
    };
    re.captures_iter(ddl)
        .filter_map(|c| {
            Some((
                captured_name(&c).unwrap_or_default(),
                expression(&ddl[c.get(0)?.end()..])?,
            ))
        })
        .collect()
}

fn expression(body: &str) -> Option<String> {
    let mut depth = 1;
    let mut quote = None;
    for (i, c) in body.char_indices() {
        if quote.is_some() {
            if quote == Some(c) {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' | '`' => quote = Some(c),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(body[..i].trim().into());
                }
            }
            _ => (),
        }
    }
    None
}
