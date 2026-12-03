//! Catalog queries and the rows they return.

use sqlx::FromRow;
use std::collections::HashMap;

pub(crate) const TYPE_SQL: &str = r#"
    SELECT t.oid::bigint, n.nspname::text AS schema, t.typname::text AS name,
        t.typtype::text AS kind, t.typcategory::text AS category, t.typbasetype::bigint AS base,
        t.typelem::bigint AS element, t.typrelid::bigint AS relation,
        pg_catalog.format_type(t.oid,NULL) AS native, pg_catalog.pg_type_is_visible(t.oid) AS visible,
        t.typnotnull AS not_null, t.typdefault AS default_expr
    FROM pg_catalog.pg_type t JOIN pg_catalog.pg_namespace n ON n.oid=t.typnamespace
"#;

#[derive(FromRow)]
pub(crate) struct TypeRow {
    pub(crate) oid: i64,
    pub(crate) schema: String,
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) category: String,
    pub(crate) base: i64,
    pub(crate) element: i64,
    pub(crate) relation: i64,
    pub(crate) native: String,
    pub(crate) visible: bool,
    pub(crate) not_null: bool,
    pub(crate) default_expr: Option<String>,
}

impl TypeRow {
    pub(crate) fn array(&self) -> bool {
        self.category == "A" && self.element != 0
    }
}

#[derive(FromRow)]
pub(crate) struct TableRow {
    pub(crate) oid: i64,
    pub(crate) schema: String,
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) comment: Option<String>,
}

#[derive(FromRow)]
pub(crate) struct AttributeRow {
    pub(crate) relation: i64,
    pub(crate) name: String,
    pub(crate) type_oid: i64,
    pub(crate) type_format: String,
    pub(crate) dimensions: i32,
    pub(crate) not_null: bool,
    pub(crate) identity: String,
    pub(crate) generation: String,
    pub(crate) default_expr: Option<String>,
    pub(crate) comment: Option<String>,
}

#[derive(FromRow)]
pub(crate) struct ConstraintRow {
    pub(crate) relation: i64,
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) fields: Vec<String>,
    pub(crate) target_schema: Option<String>,
    pub(crate) target_table: Option<String>,
    pub(crate) target_fields: Vec<String>,
    pub(crate) on_update: String,
    pub(crate) on_delete: String,
    pub(crate) expression: Option<String>,
}

#[derive(FromRow)]
pub(crate) struct IndexRow {
    pub(crate) relation: i64,
    pub(crate) name: String,
    pub(crate) fields: Vec<String>,
    pub(crate) predicate: Option<String>,
    pub(crate) plain: bool,
}

#[derive(FromRow)]
pub(crate) struct RoutineRow {
    pub(crate) oid: i64,
    pub(crate) schema: String,
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) returns_set: bool,
    pub(crate) return_oid: i64,
    pub(crate) strict: bool,
    pub(crate) volatility: String,
    pub(crate) input_oids: Vec<i64>,
    pub(crate) arg_oids: Vec<i64>,
    pub(crate) arg_modes: Option<Vec<String>>,
    pub(crate) arg_names: Option<Vec<String>>,
    pub(crate) defaults: i32,
    pub(crate) identity_arguments: String,
    pub(crate) native_defaults: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) extension: Option<String>,
}

#[derive(FromRow)]
pub(crate) struct TriggerRow {
    pub(crate) schema: String,
    pub(crate) resource: String,
    pub(crate) name: String,
    pub(crate) routine_id: i64,
    pub(crate) native: String,
    pub(crate) enabled: String,
}

pub(crate) const TABLE_SQL: &str = r#"
    SELECT c.oid::bigint,n.nspname::text AS schema,c.relname::text AS name,c.relkind::text AS kind,
        pg_catalog.obj_description(c.oid,'pg_class') AS comment
    FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
    WHERE n.nspname=ANY($1::text[]) AND c.relkind IN ('r','p','v','m')
    ORDER BY n.nspname COLLATE "C",c.relname COLLATE "C"
"#;

pub(crate) const ATTRIBUTE_SQL: &str = r#"
    SELECT a.attrelid::bigint AS relation,a.attname::text AS name,a.atttypid::bigint AS type_oid,
        pg_catalog.format_type(a.atttypid,a.atttypmod) AS type_format,a.attndims::int AS dimensions,
        a.attnotnull AS not_null,a.attidentity::text AS identity,a.attgenerated::text AS generation,
        pg_catalog.pg_get_expr(d.adbin,d.adrelid) AS default_expr,
        pg_catalog.col_description(a.attrelid,a.attnum) AS comment
    FROM pg_catalog.pg_attribute a LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid=a.attrelid AND d.adnum=a.attnum
    WHERE a.attrelid::bigint=ANY($1::bigint[]) AND a.attnum>0 AND NOT a.attisdropped
    ORDER BY a.attrelid,a.attnum
"#;

pub(crate) const CONSTRAINT_SQL: &str = r#"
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

pub(crate) const INDEX_SQL: &str = r#"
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

pub(crate) const ROUTINE_SQL: &str = r#"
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

pub(crate) const TRIGGER_SQL: &str = r#"
    SELECT n.nspname::text AS schema,c.relname::text AS resource,t.tgname::text AS name,
        t.tgfoid::bigint AS routine_id,pg_catalog.pg_get_triggerdef(t.oid) AS native,t.tgenabled::text AS enabled
    FROM pg_catalog.pg_trigger t JOIN pg_catalog.pg_class c ON c.oid=t.tgrelid
    JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
    WHERE NOT t.tgisinternal AND n.nspname=ANY($1::text[])
    ORDER BY n.nspname COLLATE "C",c.relname COLLATE "C",t.tgname COLLATE "C"
"#;

/// Discover a committed PostgreSQL catalog generation. Empty selectors include all
/// non-system schemas, per the default discovery.
pub(crate) type BulkCasts = HashMap<(String, String), HashMap<String, (String, char)>>;

pub(crate) type BulkRoutineCasts = HashMap<u64, Vec<String>>;

pub(crate) const BULK_CASTS_SQL: &str = r#"
    SELECT n.nspname::text, c.relname::text, a.attname::text,
           pn.nspname::text, pt.typname::text, pt.typdelim::text
    FROM pg_catalog.pg_attribute a
    JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
    JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
    JOIN pg_catalog.pg_type pt ON pt.oid = a.atttypid
    JOIN pg_catalog.pg_namespace pn ON pn.oid = pt.typnamespace
    WHERE n.nspname = ANY($1) AND a.attnum > 0 AND NOT a.attisdropped
"#;

pub(crate) const BULK_ROUTINE_CASTS_SQL: &str = r#"
    SELECT p.oid::bigint, tn.nspname::text, t.typname::text
    FROM pg_catalog.pg_proc p
    JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
    CROSS JOIN LATERAL unnest(COALESCE(p.proallargtypes, p.proargtypes::oid[])) WITH ORDINALITY AS a(type_oid, pos)
    JOIN pg_catalog.pg_type t ON t.oid = a.type_oid
    JOIN pg_catalog.pg_namespace tn ON tn.oid = t.typnamespace
    WHERE n.nspname = ANY($1)
    ORDER BY p.oid, a.pos
"#;
