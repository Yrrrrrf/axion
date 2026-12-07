//! JSON and SurrealDB values in both directions, and record ids.

use crate::query::traverse::col_target_table;
use axion_db::{
    contract::{LogicalType, Resource},
    engine::EngineError,
    validation::decode_binary,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE};
use serde_json::{Map, Value as JsonValue};
use std::str::FromStr;
use surrealdb::types::{
    Array as SurrealArray, Bytes as SurrealBytes, Datetime as SurrealDatetime,
    Decimal as SurrealDecimal, Number as SurrealNumber, Object as SurrealObject, RecordId,
    RecordIdKey, Set as SurrealSet, Time as SurrealTime, ToSql, Uuid as SurrealUuid,
    Value as SurrealValue,
};

/// Convert a JSON value into a typed [`SurrealValue`] guided by an optional [`axion_db::contract::Column`].
pub(crate) fn json_to_surreal_for_column(
    value: &JsonValue,
    col: Option<&axion_db::contract::Column>,
) -> Result<SurrealValue, EngineError> {
    match col {
        Some(c) if value.is_null() && optional_record(c) => Ok(SurrealValue::None),
        Some(c) => {
            let default_table = col_target_table(Some(c));
            json_to_surreal_for_type(value, &c.logical_type, default_table)
        }
        None => Ok(json_to_surreal_untyped(value)),
    }
}

fn optional_record(column: &axion_db::contract::Column) -> bool {
    column.is_nullable && is_record_logical_type(&column.logical_type)
}

fn is_record_logical_type(ty: &LogicalType) -> bool {
    ty.native
        .as_deref()
        .is_some_and(|n| n.to_ascii_lowercase().starts_with("record"))
}

pub(crate) fn json_to_surreal_for_type(
    value: &JsonValue,
    ty: &LogicalType,
    default_table: Option<&str>,
) -> Result<SurrealValue, EngineError> {
    if value.is_null() {
        return Ok(SurrealValue::Null);
    }
    if is_record_logical_type(ty) {
        let raw = value
            .as_str()
            .ok_or_else(|| EngineError::invalid("Record reference must be a string"))?;
        let target = ty
            .reference
            .as_ref()
            .map(|r| r.name.as_str())
            .or(default_table);
        return Ok(SurrealValue::RecordId(parse_record_id(raw, target)?));
    }

    match ty.kind.as_str() {
        "string" | "enum" => {
            let s = value
                .as_str()
                .ok_or_else(|| EngineError::invalid("Expected string value"))?;
            Ok(SurrealValue::String(s.to_owned()))
        }
        "integer" => {
            let i = value
                .as_i64()
                .ok_or_else(|| EngineError::invalid("Expected integer value"))?;
            Ok(SurrealValue::Number(SurrealNumber::Int(i)))
        }
        "number" => {
            let f = value
                .as_f64()
                .ok_or_else(|| EngineError::invalid("Expected numeric value"))?;
            Ok(SurrealValue::Number(SurrealNumber::Float(f)))
        }
        "decimal" => {
            let text = value
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| value.to_string());
            let dec = SurrealDecimal::from_str(&text)
                .map_err(|_| EngineError::invalid("Invalid decimal value"))?;
            Ok(SurrealValue::Number(SurrealNumber::Decimal(dec)))
        }
        "boolean" => {
            let b = value
                .as_bool()
                .ok_or_else(|| EngineError::invalid("Expected boolean value"))?;
            Ok(SurrealValue::Bool(b))
        }
        "datetime" => {
            let s = value
                .as_str()
                .ok_or_else(|| EngineError::invalid("Expected datetime string"))?;
            let dt = chrono::DateTime::parse_from_rfc3339(s)
                .map_err(|_| EngineError::invalid("Invalid RFC3339 datetime"))?;
            Ok(SurrealValue::Datetime(SurrealDatetime::from(
                dt.with_timezone(&chrono::Utc),
            )))
        }
        "time" => {
            let time = value
                .as_str()
                .ok_or_else(|| EngineError::invalid("Expected time string"))?
                .parse::<SurrealTime>()
                .map_err(|_| EngineError::invalid("Invalid time value"))?;
            Ok(SurrealValue::Time(time))
        }
        "uuid" => {
            let s = value
                .as_str()
                .ok_or_else(|| EngineError::invalid("Expected uuid string"))?;
            let u =
                uuid::Uuid::parse_str(s).map_err(|_| EngineError::invalid("Invalid UUID value"))?;
            Ok(SurrealValue::Uuid(SurrealUuid::from(u)))
        }
        "binary" => {
            let s = value
                .as_str()
                .ok_or_else(|| EngineError::invalid("Expected base64 binary string"))?;
            let bytes = decode_binary(s)
                .ok_or_else(|| EngineError::invalid("Invalid base64 binary value"))?;
            Ok(SurrealValue::Bytes(SurrealBytes::from(bytes)))
        }
        "array" => {
            let JsonValue::Array(items) = value else {
                return Err(EngineError::invalid("Expected array value"));
            };
            let converted: Vec<SurrealValue> = match ty.element.as_deref() {
                Some(elem) => items
                    .iter()
                    .map(|item| json_to_surreal_for_type(item, elem, None))
                    .collect::<Result<_, _>>()?,
                None => items.iter().map(json_to_surreal_untyped).collect(),
            };
            Ok(SurrealValue::Array(SurrealArray::from(converted)))
        }
        "set" => {
            let JsonValue::Array(items) = value else {
                return Err(EngineError::invalid("Expected set value"));
            };
            let converted: Vec<SurrealValue> = match ty.element.as_deref() {
                Some(elem) => items
                    .iter()
                    .map(|item| json_to_surreal_for_type(item, elem, None))
                    .collect::<Result<_, _>>()?,
                None => items.iter().map(json_to_surreal_untyped).collect(),
            };
            Ok(SurrealValue::Set(SurrealSet::from(converted)))
        }
        "object" => {
            let JsonValue::Object(map) = value else {
                return Err(EngineError::invalid("Expected object value"));
            };
            let mut obj = SurrealObject::new();
            for (k, v) in map {
                let field_ty = ty.fields.iter().find(|(n, _)| n == k).map(|(_, t)| t);
                let converted = match field_ty {
                    Some(ft) => json_to_surreal_for_type(v, ft, None)?,
                    None => json_to_surreal_untyped(v),
                };
                obj.insert(k.clone(), converted);
            }
            Ok(SurrealValue::Object(obj))
        }
        _ => Ok(json_to_surreal_untyped(value)),
    }
}

pub(crate) fn json_to_surreal_untyped(value: &JsonValue) -> SurrealValue {
    match value {
        JsonValue::Null => SurrealValue::Null,
        JsonValue::Bool(b) => SurrealValue::Bool(*b),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                SurrealValue::Number(SurrealNumber::Int(i))
            } else if let Some(u) = n.as_u64() {
                SurrealValue::Number(SurrealNumber::U64(u))
            } else if let Some(f) = n.as_f64() {
                SurrealValue::Number(SurrealNumber::Float(f))
            } else {
                SurrealValue::String(n.to_string())
            }
        }
        JsonValue::String(s) => SurrealValue::String(s.clone()),
        JsonValue::Array(items) => SurrealValue::Array(SurrealArray::from(
            items
                .iter()
                .map(json_to_surreal_untyped)
                .collect::<Vec<_>>(),
        )),
        JsonValue::Object(map) => {
            let mut obj = SurrealObject::new();
            for (k, v) in map {
                obj.insert(k.clone(), json_to_surreal_untyped(v));
            }
            SurrealValue::Object(obj)
        }
    }
}

/// Convert a SurrealDB record object to JSON, omitting `Value::None` fields and encoding bytes as base64.
pub(crate) fn surreal_record_to_json(
    value: SurrealValue,
    resource: Option<&Resource>,
) -> Result<JsonValue, EngineError> {
    match value {
        SurrealValue::Object(obj) => {
            let mut map = Map::with_capacity(obj.len());
            for (k, v) in obj {
                if matches!(v, SurrealValue::None) {
                    continue;
                }
                let ty = resource.and_then(|r| r.column(&k)).map(|c| &c.logical_type);
                map.insert(k, surreal_value_to_json(v, ty));
            }
            Ok(JsonValue::Object(map))
        }
        other => Ok(surreal_value_to_json(other, None)),
    }
}

/// Expose absent optional record references as JSON null when the field was selected.
pub(crate) fn selected_record_to_json(
    value: SurrealValue,
    resource: &Resource,
    projection: &[Vec<String>],
) -> Result<JsonValue, EngineError> {
    let mut row = surreal_record_to_json(value, Some(resource))?;
    if let JsonValue::Object(ref mut fields) = row {
        for column in resource.columns.iter().filter(|column| {
            optional_record(column)
                && (projection.is_empty()
                    || projection
                        .iter()
                        .any(|path| path.first() == Some(&column.name)))
        }) {
            fields.entry(column.name.clone()).or_insert(JsonValue::Null);
        }
    }
    Ok(row)
}

pub(crate) fn surreal_value_to_json(value: SurrealValue, _ty: Option<&LogicalType>) -> JsonValue {
    match value {
        SurrealValue::None | SurrealValue::Null => JsonValue::Null,
        SurrealValue::Bytes(bytes) => JsonValue::String(URL_SAFE.encode(bytes.into_inner())),
        SurrealValue::RecordId(rid) => JsonValue::String(rid.to_sql()),
        SurrealValue::Array(arr) => JsonValue::Array(
            arr.into_iter()
                .map(|v| surreal_value_to_json(v, None))
                .collect(),
        ),
        SurrealValue::Set(set) => JsonValue::Array(
            set.into_iter()
                .map(|v| surreal_value_to_json(v, None))
                .collect(),
        ),
        SurrealValue::Object(obj) => {
            let mut map = Map::with_capacity(obj.len());
            for (k, v) in obj {
                if matches!(v, SurrealValue::None) {
                    continue;
                }
                map.insert(k, surreal_value_to_json(v, None));
            }
            JsonValue::Object(map)
        }
        other => other.into_json_value(),
    }
}

pub(crate) fn extract_identity_record_id(
    resource: &Resource,
    identity: &[(String, JsonValue)],
) -> Result<RecordId, EngineError> {
    let (_, val) = identity
        .iter()
        .find(|(k, _)| k == "id")
        .ok_or_else(|| EngineError::invalid("Complete non-null identity required"))?;
    let raw = val
        .as_str()
        .ok_or_else(|| EngineError::invalid("Record identity must be a string"))?;
    parse_record_id(raw, Some(&resource.name))
}

/// Parse a SurrealDB record identifier (`table:key` or bare `key` when `expected_table` is known).
///
/// When `expected_table` is `Some(t)`, qualified identifiers whose table differs from `t` are
/// rejected so callers cannot escape the authorized resource.
pub(crate) fn parse_record_id(
    raw: &str,
    expected_table: Option<&str>,
) -> Result<RecordId, EngineError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(EngineError::invalid("Empty record identifier"));
    }
    if let Some((table_part, key_part)) = split_table_and_key(trimmed) {
        let key_trimmed = key_part.trim();
        let parsed = if let Some(uuid_str) = key_trimmed
            .strip_prefix("u'")
            .and_then(|s| s.strip_suffix('\''))
            .or_else(|| {
                key_trimmed
                    .strip_prefix("u\"")
                    .and_then(|s| s.strip_suffix('"'))
            })
            && let Ok(u) = uuid::Uuid::parse_str(uuid_str)
        {
            let table = unescape_table_part(table_part);
            RecordId::new(table, RecordIdKey::Uuid(surrealdb::types::Uuid::from(u)))
        } else if !key_trimmed.starts_with('`')
            && !key_trimmed.starts_with('\'')
            && let Ok(u) = uuid::Uuid::parse_str(key_trimmed)
        {
            let table = unescape_table_part(table_part);
            RecordId::new(table, RecordIdKey::Uuid(surrealdb::types::Uuid::from(u)))
        } else if !key_trimmed.starts_with('`')
            && !key_trimmed.starts_with('\'')
            && let Ok(num) = key_trimmed.parse::<i64>()
        {
            let table = unescape_table_part(table_part);
            RecordId::new(table, RecordIdKey::Number(num))
        } else {
            RecordId::parse_simple(trimmed)
                .map_err(|e| EngineError::invalid(format!("Invalid record identifier: {e}")))?
        };
        if let Some(expected) = expected_table
            && parsed.table.as_str() != expected
        {
            return Err(EngineError::invalid(format!(
                "Record identifier table `{}` does not match expected resource `{expected}`",
                parsed.table
            )));
        }
        return Ok(parsed);
    }
    let Some(table) = expected_table else {
        return Err(EngineError::invalid(format!(
            "Record identifier missing table prefix: {trimmed}"
        )));
    };
    if let Some(uuid_str) = trimmed
        .strip_prefix("u'")
        .and_then(|s| s.strip_suffix('\''))
        .or_else(|| {
            trimmed
                .strip_prefix("u\"")
                .and_then(|s| s.strip_suffix('"'))
        })
        && let Ok(u) = uuid::Uuid::parse_str(uuid_str)
    {
        return Ok(RecordId::new(
            table.to_owned(),
            RecordIdKey::Uuid(surrealdb::types::Uuid::from(u)),
        ));
    }
    if let Ok(u) = uuid::Uuid::parse_str(trimmed) {
        return Ok(RecordId::new(
            table.to_owned(),
            RecordIdKey::Uuid(surrealdb::types::Uuid::from(u)),
        ));
    }
    Ok(RecordId::new(table.to_owned(), trimmed.to_owned()))
}

fn split_table_and_key(s: &str) -> Option<(&str, &str)> {
    if !s.starts_with('`') {
        return s.split_once(':');
    }
    let mut chars = s.char_indices().skip(1);
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' => {
                chars.next();
            }
            '`' => {
                let end = i + 1;
                return Some((&s[..end], s[end..].strip_prefix(':')?));
            }
            _ => {}
        }
    }
    None
}

fn unescape_table_part(s: &str) -> String {
    if let Some(inner) = s.strip_prefix('`').and_then(|t| t.strip_suffix('`')) {
        inner.replace("\\`", "`")
    } else {
        s.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axion_db::engine::EngineError;

    #[test]
    fn time_values_bind_as_native_times() {
        let ty = LogicalType {
            kind: "time".into(),
            ..Default::default()
        };
        let value = JsonValue::String("00:05:00.1".into());
        let binding = json_to_surreal_for_type(&value, &ty, None).unwrap();
        assert_eq!(binding, SurrealValue::Time("00:05:00.1".parse().unwrap()));
        assert!(matches!(
            json_to_surreal_for_type(&JsonValue::String("25:00:00".into()), &ty, None),
            Err(EngineError::Invalid(_))
        ));
    }

    #[test]
    fn parse_record_id_rejects_cross_table_escape() {
        let ok = parse_record_id("posts:1", Some("posts")).unwrap();
        assert_eq!(ok.table.as_str(), "posts");

        let bare = parse_record_id("abc", Some("posts")).unwrap();
        assert_eq!(bare.table.as_str(), "posts");

        let err = parse_record_id("users:admin", Some("posts")).unwrap_err();
        assert!(matches!(err, EngineError::Invalid(_)));

        let numeric_err = parse_record_id("users:42", Some("posts")).unwrap_err();
        assert!(matches!(numeric_err, EngineError::Invalid(_)));
    }
}
