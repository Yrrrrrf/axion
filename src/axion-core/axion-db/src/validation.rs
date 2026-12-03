use crate::{
    contract::{
        Capabilities, Column, Filter, IdentityValue, LogicalType, RecordRef, Resource, Routine,
    },
    engine::EngineError,
};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD},
};
use serde_json::{Map, Number, Value};
use std::{borrow::Cow, collections::HashSet, str::FromStr};

mod scalar;
pub use scalar::duration_to_micros;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Purpose {
    Create,
    Update,
    Read,
}

fn as_output(error: EngineError) -> EngineError {
    match error {
        EngineError::Invalid(message) => EngineError::InvalidRecord(message),
        error => error,
    }
}

fn field_error(name: &str, error: EngineError) -> EngineError {
    match error {
        EngineError::Invalid(message) => EngineError::invalid(format!("{name}: {message}")),
        error => error,
    }
}

/// Validate a record at a specific lifecycle boundary. Missing optional fields
/// remain absent, so a default cannot be confused with explicit NULL.
pub fn normalize_record(
    resource: &Resource,
    purpose: Purpose,
    values: Value,
) -> Result<Value, EngineError> {
    let result = normalize_record_inner(resource, purpose, values);
    if purpose == Purpose::Read {
        result.map_err(as_output)
    } else {
        result
    }
}

fn normalize_record_inner(
    resource: &Resource,
    purpose: Purpose,
    values: Value,
) -> Result<Value, EngineError> {
    let Value::Object(mut values) = values else {
        return Err(EngineError::invalid("Record must be an object"));
    };
    // Values are normalized in place, so a record keeps its map and key strings.
    // Behavior is read by reference: this runs for every column of every row, and
    // `Column::field_behavior` would build an owned copy each time.
    let native = resource.identity_spec.strategy == "native";
    let mut matched = 0;
    for column in &resource.columns {
        let declared = column.behavior.as_ref();
        // Identity membership only matters for updates and native identities.
        let identity = (native || purpose == Purpose::Update)
            && resource
                .identity_spec
                .components
                .iter()
                .any(|part| part.name == column.name);
        let allowed = match purpose {
            Purpose::Create => declared.map_or(!column.read_only, |b| b.create_allowed),
            Purpose::Update => {
                !identity
                    && declared.map_or(!column.read_only && !column.is_pk, |b| {
                        b.update_allowed && !b.immutable
                    })
            }
            Purpose::Read => true,
        };
        if !allowed {
            if values.contains_key(&column.name) {
                return Err(EngineError::invalid(format!(
                    "Field is not writable: {}",
                    column.name
                )));
            }
            continue;
        }
        let Some(slot) = values.get_mut(&column.name) else {
            let required = match purpose {
                Purpose::Create => declared.and_then(|b| b.required_on_create).unwrap_or(
                    !column.generated && column.default_value.is_none() && !column.is_nullable,
                ),
                Purpose::Update => false,
                Purpose::Read => declared.is_none_or(|b| b.required_on_read),
            };
            if required {
                return Err(EngineError::invalid(format!(
                    "Missing field: {}",
                    column.name
                )));
            }
            continue;
        };
        if slot.is_null() && !column.is_nullable {
            return Err(EngineError::invalid(format!(
                "Field cannot be null: {}",
                column.name
            )));
        }
        let strict = identity && native;
        let logical = if strict {
            Cow::Borrowed(&column.logical_type)
        } else {
            column_type(column)
        };
        *slot = normalize_value(&logical, std::mem::take(slot), strict)
            .map_err(|e| field_error(&column.name, e))?;
        matched += 1;
    }
    if matched != values.len()
        && let Some(name) = values.keys().find(|name| resource.column(name).is_none())
    {
        return Err(EngineError::invalid(format!("Unknown field: {name}")));
    }
    Ok(Value::Object(values))
}

/// Validate field removal independently of the mutation's optional fields.
pub fn validate_unset(
    resource: &Resource,
    names: &[String],
    supports_unset: bool,
) -> Result<(), EngineError> {
    let mut seen = HashSet::new();
    for name in names {
        let writable = resource
            .columns
            .iter()
            .find(|col| &col.name == name)
            .is_some_and(|col| col.field_behavior().unset_allowed);
        let identity = resource
            .identity_spec
            .components
            .iter()
            .any(|part| &part.name == name);
        if !writable || identity || !seen.insert(name) {
            return Err(EngineError::invalid(format!(
                "Field cannot be removed: {name}"
            )));
        }
    }
    if !names.is_empty() && !supports_unset {
        return Err(EngineError::Unsupported(
            "Field removal unsupported by adapter".into(),
        ));
    }
    Ok(())
}

/// Normalize structured query operands before backend execution.
pub fn normalize_filters(
    resource: &Resource,
    capabilities: &Capabilities,
    filters: &mut [Filter],
) -> Result<(), EngineError> {
    for filter in filters {
        let col = resource
            .columns
            .iter()
            .find(|col| col.name == filter.field)
            .filter(|_| capabilities.filter_operators.contains(&filter.operator))
            .ok_or_else(|| EngineError::invalid("Unknown field or unsupported filter"))?;
        let logical = column_type(col);
        let value = std::mem::take(&mut filter.value);
        filter.value = match filter.operator.as_str() {
            "isnull" if value.is_boolean() => value,
            "isnull" => return Err(EngineError::invalid("isnull requires a boolean")),
            "in" | "notin" => {
                let Value::Array(values) = value else {
                    return Err(EngineError::invalid("Membership requires a list"));
                };
                Value::Array(
                    values
                        .into_iter()
                        .map(|v| normalize(&logical, v, false, 0, BinaryEncoding::Filter))
                        .collect::<Result<_, _>>()?,
                )
            }
            "like" | "ilike"
                if matches!(col.logical_type.kind.as_str(), "string" | "enum")
                    && value.is_string() =>
            {
                value
            }
            "like" | "ilike" => {
                return Err(EngineError::invalid("Pattern requires a string field"));
            }
            _ => normalize(&logical, value, false, 0, BinaryEncoding::Filter)?,
        };
    }
    Ok(())
}

pub fn normalize_routine_args(routine: &Routine, args: Value) -> Result<Value, EngineError> {
    let Value::Object(mut args) = args else {
        return Err(EngineError::invalid("Routine arguments must be an object"));
    };
    let mut result = Map::new();
    for parameter in &routine.parameters {
        if !matches!(parameter.mode.as_str(), "IN" | "INOUT" | "VARIADIC") {
            continue;
        }
        match args.remove(&parameter.name) {
            Some(value) => {
                let value = normalize_value(&parameter.logical_type, value, false)
                    .map_err(|e| field_error(&parameter.name, e))?;
                result.insert(parameter.name.clone(), value);
            }
            None if !parameter.has_default => {
                return Err(EngineError::invalid(format!(
                    "Missing argument: {}",
                    parameter.name
                )));
            }
            None => {}
        }
    }
    if let Some(name) = args.keys().next() {
        return Err(EngineError::invalid(format!("Unknown argument: {name}")));
    }
    Ok(Value::Object(result))
}

pub fn normalize_routine_output(routine: &Routine, result: Value) -> Result<Value, EngineError> {
    if routine.return_type.as_deref() == Some("void") && routine.output_fields.is_empty() {
        return Ok(Value::Null);
    }
    normalize(
        &routine.result_type,
        result,
        false,
        0,
        BinaryEncoding::RoutineResult,
    )
    .map_err(as_output)
}

/// Legacy descriptors fall back to SQL type spelling only when logical type
/// and its provenance are both absent.
pub fn column_type(column: &Column) -> Cow<'_, LogicalType> {
    if column.logical_type.kind == "unknown" && column.logical_type.native.is_none() {
        Cow::Owned(LogicalType::infer_sql(&column.sql_type, column.is_nullable))
    } else {
        Cow::Borrowed(&column.logical_type)
    }
}

/// Normalize a logical value, recursively disabling ordinary primitive
/// coercions when normalizing a typed native identity.
pub fn normalize_value(ty: &LogicalType, value: Value, strict: bool) -> Result<Value, EngineError> {
    normalize(ty, value, strict, 0, BinaryEncoding::Record)
}

#[derive(Clone, Copy)]
enum BinaryEncoding {
    // Generated record/argument models configure their binary fields as base64.
    Record,
    // A standalone TypeAdapter used for a query operand interprets Python
    // strings as UTF-8 bytes before passing them to the backend.
    Filter,
    // Standalone routine result serializers emit UTF-8; nested record models
    // still emit configured base64.
    RoutineResult,
}

fn normalize(
    ty: &LogicalType,
    value: Value,
    strict: bool,
    depth: usize,
    binary: BinaryEncoding,
) -> Result<Value, EngineError> {
    if depth > 64 {
        return Err(EngineError::invalid("Value nesting exceeds limit"));
    }
    if value.is_null() {
        return if ty.nullable {
            Ok(Value::Null)
        } else {
            Err(EngineError::invalid("Value cannot be null"))
        };
    }
    let recurse = |child: &LogicalType, value| normalize(child, value, strict, depth + 1, binary);
    let mismatch = || EngineError::invalid(format!("Invalid {} value", ty.kind));
    match ty.kind.as_str() {
        "string" => {
            let value = value.as_str().ok_or_else(mismatch)?;
            check_length(ty, value.chars().count())?;
            Ok(Value::String(value.into()))
        }
        "integer" => integer(value, strict).ok_or_else(mismatch),
        "number" => {
            let float = match &value {
                Value::Number(number) => number.as_f64(),
                Value::Bool(b) if !strict => Some(if *b { 1.0 } else { 0.0 }),
                Value::String(number) if !strict => scalar::float_text(number),
                _ => None,
            };
            float
                .and_then(Number::from_f64)
                .map(Value::Number)
                .ok_or_else(mismatch)
        }
        "decimal" => scalar::decimal(ty, &value)
            .map(Value::String)
            .ok_or_else(mismatch),
        "boolean" => {
            let b = match &value {
                Value::Bool(b) => Some(*b),
                Value::Number(n) if !strict => match n.as_f64() {
                    Some(0.0) => Some(false),
                    Some(1.0) => Some(true),
                    _ => None,
                },
                Value::String(s) if !strict => match s.to_ascii_lowercase().as_str() {
                    "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
                    "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
                    _ => None,
                },
                _ => None,
            };
            b.map(Value::Bool).ok_or_else(mismatch)
        }
        "binary" => {
            let value = value.as_str().ok_or_else(mismatch)?;
            let bytes = match binary {
                BinaryEncoding::Filter => value.as_bytes().to_vec(),
                BinaryEncoding::Record | BinaryEncoding::RoutineResult => {
                    decode_binary(value).ok_or_else(mismatch)?
                }
            };
            check_length(ty, bytes.len())?;
            match binary {
                BinaryEncoding::Filter | BinaryEncoding::Record => {
                    Ok(Value::String(URL_SAFE.encode(bytes)))
                }
                BinaryEncoding::RoutineResult => String::from_utf8(bytes)
                    .map(Value::String)
                    .map_err(|_| mismatch()),
            }
        }
        "date" | "time" | "datetime" => scalar::temporal(&ty.kind, &value)
            .map(Value::String)
            .ok_or_else(mismatch),
        "duration" => scalar::duration(&value)
            .map(Value::String)
            .ok_or_else(mismatch),
        "uuid" => value
            .as_str()
            .and_then(|s| uuid::Uuid::parse_str(s).ok())
            .map(|id| Value::String(id.to_string()))
            .ok_or_else(mismatch),
        "enum" if !ty.values.is_empty() => {
            if value
                .as_str()
                .is_some_and(|s| ty.values.iter().any(|member| member == s))
            {
                Ok(value)
            } else {
                Err(mismatch())
            }
        }
        "array" | "set" | "tuple" => {
            let Value::Array(values) = value else {
                return Err(mismatch());
            };
            if ty.kind == "tuple" {
                if values.len() != ty.items.len() {
                    return Err(mismatch());
                }
                return Ok(Value::Array(
                    values
                        .into_iter()
                        .zip(&ty.items)
                        .map(|(value, child)| recurse(child, value))
                        .collect::<Result<_, _>>()?,
                ));
            }
            check_length(ty, values.len())?;
            let fallback = LogicalType::default();
            let child = ty.element.as_deref().unwrap_or(&fallback);
            let mut unique = HashSet::new();
            let mut result = Vec::with_capacity(values.len());
            for value in values {
                let normalized = recurse(child, value)?;
                if ty.kind == "set" {
                    let typed = IdentityValue::from_json(child, &normalized)
                        .map_err(|error| EngineError::invalid(error.to_string()))?;
                    let key = serde_json::to_string(&typed)
                        .map_err(|error| EngineError::invalid(error.to_string()))?;
                    if !unique.insert(key) {
                        return Err(EngineError::invalid("Set elements must be unique"));
                    }
                }
                result.push(normalized);
            }
            Ok(Value::Array(result))
        }
        "object" => {
            let Value::Object(mut values) = value else {
                return Err(mismatch());
            };
            let recurse = |child: &LogicalType, value| {
                normalize(child, value, strict, depth + 1, BinaryEncoding::Record)
            };
            let mut result = Map::new();
            for (name, child) in &ty.fields {
                if let Some(val) = values.remove(name) {
                    result.insert(
                        name.clone(),
                        recurse(child, val).map_err(|error| field_error(name, error))?,
                    );
                } else if !ty.optional_fields.contains(name) {
                    return Err(EngineError::invalid(format!(
                        "Missing object field: {name}"
                    )));
                }
            }
            let open = ty.open.unwrap_or(ty.fields.is_empty());
            if let Some(name) = values.keys().next().filter(|_| !open) {
                return Err(EngineError::invalid(format!(
                    "Unknown object field: {name}"
                )));
            }
            let fallback = LogicalType::default();
            for (name, val) in values {
                result.insert(
                    name,
                    recurse(ty.additional_type.as_deref().unwrap_or(&fallback), val)?,
                );
            }
            Ok(Value::Object(result))
        }
        "union" => {
            // Prefer the matching input kind and the branch validating more
            // declared fields. Branch order breaks remaining ties.
            let mut best = None;
            for variant in &ty.variants {
                if let Ok(normalized) = recurse(variant, value.clone()) {
                    let score = union_score(variant, &value);
                    if best.as_ref().is_none_or(|(previous, _)| score > *previous) {
                        best = Some((score, normalized));
                    }
                }
            }
            best.map(|(_, value)| value).ok_or_else(mismatch)
        }
        "key" => {
            let tagged = value.as_object().is_some_and(|object| {
                object.len() == 2 && object.contains_key("type") && object.contains_key("value")
            });
            let value: IdentityValue = if tagged {
                serde_json::from_value(value).map_err(|e| EngineError::invalid(e.to_string()))?
            } else {
                IdentityValue::from_json(&LogicalType::default(), &value)
                    .map_err(|e| EngineError::invalid(e.to_string()))?
            };
            let value = value
                .canonicalized()
                .map_err(|e| EngineError::invalid(e.to_string()))?;
            serde_json::to_value(value).map_err(|e| EngineError::invalid(e.to_string()))
        }
        "record" => {
            let reference: RecordRef =
                serde_json::from_value(value).map_err(|e| EngineError::invalid(e.to_string()))?;
            let reference = reference
                .canonicalized()
                .map_err(|e| EngineError::invalid(e.to_string()))?;
            if ty
                .reference
                .as_ref()
                .is_some_and(|target| target != &reference.resource)
            {
                return Err(EngineError::invalid("Reference targets the wrong resource"));
            }
            serde_json::to_value(reference).map_err(|e| EngineError::invalid(e.to_string()))
        }
        _ => Ok(value),
    }
}

fn union_score(ty: &LogicalType, value: &Value) -> (usize, u8) {
    let exact = match ty.kind.as_str() {
        "string" | "enum" => value.is_string(),
        "integer" => value
            .as_number()
            .is_some_and(|n| is_integer_text(&n.to_string())),
        "number" => value
            .as_number()
            .is_some_and(|n| !is_integer_text(&n.to_string())),
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" | "set" | "tuple" => value.is_array(),
        _ => false,
    };
    let objects = if ty.kind == "object" {
        value.as_object().map_or(0, |v| {
            ty.fields
                .iter()
                .map(|(name, child)| v.get(name).map_or(0, |v| 1 + union_score(child, v).0))
                .sum()
        })
    } else {
        0
    };
    (
        objects,
        if exact {
            2
        } else if ty.kind == "number" && value.is_number() {
            1
        } else {
            0
        },
    )
}

fn check_length(ty: &LogicalType, len: usize) -> Result<(), EngineError> {
    let len = len as u64;
    if ty.min_length.is_some_and(|bound| len < bound)
        || ty.max_length.is_some_and(|bound| len > bound)
    {
        return Err(EngineError::invalid(
            "Value length is outside the declared bounds",
        ));
    }
    Ok(())
}

fn is_integer_text(text: &str) -> bool {
    !text.bytes().any(|b| matches!(b, b'.' | b'e' | b'E'))
}

fn integer(value: Value, strict: bool) -> Option<Value> {
    let normalized = match value {
        Value::Number(n) if is_integer_text(&n.to_string()) => return Some(Value::Number(n)),
        Value::Number(n) if !strict => {
            let value = n.as_f64()?;
            if !(i64::MIN as f64..-(i64::MIN as f64)).contains(&value) || value.fract() != 0.0 {
                return None;
            }
            return Some(Value::from(value as i64));
        }
        Value::Bool(b) if !strict => return Some(Value::from(i64::from(b))),
        Value::String(s) if !strict => scalar::integer_text(&s)?,
        _ => return None,
    };
    Number::from_str(&normalized).ok().map(Value::Number)
}

pub fn decode_binary(value: &str) -> Option<Vec<u8>> {
    let unpadded = value.trim_end_matches('=');
    let padding = value.len() - unpadded.len();
    let expected_padding = (4 - unpadded.len() % 4) % 4;
    if padding > 2 || padding > expected_padding {
        return None;
    }
    URL_SAFE_NO_PAD
        .decode(unpadded)
        .or_else(|_| STANDARD_NO_PAD.decode(unpadded))
        .ok()
}

#[cfg(test)]
mod tests;
