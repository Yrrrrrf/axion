//! PostgreSQL values as JSON: which columns need decoding, and the decoders.

use crate::error::Result;
use axion_db::{
    contract::{LogicalType, Resource},
    engine::EngineError,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE};
use serde_json::Value;

pub(crate) fn type_needs_value_decode(tp: &LogicalType) -> bool {
    match tp.kind.as_str() {
        "decimal" | "binary" | "duration" => true,
        "array" | "set" => tp.element.as_deref().is_some_and(type_needs_value_decode),
        "object" => {
            tp.fields.iter().any(|(_, t)| type_needs_value_decode(t))
                || tp
                    .additional_type
                    .as_deref()
                    .is_some_and(type_needs_value_decode)
        }
        "tuple" => tp.items.iter().any(type_needs_value_decode),
        "union" => tp.variants.iter().any(type_needs_value_decode),
        _ => false,
    }
}

/// True when Rust-side `decode_record` is required for `RawJson` reads (`decimal` needs exact
/// Contract 1.1 `NaN` rejection & exponent normalization, `duration` needs interval decoding, and
/// nested types may contain `decimal`/`binary`/`duration`). Top-level `binary` columns are
/// decoded in SQL via `ResourceMeta::select_list` (byte-identical to `base64::URL_SAFE`).
pub(crate) fn resource_needs_rust_decode(resource: &Resource) -> bool {
    resource
        .columns
        .iter()
        .any(|c| match c.logical_type.kind.as_str() {
            "binary" => false,
            "decimal" | "duration" => true,
            _ => type_needs_value_decode(&c.logical_type),
        })
}

/// True when `to_jsonb` row outputs (used by `create`/`update` RETURNING or embedded reads) need
/// Rust-side `decode_record`.
pub(crate) fn resource_needs_value_decode(resource: &Resource) -> bool {
    resource
        .columns
        .iter()
        .any(|c| type_needs_value_decode(&c.logical_type))
}

pub(crate) fn decode_record_if_needed(
    value: Value,
    resource: &Resource,
    needs_post_decode: bool,
) -> Result<Value> {
    if !needs_post_decode {
        return Ok(value);
    }
    decode_record(value, resource)
}

fn decode_record(value: Value, resource: &Resource) -> Result<Value> {
    let Value::Object(mut record) = value else {
        return Err(EngineError::invalid_record("Expected PostgreSQL record"));
    };
    for c in &resource.columns {
        if let Some(v) = record.get_mut(&c.name) {
            *v = decode_column(std::mem::take(v), &c.logical_type)?;
        }
    }
    Ok(Value::Object(record))
}

pub(crate) fn decode_column(value: Value, tp: &LogicalType) -> Result<Value> {
    match (tp.kind.as_str(), value) {
        ("decimal", Value::Number(n)) => Ok(Value::String(n.to_string())),
        ("binary", Value::String(s)) => Ok(Value::String(URL_SAFE.encode(decode_bytea(&s)?))),
        ("duration", Value::String(s)) => decode_interval(&s),
        ("array", Value::Array(items)) => {
            let tp = tp
                .element
                .as_deref()
                .ok_or_else(|| EngineError::invalid_record("Missing array element type"))?;
            Ok(Value::Array(
                items
                    .into_iter()
                    .map(|v| decode_column(v, tp))
                    .collect::<Result<_>>()?,
            ))
        }
        ("object", Value::Object(mut fields)) => {
            for (name, tp) in &tp.fields {
                if let Some(v) = fields.get_mut(name) {
                    *v = decode_column(std::mem::take(v), tp)?;
                }
            }
            Ok(Value::Object(fields))
        }
        (_, value) => Ok(value),
    }
}

fn decode_bytea(value: &str) -> Result<Vec<u8>> {
    let err = || EngineError::invalid_record("Invalid PostgreSQL bytea value");
    if let Some(hex) = value.strip_prefix("\\x") {
        let bytes = hex.as_bytes();
        let (chunks, remainder) = bytes.as_chunks::<2>();
        if !remainder.is_empty() {
            return Err(err());
        }
        return chunks
            .iter()
            .map(|pair| {
                let a = (pair[0] as char).to_digit(16).ok_or_else(err)?;
                let b = (pair[1] as char).to_digit(16).ok_or_else(err)?;
                Ok((a * 16 + b) as u8)
            })
            .collect();
    }
    let mut bytes = value.bytes();
    let mut out = Vec::new();
    while let Some(b) = bytes.next() {
        if b != b'\\' {
            out.push(b);
            continue;
        }
        match bytes.next() {
            Some(b'\\') => out.push(b'\\'),
            Some(a @ b'0'..=b'3') => {
                let b = bytes
                    .next()
                    .filter(|b| matches!(b, b'0'..=b'7'))
                    .ok_or_else(err)?;
                let c = bytes
                    .next()
                    .filter(|b| matches!(b, b'0'..=b'7'))
                    .ok_or_else(err)?;
                out.push((a - b'0') * 64 + (b - b'0') * 8 + (c - b'0'));
            }
            _ => return Err(err()),
        }
    }
    Ok(out)
}

pub(crate) fn duration_json(months: i64, days: i64, micros: i64) -> Result<Value> {
    let days = i128::from(days) + i128::from(months / 12) * 365 + i128::from(months % 12) * 30;
    let total = days * 86_400_000_000 + i128::from(micros);
    let abs = total.abs();
    let days = abs / 86_400_000_000;
    let seconds = abs / 1_000_000 % 86_400;
    let remainder = abs % 1_000_000;
    let mut iso = if total < 0 {
        "-P".into()
    } else {
        "P".to_owned()
    };
    if days != 0 {
        iso.push_str(&format!("{days}D"));
    }
    if seconds != 0 || remainder != 0 || days == 0 {
        iso.push('T');
        if seconds / 3600 != 0 {
            iso.push_str(&format!("{}H", seconds / 3600));
        }
        if seconds % 3600 / 60 != 0 {
            iso.push_str(&format!("{}M", seconds % 3600 / 60));
        }
        if remainder != 0 {
            iso.push_str(&format!("{}.{remainder:06}S", seconds % 60));
        } else if seconds % 60 != 0 || seconds == 0 {
            iso.push_str(&format!("{}S", seconds % 60));
        }
    }
    Ok(Value::String(iso))
}

pub(crate) fn decode_interval(text: &str) -> Result<Value> {
    let mut parts = text.split_ascii_whitespace().peekable();
    let mut months = 0i64;
    let mut days = 0i64;
    let mut micros = 0i64;
    let err = || EngineError::invalid_record("Invalid PostgreSQL interval output");
    if text.starts_with('P') || text.starts_with("-P") {
        return axion_db::validation::duration_to_micros(&Value::String(text.into()))
            .map(|_| Value::String(text.into()))
            .ok_or_else(err);
    }
    if parts.peek() == Some(&"@") {
        parts.next();
    }
    while let Some(part) = parts.next() {
        if part == "ago" {
            months = months.checked_neg().ok_or_else(err)?;
            days = days.checked_neg().ok_or_else(err)?;
            micros = micros.checked_neg().ok_or_else(err)?;
        } else if part.contains(':') {
            let negative = part.starts_with('-');
            let mut clock = part.trim_start_matches(['-', '+']).split(':');
            let h = clock
                .next()
                .and_then(|n| n.parse::<i64>().ok())
                .ok_or_else(err)?;
            let m = clock
                .next()
                .and_then(|n| n.parse::<i64>().ok())
                .ok_or_else(err)?;
            let sec = clock.next().ok_or_else(err)?;
            let (sec, fract) = sec.split_once('.').unwrap_or((sec, ""));
            let s = sec.parse::<i64>().map_err(|_| err())?;
            if clock.next().is_some()
                || !(0..60).contains(&m)
                || !(0..60).contains(&s)
                || fract.len() > 6
                || !fract.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(err());
            }
            let fraction = fract
                .bytes()
                .chain(std::iter::repeat(b'0'))
                .take(6)
                .fold(0i64, |n, b| n * 10 + i64::from(b - b'0'));
            let us = h
                .checked_mul(3_600_000_000)
                .and_then(|n| n.checked_add((m * 60 + s) * 1_000_000 + fraction))
                .ok_or_else(err)?;
            micros = micros
                .checked_add(if negative { -us } else { us })
                .ok_or_else(err)?;
        } else {
            let unit = parts.next().ok_or_else(err)?;
            let as_int = || part.parse::<i64>().map_err(|_| err());
            match unit {
                "year" | "years" => {
                    months = months
                        .checked_add(as_int()?.checked_mul(12).ok_or_else(err)?)
                        .ok_or_else(err)?;
                }
                "mon" | "mons" => {
                    months = months.checked_add(as_int()?).ok_or_else(err)?;
                }
                "day" | "days" => {
                    days = days.checked_add(as_int()?).ok_or_else(err)?;
                }
                "hour" | "hours" | "min" | "mins" | "sec" | "secs" => {
                    let value = part.parse::<f64>().map_err(|_| err())?;
                    let factor = match unit {
                        "hour" | "hours" => 3_600_000_000.0,
                        "min" | "mins" => 60_000_000.0,
                        _ => 1_000_000.0,
                    };
                    micros = micros
                        .checked_add((value * factor).round() as i64)
                        .ok_or_else(err)?;
                }
                _ => return Err(err()),
            }
        }
    }
    duration_json(months, days, micros)
}
