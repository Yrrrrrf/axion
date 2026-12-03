//! Catalog queries, and typed access to the cells they return.

use crate::error::tiberius_err;
use axion_db::engine::EngineError;
use tiberius::Row;

pub(crate) const SYSTEM_SCHEMAS_FILTER: &str = "\
    s.name NOT IN ('sys', 'INFORMATION_SCHEMA', 'guest') \
    AND s.name NOT LIKE 'db_%'";

pub(crate) const OBJECTS_SQL: &str = r#"
    SELECT s.name AS schema_name, o.name AS object_name, o.type AS object_type, o.object_id
    FROM sys.objects o
    JOIN sys.schemas s ON s.schema_id = o.schema_id
    WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0
    ORDER BY s.name, o.name
"#;

pub(crate) const COLUMNS_SQL: &str = r#"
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

pub(crate) const INDEXES_SQL: &str = r#"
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

pub(crate) const FOREIGN_KEYS_SQL: &str = r#"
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

pub(crate) const CHECKS_SQL: &str = r#"
    SELECT cc.parent_object_id, cc.name, cc.definition
    FROM sys.check_constraints cc
    JOIN sys.objects o ON o.object_id = cc.parent_object_id
    WHERE o.is_ms_shipped = 0
    ORDER BY cc.parent_object_id, cc.name
"#;

pub(crate) const TRIGGERS_SQL: &str = r#"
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

pub(crate) fn col_str(row: &Row, idx: usize) -> Result<String, EngineError> {
    row.try_get::<&str, _>(idx)
        .map_err(tiberius_err)?
        .map(str::to_owned)
        .ok_or_else(|| EngineError::invalid_record(format!("Unexpected NULL at column {idx}")))
}

pub(crate) fn col_opt_str(row: &Row, idx: usize) -> Result<Option<String>, EngineError> {
    Ok(row
        .try_get::<&str, _>(idx)
        .map_err(tiberius_err)?
        .map(str::to_owned))
}

pub(crate) fn col_bool(row: &Row, idx: usize) -> Result<bool, EngineError> {
    Ok(row
        .try_get::<bool, _>(idx)
        .map_err(tiberius_err)?
        .unwrap_or(false))
}

pub(crate) fn col_i32(row: &Row, idx: usize) -> Result<i32, EngineError> {
    row.try_get::<i32, _>(idx)
        .map_err(tiberius_err)?
        .ok_or_else(|| EngineError::invalid_record(format!("Unexpected NULL i32 at column {idx}")))
}

pub(crate) fn col_i16(row: &Row, idx: usize) -> Result<i16, EngineError> {
    Ok(row
        .try_get::<i16, _>(idx)
        .map_err(tiberius_err)?
        .unwrap_or(0))
}

pub(crate) fn col_u8(row: &Row, idx: usize) -> Result<u8, EngineError> {
    Ok(row
        .try_get::<u8, _>(idx)
        .map_err(tiberius_err)?
        .unwrap_or(0))
}
