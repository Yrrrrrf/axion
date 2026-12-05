//! Zero-codegen Protobuf3 wire encoder and decoder driven by [`ProtoPlan`].
//!
//! Converts directly between binary Protobuf frames and Axion's normalized JSON records,
//! honoring proto3 implicit presence (`Plain`), explicit presence (`Optional`), packed
//! repeated scalars, `map<string, string>`, and `google.protobuf.Value`.

use crate::error::status_from_code;
use axion_db::{
    contract::ErrorCode,
    proto::{ProtoCardinality, ProtoEnum, ProtoField, ProtoMessage, ProtoPlan, ProtoScalar},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::{Buf, BufMut, Bytes, BytesMut};
use prost::Message as _;
use serde_json::{Map, Number, Value};
use std::collections::HashMap;
use tonic::Status;

const WIRE_VARINT: u32 = 0;
const WIRE_64BIT: u32 = 1;
const WIRE_LEN: u32 = 2;
const WIRE_32BIT: u32 = 5;

/// Indexed lookup tables built once per generation from a [`ProtoPlan`].
#[derive(Debug, Clone)]
pub(crate) struct WireSchema {
    messages: HashMap<String, IndexedMessage>,
    enums: HashMap<String, IndexedEnum>,
}

#[derive(Debug, Clone)]
struct IndexedMessage {
    raw: ProtoMessage,
    by_tag: HashMap<u32, usize>,
}

#[derive(Debug, Clone)]
struct IndexedEnum {
    by_tag: HashMap<i32, Option<String>>,
    by_value: HashMap<String, i32>,
}

impl WireSchema {
    pub(crate) fn from_plan(plan: &ProtoPlan) -> Self {
        let mut messages = HashMap::with_capacity(plan.messages.len());
        for msg in &plan.messages {
            let by_tag = msg
                .fields
                .iter()
                .enumerate()
                .map(|(idx, f)| (f.tag, idx))
                .collect();
            messages.insert(
                msg.name.clone(),
                IndexedMessage {
                    raw: msg.clone(),
                    by_tag,
                },
            );
        }

        let mut enums = HashMap::with_capacity(plan.enums.len());
        for en in &plan.enums {
            enums.insert(en.name.clone(), IndexedEnum::from_proto(en));
        }

        Self { messages, enums }
    }

    /// Decode a binary Protobuf message of type `message_name` into a JSON object keyed by `wire_key`.
    pub(crate) fn decode_message(
        &self,
        message_name: &str,
        mut bytes: &[u8],
    ) -> Result<Map<String, Value>, Status> {
        let msg = self.messages.get(message_name).ok_or_else(|| {
            status_from_code(
                ErrorCode::Internal,
                format!("Unknown Protobuf message `{message_name}`"),
            )
        })?;

        let mut out = Map::new();
        while !bytes.is_empty() {
            let key = read_varint(&mut bytes)?;
            let tag = u32::try_from(key >> 3).map_err(|_| bad_wire("field tag overflow"))?;
            let wire_type = (key & 0x07) as u32;
            if tag == 0 {
                return Err(bad_wire("field tag 0 is invalid"));
            }
            let Some(&field_idx) = msg.by_tag.get(&tag) else {
                skip_value(&mut bytes, wire_type)?;
                continue;
            };
            let field = &msg.raw.fields[field_idx];
            self.decode_field(field, wire_type, &mut bytes, &mut out)?;
        }

        // Apply proto3 defaults for non-optional (`Plain`) fields omitted on the wire.
        for field in &msg.raw.fields {
            if out.contains_key(&field.wire_key) {
                continue;
            }
            match field.cardinality {
                ProtoCardinality::Repeated => {
                    out.insert(field.wire_key.clone(), Value::Array(Vec::new()));
                }
                ProtoCardinality::Plain => match &field.scalar {
                    ProtoScalar::Int32 | ProtoScalar::Int64 | ProtoScalar::UInt64 => {
                        out.insert(field.wire_key.clone(), Value::from(0));
                    }
                    ProtoScalar::Double => {
                        out.insert(field.wire_key.clone(), Value::from(0.0));
                    }
                    ProtoScalar::Bool => {
                        out.insert(field.wire_key.clone(), Value::Bool(false));
                    }
                    ProtoScalar::String | ProtoScalar::Bytes => {
                        out.insert(field.wire_key.clone(), Value::String(String::new()));
                    }
                    ProtoScalar::StringMap => {
                        out.insert(field.wire_key.clone(), Value::Object(Map::new()));
                    }
                    ProtoScalar::Enum(_) | ProtoScalar::Message(_) | ProtoScalar::JsonValue => {}
                },
                ProtoCardinality::Optional => {}
            }
        }

        Ok(out)
    }

    fn decode_field(
        &self,
        field: &ProtoField,
        wire_type: u32,
        bytes: &mut &[u8],
        out: &mut Map<String, Value>,
    ) -> Result<(), Status> {
        if field.scalar == ProtoScalar::StringMap {
            if wire_type != WIRE_LEN {
                return Err(bad_wire("map entry expects length-delimited wire type"));
            }
            let entry = read_bytes(bytes)?;
            let (k, v) = decode_map_entry(entry)?;
            let map = out
                .entry(field.wire_key.clone())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Value::Object(obj) = map {
                obj.insert(k, Value::String(v));
            }
            return Ok(());
        }

        if field.cardinality == ProtoCardinality::Repeated {
            let arr = out
                .entry(field.wire_key.clone())
                .or_insert_with(|| Value::Array(Vec::new()));
            let Value::Array(items) = arr else {
                return Err(bad_wire("expected array accumulator"));
            };
            // Packed repeated numeric/bool/enum representation.
            if wire_type == WIRE_LEN && is_packable(&field.scalar) {
                let mut packed = read_bytes(bytes)?;
                while !packed.is_empty() {
                    let elem_wt = expected_wire_type(&field.scalar);
                    if let Some(v) = self.decode_scalar(&field.scalar, elem_wt, &mut packed)? {
                        items.push(v);
                    }
                }
                return Ok(());
            }
            if let Some(v) = self.decode_scalar(&field.scalar, wire_type, bytes)? {
                items.push(v);
            }
            return Ok(());
        }

        if let Some(val) = self.decode_scalar(&field.scalar, wire_type, bytes)? {
            out.insert(field.wire_key.clone(), val);
        }
        Ok(())
    }

    fn decode_scalar(
        &self,
        scalar: &ProtoScalar,
        wire_type: u32,
        bytes: &mut &[u8],
    ) -> Result<Option<Value>, Status> {
        match scalar {
            ProtoScalar::Int32 => {
                expect_wire(wire_type, WIRE_VARINT)?;
                let v = read_varint(bytes)? as i32;
                Ok(Some(Value::from(v)))
            }
            ProtoScalar::Int64 => {
                expect_wire(wire_type, WIRE_VARINT)?;
                let v = read_varint(bytes)? as i64;
                Ok(Some(Value::from(v)))
            }
            ProtoScalar::UInt64 => {
                expect_wire(wire_type, WIRE_VARINT)?;
                let v = read_varint(bytes)?;
                Ok(Some(Value::from(v)))
            }
            ProtoScalar::Bool => {
                expect_wire(wire_type, WIRE_VARINT)?;
                let v = read_varint(bytes)? != 0;
                Ok(Some(Value::Bool(v)))
            }
            ProtoScalar::Double => {
                expect_wire(wire_type, WIRE_64BIT)?;
                if bytes.len() < 8 {
                    return Err(bad_wire("truncated 64-bit float"));
                }
                let f = bytes.get_f64_le();
                let num = Number::from_f64(f)
                    .ok_or_else(|| bad_wire("non-finite float is not valid JSON"))?;
                Ok(Some(Value::Number(num)))
            }
            ProtoScalar::String => {
                expect_wire(wire_type, WIRE_LEN)?;
                let slice = read_bytes(bytes)?;
                let s = std::str::from_utf8(slice)
                    .map_err(|_| bad_wire("invalid UTF-8 in string field"))?;
                Ok(Some(Value::String(s.to_owned())))
            }
            ProtoScalar::Bytes => {
                expect_wire(wire_type, WIRE_LEN)?;
                let slice = read_bytes(bytes)?;
                Ok(Some(Value::String(URL_SAFE_NO_PAD.encode(slice))))
            }
            ProtoScalar::Enum(enum_name) => {
                expect_wire(wire_type, WIRE_VARINT)?;
                let tag = read_varint(bytes)? as i32;
                if tag == 0 {
                    return Ok(None);
                }
                let en = self
                    .enums
                    .get(enum_name)
                    .ok_or_else(|| bad_wire("unknown enum type"))?;
                let val = en
                    .by_tag
                    .get(&tag)
                    .and_then(|v| v.clone())
                    .ok_or_else(|| bad_wire("unknown enum variant tag"))?;
                Ok(Some(Value::String(val)))
            }
            ProtoScalar::Message(nested_name) => {
                expect_wire(wire_type, WIRE_LEN)?;
                let slice = read_bytes(bytes)?;
                let nested = self.decode_message(nested_name, slice)?;
                Ok(Some(Value::Object(nested)))
            }
            ProtoScalar::JsonValue => {
                expect_wire(wire_type, WIRE_LEN)?;
                let slice = read_bytes(bytes)?;
                let pv = prost_types::Value::decode(slice)
                    .map_err(|e| bad_wire(&format!("invalid google.protobuf.Value: {e}")))?;
                Ok(Some(prost_value_to_json(pv)))
            }
            ProtoScalar::StringMap => Err(bad_wire("unexpected nested StringMap")),
        }
    }

    /// Encode a JSON object (keyed by `wire_key`) into binary Protobuf bytes for `message_name`.
    pub(crate) fn encode_message(
        &self,
        message_name: &str,
        obj: &Map<String, Value>,
    ) -> Result<Bytes, Status> {
        let mut buf = BytesMut::new();
        self.encode_message_into(message_name, obj, &mut buf)?;
        Ok(buf.freeze())
    }

    fn encode_message_into(
        &self,
        message_name: &str,
        obj: &Map<String, Value>,
        buf: &mut BytesMut,
    ) -> Result<(), Status> {
        let msg = self.messages.get(message_name).ok_or_else(|| {
            status_from_code(
                ErrorCode::Internal,
                format!("Unknown Protobuf message `{message_name}`"),
            )
        })?;

        for field in &msg.raw.fields {
            let Some(value) = obj.get(&field.wire_key) else {
                continue;
            };
            if value.is_null() && field.scalar != ProtoScalar::JsonValue {
                continue;
            }
            self.encode_field(field, value, buf)?;
        }
        Ok(())
    }

    fn encode_field(
        &self,
        field: &ProtoField,
        value: &Value,
        buf: &mut BytesMut,
    ) -> Result<(), Status> {
        let is_plain = field.cardinality == ProtoCardinality::Plain;

        if field.scalar == ProtoScalar::StringMap {
            if let Value::Object(entries) = value {
                for (k, v) in entries {
                    let s = match v {
                        Value::String(s) => s.as_str(),
                        other => &other.to_string(),
                    };
                    let mut entry = BytesMut::new();
                    if !k.is_empty() {
                        write_key(&mut entry, 1, WIRE_LEN);
                        write_bytes(&mut entry, k.as_bytes());
                    }
                    if !s.is_empty() {
                        write_key(&mut entry, 2, WIRE_LEN);
                        write_bytes(&mut entry, s.as_bytes());
                    }
                    write_key(buf, field.tag, WIRE_LEN);
                    write_bytes(buf, &entry);
                }
            }
            return Ok(());
        }

        if field.cardinality == ProtoCardinality::Repeated {
            let Value::Array(items) = value else {
                return Ok(());
            };
            if items.is_empty() {
                return Ok(());
            }
            if is_packable(&field.scalar) {
                let mut packed = BytesMut::new();
                for item in items {
                    self.encode_packed_scalar(&field.scalar, item, &mut packed)?;
                }
                write_key(buf, field.tag, WIRE_LEN);
                write_bytes(buf, &packed);
            } else {
                for item in items {
                    self.encode_single_scalar(field.tag, &field.scalar, false, item, buf)?;
                }
            }
            return Ok(());
        }

        self.encode_single_scalar(field.tag, &field.scalar, is_plain, value, buf)
    }

    fn encode_single_scalar(
        &self,
        tag: u32,
        scalar: &ProtoScalar,
        omit_default: bool,
        value: &Value,
        buf: &mut BytesMut,
    ) -> Result<(), Status> {
        match scalar {
            ProtoScalar::Int32 => {
                let n = json_to_i64(value)? as i32;
                if omit_default && n == 0 {
                    return Ok(());
                }
                write_key(buf, tag, WIRE_VARINT);
                // Protobuf int32 negative numbers sign-extend to 64-bit varint.
                write_varint(buf, (n as i64) as u64);
            }
            ProtoScalar::Int64 => {
                let n = json_to_i64(value)?;
                if omit_default && n == 0 {
                    return Ok(());
                }
                write_key(buf, tag, WIRE_VARINT);
                write_varint(buf, n as u64);
            }
            ProtoScalar::UInt64 => {
                let n = json_to_u64(value)?;
                if omit_default && n == 0 {
                    return Ok(());
                }
                write_key(buf, tag, WIRE_VARINT);
                write_varint(buf, n);
            }
            ProtoScalar::Bool => {
                let b = value
                    .as_bool()
                    .ok_or_else(|| bad_encode("expected boolean"))?;
                if omit_default && !b {
                    return Ok(());
                }
                write_key(buf, tag, WIRE_VARINT);
                write_varint(buf, u64::from(b));
            }
            ProtoScalar::Double => {
                let f = value
                    .as_f64()
                    .ok_or_else(|| bad_encode("expected number"))?;
                if omit_default && f == 0.0 && f.is_sign_positive() {
                    return Ok(());
                }
                write_key(buf, tag, WIRE_64BIT);
                buf.put_f64_le(f);
            }
            ProtoScalar::String => {
                let s = match value {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                if omit_default && s.is_empty() {
                    return Ok(());
                }
                write_key(buf, tag, WIRE_LEN);
                write_bytes(buf, s.as_bytes());
            }
            ProtoScalar::Bytes => {
                let raw = match value {
                    Value::String(s) => decode_base64_any(s)?,
                    _ => return Err(bad_encode("expected base64 string for binary column")),
                };
                if omit_default && raw.is_empty() {
                    return Ok(());
                }
                write_key(buf, tag, WIRE_LEN);
                write_bytes(buf, &raw);
            }
            ProtoScalar::Enum(enum_name) => {
                let s = value
                    .as_str()
                    .ok_or_else(|| bad_encode("expected string for enum"))?;
                let en = self
                    .enums
                    .get(enum_name)
                    .ok_or_else(|| bad_encode("unknown enum"))?;
                let code = en.by_value.get(s).copied().unwrap_or(0);
                if omit_default && code == 0 {
                    return Ok(());
                }
                write_key(buf, tag, WIRE_VARINT);
                write_varint(buf, (code as i64) as u64);
            }
            ProtoScalar::Message(nested_name) => {
                let obj = value
                    .as_object()
                    .ok_or_else(|| bad_encode("expected JSON object for nested message"))?;
                let mut nested = BytesMut::new();
                self.encode_message_into(nested_name, obj, &mut nested)?;
                write_key(buf, tag, WIRE_LEN);
                write_bytes(buf, &nested);
            }
            ProtoScalar::JsonValue => {
                let pv = json_to_prost_value(value);
                let mut nested = BytesMut::with_capacity(pv.encoded_len());
                pv.encode(&mut nested)
                    .map_err(|e| bad_encode(&e.to_string()))?;
                write_key(buf, tag, WIRE_LEN);
                write_bytes(buf, &nested);
            }
            ProtoScalar::StringMap => {}
        }
        Ok(())
    }

    fn encode_packed_scalar(
        &self,
        scalar: &ProtoScalar,
        value: &Value,
        buf: &mut BytesMut,
    ) -> Result<(), Status> {
        match scalar {
            ProtoScalar::Int32 => {
                let n = json_to_i64(value)? as i32;
                write_varint(buf, (n as i64) as u64);
            }
            ProtoScalar::Int64 => write_varint(buf, json_to_i64(value)? as u64),
            ProtoScalar::UInt64 => write_varint(buf, json_to_u64(value)?),
            ProtoScalar::Bool => {
                let b = value
                    .as_bool()
                    .ok_or_else(|| bad_encode("expected boolean"))?;
                write_varint(buf, u64::from(b));
            }
            ProtoScalar::Double => {
                let f = value
                    .as_f64()
                    .ok_or_else(|| bad_encode("expected number"))?;
                buf.put_f64_le(f);
            }
            ProtoScalar::Enum(enum_name) => {
                let s = value
                    .as_str()
                    .ok_or_else(|| bad_encode("expected enum string"))?;
                let code = self
                    .enums
                    .get(enum_name)
                    .and_then(|e| e.by_value.get(s))
                    .copied()
                    .unwrap_or(0);
                write_varint(buf, (code as i64) as u64);
            }
            _ => return Err(bad_encode("non-packable type in packed encoder")),
        }
        Ok(())
    }
}

impl IndexedEnum {
    fn from_proto(en: &ProtoEnum) -> Self {
        let mut by_tag = HashMap::with_capacity(en.variants.len());
        let mut by_value = HashMap::with_capacity(en.variants.len());
        for (_, tag, wire_val) in &en.variants {
            by_tag.insert(*tag, wire_val.clone());
            if let Some(val) = wire_val {
                by_value.insert(val.clone(), *tag);
            }
        }
        Self { by_tag, by_value }
    }
}

fn is_packable(scalar: &ProtoScalar) -> bool {
    matches!(
        scalar,
        ProtoScalar::Int32
            | ProtoScalar::Int64
            | ProtoScalar::UInt64
            | ProtoScalar::Bool
            | ProtoScalar::Double
            | ProtoScalar::Enum(_)
    )
}

fn expected_wire_type(scalar: &ProtoScalar) -> u32 {
    match scalar {
        ProtoScalar::Double => WIRE_64BIT,
        ProtoScalar::Int32
        | ProtoScalar::Int64
        | ProtoScalar::UInt64
        | ProtoScalar::Bool
        | ProtoScalar::Enum(_) => WIRE_VARINT,
        _ => WIRE_LEN,
    }
}

fn expect_wire(found: u32, expected: u32) -> Result<(), Status> {
    if found == expected {
        Ok(())
    } else {
        Err(bad_wire("wire type mismatch"))
    }
}

fn bad_wire(msg: &str) -> Status {
    status_from_code(ErrorCode::InvalidArgument, format!("Invalid Protobuf payload: {msg}"))
}

fn bad_encode(msg: &str) -> Status {
    status_from_code(ErrorCode::Internal, format!("Protobuf encode error: {msg}"))
}

fn read_varint(bytes: &mut &[u8]) -> Result<u64, Status> {
    let mut result = 0u64;
    let mut shift = 0u32;
    while !bytes.is_empty() {
        let byte = bytes[0];
        *bytes = &bytes[1..];
        result |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(result);
        }
        shift += 7;
        if shift >= 64 {
            return Err(bad_wire("varint exceeds 64 bits"));
        }
    }
    Err(bad_wire("truncated varint"))
}

fn read_bytes<'a>(bytes: &mut &'a [u8]) -> Result<&'a [u8], Status> {
    let len = usize::try_from(read_varint(bytes)?).map_err(|_| bad_wire("length overflow"))?;
    if bytes.len() < len {
        return Err(bad_wire("truncated length-delimited field"));
    }
    let (head, tail) = bytes.split_at(len);
    *bytes = tail;
    Ok(head)
}

fn skip_value(bytes: &mut &[u8], wire_type: u32) -> Result<(), Status> {
    match wire_type {
        WIRE_VARINT => {
            read_varint(bytes)?;
            Ok(())
        }
        WIRE_64BIT => {
            if bytes.len() < 8 {
                return Err(bad_wire("truncated 64-bit value"));
            }
            *bytes = &bytes[8..];
            Ok(())
        }
        WIRE_LEN => {
            read_bytes(bytes)?;
            Ok(())
        }
        WIRE_32BIT => {
            if bytes.len() < 4 {
                return Err(bad_wire("truncated 32-bit value"));
            }
            *bytes = &bytes[4..];
            Ok(())
        }
        _ => Err(bad_wire("unsupported Protobuf wire type")),
    }
}

fn decode_map_entry(mut bytes: &[u8]) -> Result<(String, String), Status> {
    let mut key = String::new();
    let mut val = String::new();
    while !bytes.is_empty() {
        let k = read_varint(&mut bytes)?;
        let tag = (k >> 3) as u32;
        let wt = (k & 0x07) as u32;
        match tag {
            1 => {
                expect_wire(wt, WIRE_LEN)?;
                key = std::str::from_utf8(read_bytes(&mut bytes)?)
                    .map_err(|_| bad_wire("invalid UTF-8 map key"))?
                    .to_owned();
            }
            2 => {
                expect_wire(wt, WIRE_LEN)?;
                val = std::str::from_utf8(read_bytes(&mut bytes)?)
                    .map_err(|_| bad_wire("invalid UTF-8 map value"))?
                    .to_owned();
            }
            _ => skip_value(&mut bytes, wt)?,
        }
    }
    Ok((key, val))
}

fn write_key(buf: &mut BytesMut, tag: u32, wire_type: u32) {
    write_varint(buf, (u64::from(tag) << 3) | u64::from(wire_type));
}

fn write_varint(buf: &mut BytesMut, mut val: u64) {
    while val >= 0x80 {
        buf.put_u8((val as u8) | 0x80);
        val >>= 7;
    }
    buf.put_u8(val as u8);
}

fn write_bytes(buf: &mut BytesMut, slice: &[u8]) {
    write_varint(buf, slice.len() as u64);
    buf.put_slice(slice);
}

fn json_to_i64(v: &Value) -> Result<i64, Status> {
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
        .ok_or_else(|| bad_encode("expected signed integer"))
}

fn json_to_u64(v: &Value) -> Result<u64, Status> {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
        .ok_or_else(|| bad_encode("expected unsigned integer"))
}

fn decode_base64_any(s: &str) -> Result<Vec<u8>, Status> {
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE};
    URL_SAFE_NO_PAD
        .decode(s)
        .or_else(|_| URL_SAFE.decode(s))
        .or_else(|_| STANDARD.decode(s))
        .or_else(|_| STANDARD_NO_PAD.decode(s))
        .map_err(|_| bad_encode("invalid base64 binary value"))
}

pub(crate) fn prost_value_to_json(val: prost_types::Value) -> Value {
    use prost_types::value::Kind;
    match val.kind {
        None | Some(Kind::NullValue(_)) => Value::Null,
        Some(Kind::BoolValue(b)) => Value::Bool(b),
        Some(Kind::NumberValue(n)) => Number::from_f64(n).map_or(Value::Null, Value::Number),
        Some(Kind::StringValue(s)) => Value::String(s),
        Some(Kind::ListValue(list)) => {
            Value::Array(list.values.into_iter().map(prost_value_to_json).collect())
        }
        Some(Kind::StructValue(st)) => Value::Object(
            st.fields
                .into_iter()
                .map(|(k, v)| (k, prost_value_to_json(v)))
                .collect(),
        ),
    }
}

pub(crate) fn json_to_prost_value(val: &Value) -> prost_types::Value {
    use prost_types::value::Kind;
    let kind = match val {
        Value::Null => Kind::NullValue(0),
        Value::Bool(b) => Kind::BoolValue(*b),
        Value::Number(n) => match n.as_f64() {
            Some(f) => Kind::NumberValue(f),
            None => Kind::StringValue(n.to_string()),
        },
        Value::String(s) => Kind::StringValue(s.clone()),
        Value::Array(items) => Kind::ListValue(prost_types::ListValue {
            values: items.iter().map(json_to_prost_value).collect(),
        }),
        Value::Object(map) => Kind::StructValue(prost_types::Struct {
            fields: map
                .iter()
                .map(|(k, v)| (k.clone(), json_to_prost_value(v)))
                .collect(),
        }),
    };
    prost_types::Value { kind: Some(kind) }
}
