//! `createAxionClient` emitter: binds the generated types to the routes `axion-server` mounts.

use crate::typescript::{EmittedResource, EmittedRoutine, supports_op, ts_string_literal as quote};
use axion_db::contract::{ResourceId, SchemaGraph};
use std::{collections::BTreeMap, fmt::Write};

const RUNTIME: &str = include_str!("client_runtime.ts");

/// Identity types the server accepts in a URL; others are only reachable through `$lookup` and `$record`.
const URL_KEY_KINDS: &[&str] = &[
    "string", "integer", "number", "decimal", "boolean", "uuid", "date", "datetime", "time",
    "duration", "enum",
];

/// Percent-encode one path segment the way `encodeURIComponent` does.
pub(crate) fn segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()$".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn resource_members(graph: &SchemaGraph, entry: &EmittedResource) -> Vec<String> {
    let Some(resource) = graph
        .resources
        .iter()
        .find(|r| r.resource_id(&graph.source) == entry.id)
    else {
        return Vec::new();
    };
    let ResourceId {
        namespace, name, ..
    } = &entry.id;
    let path = quote(&format!("/{}/{}", segment(namespace), segment(name)));
    let row = &entry.row;
    let mut members = vec![format!("...axionList<{row}>(http, {path})")];
    if !graph.capabilities.keyset_types.is_empty()
        && !resource.identity_spec.components.is_empty()
        && resource.column("cursor").is_none()
    {
        members.push(format!("...axionPaged<{row}>(http, {path})"));
    }
    if graph.capabilities.projection || graph.capabilities.expansion {
        members.push(format!("...axionQuery(http, {path})"));
    }
    if let Some(create) = &entry.create {
        members.push(format!("...axionCreate<{create}, {row}>(http, {path})"));
    }
    let keys = &resource.identity_spec.components;
    let url_keys = !keys.is_empty()
        && keys
            .iter()
            .all(|k| URL_KEY_KINDS.contains(&k.r#type.kind.as_str()));
    let Some(identity) = entry.identity.as_ref().filter(|_| url_keys) else {
        return members;
    };
    let locate = if let [key] = keys.as_slice() {
        format!("axionKeyPath<{identity}>({path}, {})", quote(&key.name))
    } else {
        let names: Vec<_> = keys.iter().map(|k| quote(&k.name)).collect();
        format!("axionKeyQuery<{identity}>({path}, [{}])", names.join(", "))
    };
    // Composite keys are read through the collection route, which returns one record.
    members.push(format!("...axionGet<{identity}, {row}>(http, {locate})"));
    if let Some(update) = &entry.update {
        members.push(format!(
            "...axionUpdate<{identity}, {update}, {row}>(http, {locate})"
        ));
    }
    if supports_op(graph, resource, "delete") {
        members.push(format!("...axionDelete<{identity}>(http, {locate})"));
    }
    members
}

pub(crate) fn write_client(
    out: &mut String,
    graph: &SchemaGraph,
    resources: &[EmittedResource],
    routines: &[EmittedRoutine],
) {
    out.push('\n');
    out.push_str(RUNTIME);

    // namespace -> member name -> source of its value
    let mut tree: BTreeMap<&str, BTreeMap<&str, String>> = BTreeMap::new();
    for entry in resources {
        let members = resource_members(graph, entry);
        if members.is_empty() {
            continue;
        }
        tree.entry(&entry.id.namespace)
            .or_default()
            .entry(&entry.id.name)
            .or_insert_with(|| format!("{{\n        {},\n      }}", members.join(",\n        ")));
    }

    // namespace -> "$fn" | "$proc" -> call name -> source
    let mut calls: BTreeMap<&str, BTreeMap<&str, Vec<String>>> = BTreeMap::new();
    for routine in routines {
        let (prefix, group) = if routine.object_type == "procedure" {
            ("proc", "$proc")
        } else {
            ("fn", "$fn")
        };
        // Overloads share a base route and are told apart by their signature id.
        let overloaded = graph
            .routines
            .iter()
            .filter(|r| {
                r.schema == routine.schema
                    && r.name == routine.name
                    && r.object_type == routine.object_type
            })
            .count()
            > 1;
        let mut path = format!(
            "/{}/{prefix}/{}",
            segment(&routine.schema),
            segment(&routine.name)
        );
        let mut key = routine.name.clone();
        if overloaded {
            let _ = write!(path, "/{}", segment(&routine.signature_id));
            let _ = write!(key, ":{}", routine.signature_id);
        }
        calls
            .entry(&routine.schema)
            .or_default()
            .entry(group)
            .or_default()
            .push(format!(
                "{}: axionCall<{}, {}>(http, {})",
                quote(&key),
                routine.args,
                routine.result,
                quote(&path)
            ));
    }
    for (namespace, groups) in calls {
        for (group, entries) in groups {
            tree.entry(namespace).or_default().insert(
                group,
                format!("{{\n        {},\n      }}", entries.join(",\n        ")),
            );
        }
    }

    out.push_str("\nexport function createAxionClient(options: AxionClientOptions) {\n");
    out.push_str("  const http = axionTransport(options);\n  return {\n");
    for (namespace, members) in tree {
        let _ = writeln!(out, "    {}: {{", quote(namespace));
        for (name, value) in members {
            let _ = writeln!(out, "      {}: {value},", quote(name));
        }
        out.push_str("    },\n");
    }
    out.push_str("  };\n}\n\nexport type AxionClient = ReturnType<typeof createAxionClient>;\n");
}
