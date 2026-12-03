//! C# emitter: row, write and client types over the `Axion.Core` runtime.
//!
//! The output is safe for Native AOT: rows are read through a `System.Text.Json` source
//! generation context, and write models record only the properties that were assigned.
//!
//! Naming, keys and writable columns follow the TypeScript emitter. Decimal, date, time,
//! duration and binary values stay strings, so no precision or format is lost.

use crate::{
    CodegenError,
    client::segment,
    typescript::{
        effective_column_type, is_identity_column, supports_op, ts_string_literal as quote,
    },
};
use axion_db::{
    contract::{Column, LogicalType, Resource, ResourceId, SchemaGraph},
    csharp_type_of,
    naming::{TypeNames, identifier as ensure_valid_ident_start, pascal_segment},
};
use std::{
    collections::{BTreeMap, HashSet},
    fmt::Write,
};

/// Members a record or write model already has.
const TAKEN_MEMBERS: &[&str] = &[
    "Clone",
    "Deconstruct",
    "Equals",
    "EqualityContract",
    "GetHashCode",
    "GetType",
    "PrintMembers",
    "Set",
    "ToJson",
    "ToString",
];

const KEYWORDS: &[&str] = &[
    "abstract",
    "as",
    "base",
    "bool",
    "break",
    "byte",
    "case",
    "catch",
    "char",
    "checked",
    "class",
    "const",
    "continue",
    "decimal",
    "default",
    "delegate",
    "do",
    "double",
    "else",
    "enum",
    "event",
    "explicit",
    "extern",
    "false",
    "finally",
    "fixed",
    "float",
    "for",
    "foreach",
    "goto",
    "if",
    "implicit",
    "in",
    "int",
    "interface",
    "internal",
    "is",
    "lock",
    "long",
    "namespace",
    "new",
    "null",
    "object",
    "operator",
    "out",
    "override",
    "params",
    "private",
    "protected",
    "public",
    "readonly",
    "ref",
    "return",
    "sbyte",
    "sealed",
    "short",
    "sizeof",
    "stackalloc",
    "static",
    "string",
    "struct",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "typeof",
    "uint",
    "ulong",
    "unchecked",
    "unsafe",
    "ushort",
    "using",
    "virtual",
    "void",
    "volatile",
    "while",
];

/// Identity types that can be written into a URL.
const URL_KEY_KINDS: &[&str] = &[
    "string", "integer", "number", "boolean", "uuid", "date", "datetime", "time", "duration",
    "decimal", "enum",
];

/// C# type of a value, and whether it is a reference type.
fn type_name(ty: &LogicalType, sql: Option<&str>, write: bool) -> (&'static str, bool) {
    match csharp_type_of(ty, sql) {
        // Writes take a mutable JSON node instead of a parsed element.
        ("JsonElement", _) if write => ("JsonNode", true),
        found => found,
    }
}

/// A member name that is a valid identifier and unused in its class.
fn member(raw: &str, class: &str, used: &mut HashSet<String>) -> String {
    let base = ensure_valid_ident_start(&pascal_segment(raw));
    let mut name = base.clone();
    let mut n = 2;
    while name == class || used.contains(&name) {
        name = format!("{base}{n}");
        n += 1;
    }
    used.insert(name.clone());
    name
}

fn members() -> HashSet<String> {
    TAKEN_MEMBERS.iter().map(|s| (*s).to_owned()).collect()
}

fn parameter(name: &str, used: &mut HashSet<String>) -> String {
    let pascal = ensure_valid_ident_start(&pascal_segment(name));
    let mut chars = pascal.chars();
    let camel: String = chars
        .next()
        .map(|c| c.to_ascii_lowercase())
        .into_iter()
        .chain(chars)
        .collect();
    let mut candidate = camel.clone();
    let mut n = 2;
    while ["values", "cancellationToken"].contains(&candidate.as_str()) || used.contains(&candidate)
    {
        candidate = format!("{camel}{n}");
        n += 1;
    }
    used.insert(candidate.clone());
    if KEYWORDS.contains(&candidate.as_str()) {
        format!("@{candidate}")
    } else {
        candidate
    }
}

fn summary(out: &mut String, comment: Option<&str>, indent: &str) {
    let Some(text) = comment.map(str::trim).filter(|t| !t.is_empty()) else {
        return;
    };
    let text = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let _ = writeln!(out, "{indent}/// <summary>");
    for line in text.lines() {
        let _ = writeln!(out, "{indent}/// {line}");
    }
    let _ = writeln!(out, "{indent}/// </summary>");
}

fn write_row(out: &mut String, class: &str, resource: &Resource) {
    summary(out, resource.comment.as_deref(), "");
    let _ = writeln!(out, "public sealed record {class}\n{{");
    let mut used = members();
    for column in &resource.columns {
        let ty = effective_column_type(resource, column);
        let (name, _) = type_name(&ty, Some(&column.sql_type), false);
        let always = column.field_behavior().required_on_read;
        let optional = column.is_nullable || !always;
        let (required, mark) = if optional {
            ("", "?")
        } else {
            ("required ", "")
        };
        summary(out, column.comment.as_deref(), "    ");
        let property = member(&column.name, class, &mut used);
        let _ = writeln!(out, "    [JsonPropertyName({})]", quote(&column.name));
        let _ = writeln!(
            out,
            "    public {required}{name}{mark} {property} {{ get; init; }}"
        );
    }
    out.push_str("}\n\n");
}

/// A write model: only assigned properties are sent, so an explicit `null` clears a column and
/// an untouched one is left alone.
fn write_input(
    out: &mut String,
    class: &str,
    resource: &Resource,
    columns: &[&Column],
    create: bool,
) {
    let _ = writeln!(out, "public sealed class {class} : AxionWrite\n{{");
    let mut used = members();
    for column in columns {
        let ty = effective_column_type(resource, column);
        let (name, _) = type_name(&ty, Some(&column.sql_type), true);
        let behavior = column.field_behavior();
        let needed = create
            && behavior.required_on_create.unwrap_or(
                !column.generated && column.default_value.is_none() && !column.is_nullable,
            );
        let required = if needed { "required " } else { "" };
        let mark = if column.is_nullable { "?" } else { "" };
        summary(out, column.comment.as_deref(), "    ");
        let property = member(&column.name, class, &mut used);
        let _ = writeln!(
            out,
            "    public {required}{name}{mark} {property} {{ init => Set({}, value); }}",
            quote(&column.name)
        );
    }
    out.push_str("}\n\n");
}

struct Entry {
    id: ResourceId,
    class: String,
    row: String,
}

/// The C# names of one resource.
struct Names<'a> {
    class: &'a str,
    row: &'a str,
    create: Option<&'a str>,
    update: Option<&'a str>,
}

pub(crate) fn emit(graph: &SchemaGraph) -> Result<String, CodegenError> {
    // Names come from the contract the startup report also prints.
    let names = TypeNames::for_graph(graph);
    let mut resources: Vec<(ResourceId, &Resource)> = graph
        .resources
        .iter()
        .filter(|r| supports_op(graph, r, "read"))
        .map(|r| (r.resource_id(&graph.source), r))
        .collect();
    resources.sort_by_key(|(a, _)| a.key());

    let mut body = String::new();
    let mut entries = Vec::with_capacity(resources.len());
    for (id, resource) in resources {
        let Some(declared) = names.resource(&id) else {
            continue;
        };
        let row = declared.row.clone();
        let class = declared.client.clone();
        let keys = &resource.identity_spec.components;
        let create = supports_op(graph, resource, "create").then(|| declared.create.clone());
        let update = (supports_op(graph, resource, "update") && !keys.is_empty())
            .then(|| declared.update.clone());

        write_row(&mut body, &row, resource);
        if let Some(name) = &create {
            let columns: Vec<&Column> = resource
                .columns
                .iter()
                .filter(|c| c.field_behavior().create_allowed)
                .collect();
            write_input(&mut body, name, resource, &columns, true);
        }
        if let Some(name) = &update {
            let columns: Vec<&Column> = resource
                .columns
                .iter()
                .filter(|c| c.field_behavior().update_allowed && !is_identity_column(resource, c))
                .collect();
            write_input(&mut body, name, resource, &columns, false);
        }
        let names = Names {
            class: &class,
            row: &row,
            create: create.as_deref(),
            update: update.as_deref(),
        };
        write_resource(&mut body, graph, &id, resource, &names);
        entries.push(Entry { id, class, row });
    }

    // Namespace classes and the root client.
    let mut namespaces: BTreeMap<&str, Vec<&Entry>> = BTreeMap::new();
    for entry in &entries {
        namespaces
            .entry(&entry.id.namespace)
            .or_default()
            .push(entry);
    }
    let mut root = String::new();
    let mut root_members: HashSet<String> = members();
    for (namespace, list) in &namespaces {
        let class = names.namespace(namespace).map_or_else(
            || format!("{}Schema", pascal_segment(namespace)),
            str::to_owned,
        );
        let _ = writeln!(body, "public sealed class {class}(HttpClient http)\n{{");
        let mut used = members();
        for entry in list {
            let property = member(&entry.id.name, &class, &mut used);
            let _ = writeln!(body, "    public {} {property} => new(http);", entry.class);
        }
        body.push_str("}\n\n");
        let property = member(namespace, "AxionClient", &mut root_members);
        let _ = writeln!(root, "    public {class} {property} => new(http);");
    }

    let mut out = String::new();
    let _ = writeln!(out, "// <auto-generated />");
    let _ = writeln!(out, "// Generated by axion-codegen. Do not edit manually.");
    let _ = writeln!(out, "// Graph revision: {}", graph.revision());
    out.push_str("#nullable enable\n");
    out.push_str("using System;\nusing System.Collections.Generic;\nusing System.Net.Http;\n");
    out.push_str("using System.Text.Json;\nusing System.Text.Json.Nodes;\n");
    out.push_str("using System.Text.Json.Serialization;\nusing System.Threading;\n");
    out.push_str("using System.Threading.Tasks;\nusing Axion;\n\n");
    out.push_str("namespace Axion.Generated;\n\n");
    out.push_str("/// <summary>Typed access to a running Axion server.</summary>\n");
    out.push_str("public sealed class AxionClient(HttpClient http)\n{\n");
    out.push_str(&root);
    out.push_str("}\n\n");
    out.push_str(&body);
    out.push_str(
        "[JsonSourceGenerationOptions(NumberHandling = JsonNumberHandling.AllowReadingFromString,\n    Converters = [typeof(AxionDateTimeConverter), typeof(AxionDateTimeOffsetConverter)])]\n",
    );
    for entry in &entries {
        let _ = writeln!(out, "[JsonSerializable(typeof({}))]", entry.row);
        let _ = writeln!(out, "[JsonSerializable(typeof(List<{}>))]", entry.row);
    }
    if entries.is_empty() {
        out.push_str("[JsonSerializable(typeof(JsonElement))]\n");
    }
    out.push_str("internal sealed partial class AxionJsonContext : JsonSerializerContext;\n");
    Ok(out)
}

fn write_resource(
    out: &mut String,
    graph: &SchemaGraph,
    id: &ResourceId,
    resource: &Resource,
    names: &Names<'_>,
) {
    let &Names {
        class,
        row,
        create,
        update,
    } = names;
    let path = quote(&format!("{}/{}", segment(&id.namespace), segment(&id.name)));
    let one = format!("AxionJsonContext.Default.{row}");
    let many = format!("AxionJsonContext.Default.List{row}");
    let _ = writeln!(out, "public sealed class {class}(HttpClient http)\n{{");
    let _ = writeln!(out, "    private const string Path = {path};\n");
    let _ = writeln!(
        out,
        "    public Task<List<{row}>> ListAsync(AxionList? options = null, CancellationToken cancellationToken = default) =>\n        AxionHttp.GetAsync(http, AxionHttp.ListPath(Path, options), {many}, cancellationToken);\n"
    );
    if !graph.capabilities.keyset_types.is_empty()
        && !resource.identity_spec.components.is_empty()
        && resource.column("cursor").is_none()
    {
        let _ = writeln!(
            out,
            "    /// <summary>Keyset pagination: pass the previous page's NextCursor.</summary>\n    public Task<AxionPage<{row}>> PageAsync(string? cursor = null, AxionList? options = null, CancellationToken cancellationToken = default) =>\n        AxionHttp.PageAsync(http, AxionHttp.ListPath(Path, options, cursor ?? \"\"), {many}, cancellationToken);\n"
        );
    }
    if graph.capabilities.projection || graph.capabilities.expansion {
        out.push_str(
            "    /// <summary>Filters, projection and expansion through $query.</summary>\n",
        );
        out.push_str("    public Task<JsonElement> QueryAsync(JsonObject spec, CancellationToken cancellationToken = default) =>\n        AxionHttp.QueryAsync(http, Path + \"/$query\", spec, cancellationToken);\n\n");
    }
    if let Some(create) = create {
        let _ = writeln!(
            out,
            "    public Task<{row}> CreateAsync({create} values, CancellationToken cancellationToken = default) =>\n        AxionHttp.WriteAsync(http, HttpMethod.Post, Path, values, {one}, cancellationToken);\n"
        );
    }
    let keys = &resource.identity_spec.components;
    let addressable = !keys.is_empty()
        && keys
            .iter()
            .all(|k| URL_KEY_KINDS.contains(&k.r#type.kind.as_str()));
    if addressable {
        let mut used = HashSet::new();
        let named: Vec<(String, &str, &'static str)> = keys
            .iter()
            .map(|k| {
                let sql = resource
                    .columns
                    .iter()
                    .find(|c| c.name == k.name)
                    .map(|c| c.sql_type.as_str());
                let (ty, _) = type_name(&k.r#type, sql, false);
                (parameter(&k.name, &mut used), k.name.as_str(), ty)
            })
            .collect();
        let signature: Vec<String> = named.iter().map(|(p, _, ty)| format!("{ty} {p}")).collect();
        let signature = signature.join(", ");
        // One key goes in the path; composite keys are query parameters of the collection.
        let locate = if let [(p, _, _)] = named.as_slice() {
            format!("AxionHttp.KeyPath(Path, {p})")
        } else {
            let pairs: Vec<String> = named
                .iter()
                .map(|(p, column, _)| format!("({}, {p})", quote(column)))
                .collect();
            format!("AxionHttp.KeyQuery(Path, {})", pairs.join(", "))
        };
        let _ = writeln!(
            out,
            "    public Task<{row}> GetAsync({signature}, CancellationToken cancellationToken = default) =>\n        AxionHttp.GetAsync(http, {locate}, {one}, cancellationToken);\n"
        );
        if let Some(update) = update {
            let _ = writeln!(
                out,
                "    public Task<{row}> UpdateAsync({signature}, {update} values, CancellationToken cancellationToken = default) =>\n        AxionHttp.WriteAsync(http, HttpMethod.Patch, {locate}, values, {one}, cancellationToken);\n"
            );
        }
        if supports_op(graph, resource, "delete") {
            let _ = writeln!(
                out,
                "    public Task DeleteAsync({signature}, CancellationToken cancellationToken = default) =>\n        AxionHttp.DeleteAsync(http, {locate}, cancellationToken);\n"
            );
        }
    }
    out.push_str("}\n\n");
}
