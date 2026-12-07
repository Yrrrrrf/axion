//! Portable Protobuf3 schema plan and field-number lockfile derived from a [`SchemaGraph`].
//!
//! Shared by `axion-codegen` (`--target proto`) and `axion-grpc` (dynamic typed services and
//! `grpc.reflection.v1` descriptors) so generated `.proto` files and the live gRPC runtime
//! always agree on message names, field tags, and service RPC signatures.

use crate::{
    contract::{EnumInfo, LogicalType, Resource, ResourceId, Routine, SchemaGraph},
    naming::{TypeNames, identifier, pascal_segment},
    validation::column_type,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fmt::Write,
};

pub const DEFAULT_PROTO_PACKAGE: &str = "axion.generated";
pub const PROTO_LOCK_VERSION: u32 = 1;

const PROTO_RESERVED_START: u32 = 19_000;
const PROTO_RESERVED_END: u32 = 19_999;

const PROTO_KEYWORDS: &[&str] = &[
    "syntax",
    "import",
    "weak",
    "public",
    "package",
    "option",
    "inf",
    "nan",
    "message",
    "enum",
    "service",
    "rpc",
    "returns",
    "stream",
    "repeated",
    "optional",
    "required",
    "map",
    "oneof",
    "extensions",
    "reserved",
    "to",
    "max",
    "true",
    "false",
    "double",
    "float",
    "int32",
    "int64",
    "uint32",
    "uint64",
    "sint32",
    "sint64",
    "fixed32",
    "fixed64",
    "sfixed32",
    "sfixed64",
    "bool",
    "string",
    "bytes",
];

/// Committed lockfile keeping Protobuf field and enum numbers stable across schema migrations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtoLock {
    pub version: u32,
    #[serde(default)]
    pub messages: BTreeMap<String, MessageLock>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub enums: BTreeMap<String, EnumLock>,
}

impl Default for ProtoLock {
    fn default() -> Self {
        Self {
            version: PROTO_LOCK_VERSION,
            messages: BTreeMap::new(),
            enums: BTreeMap::new(),
        }
    }
}

impl ProtoLock {
    /// Read and deserialize a lockfile from `path`, returning `Ok(None)` if it does not exist yet.
    pub fn load_from_file(path: &std::path::Path) -> Result<Option<Self>, String> {
        if !path.exists() {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(path)
            .map_err(|err| format!("failed to read proto lockfile `{}`: {err}", path.display()))?;
        let lock = serde_json::from_str::<Self>(&raw)
            .map_err(|err| format!("invalid proto lockfile `{}`: {err}", path.display()))?;
        Ok(Some(lock))
    }

    /// Serialize this lockfile as pretty-printed JSON with a trailing newline.
    pub fn to_json_bytes(&self) -> Result<Vec<u8>, String> {
        let mut text = serde_json::to_string_pretty(self).map_err(|err| err.to_string())?;
        text.push('\n');
        Ok(text.into_bytes())
    }

    /// Persist this lockfile to `path` atomically (creating parent directories if needed).
    pub fn save_to_file(&self, path: &std::path::Path) -> Result<(), String> {
        let bytes = self.to_json_bytes()?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|err| {
                format!(
                    "failed to create directory `{}` for proto lockfile: {err}",
                    parent.display()
                )
            })?;
        }
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("proto.lock.json");
        let tmp = path.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()));
        std::fs::write(&tmp, &bytes).map_err(|err| {
            format!(
                "failed to write temporary proto lockfile `{}`: {err}",
                tmp.display()
            )
        })?;
        if let Err(err) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "failed to persist proto lockfile `{}`: {err}",
                path.display()
            ));
        }
        Ok(())
    }
}

/// Persisted enum value numbers and retired reservations for one Protobuf enum.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumLock {
    pub next_tag: i32,
    #[serde(default)]
    pub values: BTreeMap<String, i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reserved_tags: Vec<i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reserved_names: Vec<String>,
}

/// Persisted field tags and retired reservations for one Protobuf message.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageLock {
    pub next_tag: u32,
    #[serde(default)]
    pub fields: BTreeMap<String, u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reserved_tags: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reserved_names: Vec<String>,
}

fn next_valid_tag(mut tag: u32, taken: &HashSet<u32>) -> u32 {
    if tag == 0 {
        tag = 1;
    }
    loop {
        if (PROTO_RESERVED_START..=PROTO_RESERVED_END).contains(&tag) {
            tag = PROTO_RESERVED_END + 1;
        }
        if !taken.contains(&tag) {
            return tag;
        }
        tag += 1;
    }
}

/// Scalar or composite Protobuf3 field type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtoScalar {
    Int32,
    Int64,
    UInt64,
    Double,
    Bool,
    String,
    Bytes,
    /// Declared enum message name in the same package.
    Enum(String),
    /// Nested message in the same package (e.g. `<Row>` or `<Identity>`).
    Message(String),
    /// `google.protobuf.Value` for arbitrary JSON/objects/unions/nested arrays.
    JsonValue,
    /// `map<string, string>` (used by `AxionListQuery.filters`).
    StringMap,
}

impl ProtoScalar {
    pub fn proto_type(&self) -> &str {
        match self {
            Self::Int32 => "int32",
            Self::Int64 => "int64",
            Self::UInt64 => "uint64",
            Self::Double => "double",
            Self::Bool => "bool",
            Self::String => "string",
            Self::Bytes => "bytes",
            Self::Enum(name) | Self::Message(name) => name.as_str(),
            Self::JsonValue => "google.protobuf.Value",
            Self::StringMap => "map<string, string>",
        }
    }

    pub fn is_message_like(&self) -> bool {
        matches!(self, Self::Message(_) | Self::JsonValue | Self::StringMap)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtoCardinality {
    Plain,
    Optional,
    Repeated,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtoField {
    /// Assigned Protobuf wire field number (`>= 1`, outside `19000..=19999`).
    pub tag: u32,
    /// Sanitized `snake_case` identifier emitted in `.proto`.
    pub proto_name: String,
    /// Original database column / routine parameter / envelope key name.
    pub wire_key: String,
    pub scalar: ProtoScalar,
    pub cardinality: ProtoCardinality,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtoEnum {
    pub name: String,
    pub schema: String,
    pub original_name: String,
    /// `(proto_variant_name, tag, wire_value)`; index 0 is always `<PREFIX>_UNSPECIFIED = 0`.
    pub variants: Vec<(String, i32, Option<String>)>,
    pub reserved_tags: Vec<i32>,
    pub reserved_names: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtoMessage {
    pub name: String,
    pub fields: Vec<ProtoField>,
    pub reserved_tags: Vec<u32>,
    pub reserved_names: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtoMethodKind {
    List {
        resource: ResourceId,
    },
    StreamList {
        resource: ResourceId,
    },
    Get {
        resource: ResourceId,
    },
    Create {
        resource: ResourceId,
    },
    Update {
        resource: ResourceId,
    },
    Delete {
        resource: ResourceId,
    },
    Invoke {
        schema: String,
        name: String,
        object_type: String,
        signature_id: String,
        is_void: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtoMethod {
    pub name: String,
    pub input_type: String,
    pub output_type: String,
    pub server_streaming: bool,
    pub kind: ProtoMethodKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtoService {
    pub name: String,
    pub namespace: String,
    pub methods: Vec<ProtoMethod>,
}

/// Complete Protobuf3 contract compiled from a [`SchemaGraph`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtoPlan {
    pub package: String,
    pub needs_struct_import: bool,
    pub list_query_message: String,
    pub delete_response_message: String,
    pub enums: Vec<ProtoEnum>,
    pub messages: Vec<ProtoMessage>,
    pub services: Vec<ProtoService>,
}

impl ProtoPlan {
    /// Build a [`ProtoPlan`] and updated [`ProtoLock`] from a [`SchemaGraph`].
    pub fn build(graph: &SchemaGraph, existing_lock: Option<&ProtoLock>) -> (Self, ProtoLock) {
        Self::build_with_package(graph, DEFAULT_PROTO_PACKAGE, existing_lock)
    }

    pub fn build_with_package(
        graph: &SchemaGraph,
        package: &str,
        existing_lock: Option<&ProtoLock>,
    ) -> (Self, ProtoLock) {
        let names = TypeNames::for_graph(graph);
        let mut used_types: HashSet<String> = HashSet::new();
        for (_, rn) in names.resources() {
            used_types.extend([
                rn.row.clone(),
                rn.create.clone(),
                rn.update.clone(),
                rn.identity.clone(),
                rn.client.clone(),
            ]);
        }
        for rt in names.routines() {
            used_types.extend([rt.args.clone(), rt.result.clone()]);
        }

        let list_query_message = alloc_unique("AxionListQuery", "", &mut used_types);
        let delete_response_message = alloc_unique("AxionDeleteResponse", "", &mut used_types);

        let mut new_lock = ProtoLock {
            version: PROTO_LOCK_VERSION,
            messages: BTreeMap::new(),
            enums: BTreeMap::new(),
        };

        // 1. Enums (sorted deterministically by schema + name; tags reconciled via ProtoLock).
        let mut sorted_enums: Vec<&EnumInfo> = graph.enums.iter().collect();
        sorted_enums.sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
        let mut enum_map: BTreeMap<(String, String), ProtoEnum> = BTreeMap::new();
        let mut enums = Vec::new();
        let mut used_enum_variants: HashSet<String> = HashSet::new();
        for info in sorted_enums {
            let base = identifier(&format!(
                "{}{}Enum",
                pascal_segment(&info.schema),
                pascal_segment(&info.name)
            ));
            let enum_name = alloc_unique(&base, "", &mut used_types);
            let pe = reconcile_enum(
                &enum_name,
                info,
                existing_lock,
                &mut new_lock,
                &mut used_enum_variants,
            );
            enum_map.insert((info.schema.clone(), info.name.clone()), pe.clone());
            enums.push(pe);
        }

        let mut needs_struct_import = false;
        let mut messages = Vec::new();

        // Shared utility messages (fixed tags, not subject to user column churn).
        messages.push(ProtoMessage {
            name: list_query_message.clone(),
            fields: vec![
                ProtoField {
                    tag: 1,
                    proto_name: "limit".into(),
                    wire_key: "limit".into(),
                    scalar: ProtoScalar::UInt64,
                    cardinality: ProtoCardinality::Optional,
                },
                ProtoField {
                    tag: 2,
                    proto_name: "offset".into(),
                    wire_key: "offset".into(),
                    scalar: ProtoScalar::UInt64,
                    cardinality: ProtoCardinality::Optional,
                },
                ProtoField {
                    tag: 3,
                    proto_name: "sort".into(),
                    wire_key: "sort".into(),
                    scalar: ProtoScalar::String,
                    cardinality: ProtoCardinality::Optional,
                },
                ProtoField {
                    tag: 4,
                    proto_name: "filters".into(),
                    wire_key: "filters".into(),
                    scalar: ProtoScalar::StringMap,
                    cardinality: ProtoCardinality::Plain,
                },
                ProtoField {
                    tag: 5,
                    proto_name: "cursor".into(),
                    wire_key: "cursor".into(),
                    scalar: ProtoScalar::String,
                    cardinality: ProtoCardinality::Optional,
                },
            ],
            reserved_tags: vec![],
            reserved_names: vec![],
        });
        messages.push(ProtoMessage {
            name: delete_response_message.clone(),
            fields: vec![ProtoField {
                tag: 1,
                proto_name: "deleted".into(),
                wire_key: "deleted".into(),
                scalar: ProtoScalar::UInt64,
                cardinality: ProtoCardinality::Plain,
            }],
            reserved_tags: vec![],
            reserved_names: vec![],
        });

        let resource_by_id: BTreeMap<String, &Resource> = graph
            .resources
            .iter()
            .map(|r| (r.resource_id(&graph.source).key(), r))
            .collect();

        let mut methods_by_ns: BTreeMap<String, Vec<ProtoMethod>> = BTreeMap::new();

        // 2. Resources -> Row, ListResponse, Identity, Create, Update + RPC methods.
        for (res_id, rn) in names.resources() {
            let Some(&resource) = resource_by_id.get(&res_id.key()) else {
                continue;
            };
            let ns_methods = methods_by_ns.entry(res_id.namespace.clone()).or_default();
            let res_pascal = identifier(&pascal_segment(&resource.name));

            // Row message
            let row_specs: Vec<(String, ProtoScalar, ProtoCardinality)> = resource
                .columns
                .iter()
                .map(|col| {
                    let ty = column_type(col);
                    let optional = ty.nullable || !col.field_behavior().required_on_read;
                    let (scalar, card) = map_logical_type(
                        &ty,
                        &resource.schema,
                        &enum_map,
                        optional,
                        &mut needs_struct_import,
                    );
                    (col.name.clone(), scalar, card)
                })
                .collect();
            messages.push(reconcile_message(
                &rn.row,
                row_specs,
                existing_lock,
                &mut new_lock,
            ));

            // ListResponse message
            let list_resp_name = alloc_unique(&format!("{}ListResponse", rn.row), "", &mut used_types);
            messages.push(ProtoMessage {
                name: list_resp_name.clone(),
                fields: vec![
                    ProtoField {
                        tag: 1,
                        proto_name: "rows".into(),
                        wire_key: "rows".into(),
                        scalar: ProtoScalar::Message(rn.row.clone()),
                        cardinality: ProtoCardinality::Repeated,
                    },
                    ProtoField {
                        tag: 2,
                        proto_name: "next_cursor".into(),
                        wire_key: "next_cursor".into(),
                        scalar: ProtoScalar::String,
                        cardinality: ProtoCardinality::Optional,
                    },
                ],
                reserved_tags: vec![],
                reserved_names: vec![],
            });

            ns_methods.push(ProtoMethod {
                name: format!("List{res_pascal}"),
                input_type: list_query_message.clone(),
                output_type: list_resp_name,
                server_streaming: false,
                kind: ProtoMethodKind::List {
                    resource: res_id.clone(),
                },
            });
            ns_methods.push(ProtoMethod {
                name: format!("StreamList{res_pascal}"),
                input_type: list_query_message.clone(),
                output_type: rn.row.clone(),
                server_streaming: true,
                kind: ProtoMethodKind::StreamList {
                    resource: res_id.clone(),
                },
            });

            // Identity message (if addressable)
            let addressable = resource.identity_spec.strategy != "none"
                && !resource.identity_spec.components.is_empty();
            if addressable {
                let id_specs: Vec<(String, ProtoScalar, ProtoCardinality)> = resource
                    .identity_spec
                    .components
                    .iter()
                    .map(|comp| {
                        let (scalar, _) = map_logical_type(
                            &comp.r#type,
                            &resource.schema,
                            &enum_map,
                            false,
                            &mut needs_struct_import,
                        );
                        (comp.name.clone(), scalar, ProtoCardinality::Plain)
                    })
                    .collect();
                messages.push(reconcile_message(
                    &rn.identity,
                    id_specs,
                    existing_lock,
                    &mut new_lock,
                ));

                ns_methods.push(ProtoMethod {
                    name: format!("Get{res_pascal}"),
                    input_type: rn.identity.clone(),
                    output_type: rn.row.clone(),
                    server_streaming: false,
                    kind: ProtoMethodKind::Get {
                        resource: res_id.clone(),
                    },
                });
            }

            // Create message
            if graph.supports(resource, "create") {
                let create_specs: Vec<(String, ProtoScalar, ProtoCardinality)> = resource
                    .columns
                    .iter()
                    .filter(|c| c.create_allowed())
                    .map(|col| {
                        let ty = column_type(col);
                        let required = col.required_on_create() && !ty.nullable;
                        let (scalar, card) = map_logical_type(
                            &ty,
                            &resource.schema,
                            &enum_map,
                            !required,
                            &mut needs_struct_import,
                        );
                        (col.name.clone(), scalar, card)
                    })
                    .collect();
                messages.push(reconcile_message(
                    &rn.create,
                    create_specs,
                    existing_lock,
                    &mut new_lock,
                ));

                ns_methods.push(ProtoMethod {
                    name: format!("Create{res_pascal}"),
                    input_type: rn.create.clone(),
                    output_type: rn.row.clone(),
                    server_streaming: false,
                    kind: ProtoMethodKind::Create {
                        resource: res_id.clone(),
                    },
                });
            }

            // Update & Delete (require addressable identity)
            if addressable && graph.supports(resource, "update") {
                let mut update_specs: Vec<(String, ProtoScalar, ProtoCardinality)> = vec![(
                    "__identity".into(),
                    ProtoScalar::Message(rn.identity.clone()),
                    ProtoCardinality::Plain,
                )];
                for col in resource
                    .columns
                    .iter()
                    .filter(|c| c.update_allowed() && !resource.is_identity(&c.name))
                {
                    let ty = column_type(col);
                    let (scalar, card) = map_logical_type(
                        &ty,
                        &resource.schema,
                        &enum_map,
                        true,
                        &mut needs_struct_import,
                    );
                    let card = match card {
                        ProtoCardinality::Plain if !scalar.is_message_like() => {
                            ProtoCardinality::Optional
                        }
                        other => other,
                    };
                    update_specs.push((col.name.clone(), scalar, card));
                }
                if graph.capabilities.unset_fields {
                    update_specs.push((
                        "__unset".into(),
                        ProtoScalar::String,
                        ProtoCardinality::Repeated,
                    ));
                }
                messages.push(reconcile_message(
                    &rn.update,
                    update_specs,
                    existing_lock,
                    &mut new_lock,
                ));

                ns_methods.push(ProtoMethod {
                    name: format!("Update{res_pascal}"),
                    input_type: rn.update.clone(),
                    output_type: rn.row.clone(),
                    server_streaming: false,
                    kind: ProtoMethodKind::Update {
                        resource: res_id.clone(),
                    },
                });
            }

            if addressable && graph.supports(resource, "delete") {
                ns_methods.push(ProtoMethod {
                    name: format!("Delete{res_pascal}"),
                    input_type: rn.identity.clone(),
                    output_type: delete_response_message.clone(),
                    server_streaming: false,
                    kind: ProtoMethodKind::Delete {
                        resource: res_id.clone(),
                    },
                });
            }
        }

        // 3. Routines -> Args & Result messages + Call<Routine> RPCs.
        let routine_lookup: BTreeMap<(&str, &str, &str, &str), &Routine> = graph
            .routines
            .iter()
            .map(|r| {
                (
                    (
                        r.schema.as_str(),
                        r.object_type.as_str(),
                        r.name.as_str(),
                        r.signature_id.as_str(),
                    ),
                    r,
                )
            })
            .collect();

        for rn in names.routines() {
            let Some(&routine) = routine_lookup.get(&(
                rn.schema.as_str(),
                rn.object_type.as_str(),
                rn.name.as_str(),
                rn.signature_id.as_str(),
            )) else {
                continue;
            };
            let arg_specs: Vec<(String, ProtoScalar, ProtoCardinality)> = routine
                .parameters
                .iter()
                .filter(|p| matches!(p.mode.as_str(), "IN" | "INOUT" | "VARIADIC"))
                .map(|p| {
                    let optional = p.has_default || p.logical_type.nullable;
                    let (scalar, card) = map_logical_type(
                        &p.logical_type,
                        &routine.schema,
                        &enum_map,
                        optional,
                        &mut needs_struct_import,
                    );
                    (p.name.clone(), scalar, card)
                })
                .collect();
            messages.push(reconcile_message(
                &rn.args,
                arg_specs,
                existing_lock,
                &mut new_lock,
            ));

            let is_void = routine.return_type.as_deref() == Some("void")
                && routine.result_type.kind != "object";
            let result_specs = if is_void {
                vec![]
            } else {
                let (scalar, card) = map_logical_type(
                    &routine.result_type,
                    &routine.schema,
                    &enum_map,
                    routine.result_type.nullable,
                    &mut needs_struct_import,
                );
                vec![("value".into(), scalar, card)]
            };
            messages.push(reconcile_message(
                &rn.result,
                result_specs,
                existing_lock,
                &mut new_lock,
            ));

            let ns_methods = methods_by_ns.entry(routine.schema.clone()).or_default();
            let base_rpc = format!(
                "Call{}{}",
                if routine.object_type == "procedure" {
                    "Proc"
                } else {
                    "Fn"
                },
                pascal_segment(&routine.name)
            );
            ns_methods.push(ProtoMethod {
                name: base_rpc,
                input_type: rn.args.clone(),
                output_type: rn.result.clone(),
                server_streaming: false,
                kind: ProtoMethodKind::Invoke {
                    schema: routine.schema.clone(),
                    name: routine.name.clone(),
                    object_type: routine.object_type.clone(),
                    signature_id: routine.signature_id.clone(),
                    is_void,
                },
            });
        }

        // Disambiguate any RPC method name collisions inside a service (e.g. overloaded routines).
        let mut services = Vec::new();
        let mut used_services = used_types;
        for (ns, mut methods) in methods_by_ns {
            if methods.is_empty() {
                continue;
            }
            let mut seen_methods: HashSet<String> = HashSet::new();
            for method in &mut methods {
                let candidate = identifier(&method.name);
                if seen_methods.insert(candidate.clone()) {
                    method.name = candidate;
                } else if let ProtoMethodKind::Invoke { signature_id, .. } = &method.kind {
                    method.name =
                        alloc_unique(&format!("{candidate}_{signature_id}"), "_", &mut seen_methods);
                } else {
                    method.name = alloc_unique(&candidate, "", &mut seen_methods);
                }
            }
            let svc_base = identifier(&format!("{}Service", pascal_segment(&ns)));
            let svc_name = alloc_unique(&svc_base, "", &mut used_services);
            services.push(ProtoService {
                name: svc_name,
                namespace: ns,
                methods,
            });
        }

        (
            Self {
                package: package.to_owned(),
                needs_struct_import,
                list_query_message,
                delete_response_message,
                enums,
                messages,
                services,
            },
            new_lock,
        )
    }

    /// Render the plan as a standalone `syntax = "proto3";` `.proto` document.
    pub fn render_proto(&self, graph_revision: &str) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "// Generated by axion-codegen (contract {}, revision {graph_revision}). DO NOT EDIT.",
            crate::contract::CONTRACT_VERSION
        );
        out.push_str("syntax = \"proto3\";\n\n");
        if !self.package.is_empty() {
            let _ = writeln!(out, "package {};\n", self.package);
        }
        if self.needs_struct_import {
            out.push_str("import \"google/protobuf/struct.proto\";\n\n");
        }

        for en in &self.enums {
            let _ = writeln!(out, "enum {} {{", en.name);
            write_reserved(&mut out, &en.reserved_tags, &en.reserved_names);
            for (v_name, tag, _) in &en.variants {
                let _ = writeln!(out, "  {v_name} = {tag};");
            }
            out.push_str("}\n\n");
        }

        for msg in &self.messages {
            let _ = writeln!(out, "message {} {{", msg.name);
            write_reserved(&mut out, &msg.reserved_tags, &msg.reserved_names);
            for field in &msg.fields {
                let prefix = match field.cardinality {
                    ProtoCardinality::Plain => "",
                    ProtoCardinality::Optional if field.scalar.is_message_like() => "",
                    ProtoCardinality::Optional => "optional ",
                    ProtoCardinality::Repeated => "repeated ",
                };
                let _ = writeln!(
                    out,
                    "  {prefix}{} {} = {};",
                    field.scalar.proto_type(),
                    field.proto_name,
                    field.tag
                );
            }
            out.push_str("}\n\n");
        }

        for svc in &self.services {
            let _ = writeln!(out, "service {} {{", svc.name);
            for m in &svc.methods {
                let stream_kw = if m.server_streaming { "stream " } else { "" };
                let _ = writeln!(
                    out,
                    "  rpc {}({}) returns ({stream_kw}{});",
                    m.name, m.input_type, m.output_type
                );
            }
            out.push_str("}\n\n");
        }

        out
    }
}

fn map_logical_type(
    ty: &LogicalType,
    default_schema: &str,
    enum_map: &BTreeMap<(String, String), ProtoEnum>,
    optional: bool,
    needs_struct_import: &mut bool,
) -> (ProtoScalar, ProtoCardinality) {
    if matches!(ty.kind.as_str(), "array" | "set")
        && let Some(elem) = ty.element.as_deref()
        && !matches!(elem.kind.as_str(), "array" | "set")
        && !elem.nullable
    {
        let scalar = map_scalar(elem, default_schema, enum_map, needs_struct_import);
        return (scalar, ProtoCardinality::Repeated);
    }

    let scalar = map_scalar(ty, default_schema, enum_map, needs_struct_import);
    let card = if optional && !scalar.is_message_like() {
        ProtoCardinality::Optional
    } else {
        ProtoCardinality::Plain
    };
    (scalar, card)
}

fn map_scalar(
    ty: &LogicalType,
    default_schema: &str,
    enum_map: &BTreeMap<(String, String), ProtoEnum>,
    needs_struct_import: &mut bool,
) -> ProtoScalar {
    match ty.kind.as_str() {
        "integer" => match ty.bits {
            Some(b) if b <= 32 => ProtoScalar::Int32,
            _ => ProtoScalar::Int64,
        },
        "number" => ProtoScalar::Double,
        "boolean" => ProtoScalar::Bool,
        "string" | "decimal" | "uuid" | "date" | "time" | "datetime" | "duration" | "record" => {
            ProtoScalar::String
        }
        "binary" => ProtoScalar::Bytes,
        "enum" => {
            if let Some(name) = ty.native.as_deref() {
                let schema = ty.native_namespace.as_deref().unwrap_or(default_schema);
                let lookup = if let Some((s, n)) = name.split_once('.') {
                    (s.to_owned(), n.to_owned())
                } else {
                    (schema.to_owned(), name.to_owned())
                };
                if let Some(pe) = enum_map.get(&lookup) {
                    return ProtoScalar::Enum(pe.name.clone());
                }
            }
            if !ty.values.is_empty()
                && let Some(pe) = enum_map
                    .values()
                    .find(|pe| pe.schema == default_schema && pe.variants.len() == ty.values.len() + 1)
            {
                let matches = pe
                    .variants
                    .iter()
                    .skip(1)
                    .zip(&ty.values)
                    .all(|((_, _, w), v)| w.as_deref() == Some(v.as_str()));
                if matches {
                    return ProtoScalar::Enum(pe.name.clone());
                }
            }
            ProtoScalar::String
        }
        _ => {
            *needs_struct_import = true;
            ProtoScalar::JsonValue
        }
    }
}

struct ReconciledTags<T> {
    next_tag: T,
    assigned: Vec<(String, T)>,
    lock_map: BTreeMap<String, T>,
    reserved_tags: Vec<T>,
    reserved_names: Vec<String>,
}

/// Shared tag reconciliation for both messages (`u32`) and enums (`i32`): preserves existing tags,
/// retires dropped keys into `reserved`, and allocates monotonic tags for new keys.
fn reconcile_tags<T: Copy + Ord + std::hash::Hash>(
    keys: &[String],
    prev_map: Option<&BTreeMap<String, T>>,
    prev_reserved_tags: Option<&[T]>,
    prev_reserved_names: Option<&[String]>,
    initial_next: T,
    extra_taken: &[T],
    format_reserved_name: impl Fn(&str) -> String,
    allocate_next: impl Fn(T, &HashSet<T>) -> T,
    increment: impl Fn(T) -> T,
) -> ReconciledTags<T> {
    let mut reserved_tags: BTreeSet<T> = prev_reserved_tags
        .map(|s| s.iter().copied().collect())
        .unwrap_or_default();
    let mut reserved_names: BTreeSet<String> = prev_reserved_names
        .map(|s| s.iter().cloned().collect())
        .unwrap_or_default();

    let current_set: HashSet<&str> = keys.iter().map(String::as_str).collect();
    if let Some(prev) = prev_map {
        for (old_key, &old_tag) in prev {
            if !current_set.contains(old_key.as_str()) {
                reserved_tags.insert(old_tag);
                reserved_names.insert(format_reserved_name(old_key));
            }
        }
    }

    let mut taken: HashSet<T> = reserved_tags.iter().copied().collect();
    taken.extend(extra_taken.iter().copied());
    if let Some(prev) = prev_map {
        for (k, &t) in prev {
            if current_set.contains(k.as_str()) {
                taken.insert(t);
            }
        }
    }

    let mut next_tag = initial_next;
    let mut lock_map = BTreeMap::new();
    let mut assigned = Vec::with_capacity(keys.len());
    for key in keys {
        let tag = if let Some(&existing) = prev_map.and_then(|m| m.get(key)) {
            existing
        } else {
            let fresh = allocate_next(next_tag, &taken);
            taken.insert(fresh);
            next_tag = increment(fresh);
            fresh
        };
        if tag >= next_tag {
            next_tag = increment(tag);
        }
        lock_map.insert(key.clone(), tag);
        assigned.push((key.clone(), tag));
    }

    ReconciledTags {
        next_tag,
        assigned,
        lock_map,
        reserved_tags: reserved_tags.into_iter().collect(),
        reserved_names: reserved_names.into_iter().collect(),
    }
}

fn write_reserved<T: std::fmt::Display>(out: &mut String, tags: &[T], names: &[String]) {
    if !tags.is_empty() {
        let joined = tags
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(out, "  reserved {joined};");
    }
    if !names.is_empty() {
        let joined = names
            .iter()
            .map(|n| format!("\"{n}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(out, "  reserved {joined};");
    }
}

fn reconcile_enum(
    enum_name: &str,
    info: &EnumInfo,
    existing_lock: Option<&ProtoLock>,
    new_lock: &mut ProtoLock,
    used_enum_variants: &mut HashSet<String>,
) -> ProtoEnum {
    let prefix = upper_snake(enum_name);
    let prev = existing_lock.and_then(|l| l.enums.get(enum_name));
    let rec = reconcile_tags(
        &info.values,
        prev.map(|e| &e.values),
        prev.map(|e| e.reserved_tags.as_slice()),
        prev.map(|e| e.reserved_names.as_slice()),
        prev.map_or(1, |e| e.next_tag.max(1)),
        &[0],
        |old_val| format!("{prefix}_{}", upper_snake(old_val)),
        |mut tag, taken| {
            while taken.contains(&tag) {
                tag += 1;
            }
            tag
        },
        |t| t + 1,
    );

    for name in &rec.reserved_names {
        used_enum_variants.insert(name.clone());
    }
    let mut variants = Vec::with_capacity(rec.assigned.len() + 1);
    let unspec = alloc_variant(&format!("{prefix}_UNSPECIFIED"), used_enum_variants);
    variants.push((unspec, 0, None));
    for (val, tag) in rec.assigned {
        let v_name = alloc_variant(&format!("{prefix}_{}", upper_snake(&val)), used_enum_variants);
        variants.push((v_name, tag, Some(val)));
    }

    new_lock.enums.insert(
        enum_name.to_owned(),
        EnumLock {
            next_tag: rec.next_tag,
            values: rec.lock_map,
            reserved_tags: rec.reserved_tags.clone(),
            reserved_names: rec.reserved_names.clone(),
        },
    );

    ProtoEnum {
        name: enum_name.to_owned(),
        schema: info.schema.clone(),
        original_name: info.name.clone(),
        variants,
        reserved_tags: rec.reserved_tags,
        reserved_names: rec.reserved_names,
    }
}

fn reconcile_message(
    name: &str,
    specs: Vec<(String, ProtoScalar, ProtoCardinality)>,
    existing_lock: Option<&ProtoLock>,
    new_lock: &mut ProtoLock,
) -> ProtoMessage {
    let prev = existing_lock.and_then(|l| l.messages.get(name));
    let keys: Vec<String> = specs.iter().map(|(k, _, _)| k.clone()).collect();
    let rec = reconcile_tags(
        &keys,
        prev.map(|m| &m.fields),
        prev.map(|m| m.reserved_tags.as_slice()),
        prev.map(|m| m.reserved_names.as_slice()),
        prev.map_or(1, |m| m.next_tag.max(1)),
        &[],
        sanitize_proto_field,
        next_valid_tag,
        |t| t + 1,
    );

    let mut used_proto_names: HashSet<String> = rec.reserved_names.iter().cloned().collect();
    let mut fields = Vec::with_capacity(specs.len());
    for ((wire_key, scalar, cardinality), (_, tag)) in specs.into_iter().zip(rec.assigned) {
        let base_proto = match wire_key.as_str() {
            "__identity" => "identity".to_owned(),
            "__unset" => "unset".to_owned(),
            other => sanitize_proto_field(other),
        };
        let proto_name = alloc_unique(&base_proto, "_", &mut used_proto_names);
        fields.push(ProtoField {
            tag,
            proto_name,
            wire_key,
            scalar,
            cardinality,
        });
    }

    new_lock.messages.insert(
        name.to_owned(),
        MessageLock {
            next_tag: rec.next_tag,
            fields: rec.lock_map,
            reserved_tags: rec.reserved_tags.clone(),
            reserved_names: rec.reserved_names.clone(),
        },
    );

    ProtoMessage {
        name: name.to_owned(),
        fields,
        reserved_tags: rec.reserved_tags,
        reserved_names: rec.reserved_names,
    }
}

fn sanitize_proto_field(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_underscore = false;
    for (idx, ch) in raw.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if idx > 0 && !prev_underscore {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if ch.is_ascii_alphanumeric() {
            out.push(ch);
            prev_underscore = false;
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
    }
    let trimmed = out.trim_matches('_');
    let mut ident = if trimmed.is_empty() {
        "field".to_owned()
    } else if trimmed.as_bytes()[0].is_ascii_digit() {
        format!("f_{trimmed}")
    } else {
        trimmed.to_owned()
    };
    if PROTO_KEYWORDS.contains(&ident.as_str()) {
        ident.push('_');
    }
    ident
}

fn alloc_unique(base: &str, sep: &str, used: &mut HashSet<String>) -> String {
    if used.insert(base.to_owned()) {
        return base.to_owned();
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{base}{sep}{n}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        n += 1;
    }
}

fn upper_snake(raw: &str) -> String {
    let s = sanitize_proto_field(raw).trim_end_matches('_').to_ascii_uppercase();
    if s.is_empty() { "VALUE".into() } else { s }
}

fn alloc_variant(base: &str, used: &mut HashSet<String>) -> String {
    let clean = if base.as_bytes().first().is_none_or(|b| b.is_ascii_digit()) {
        format!("V_{base}")
    } else {
        base.to_owned()
    };
    alloc_unique(&clean, "_", used)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{Column, FieldBehavior, IdentityComponent, IdentitySpec};

    #[test]
    fn lockfile_preserves_tags_and_reserves_dropped_columns() {
        let col = |name: &str| Column {
            name: name.into(),
            sql_type: "text".into(),
            is_nullable: false,
            logical_type: LogicalType {
                kind: "string".into(),
                nullable: false,
                ..Default::default()
            },
            behavior: Some(FieldBehavior::default()),
            ..Default::default()
        };
        let make_graph = |cols: Vec<Column>| SchemaGraph {
            source: "default".into(),
            namespaces: vec!["app".into()],
            resources: vec![Resource {
                name: "users".into(),
                schema: "app".into(),
                columns: cols,
                primary_key_columns: vec!["id".into()],
                supported_operations: vec!["read".into(), "create".into(), "update".into()],
                identity_spec: IdentitySpec {
                    strategy: "columns".into(),
                    components: vec![IdentityComponent {
                        name: "id".into(),
                        r#type: LogicalType {
                            kind: "string".into(),
                            ..Default::default()
                        },
                        generated: false,
                        native: None,
                    }],
                    equality: "canonical".into(),
                },
                ..Default::default()
            }],
            ..Default::default()
        };

        let g1 = make_graph(vec![col("id"), col("email"), col("legacy_bio")]);
        let (plan1, lock1) = ProtoPlan::build(&g1, None);
        let row1 = plan1.messages.iter().find(|m| m.name == "AppUsers").unwrap();
        assert_eq!(row1.fields[0].tag, 1);
        assert_eq!(row1.fields[1].tag, 2);
        assert_eq!(row1.fields[2].tag, 3);

        // Drop `legacy_bio` (tag 3) and add `display_name`: `email` stays 2, 3 becomes reserved, `display_name` gets 4.
        let g2 = make_graph(vec![col("id"), col("email"), col("display_name")]);
        let (plan2, _lock2) = ProtoPlan::build(&g2, Some(&lock1));
        let row2 = plan2.messages.iter().find(|m| m.name == "AppUsers").unwrap();
        let by_key: BTreeMap<_, _> = row2
            .fields
            .iter()
            .map(|f| (f.wire_key.as_str(), f.tag))
            .collect();
        assert_eq!(by_key["id"], 1);
        assert_eq!(by_key["email"], 2);
        assert_eq!(by_key["display_name"], 4);
        assert_eq!(row2.reserved_tags, vec![3]);
        assert_eq!(row2.reserved_names, vec!["legacy_bio"]);
    }

    #[test]
    fn lockfile_preserves_enum_numbers_and_reserves_dropped_variants() {
        let make_graph = |values: &[&str]| SchemaGraph {
            source: "default".into(),
            namespaces: vec!["app".into()],
            enums: vec![EnumInfo {
                schema: "app".into(),
                name: "status".into(),
                values: values.iter().map(|s| (*s).to_owned()).collect(),
            }],
            ..Default::default()
        };

        let (p1, lock1) = ProtoPlan::build(&make_graph(&["draft", "active", "archived"]), None);
        let e1 = &p1.enums[0];
        assert_eq!(
            e1.variants
                .iter()
                .filter_map(|(_, tag, w)| w.as_deref().map(|v| (v, *tag)))
                .collect::<Vec<_>>(),
            vec![("draft", 1), ("active", 2), ("archived", 3)]
        );

        // Insert "pending" at the front and drop "active" (2): draft stays 1, archived stays 3,
        // 2 is reserved, and pending gets 4.
        let (p2, _lock2) = ProtoPlan::build(
            &make_graph(&["pending", "draft", "archived"]),
            Some(&lock1),
        );
        let e2 = &p2.enums[0];
        let by_val: BTreeMap<_, _> = e2
            .variants
            .iter()
            .filter_map(|(_, tag, w)| w.as_deref().map(|v| (v, *tag)))
            .collect();
        assert_eq!(by_val["draft"], 1);
        assert_eq!(by_val["archived"], 3);
        assert_eq!(by_val["pending"], 4);
        assert_eq!(e2.reserved_tags, vec![2]);
        assert_eq!(e2.reserved_names, vec!["APP_STATUS_ENUM_ACTIVE"]);
    }
}
