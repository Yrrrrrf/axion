//! `prost_types::FileDescriptorSet` builder for `grpc.reflection.v1` and tooling inspection.

use axion_db::proto::{ProtoCardinality, ProtoMessage, ProtoPlan, ProtoScalar};
use bytes::Bytes;
use prost::Message as _;
use prost_types::{
    DescriptorProto, EnumDescriptorProto, EnumValueDescriptorProto, FieldDescriptorProto,
    FileDescriptorProto, FileDescriptorSet, MethodDescriptorProto, OneofDescriptorProto,
    ServiceDescriptorProto,
    field_descriptor_proto::{Label, Type},
};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub(crate) struct ReflectionIndex {
    pub files_by_name: HashMap<String, Bytes>,
    pub file_by_symbol: HashMap<String, String>,
    pub services: Vec<String>,
    pub descriptor_set: FileDescriptorSet,
}

impl ReflectionIndex {
    pub(crate) fn build(
        plan: &ProtoPlan,
        enable_engine: bool,
        enable_typed: bool,
        enable_health: bool,
        enable_reflection: bool,
    ) -> Self {
        let mut files = Vec::new();
        let mut services = Vec::new();

        if plan.needs_struct_import && enable_typed {
            files.push(google_struct_file_descriptor());
        }
        if enable_health {
            files.push(health_file_descriptor());
            services.push("grpc.health.v1.Health".into());
        }
        if enable_engine {
            files.push(engine_file_descriptor());
            services.push("axion.v1.EngineService".into());
        }
        if enable_typed && (!plan.services.is_empty() || !plan.messages.is_empty()) {
            let file = plan_file_descriptor(plan);
            for svc in &plan.services {
                let fqn = if plan.package.is_empty() {
                    svc.name.clone()
                } else {
                    format!("{}.{}", plan.package, svc.name)
                };
                services.push(fqn);
            }
            files.push(file);
        }
        if enable_reflection {
            services.push("grpc.reflection.v1.ServerReflection".into());
        }

        let mut files_by_name = HashMap::new();
        let mut file_by_symbol = HashMap::new();
        for file in &files {
            let file_name = file.name.clone().unwrap_or_default();
            let pkg = file.package.clone().unwrap_or_default();
            let qualify = |name: &str| {
                if pkg.is_empty() {
                    name.to_owned()
                } else {
                    format!("{pkg}.{name}")
                }
            };
            for msg in &file.message_type {
                if let Some(n) = &msg.name {
                    file_by_symbol.insert(qualify(n), file_name.clone());
                }
            }
            for en in &file.enum_type {
                if let Some(n) = &en.name {
                    file_by_symbol.insert(qualify(n), file_name.clone());
                }
            }
            for svc in &file.service {
                if let Some(sn) = &svc.name {
                    let svc_fqn = qualify(sn);
                    file_by_symbol.insert(svc_fqn.clone(), file_name.clone());
                    for m in &svc.method {
                        if let Some(mn) = &m.name {
                            file_by_symbol.insert(format!("{svc_fqn}.{mn}"), file_name.clone());
                        }
                    }
                }
            }
            let encoded = Bytes::from(file.encode_to_vec());
            files_by_name.insert(file_name, encoded);
        }

        Self {
            files_by_name,
            file_by_symbol,
            services,
            descriptor_set: FileDescriptorSet { file: files },
        }
    }
}

fn plan_file_descriptor(plan: &ProtoPlan) -> FileDescriptorProto {
    let pkg_prefix = if plan.package.is_empty() {
        String::new()
    } else {
        format!(".{}", plan.package)
    };

    let enum_type = plan
        .enums
        .iter()
        .map(|en| EnumDescriptorProto {
            name: Some(en.name.clone()),
            value: en
                .variants
                .iter()
                .map(|(v_name, tag, _)| EnumValueDescriptorProto {
                    name: Some(v_name.clone()),
                    number: Some(*tag),
                    options: None,
                })
                .collect(),
            options: None,
            reserved_range: en
                .reserved_tags
                .iter()
                .map(|&t| prost_types::enum_descriptor_proto::EnumReservedRange {
                    start: Some(t),
                    end: Some(t),
                })
                .collect(),
            reserved_name: en.reserved_names.clone(),
        })
        .collect();

    let message_type = plan
        .messages
        .iter()
        .map(|m| build_message_descriptor(m, &pkg_prefix))
        .collect();

    let service = plan
        .services
        .iter()
        .map(|svc| ServiceDescriptorProto {
            name: Some(svc.name.clone()),
            method: svc
                .methods
                .iter()
                .map(|m| MethodDescriptorProto {
                    name: Some(m.name.clone()),
                    input_type: Some(format!("{pkg_prefix}.{}", m.input_type)),
                    output_type: Some(format!("{pkg_prefix}.{}", m.output_type)),
                    options: None,
                    client_streaming: Some(false),
                    server_streaming: Some(m.server_streaming),
                })
                .collect(),
            options: None,
        })
        .collect();

    let mut dependency = Vec::new();
    if plan.needs_struct_import {
        dependency.push("google/protobuf/struct.proto".into());
    }

    FileDescriptorProto {
        name: Some("axion/generated/schema.proto".into()),
        package: (!plan.package.is_empty()).then(|| plan.package.clone()),
        dependency,
        message_type,
        enum_type,
        service,
        syntax: Some("proto3".into()),
        ..Default::default()
    }
}

fn build_message_descriptor(msg: &ProtoMessage, pkg_prefix: &str) -> DescriptorProto {
    let mut fields = Vec::with_capacity(msg.fields.len());
    let mut oneof_decls = Vec::new();
    let mut nested_types = Vec::new();

    for field in &msg.fields {
        if field.scalar == ProtoScalar::StringMap {
            let entry_name = format!("{}Entry", to_camel(&field.proto_name, true));
            nested_types.push(DescriptorProto {
                name: Some(entry_name.clone()),
                field: vec![
                    simple_field("key", 1, Type::String, Label::Optional, None),
                    simple_field("value", 2, Type::String, Label::Optional, None),
                ],
                options: Some(prost_types::MessageOptions {
                    map_entry: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            });
            fields.push(FieldDescriptorProto {
                name: Some(field.proto_name.clone()),
                number: Some(field.tag as i32),
                label: Some(Label::Repeated as i32),
                r#type: Some(Type::Message as i32),
                type_name: Some(format!("{pkg_prefix}.{}.{entry_name}", msg.name)),
                json_name: Some(json_camel(&field.proto_name)),
                ..Default::default()
            });
            continue;
        }

        let (ty, type_name) = match &field.scalar {
            ProtoScalar::Int32 => (Type::Int32, None),
            ProtoScalar::Int64 => (Type::Int64, None),
            ProtoScalar::UInt64 => (Type::Uint64, None),
            ProtoScalar::Double => (Type::Double, None),
            ProtoScalar::Bool => (Type::Bool, None),
            ProtoScalar::String => (Type::String, None),
            ProtoScalar::Bytes => (Type::Bytes, None),
            ProtoScalar::Enum(n) => (Type::Enum, Some(format!("{pkg_prefix}.{n}"))),
            ProtoScalar::Message(n) => (Type::Message, Some(format!("{pkg_prefix}.{n}"))),
            ProtoScalar::JsonValue => (Type::Message, Some(".google.protobuf.Value".into())),
            ProtoScalar::StringMap => unreachable!(),
        };

        let is_proto3_optional =
            field.cardinality == ProtoCardinality::Optional && !field.scalar.is_message_like();
        let oneof_index = if is_proto3_optional {
            let idx = oneof_decls.len() as i32;
            oneof_decls.push(OneofDescriptorProto {
                name: Some(format!("_{}", field.proto_name)),
                options: None,
            });
            Some(idx)
        } else {
            None
        };

        let label = match field.cardinality {
            ProtoCardinality::Repeated => Label::Repeated,
            _ => Label::Optional,
        };

        fields.push(FieldDescriptorProto {
            name: Some(field.proto_name.clone()),
            number: Some(field.tag as i32),
            label: Some(label as i32),
            r#type: Some(ty as i32),
            type_name,
            json_name: Some(json_camel(&field.proto_name)),
            oneof_index,
            proto3_optional: is_proto3_optional.then_some(true),
            ..Default::default()
        });
    }

    let reserved_range = msg
        .reserved_tags
        .iter()
        .map(|&t| prost_types::descriptor_proto::ReservedRange {
            start: Some(t as i32),
            end: Some((t + 1) as i32),
        })
        .collect();

    DescriptorProto {
        name: Some(msg.name.clone()),
        field: fields,
        nested_type: nested_types,
        oneof_decl: oneof_decls,
        reserved_range,
        reserved_name: msg.reserved_names.clone(),
        ..Default::default()
    }
}

fn engine_file_descriptor() -> FileDescriptorProto {
    let empty_msg = |name: &str| DescriptorProto {
        name: Some(name.into()),
        ..Default::default()
    };
    let bytes_resp = |name: &str, field: &str| DescriptorProto {
        name: Some(name.into()),
        field: vec![simple_field(field, 1, Type::Bytes, Label::Optional, None)],
        ..Default::default()
    };

    let list_req = DescriptorProto {
        name: Some("ListRequest".into()),
        field: vec![
            simple_field("namespace", 1, Type::String, Label::Optional, None),
            simple_field("resource", 2, Type::String, Label::Optional, None),
            optional_scalar("limit", 3, Type::Uint64, 0),
            optional_scalar("offset", 4, Type::Uint64, 1),
            optional_scalar("sort", 5, Type::String, 2),
            FieldDescriptorProto {
                name: Some("filters".into()),
                number: Some(6),
                label: Some(Label::Repeated as i32),
                r#type: Some(Type::Message as i32),
                type_name: Some(".axion.v1.ListRequest.FiltersEntry".into()),
                json_name: Some("filters".into()),
                ..Default::default()
            },
            optional_scalar("cursor", 7, Type::String, 3),
        ],
        nested_type: vec![DescriptorProto {
            name: Some("FiltersEntry".into()),
            field: vec![
                simple_field("key", 1, Type::String, Label::Optional, None),
                simple_field("value", 2, Type::String, Label::Optional, None),
            ],
            options: Some(prost_types::MessageOptions {
                map_entry: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        }],
        oneof_decl: ["_limit", "_offset", "_sort", "_cursor"]
            .into_iter()
            .map(|n| OneofDescriptorProto {
                name: Some(n.into()),
                options: None,
            })
            .collect(),
        ..Default::default()
    };

    let rpc = |name: &str, inp: &str, out: &str, stream: bool| MethodDescriptorProto {
        name: Some(name.into()),
        input_type: Some(format!(".axion.v1.{inp}")),
        output_type: Some(format!(".axion.v1.{out}")),
        client_streaming: Some(false),
        server_streaming: Some(stream),
        options: None,
    };

    FileDescriptorProto {
        name: Some("axion/v1/engine.proto".into()),
        package: Some("axion.v1".into()),
        syntax: Some("proto3".into()),
        message_type: vec![
            empty_msg("GetGraphRequest"),
            DescriptorProto {
                name: Some("GetGraphResponse".into()),
                field: vec![
                    simple_field("revision", 1, Type::String, Label::Optional, None),
                    simple_field("graph_json", 2, Type::Bytes, Label::Optional, None),
                ],
                ..Default::default()
            },
            empty_msg("ReloadCacheRequest"),
            DescriptorProto {
                name: Some("ReloadCacheResponse".into()),
                field: vec![simple_field("revision", 1, Type::String, Label::Optional, None)],
                ..Default::default()
            },
            list_req,
            DescriptorProto {
                name: Some("ListResponse".into()),
                field: vec![
                    simple_field("rows_json", 1, Type::Bytes, Label::Optional, None),
                    optional_scalar("next_cursor", 2, Type::String, 0),
                ],
                oneof_decl: vec![OneofDescriptorProto {
                    name: Some("_next_cursor".into()),
                    options: None,
                }],
                ..Default::default()
            },
            bytes_resp("RecordChunk", "record_json"),
            DescriptorProto {
                name: Some("GetRequest".into()),
                field: vec![
                    simple_field("namespace", 1, Type::String, Label::Optional, None),
                    simple_field("resource", 2, Type::String, Label::Optional, None),
                    simple_field("identity_json", 3, Type::Bytes, Label::Optional, None),
                ],
                ..Default::default()
            },
            DescriptorProto {
                name: Some("CreateRequest".into()),
                field: vec![
                    simple_field("namespace", 1, Type::String, Label::Optional, None),
                    simple_field("resource", 2, Type::String, Label::Optional, None),
                    simple_field("values_json", 3, Type::Bytes, Label::Optional, None),
                ],
                ..Default::default()
            },
            DescriptorProto {
                name: Some("UpdateRequest".into()),
                field: vec![
                    simple_field("namespace", 1, Type::String, Label::Optional, None),
                    simple_field("resource", 2, Type::String, Label::Optional, None),
                    simple_field("identity_json", 3, Type::Bytes, Label::Optional, None),
                    simple_field("values_json", 4, Type::Bytes, Label::Optional, None),
                    simple_field("unset", 5, Type::String, Label::Repeated, None),
                ],
                ..Default::default()
            },
            DescriptorProto {
                name: Some("DeleteRequest".into()),
                field: vec![
                    simple_field("namespace", 1, Type::String, Label::Optional, None),
                    simple_field("resource", 2, Type::String, Label::Optional, None),
                    simple_field("identity_json", 3, Type::Bytes, Label::Optional, None),
                ],
                ..Default::default()
            },
            bytes_resp("RecordResponse", "record_json"),
            DescriptorProto {
                name: Some("DeleteResponse".into()),
                field: vec![simple_field("deleted", 1, Type::Uint64, Label::Optional, None)],
                ..Default::default()
            },
            DescriptorProto {
                name: Some("QueryRequest".into()),
                field: vec![
                    simple_field("namespace", 1, Type::String, Label::Optional, None),
                    simple_field("resource", 2, Type::String, Label::Optional, None),
                    simple_field("query_spec_json", 3, Type::Bytes, Label::Optional, None),
                ],
                ..Default::default()
            },
            bytes_resp("QueryResponse", "result_json"),
            DescriptorProto {
                name: Some("InvokeRequest".into()),
                field: vec![
                    simple_field("namespace", 1, Type::String, Label::Optional, None),
                    simple_field("routine", 2, Type::String, Label::Optional, None),
                    optional_scalar("object_type", 3, Type::String, 0),
                    optional_scalar("signature_id", 4, Type::String, 1),
                    simple_field("arguments_json", 5, Type::Bytes, Label::Optional, None),
                ],
                oneof_decl: vec![
                    OneofDescriptorProto {
                        name: Some("_object_type".into()),
                        options: None,
                    },
                    OneofDescriptorProto {
                        name: Some("_signature_id".into()),
                        options: None,
                    },
                ],
                ..Default::default()
            },
            bytes_resp("InvokeResponse", "result_json"),
        ],
        service: vec![ServiceDescriptorProto {
            name: Some("EngineService".into()),
            method: vec![
                rpc("GetGraph", "GetGraphRequest", "GetGraphResponse", false),
                rpc("ReloadCache", "ReloadCacheRequest", "ReloadCacheResponse", false),
                rpc("List", "ListRequest", "ListResponse", false),
                rpc("StreamList", "ListRequest", "RecordChunk", true),
                rpc("Get", "GetRequest", "RecordResponse", false),
                rpc("Create", "CreateRequest", "RecordResponse", false),
                rpc("Update", "UpdateRequest", "RecordResponse", false),
                rpc("Delete", "DeleteRequest", "DeleteResponse", false),
                rpc("Query", "QueryRequest", "QueryResponse", false),
                rpc("Invoke", "InvokeRequest", "InvokeResponse", false),
            ],
            options: None,
        }],
        ..Default::default()
    }
}

fn health_file_descriptor() -> FileDescriptorProto {
    FileDescriptorProto {
        name: Some("grpc/health/v1/health.proto".into()),
        package: Some("grpc.health.v1".into()),
        syntax: Some("proto3".into()),
        message_type: vec![
            DescriptorProto {
                name: Some("HealthCheckRequest".into()),
                field: vec![simple_field("service", 1, Type::String, Label::Optional, None)],
                ..Default::default()
            },
            DescriptorProto {
                name: Some("HealthCheckResponse".into()),
                field: vec![simple_field(
                    "status",
                    1,
                    Type::Enum,
                    Label::Optional,
                    Some(".grpc.health.v1.HealthCheckResponse.ServingStatus"),
                )],
                enum_type: vec![EnumDescriptorProto {
                    name: Some("ServingStatus".into()),
                    value: [
                        ("UNKNOWN", 0),
                        ("SERVING", 1),
                        ("NOT_SERVING", 2),
                        ("SERVICE_UNKNOWN", 3),
                    ]
                    .into_iter()
                    .map(|(n, v)| EnumValueDescriptorProto {
                        name: Some(n.into()),
                        number: Some(v),
                        options: None,
                    })
                    .collect(),
                    ..Default::default()
                }],
                ..Default::default()
            },
        ],
        service: vec![ServiceDescriptorProto {
            name: Some("Health".into()),
            method: vec![
                MethodDescriptorProto {
                    name: Some("Check".into()),
                    input_type: Some(".grpc.health.v1.HealthCheckRequest".into()),
                    output_type: Some(".grpc.health.v1.HealthCheckResponse".into()),
                    client_streaming: Some(false),
                    server_streaming: Some(false),
                    options: None,
                },
                MethodDescriptorProto {
                    name: Some("Watch".into()),
                    input_type: Some(".grpc.health.v1.HealthCheckRequest".into()),
                    output_type: Some(".grpc.health.v1.HealthCheckResponse".into()),
                    client_streaming: Some(false),
                    server_streaming: Some(true),
                    options: None,
                },
            ],
            options: None,
        }],
        ..Default::default()
    }
}

fn google_struct_file_descriptor() -> FileDescriptorProto {
    FileDescriptorProto {
        name: Some("google/protobuf/struct.proto".into()),
        package: Some("google.protobuf".into()),
        syntax: Some("proto3".into()),
        enum_type: vec![EnumDescriptorProto {
            name: Some("NullValue".into()),
            value: vec![EnumValueDescriptorProto {
                name: Some("NULL_VALUE".into()),
                number: Some(0),
                options: None,
            }],
            ..Default::default()
        }],
        message_type: vec![
            DescriptorProto {
                name: Some("Struct".into()),
                field: vec![FieldDescriptorProto {
                    name: Some("fields".into()),
                    number: Some(1),
                    label: Some(Label::Repeated as i32),
                    r#type: Some(Type::Message as i32),
                    type_name: Some(".google.protobuf.Struct.FieldsEntry".into()),
                    json_name: Some("fields".into()),
                    ..Default::default()
                }],
                nested_type: vec![DescriptorProto {
                    name: Some("FieldsEntry".into()),
                    field: vec![
                        simple_field("key", 1, Type::String, Label::Optional, None),
                        simple_field(
                            "value",
                            2,
                            Type::Message,
                            Label::Optional,
                            Some(".google.protobuf.Value"),
                        ),
                    ],
                    options: Some(prost_types::MessageOptions {
                        map_entry: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            },
            DescriptorProto {
                name: Some("Value".into()),
                field: vec![
                    oneof_field("null_value", 1, Type::Enum, Some(".google.protobuf.NullValue"), 0),
                    oneof_field("number_value", 2, Type::Double, None, 0),
                    oneof_field("string_value", 3, Type::String, None, 0),
                    oneof_field("bool_value", 4, Type::Bool, None, 0),
                    oneof_field(
                        "struct_value",
                        5,
                        Type::Message,
                        Some(".google.protobuf.Struct"),
                        0,
                    ),
                    oneof_field(
                        "list_value",
                        6,
                        Type::Message,
                        Some(".google.protobuf.ListValue"),
                        0,
                    ),
                ],
                oneof_decl: vec![OneofDescriptorProto {
                    name: Some("kind".into()),
                    options: None,
                }],
                ..Default::default()
            },
            DescriptorProto {
                name: Some("ListValue".into()),
                field: vec![simple_field(
                    "values",
                    1,
                    Type::Message,
                    Label::Repeated,
                    Some(".google.protobuf.Value"),
                )],
                ..Default::default()
            },
        ],
        ..Default::default()
    }
}

fn simple_field(
    name: &str,
    number: i32,
    ty: Type,
    label: Label,
    type_name: Option<&str>,
) -> FieldDescriptorProto {
    FieldDescriptorProto {
        name: Some(name.into()),
        number: Some(number),
        label: Some(label as i32),
        r#type: Some(ty as i32),
        type_name: type_name.map(str::to_owned),
        json_name: Some(json_camel(name)),
        ..Default::default()
    }
}

fn optional_scalar(name: &str, number: i32, ty: Type, oneof_index: i32) -> FieldDescriptorProto {
    FieldDescriptorProto {
        name: Some(name.into()),
        number: Some(number),
        label: Some(Label::Optional as i32),
        r#type: Some(ty as i32),
        json_name: Some(json_camel(name)),
        oneof_index: Some(oneof_index),
        proto3_optional: Some(true),
        ..Default::default()
    }
}

fn oneof_field(
    name: &str,
    number: i32,
    ty: Type,
    type_name: Option<&str>,
    oneof_index: i32,
) -> FieldDescriptorProto {
    FieldDescriptorProto {
        name: Some(name.into()),
        number: Some(number),
        label: Some(Label::Optional as i32),
        r#type: Some(ty as i32),
        type_name: type_name.map(str::to_owned),
        json_name: Some(json_camel(name)),
        oneof_index: Some(oneof_index),
        ..Default::default()
    }
}

fn json_camel(snake: &str) -> String {
    to_camel(snake, false)
}

fn to_camel(snake: &str, capitalize_first: bool) -> String {
    let mut out = String::with_capacity(snake.len());
    let mut upper_next = capitalize_first;
    for ch in snake.chars() {
        if ch == '_' {
            upper_next = true;
        } else if upper_next {
            out.push(ch.to_ascii_uppercase());
            upper_next = false;
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::Path,
        process::Command,
        time::{SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn engine_proto_matches_handwritten_descriptor() {
        let proto_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("proto");
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let out_pb = std::env::temp_dir().join(format!("axion_engine_proto_{nonce}.pb"));

        let protoc = protoc_bin_vendored::protoc_bin_path().unwrap();
        let include = protoc_bin_vendored::include_path().unwrap();
        let output = Command::new(protoc)
            .arg("-I")
            .arg(&proto_dir)
            .arg("-I")
            .arg(&include)
            .arg(format!("--descriptor_set_out={}", out_pb.display()))
            .arg("axion/v1/engine.proto")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "protoc failed on engine.proto:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let bytes = fs::read(&out_pb).unwrap();
        let _ = fs::remove_file(&out_pb);

        let compiled = FileDescriptorSet::decode(bytes.as_slice()).unwrap();
        let expected = compiled
            .file
            .iter()
            .find(|f| f.name.as_deref() == Some("axion/v1/engine.proto"))
            .expect("compiled engine.proto");
        let actual = engine_file_descriptor();

        assert_eq!(actual.package, expected.package);
        assert_eq!(actual.syntax, expected.syntax);

        // Compare services and methods (names, input/output types, streaming flags).
        let svc_sig = |fd: &FileDescriptorProto| -> Vec<_> {
            fd.service
                .iter()
                .map(|s| {
                    let methods: Vec<_> = s
                        .method
                        .iter()
                        .map(|m| {
                            (
                                m.name.clone(),
                                m.input_type.clone(),
                                m.output_type.clone(),
                                m.client_streaming.unwrap_or(false),
                                m.server_streaming.unwrap_or(false),
                            )
                        })
                        .collect();
                    (s.name.clone(), methods)
                })
                .collect()
        };
        assert_eq!(svc_sig(&actual), svc_sig(expected));

        // Compare every message and its fields (name, tag, type, label, type_name, proto3_optional).
        let msg_sig = |fd: &FileDescriptorProto| -> Vec<_> {
            fd.message_type
                .iter()
                .map(|m| {
                    let fields: Vec<_> = m
                        .field
                        .iter()
                        .map(|f| {
                            (
                                f.name.clone(),
                                f.number,
                                f.r#type,
                                f.label,
                                f.type_name.clone(),
                                f.proto3_optional.unwrap_or(false),
                            )
                        })
                        .collect();
                    (m.name.clone(), fields)
                })
                .collect()
        };
        assert_eq!(msg_sig(&actual), msg_sig(expected));
    }
}
