//! Consumer declaration generator from Axion's [`SchemaGraph`].
//!
//! `axion-codegen` is a pure, synchronous library that validates an in-memory
//! [`SchemaGraph`] or a serialized JSON snapshot from `GET /dt/graph` and emits
//! standalone, dependency-free target declarations in memory.

mod client;
mod csharp;
mod csharp_options;
mod typescript;

use axion_db::{
    contract::{CONTRACT_VERSION, ResourceId, SchemaGraph},
    proto::ProtoPlan,
};
pub use axion_db::proto::ProtoLock;
pub use csharp_options::csharp_options;
use serde_json::Value;

/// Supported output targets for declaration generation.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Target {
    /// Standalone TypeScript declaration file (`.d.ts`).
    TypeScript,
    /// TypeScript module (`.ts`): the declarations plus a dependency-free `fetch` client.
    TypeScriptClient,
    /// C# rows, write models and client over the `Axion.Core` runtime.
    CSharp,
    /// Protobuf3 schema (`.proto`) with typed CRUD, streaming list, and routine RPCs.
    Proto,
}

/// Structured errors returned by [`generate`] and [`generate_from_json`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CodegenError {
    /// The input string is not valid JSON.
    #[error("invalid JSON at line {line}, column {column}: {message}")]
    InvalidJson {
        message: String,
        line: usize,
        column: usize,
    },

    /// The snapshot's `contract_version` does not match this generator's supported version.
    #[error("unsupported snapshot contract_version `{found}` (expected `{expected}`)")]
    UnsupportedContractVersion {
        found: String,
        expected: &'static str,
    },

    /// The JSON snapshot envelope is missing required top-level fields or has wrong types.
    #[error("invalid schema snapshot: {message}")]
    InvalidSnapshot { message: String },

    /// Supplied derived metadata (`id` or `revision`) contradicts the decoded graph.
    #[error("inconsistent schema snapshot: {message}")]
    InconsistentSnapshot { message: String },

    /// `SchemaGraph::validate()` rejected the graph.
    #[error("invalid schema graph: {message}")]
    InvalidGraph { message: String },

    /// A valid graph contains an entry that cannot be unambiguously rendered.
    #[error("unrenderable schema entry ({context}): {message}")]
    Unrenderable { context: String, message: String },
}

/// Generate consumer declarations from an in-memory [`SchemaGraph`].
pub fn generate(graph: &SchemaGraph, target: Target) -> Result<String, CodegenError> {
    graph.validate().map_err(|err| CodegenError::InvalidGraph {
        message: err.to_string(),
    })?;
    match target {
        Target::TypeScript => typescript::emit(graph, false),
        Target::TypeScriptClient => typescript::emit(graph, true),
        Target::CSharp => csharp::emit(graph),
        Target::Proto => {
            let (plan, _) = ProtoPlan::build(graph, None);
            Ok(plan.render_proto(&graph.revision()))
        }
    }
}

/// Generate a Protobuf3 `.proto` file and updated [`ProtoLock`] keeping field numbers stable.
pub fn generate_proto_with_lock(
    graph: &SchemaGraph,
    existing_lock: Option<&ProtoLock>,
) -> Result<(String, ProtoLock), CodegenError> {
    graph.validate().map_err(|err| CodegenError::InvalidGraph {
        message: err.to_string(),
    })?;
    let (plan, lock) = ProtoPlan::build(graph, existing_lock);
    Ok((plan.render_proto(&graph.revision()), lock))
}

/// Parse a serialized schema snapshot and generate a `.proto` file + updated [`ProtoLock`].
pub fn generate_proto_from_json_with_lock(
    graph_json: &str,
    existing_lock: Option<&ProtoLock>,
) -> Result<(String, ProtoLock), CodegenError> {
    let graph = parse_snapshot_json(graph_json)?;
    generate_proto_with_lock(&graph, existing_lock)
}

/// Parse, preflight, validate, and generate declarations from a serialized
/// Axion schema snapshot (such as the response body of `GET /dt/graph`).
pub fn generate_from_json(graph_json: &str, target: Target) -> Result<String, CodegenError> {
    let graph = parse_snapshot_json(graph_json)?;
    generate(&graph, target)
}

fn invalid(message: impl Into<String>) -> CodegenError {
    CodegenError::InvalidSnapshot {
        message: message.into(),
    }
}

/// The snapshot field `name`, which must be present and of the kind `is_kind` checks.
fn require<'a>(
    obj: &'a serde_json::Map<String, Value>,
    name: &str,
    kind: &str,
    is_kind: fn(&Value) -> bool,
) -> Result<&'a Value, CodegenError> {
    match obj.get(name) {
        Some(value) if is_kind(value) => Ok(value),
        Some(_) => Err(invalid(format!("field `{name}` must be {kind}"))),
        None => Err(invalid(format!("missing required field `{name}`"))),
    }
}

/// Parse, preflight, and validate a serialized Axion schema snapshot without running an emitter.
pub fn parse_snapshot_json(graph_json: &str) -> Result<SchemaGraph, CodegenError> {
    let root: Value =
        serde_json::from_str(graph_json).map_err(|err| CodegenError::InvalidJson {
            message: err.to_string(),
            line: err.line(),
            column: err.column(),
        })?;

    let obj = root
        .as_object()
        .ok_or_else(|| CodegenError::InvalidSnapshot {
            message: "top-level snapshot value must be a JSON object".into(),
        })?;

    // Required envelope fields are checked here so Serde defaults cannot mask omissions; an
    // explicit `contract_version` string is mandatory.
    let version = require(obj, "contract_version", "a string", Value::is_string)?
        .as_str()
        .unwrap_or_default();
    if version != CONTRACT_VERSION {
        return Err(CodegenError::UnsupportedContractVersion {
            found: version.to_owned(),
            expected: CONTRACT_VERSION,
        });
    }
    let source = require(obj, "source", "a string", Value::is_string)?;
    if source.as_str().is_some_and(str::is_empty) {
        return Err(invalid("field `source` must be a non-empty string"));
    }
    for array_field in ["namespaces", "resources", "relationships", "routines"] {
        require(obj, array_field, "an array", Value::is_array)?;
    }
    require(obj, "capabilities", "an object", Value::is_object)?;

    let supplied_revision = match obj.get("revision") {
        None => None,
        Some(Value::String(rev)) => Some(rev.clone()),
        Some(_) => {
            return Err(CodegenError::InvalidSnapshot {
                message: "field `revision` must be a string when present".into(),
            });
        }
    };

    // Extract optional per-resource derived `id` values before decoding into `SchemaGraph`.
    let raw_resources = obj
        .get("resources")
        .and_then(Value::as_array)
        .ok_or_else(|| CodegenError::InvalidSnapshot {
            message: "field `resources` must be an array".into(),
        })?;
    let mut supplied_resource_ids: Vec<Option<ResourceId>> =
        Vec::with_capacity(raw_resources.len());
    for (idx, item) in raw_resources.iter().enumerate() {
        let Some(res_obj) = item.as_object() else {
            return Err(CodegenError::InvalidSnapshot {
                message: format!("resources[{idx}] must be an object"),
            });
        };
        if let Some(id_val) = res_obj.get("id") {
            let parsed_id: ResourceId = serde_json::from_value(id_val.clone()).map_err(|err| {
                CodegenError::InvalidSnapshot {
                    message: format!("resources[{idx}].id is invalid: {err}"),
                }
            })?;
            supplied_resource_ids.push(Some(parsed_id));
        } else {
            supplied_resource_ids.push(None);
        }
    }

    let graph: SchemaGraph =
        serde_json::from_value(root).map_err(|err| CodegenError::InvalidSnapshot {
            message: format!("failed to decode schema graph: {err}"),
        })?;

    graph.validate().map_err(|err| CodegenError::InvalidGraph {
        message: err.to_string(),
    })?;

    for (idx, (resource, supplied_id)) in graph
        .resources
        .iter()
        .zip(supplied_resource_ids)
        .enumerate()
    {
        if let Some(supplied) = supplied_id {
            let derived = resource.resource_id(&graph.source);
            if supplied != derived {
                return Err(CodegenError::InconsistentSnapshot {
                    message: format!(
                        "resources[{idx}] id `{}.{}` ({}) does not match derived `{}.{}` ({})",
                        supplied.namespace,
                        supplied.name,
                        supplied.kind,
                        derived.namespace,
                        derived.name,
                        derived.kind,
                    ),
                });
            }
        }
    }

    if let Some(supplied) = supplied_revision {
        let computed = graph.revision();
        if supplied != computed {
            return Err(CodegenError::InconsistentSnapshot {
                message: format!(
                    "snapshot revision `{supplied}` does not match computed graph revision `{computed}`"
                ),
            });
        }
    }

    Ok(graph)
}
