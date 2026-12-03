//! Native PostgreSQL discovery, read as one repeatable catalog snapshot.
use crate::sqlx_err;
use axion_db::{
    contract::{
        Capabilities, Column, ColumnReference, Constraint, EnumInfo, FieldBehavior, LogicalType,
        Relationship, Resource, ResourceId, Routine, RoutineParameter, SchemaGraph, Trigger,
    },
    engine::EngineError,
};
use sha2::{Digest, Sha256};
use sqlx::{FromRow, PgPool};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub(crate) fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}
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
    values.iter().map(|&value| value.to_owned()).collect()
}
pub(crate) fn relational_capabilities(postgres: bool) -> Capabilities {
    let mut operations = names(&["read", "create", "update", "delete"]);
    if postgres {
        operations.push("invoke".into());
    }
    Capabilities {
        operations,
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
        keyset_types: names(&[
            "integer", "string", "enum", "uuid", "decimal", "date", "datetime", "time", "boolean",
        ]),
    }
}

#[derive(FromRow)]
struct TypeRow {
    oid: i64,
    schema: String,
    name: String,
    kind: String,
    category: String,
    base: i64,
    element: i64,
    relation: i64,
    native: String,
    visible: bool,
    not_null: bool,
    default_expr: Option<String>,
}
impl TypeRow {
    fn array(&self) -> bool {
        self.category == "A" && self.element != 0
    }
}
#[derive(Default)]
struct Types {
    rows: HashMap<i64, TypeRow>,
    enum_values: HashMap<i64, Vec<String>>,
    fields: HashMap<i64, Vec<(String, i64)>>,
}

const TYPE_SQL: &str = r#"
    SELECT t.oid::bigint, n.nspname::text AS schema, t.typname::text AS name,
        t.typtype::text AS kind, t.typcategory::text AS category, t.typbasetype::bigint AS base,
        t.typelem::bigint AS element, t.typrelid::bigint AS relation,
        pg_catalog.format_type(t.oid,NULL) AS native, pg_catalog.pg_type_is_visible(t.oid) AS visible,
        t.typnotnull AS not_null, t.typdefault AS default_expr
    FROM pg_catalog.pg_type t JOIN pg_catalog.pg_namespace n ON n.oid=t.typnamespace
"#;

fn modifiers(native: &str) -> Vec<i32> {
    native
        .split_once('(')
        .and_then(|(_, tail)| tail.split_once(')'))
        .map(|(values, _)| {
            values
                .split(',')
                .filter_map(|n| n.trim().parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Bits of a PostgreSQL integer type, by its name.
fn integer_bits(name: &str) -> Option<u8> {
    match name.to_ascii_lowercase().as_str() {
        "int2" | "smallint" | "smallserial" => Some(16),
        "int4" | "integer" | "int" | "serial" => Some(32),
        "int8" | "bigint" | "bigserial" => Some(64),
        _ => None,
    }
}

fn scalar_kind(native: &str) -> &'static str {
    let native = native.to_ascii_lowercase();
    match native.as_str() {
        "smallint" | "integer" | "bigint" | "int2" | "int4" | "int8" | "int" | "serial"
        | "bigserial" => "integer",
        "real" | "double precision" | "float4" | "float8" => "number",
        "text" => "string",
        "boolean" | "bool" => "boolean",
        "date" => "date",
        "interval" => "duration",
        "uuid" => "uuid",
        "json" | "jsonb" => "json",
        "bytea" => "binary",
        s if s.starts_with("numeric") || s.starts_with("decimal") => "decimal",
        s if s.starts_with("character") || s.starts_with("char") || s.starts_with("varchar") => {
            "string"
        }
        s if s.starts_with("timestamp") => "datetime",
        s if s.starts_with("time") => "time",
        _ => "unknown",
    }
}

fn reflected_native(row: &TypeRow, formatted: &str) -> String {
    // This mirrors reflected DDL spelling for graph compatibility. It is display metadata,
    // and is never reused as a free-form cast fragment by the executor.
    let args = modifiers(formatted);
    let len = args.first();
    let with_len = |name: &str| len.map_or_else(|| name.to_owned(), |n| format!("{name}({n})"));
    match row.name.as_str() {
        "varchar" => with_len("VARCHAR"),
        "name" => "VARCHAR".into(),
        "bpchar" => with_len("CHAR"),
        "numeric" if args.len() == 2 => format!("NUMERIC({}, {})", args[0], args[1]),
        "numeric" => "NUMERIC".into(),
        "timestamp" => format!("{} WITHOUT TIME ZONE", with_len("TIMESTAMP")),
        "timestamptz" => format!("{} WITH TIME ZONE", with_len("TIMESTAMP")),
        "time" => format!("{} WITHOUT TIME ZONE", with_len("TIME")),
        "timetz" => format!("{} WITH TIME ZONE", with_len("TIME")),
        "interval" => {
            let suffix = formatted.strip_prefix("interval").unwrap_or_default();
            match suffix.split_once('(') {
                Some((head, tail)) => format!("INTERVAL{} ({tail}", head.trim_end()),
                None => format!("INTERVAL{suffix}"),
            }
        }
        "bit" => format!("BIT({})", len.copied().unwrap_or(1)),
        "varbit" => with_len("BIT VARYING"),
        "citext" => "CITEXT".into(),
        _ if row.schema != "pg_catalog" => formatted.to_owned(),
        _ => formatted.to_ascii_uppercase(),
    }
}

impl Types {
    fn get(&self, oid: i64) -> Result<&TypeRow, EngineError> {
        self.rows
            .get(&oid)
            .ok_or_else(|| invalid(format!("Unknown PostgreSQL type OID {oid}")))
    }
    fn cast(&self, oid: i64) -> Result<String, EngineError> {
        let t = self.get(oid)?;
        if t.array() {
            Ok(format!("{}[]", self.cast(t.element)?))
        } else if t.schema == "pg_catalog" {
            Ok(t.native.clone())
        } else {
            Ok(qualified(&t.schema, &t.name))
        }
    }
    fn column(&self, oid: i64, display: &str, nullable: bool) -> Result<LogicalType, EngineError> {
        let t = self.get(oid)?;
        if t.kind == "e" {
            return Ok(LogicalType {
                kind: "enum".into(),
                nullable,
                values: self.enum_values.get(&oid).cloned().unwrap_or_default(),
                native: Some(display.into()),
                native_namespace: (!t.visible).then(|| t.schema.clone()),
                ..Default::default()
            });
        }
        if t.kind == "d" && t.base != 0 {
            // Domain typemods are enforced by PostgreSQL; the graph reflects the base
            // logical kind without publishing the domain's size constraints.
            let mut base = self.column(t.base, &self.get(t.base)?.native, nullable)?;
            base.native = Some(display.into());
            base.native_namespace = (!t.visible).then(|| t.schema.clone());
            return Ok(base);
        }
        if t.array() {
            let display = display
                .strip_suffix("[]")
                .unwrap_or(&self.get(t.element)?.native);
            let inner = self.column(t.element, display, true)?;
            let native = Some(format!("{}[]", inner.native.as_deref().unwrap_or(display)));
            return Ok(LogicalType {
                kind: "array".into(),
                nullable,
                element: Some(Box::new(inner)),
                native,
                ..Default::default()
            });
        }
        let native = reflected_native(t, display);
        let args = modifiers(display);
        Ok(LogicalType {
            kind: if t.name == "citext" {
                "string"
            } else {
                scalar_kind(&native)
            }
            .into(),
            nullable,
            max_length: if matches!(t.name.as_str(), "varchar" | "bpchar") {
                args.first().and_then(|&n| u64::try_from(n).ok())
            } else {
                None
            },
            precision: if t.name == "numeric" {
                args.first().copied()
            } else {
                None
            },
            scale: if t.name == "numeric" {
                args.get(1).copied()
            } else {
                None
            },
            bits: integer_bits(&t.name),
            native: Some(native),
            ..Default::default()
        })
    }
    fn routine(&self, oid: i64, seen: &mut Vec<i64>) -> Result<LogicalType, EngineError> {
        let t = self.get(oid)?;
        if seen.contains(&oid) {
            return Ok(LogicalType {
                native: Some(t.native.clone()),
                native_namespace: Some(t.schema.clone()),
                ..Default::default()
            });
        }
        seen.push(oid);
        let result = if t.kind == "e" {
            LogicalType {
                kind: "enum".into(),
                values: self.enum_values.get(&oid).cloned().unwrap_or_default(),
                native: Some(self.cast(oid)?),
                native_namespace: Some(t.schema.clone()),
                ..Default::default()
            }
        } else if t.kind == "d" && t.base != 0 {
            let mut result = self.routine(t.base, seen)?;
            result.native = Some(self.cast(oid)?);
            result.native_namespace = Some(t.schema.clone());
            result
        } else if t.array() {
            LogicalType {
                kind: "array".into(),
                element: Some(Box::new(self.routine(t.element, seen)?)),
                native: Some(t.native.clone()),
                ..Default::default()
            }
        } else if t.relation != 0 {
            let fields = self
                .fields
                .get(&t.relation)
                .into_iter()
                .flatten()
                .map(|(name, oid)| Ok((name.clone(), self.routine(*oid, seen)?)))
                .collect::<Result<Vec<_>, EngineError>>()?;
            LogicalType {
                kind: "object".into(),
                fields,
                native: Some(self.cast(oid)?),
                ..Default::default()
            }
        } else {
            LogicalType {
                kind: scalar_kind(&t.native).into(),
                bits: integer_bits(&t.native),
                native: Some(t.native.clone()),
                ..Default::default()
            }
        };
        seen.pop();
        Ok(result)
    }
}

#[derive(FromRow)]
struct TableRow {
    oid: i64,
    schema: String,
    name: String,
    kind: String,
    comment: Option<String>,
}
#[derive(FromRow)]
struct AttributeRow {
    relation: i64,
    name: String,
    type_oid: i64,
    type_format: String,
    dimensions: i32,
    not_null: bool,
    identity: String,
    generation: String,
    default_expr: Option<String>,
    comment: Option<String>,
}
#[derive(FromRow)]
struct ConstraintRow {
    relation: i64,
    name: String,
    kind: String,
    fields: Vec<String>,
    target_schema: Option<String>,
    target_table: Option<String>,
    target_fields: Vec<String>,
    on_update: String,
    on_delete: String,
    expression: Option<String>,
}
#[derive(FromRow)]
struct IndexRow {
    relation: i64,
    name: String,
    fields: Vec<String>,
    predicate: Option<String>,
    plain: bool,
}
#[derive(FromRow)]
struct RoutineRow {
    oid: i64,
    schema: String,
    name: String,
    kind: String,
    returns_set: bool,
    return_oid: i64,
    strict: bool,
    volatility: String,
    input_oids: Vec<i64>,
    arg_oids: Vec<i64>,
    arg_modes: Option<Vec<String>>,
    arg_names: Option<Vec<String>>,
    defaults: i32,
    identity_arguments: String,
    native_defaults: Option<String>,
    description: Option<String>,
    extension: Option<String>,
}
#[derive(FromRow)]
struct TriggerRow {
    schema: String,
    resource: String,
    name: String,
    routine_id: i64,
    native: String,
    enabled: String,
}

const TABLE_SQL: &str = r#"
    SELECT c.oid::bigint,n.nspname::text AS schema,c.relname::text AS name,c.relkind::text AS kind,
        pg_catalog.obj_description(c.oid,'pg_class') AS comment
    FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
    WHERE n.nspname=ANY($1::text[]) AND c.relkind IN ('r','p','v','m')
    ORDER BY n.nspname COLLATE "C",c.relname COLLATE "C"
"#;

const ATTRIBUTE_SQL: &str = r#"
    SELECT a.attrelid::bigint AS relation,a.attname::text AS name,a.atttypid::bigint AS type_oid,
        pg_catalog.format_type(a.atttypid,a.atttypmod) AS type_format,a.attndims::int AS dimensions,
        a.attnotnull AS not_null,a.attidentity::text AS identity,a.attgenerated::text AS generation,
        pg_catalog.pg_get_expr(d.adbin,d.adrelid) AS default_expr,
        pg_catalog.col_description(a.attrelid,a.attnum) AS comment
    FROM pg_catalog.pg_attribute a LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid=a.attrelid AND d.adnum=a.attnum
    WHERE a.attrelid::bigint=ANY($1::bigint[]) AND a.attnum>0 AND NOT a.attisdropped
    ORDER BY a.attrelid,a.attnum
"#;

const CONSTRAINT_SQL: &str = r#"
    SELECT c.conrelid::bigint AS relation,c.conname::text AS name,c.contype::text AS kind,
        ARRAY(SELECT a.attname::text FROM unnest(c.conkey) WITH ORDINALITY AS k(attnum,pos)
            JOIN pg_catalog.pg_attribute a ON a.attrelid=c.conrelid AND a.attnum=k.attnum ORDER BY k.pos) AS fields,
        ns.nspname::text AS target_schema,t.relname::text AS target_table,
        ARRAY(SELECT a.attname::text FROM unnest(c.confkey) WITH ORDINALITY AS k(attnum,pos)
            JOIN pg_catalog.pg_attribute a ON a.attrelid=c.confrelid AND a.attnum=k.attnum ORDER BY k.pos) AS target_fields,
        c.confupdtype::text AS on_update,c.confdeltype::text AS on_delete,
        CASE WHEN c.contype='c' THEN pg_catalog.pg_get_expr(c.conbin,c.conrelid) END AS expression
    FROM pg_catalog.pg_constraint c LEFT JOIN pg_catalog.pg_class t ON t.oid=c.confrelid
    LEFT JOIN pg_catalog.pg_namespace ns ON ns.oid=t.relnamespace
    WHERE c.conrelid::bigint=ANY($1::bigint[]) AND c.contype IN ('p','u','f','c')
    ORDER BY c.conrelid,c.conname COLLATE "C",c.oid
"#;

const INDEX_SQL: &str = r#"
    SELECT x.indrelid::bigint AS relation,i.relname::text AS name,
        ARRAY(SELECT a.attname::text FROM unnest(x.indkey) WITH ORDINALITY AS k(attnum,pos)
            JOIN pg_catalog.pg_attribute a ON a.attrelid=x.indrelid AND a.attnum=k.attnum
            WHERE k.pos<=x.indnkeyatts ORDER BY k.pos) AS fields,
        pg_catalog.pg_get_expr(x.indpred,x.indrelid) AS predicate,x.indexprs IS NULL AS plain
    FROM pg_catalog.pg_index x JOIN pg_catalog.pg_class i ON i.oid=x.indexrelid
    WHERE x.indrelid::bigint=ANY($1::bigint[]) AND x.indisunique AND x.indisvalid
        AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_constraint c
            WHERE c.conindid=x.indexrelid AND c.conrelid=x.indrelid AND c.contype IN ('p','u'))
    ORDER BY x.indrelid,i.relname COLLATE "C"
"#;

const ROUTINE_SQL: &str = r#"
    SELECT p.oid::bigint,n.nspname::text AS schema,p.proname::text AS name,p.prokind::text AS kind,
        p.proretset AS returns_set,p.prorettype::bigint AS return_oid,p.proisstrict AS strict,
        p.provolatile::text AS volatility,ARRAY(SELECT oid::bigint FROM unnest(p.proargtypes::oid[]) oid) AS input_oids,
        ARRAY(SELECT oid::bigint FROM unnest(COALESCE(p.proallargtypes,p.proargtypes::oid[])) oid) AS arg_oids,
        p.proargmodes::text[] AS arg_modes,p.proargnames AS arg_names,p.pronargdefaults::int AS defaults,
        pg_catalog.pg_get_function_identity_arguments(p.oid) AS identity_arguments,
        pg_catalog.pg_get_expr(p.proargdefaults,0) AS native_defaults,pg_catalog.obj_description(p.oid,'pg_proc') AS description,
        -- An extension's own functions (pgcrypto's armor, crypt, ...); the server hides them by default.
        (SELECT e.extname::text FROM pg_catalog.pg_depend d JOIN pg_catalog.pg_extension e ON e.oid=d.refobjid
            WHERE d.classid='pg_catalog.pg_proc'::regclass AND d.objid=p.oid AND d.deptype='e' LIMIT 1) AS extension
    FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid=p.pronamespace
    WHERE n.nspname=ANY($1::text[])
    ORDER BY n.nspname COLLATE "C",p.proname COLLATE "C",p.oid
"#;

const TRIGGER_SQL: &str = r#"
    SELECT n.nspname::text AS schema,c.relname::text AS resource,t.tgname::text AS name,
        t.tgfoid::bigint AS routine_id,pg_catalog.pg_get_triggerdef(t.oid) AS native,t.tgenabled::text AS enabled
    FROM pg_catalog.pg_trigger t JOIN pg_catalog.pg_class c ON c.oid=t.tgrelid
    JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
    WHERE NOT t.tgisinternal AND n.nspname=ANY($1::text[])
    ORDER BY n.nspname COLLATE "C",c.relname COLLATE "C",t.tgname COLLATE "C"
"#;

/// Resolve the real PostgreSQL arg types by OID and quote each identifier component.
/// Function metadata is never interpolated into executable SQL type syntax.
pub(crate) async fn routine_arg_casts(
    conn: &mut sqlx::PgConnection,
    oid: u64,
    schema: &str,
    name: &str,
) -> Result<Vec<String>, EngineError> {
    let oid = i64::try_from(oid).map_err(|_| invalid("Invalid PostgreSQL routine OID"))?;
    let args:Vec<(String,String)>=sqlx::query_as(r#"
        SELECT tn.nspname::text,t.typname::text
        FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid=p.pronamespace
        CROSS JOIN LATERAL unnest(COALESCE(p.proallargtypes,p.proargtypes::oid[])) WITH ORDINALITY AS a(type_oid,pos)
        JOIN pg_catalog.pg_type t ON t.oid=a.type_oid
        JOIN pg_catalog.pg_namespace tn ON tn.oid=t.typnamespace
        WHERE p.oid::bigint=$1 AND n.nspname=$2 AND p.proname=$3
        ORDER BY a.pos
    "#).bind(oid).bind(schema).bind(name).fetch_all(conn).await.map_err(sqlx_err)?;
    Ok(args
        .into_iter()
        .map(|(schema, name)| qualified(&schema, &name))
        .collect())
}

fn make_routine(
    row: RoutineRow,
    types: &Types,
    diagnostics: &mut Vec<String>,
) -> Result<Routine, EngineError> {
    fn input_supported(t: &LogicalType) -> bool {
        match t.kind.as_str() {
            "object" => false,
            "array" => t.element.as_deref().is_some_and(input_supported),
            _ => true,
        }
    }
    let arg_mode = |i: usize| {
        row.arg_modes
            .as_ref()
            .and_then(|m| m.get(i))
            .map(String::as_str)
            .unwrap_or("i")
    };
    let default_indices: BTreeSet<usize> = (0..row.arg_oids.len())
        .filter(|&i| matches!(arg_mode(i), "i" | "b" | "v"))
        .rev()
        .take(row.defaults as usize)
        .collect();
    let parameters = row
        .arg_oids
        .iter()
        .enumerate()
        .map(|(i, &oid)| {
            let native_name = row
                .arg_names
                .as_ref()
                .and_then(|names| names.get(i))
                .cloned();
            Ok(RoutineParameter {
                name: native_name
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("arg_{}", i + 1)),
                r#type: types.cast(oid)?,
                mode: match arg_mode(i) {
                    "i" => "IN",
                    "o" => "OUT",
                    "b" => "INOUT",
                    "v" => "VARIADIC",
                    "t" => "TABLE",
                    m => {
                        return Err(invalid(format!(
                            "Unknown PostgreSQL routine argument mode {m}"
                        )));
                    }
                }
                .into(),
                has_default: default_indices.contains(&i),
                default_value: None,
                logical_type: types.routine(oid, &mut Vec::new())?,
                native_name,
            })
        })
        .collect::<Result<Vec<_>, EngineError>>()?;
    let mut result = types.routine(row.return_oid, &mut Vec::new())?;
    let return_type = types.get(row.return_oid)?;
    let object_type = match (row.kind.as_str(), return_type.name.as_str()) {
        ("p", _) => "procedure",
        (_, "trigger" | "event_trigger") => "trigger",
        _ => "function",
    };
    let outputs: Vec<RoutineParameter> = parameters
        .iter()
        .filter(|p| matches!(p.mode.as_str(), "OUT" | "INOUT" | "TABLE"))
        .cloned()
        .collect();
    let kind = match row.kind.as_str() {
        "a" => "aggregate",
        "w" => "window",
        _ if !outputs.is_empty() || result.kind == "object" => "table",
        _ if row.returns_set => "set",
        _ => "scalar",
    };
    let casts = row
        .input_oids
        .into_iter()
        .map(|oid| types.cast(oid))
        .collect::<Result<Vec<_>, _>>()?;
    let signature = hash_prefix(
        &format!("{}.{}:{}", row.schema, row.name, casts.join(",")),
        16,
    );
    let supported = matches!(row.kind.as_str(), "f" | "p")
        && object_type != "trigger"
        && (return_type.name != "record" || !outputs.is_empty())
        && parameters.iter().all(|p| {
            p.mode != "VARIADIC"
                && (!matches!(p.mode.as_str(), "IN" | "INOUT") || input_supported(&p.logical_type))
        });
    if !supported {
        diagnostics.push(format!(
            "Routine {}.{}:{signature} retained as metadata; invocation unsupported",
            row.schema, row.name
        ));
    }
    if !outputs.is_empty() {
        result = LogicalType {
            kind: "object".into(),
            fields: outputs
                .iter()
                .map(|p| (p.name.clone(), p.logical_type.clone()))
                .collect(),
            native: result.native,
            ..Default::default()
        };
    }
    if row.returns_set {
        result = LogicalType {
            kind: "array".into(),
            nullable: false,
            native: result.native.clone(),
            element: Some(Box::new(result)),
            ..Default::default()
        };
    }
    Ok(Routine {
        schema: row.schema,
        name: row.name,
        r#type: kind.into(),
        object_type: object_type.into(),
        parameters,
        return_type: Some(return_type.native.clone()),
        is_strict: row.strict,
        description: row.description,
        signature_id: signature,
        identity_arguments: row.identity_arguments,
        result_type: result,
        output_fields: outputs,
        supported,
        volatility: match row.volatility.as_str() {
            "i" => "immutable",
            "s" => "stable",
            "v" => "volatile",
            _ => "unknown",
        }
        .into(),
        native_id: Some(row.oid as u64),
        returns_set: row.returns_set,
        native_defaults: row.native_defaults,
        extension: row.extension,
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

fn python_string(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut result = String::from(quote);
    for c in s.chars() {
        match c {
            '\\' => result.push_str("\\\\"),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            c if c == quote => {
                result.push('\\');
                result.push(c);
            }
            c if c.is_control() || matches!(c, '\u{00a0}' | '\u{2028}' | '\u{2029}') => {
                let n = c as u32;
                if n < 0x100 {
                    result.push_str(&format!("\\x{n:02x}"));
                } else if n < 0x10000 {
                    result.push_str(&format!("\\u{n:04x}"));
                } else {
                    result.push_str(&format!("\\U{n:08x}"));
                }
            }
            c => result.push(c),
        }
    }
    result.push(quote);
    result
}
fn tuple_repr(parts: &[String]) -> String {
    let fields: Vec<String> = parts.iter().map(|x| python_string(x)).collect();
    let suffix = if parts.len() == 1 { "," } else { "" };
    format!("({}{suffix})", fields.join(", "))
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

/// Discover a committed PostgreSQL catalog generation. Empty selectors include all
/// non-system schemas, per the default discovery.
pub(crate) type BulkCasts = HashMap<(String, String), HashMap<String, (String, char)>>;
pub(crate) type BulkRoutineCasts = HashMap<u64, Vec<String>>;

const BULK_CASTS_SQL: &str = r#"
    SELECT n.nspname::text, c.relname::text, a.attname::text,
           pn.nspname::text, pt.typname::text, pt.typdelim::text
    FROM pg_catalog.pg_attribute a
    JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
    JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
    JOIN pg_catalog.pg_type pt ON pt.oid = a.atttypid
    JOIN pg_catalog.pg_namespace pn ON pn.oid = pt.typnamespace
    WHERE n.nspname = ANY($1) AND a.attnum > 0 AND NOT a.attisdropped
"#;

const BULK_ROUTINE_CASTS_SQL: &str = r#"
    SELECT p.oid::bigint, tn.nspname::text, t.typname::text
    FROM pg_catalog.pg_proc p
    JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
    CROSS JOIN LATERAL unnest(COALESCE(p.proallargtypes, p.proargtypes::oid[])) WITH ORDINALITY AS a(type_oid, pos)
    JOIN pg_catalog.pg_type t ON t.oid = a.type_oid
    JOIN pg_catalog.pg_namespace tn ON tn.oid = t.typnamespace
    WHERE n.nspname = ANY($1)
    ORDER BY p.oid, a.pos
"#;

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

#[cfg(test)]
mod tests {
    use super::*;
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
