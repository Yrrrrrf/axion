//! Deterministic TypeScript declaration (`.d.ts`) emitter.

use crate::CodegenError;
use axion_db::{
    contract::{CONTRACT_VERSION, Column, LogicalType, Resource, ResourceId, Routine, SchemaGraph},
    validation::column_type,
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
    fmt::Write,
};

const RESERVED_SYMBOLS: &[&str] = &[
    "AxionJson",
    "AxionResourceId",
    "AxionNamedIdentity",
    "AxionRecordRef",
    "AxionIdentityValue",
    "AxionSchema",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenderMode {
    Read,
    Input { strict: bool },
}

#[derive(Default)]
struct HelperUsage {
    json: bool,
    record_ref: bool,
    identity_value: bool,
}

impl HelperUsage {
    fn mark_record_ref(&mut self) {
        self.record_ref = true;
        self.identity_value = true;
    }

    fn mark_identity_value(&mut self) {
        self.identity_value = true;
        self.record_ref = true;
    }
}

struct SymbolAllocator {
    used: HashSet<String>,
}

impl SymbolAllocator {
    fn new() -> Self {
        let mut used = HashSet::new();
        for &sym in RESERVED_SYMBOLS {
            used.insert(sym.to_owned());
        }
        Self { used }
    }

    /// Allocate a base prefix such that every `<prefix><suffix>` is unique.
    /// When a collision occurs, a deterministic 8-hex-char FNV-1a/stable hash
    /// derived from `canonical_key` is appended (with numeric fallback if ever needed).
    fn allocate_group(&mut self, base: &str, suffixes: &[&str], canonical_key: &str) -> String {
        if self.group_available(base, suffixes) {
            self.reserve_group(base, suffixes);
            return base.to_owned();
        }
        let tag = stable_hex_tag(canonical_key);
        let hashed = format!("{base}_{tag}");
        if self.group_available(&hashed, suffixes) {
            self.reserve_group(&hashed, suffixes);
            return hashed;
        }
        let mut counter = 2usize;
        loop {
            let candidate = format!("{hashed}_{counter}");
            if self.group_available(&candidate, suffixes) {
                self.reserve_group(&candidate, suffixes);
                return candidate;
            }
            counter += 1;
        }
    }

    fn group_available(&self, base: &str, suffixes: &[&str]) -> bool {
        suffixes
            .iter()
            .all(|suffix| !self.used.contains(&format!("{base}{suffix}")))
    }

    fn reserve_group(&mut self, base: &str, suffixes: &[&str]) {
        for suffix in suffixes {
            self.used.insert(format!("{base}{suffix}"));
        }
    }
}

/// Deterministic 64-bit FNV-1a hash truncated to 8 lowercase hex characters.
fn stable_hex_tag(input: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{:08x}", (hash >> 32) as u32 ^ (hash as u32))
}

pub(crate) struct EmittedRoutine {
    pub(crate) schema: String,
    pub(crate) name: String,
    pub(crate) object_type: String,
    pub(crate) signature_id: String,
    pub(crate) args: String,
    pub(crate) result: String,
}

pub(crate) struct EmittedResource {
    pub(crate) id: ResourceId,
    pub(crate) row: String,
    pub(crate) create: Option<String>,
    pub(crate) update: Option<String>,
    pub(crate) identity: Option<String>,
}

pub(crate) fn emit(graph: &SchemaGraph, client: bool) -> Result<String, CodegenError> {
    let mut helpers = HelperUsage::default();
    let mut allocator = SymbolAllocator::new();
    let mut body = String::new();

    // Sort readable resources deterministically by complete ResourceId.
    let mut resources: Vec<(ResourceId, &Resource)> = graph
        .resources
        .iter()
        .filter(|r| supports_op(graph, r, "read"))
        .map(|r| (r.resource_id(&graph.source), r))
        .collect();
    resources.sort_by(|(a, _), (b, _)| {
        (&a.namespace, &a.name, &a.kind, &a.source).cmp(&(
            &b.namespace,
            &b.name,
            &b.kind,
            &b.source,
        ))
    });

    let mut emitted_resources = Vec::with_capacity(resources.len());
    for (id, resource) in resources {
        let has_create = supports_op(graph, resource, "create");
        let has_identity = !resource.identity_spec.components.is_empty();
        let has_update = supports_op(graph, resource, "update") && has_identity;

        let mut suffixes = vec!["Row"];
        if has_create {
            suffixes.push("Create");
        }
        if has_update {
            suffixes.push("Update");
        }
        if has_identity {
            suffixes.push("Identity");
        }

        let base_raw = format!(
            "{}{}",
            pascal_segment(&id.namespace),
            pascal_segment(&id.name)
        );
        let base_sanitized = ensure_valid_ident_start(&base_raw);
        let prefix = allocator.allocate_group(&base_sanitized, &suffixes, &id.key());

        let row_name = format!("{prefix}Row");
        let create_name = has_create.then(|| format!("{prefix}Create"));
        let update_name = has_update.then(|| format!("{prefix}Update"));
        let identity_name = has_identity.then(|| format!("{prefix}Identity"));

        write_resource_row(&mut body, &row_name, resource, &mut helpers);
        if let Some(ref name) = create_name {
            write_resource_create(&mut body, name, resource, &mut helpers);
        }
        if let Some(ref name) = update_name {
            write_resource_update(&mut body, name, resource, &mut helpers);
        }
        if let Some(ref name) = identity_name {
            write_resource_identity(&mut body, name, resource, &mut helpers);
        }

        emitted_resources.push(EmittedResource {
            id,
            row: row_name,
            create: create_name,
            update: update_name,
            identity: identity_name,
        });
    }

    let mut emitted_routines = Vec::new();

    // Routines: emit only when graph advertises `invoke`.
    if graph
        .capabilities
        .operations
        .iter()
        .any(|op| op == "invoke")
    {
        let mut routines: Vec<&Routine> = graph
            .routines
            .iter()
            .filter(|r| r.supported && matches!(r.object_type.as_str(), "function" | "procedure"))
            .collect();
        routines.sort_by(|a, b| {
            (&a.schema, &a.object_type, &a.name, &a.signature_id).cmp(&(
                &b.schema,
                &b.object_type,
                &b.name,
                &b.signature_id,
            ))
        });

        let mut seen_routine_ids: HashSet<(&str, &str, &str, &str)> = HashSet::new();
        for routine in routines {
            if routine.signature_id.is_empty() {
                return Err(CodegenError::Unrenderable {
                    context: format!("{}.{}", routine.schema, routine.name),
                    message: "callable routine is missing a signature_id".into(),
                });
            }
            let key = (
                routine.schema.as_str(),
                routine.object_type.as_str(),
                routine.name.as_str(),
                routine.signature_id.as_str(),
            );
            if !seen_routine_ids.insert(key) {
                return Err(CodegenError::Unrenderable {
                    context: format!(
                        "{}.{} ({})",
                        routine.schema, routine.name, routine.signature_id
                    ),
                    message: "duplicate callable routine declaration identity".into(),
                });
            }

            let base_raw = format!(
                "{}{}{}_{}",
                pascal_segment(&routine.schema),
                pascal_segment(&routine.object_type),
                pascal_segment(&routine.name),
                sanitize_ident_tail(&routine.signature_id),
            );
            let base_sanitized = ensure_valid_ident_start(&base_raw);
            let canonical_key = format!(
                "{}:{}:{}:{}",
                routine.schema, routine.object_type, routine.name, routine.signature_id
            );
            let prefix =
                allocator.allocate_group(&base_sanitized, &["Args", "Result"], &canonical_key);

            write_routine(&mut body, &prefix, routine, &mut helpers);
            emitted_routines.push(EmittedRoutine {
                schema: routine.schema.clone(),
                name: routine.name.clone(),
                object_type: routine.object_type.clone(),
                signature_id: routine.signature_id.clone(),
                args: format!("{prefix}Args"),
                result: format!("{prefix}Result"),
            });
        }
    }

    // Assemble final file: header + needed helpers + declarations + AxionSchema registry.
    let mut out = String::new();
    let _ = writeln!(out, "// Generated by axion-codegen. Do not edit manually.");
    let _ = writeln!(out, "// Contract version: {CONTRACT_VERSION}");
    let _ = writeln!(out, "// Graph revision: {}", graph.revision());

    if helpers.json {
        out.push('\n');
        write_json_helper(&mut out);
    }
    if helpers.record_ref || helpers.identity_value {
        out.push('\n');
        write_identity_helpers(&mut out);
    }

    if !body.is_empty() {
        out.push_str(&body);
    }

    out.push('\n');
    write_schema_registry(&mut out, &emitted_resources);

    if client {
        crate::client::write_client(&mut out, graph, &emitted_resources, &emitted_routines);
    }

    // Guarantee LF endings and a single trailing newline.
    if !out.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

pub(crate) fn supports_op(graph: &SchemaGraph, resource: &Resource, op: &str) -> bool {
    graph.capabilities.operations.iter().any(|o| o == op)
        && resource.supported_operations.iter().any(|o| o == op)
}

fn is_identity_column(resource: &Resource, col: &Column) -> bool {
    resource
        .identity_spec
        .components
        .iter()
        .any(|part| part.name == col.name)
}

fn effective_column_type<'a>(resource: &Resource, col: &'a Column) -> Cow<'a, LogicalType> {
    let strict = is_identity_column(resource, col) && resource.identity_spec.strategy == "native";
    if strict {
        Cow::Borrowed(&col.logical_type)
    } else {
        column_type(col)
    }
}

fn write_resource_row(
    out: &mut String,
    name: &str,
    resource: &Resource,
    helpers: &mut HelperUsage,
) {
    out.push('\n');
    write_doc_comment(out, resource.comment.as_deref(), "");
    if resource.columns.is_empty() {
        let _ = writeln!(out, "export type {name} = Record<string, never>;");
        return;
    }
    let _ = writeln!(out, "export interface {name} {{");
    for col in &resource.columns {
        write_doc_comment(out, col.comment.as_deref(), "  ");
        let behavior = col.field_behavior();
        let ty = effective_column_type(resource, col);
        let rendered = render_type(&ty, RenderMode::Read, col.is_nullable, helpers);
        let opt = if behavior.required_on_read { "" } else { "?" };
        let _ = writeln!(out, "  {}{opt}: {rendered};", ts_string_literal(&col.name));
    }
    let _ = writeln!(out, "}}");
}

fn write_resource_create(
    out: &mut String,
    name: &str,
    resource: &Resource,
    helpers: &mut HelperUsage,
) {
    out.push('\n');
    let writable: Vec<&Column> = resource
        .columns
        .iter()
        .filter(|col| col.field_behavior().create_allowed)
        .collect();
    if writable.is_empty() {
        let _ = writeln!(out, "export type {name} = Record<string, never>;");
        return;
    }
    let _ = writeln!(out, "export interface {name} {{");
    for col in writable {
        write_doc_comment(out, col.comment.as_deref(), "  ");
        let behavior = col.field_behavior();
        let required = behavior
            .required_on_create
            .unwrap_or(!col.generated && col.default_value.is_none() && !col.is_nullable);
        let strict =
            is_identity_column(resource, col) && resource.identity_spec.strategy == "native";
        let ty = effective_column_type(resource, col);
        let rendered = render_type(&ty, RenderMode::Input { strict }, col.is_nullable, helpers);
        let opt = if required { "" } else { "?" };
        let _ = writeln!(out, "  {}{opt}: {rendered};", ts_string_literal(&col.name));
    }
    let _ = writeln!(out, "}}");
}

fn write_resource_update(
    out: &mut String,
    name: &str,
    resource: &Resource,
    helpers: &mut HelperUsage,
) {
    out.push('\n');
    let writable: Vec<&Column> = resource
        .columns
        .iter()
        .filter(|col| col.field_behavior().update_allowed && !is_identity_column(resource, col))
        .collect();
    if writable.is_empty() {
        let _ = writeln!(out, "export type {name} = Record<string, never>;");
        return;
    }
    let _ = writeln!(out, "export interface {name} {{");
    for col in writable {
        write_doc_comment(out, col.comment.as_deref(), "  ");
        let ty = effective_column_type(resource, col);
        let rendered = render_type(
            &ty,
            RenderMode::Input { strict: false },
            col.is_nullable,
            helpers,
        );
        let _ = writeln!(out, "  {}?: {rendered};", ts_string_literal(&col.name));
    }
    let _ = writeln!(out, "}}");
}

fn write_resource_identity(
    out: &mut String,
    name: &str,
    resource: &Resource,
    helpers: &mut HelperUsage,
) {
    out.push('\n');
    let strict = resource.identity_spec.strategy == "native";
    let _ = writeln!(out, "export interface {name} {{");
    for component in &resource.identity_spec.components {
        let rendered = render_type(
            &component.r#type,
            RenderMode::Input { strict },
            false,
            helpers,
        );
        let _ = writeln!(out, "  {}: {rendered};", ts_string_literal(&component.name));
    }
    let _ = writeln!(out, "}}");
}

fn write_routine(out: &mut String, prefix: &str, routine: &Routine, helpers: &mut HelperUsage) {
    out.push('\n');
    write_doc_comment(out, routine.description.as_deref(), "");
    let args_name = format!("{prefix}Args");
    let input_params: Vec<_> = routine
        .parameters
        .iter()
        .filter(|p| matches!(p.mode.as_str(), "IN" | "INOUT"))
        .collect();
    if input_params.is_empty() {
        let _ = writeln!(out, "export type {args_name} = Record<string, never>;");
    } else {
        let _ = writeln!(out, "export interface {args_name} {{");
        for param in input_params {
            let rendered = render_type(
                &param.logical_type,
                RenderMode::Input { strict: false },
                param.logical_type.nullable,
                helpers,
            );
            let opt = if param.has_default { "?" } else { "" };
            let _ = writeln!(
                out,
                "  {}{opt}: {rendered};",
                ts_string_literal(&param.name)
            );
        }
        let _ = writeln!(out, "}}");
    }

    out.push('\n');
    let result_name = format!("{prefix}Result");
    let result_ts =
        if routine.return_type.as_deref() == Some("void") && routine.output_fields.is_empty() {
            "null".to_owned()
        } else {
            render_type(
                &routine.result_type,
                RenderMode::Read,
                routine.result_type.nullable,
                helpers,
            )
        };
    let _ = writeln!(out, "export type {result_name} = {result_ts};");
}

fn render_type(
    ty: &LogicalType,
    mode: RenderMode,
    nullable: bool,
    helpers: &mut HelperUsage,
) -> String {
    let base = match ty.kind.as_str() {
        "string" => "string".to_owned(),
        "boolean" => "boolean".to_owned(),
        "number" => "number".to_owned(),
        "integer" => match mode {
            RenderMode::Read | RenderMode::Input { strict: true } => "number".to_owned(),
            RenderMode::Input { strict: false } => "number | string".to_owned(),
        },
        "decimal" | "uuid" | "date" | "time" | "datetime" | "duration" | "binary" => {
            "string".to_owned()
        }
        "enum" => {
            if ty.values.is_empty() {
                "string".to_owned()
            } else {
                ty.values
                    .iter()
                    .map(|v| ts_string_literal(v))
                    .collect::<Vec<_>>()
                    .join(" | ")
            }
        }
        "array" | "set" => {
            let inner = ty
                .element
                .as_deref()
                .map(|elem| render_type(elem, mode, elem.nullable, helpers))
                .unwrap_or_else(|| "unknown".to_owned());
            format!("Array<{inner}>")
        }
        "tuple" => {
            let items: Vec<String> = ty
                .items
                .iter()
                .map(|item| render_type(item, mode, item.nullable, helpers))
                .collect();
            format!("[{}]", items.join(", "))
        }
        "union" => {
            let mut parts = Vec::with_capacity(ty.variants.len());
            for variant in &ty.variants {
                let rendered = render_type(variant, mode, variant.nullable, helpers);
                if !parts.contains(&rendered) {
                    parts.push(rendered);
                }
            }
            if parts.is_empty() {
                "unknown".to_owned()
            } else {
                parts.join(" | ")
            }
        }
        "object" => render_object_type(ty, mode, helpers),
        "json" => {
            helpers.json = true;
            "AxionJson".to_owned()
        }
        "null" => "null".to_owned(),
        "record" => {
            helpers.mark_record_ref();
            if let Some(ref target) = ty.reference {
                format!(
                    "AxionRecordRef<{{ \"source\": {}; \"namespace\": {}; \"name\": {}; \"kind\": {} }}>",
                    ts_string_literal(&target.source),
                    ts_string_literal(&target.namespace),
                    ts_string_literal(&target.name),
                    ts_string_literal(&target.kind),
                )
            } else {
                "AxionRecordRef".to_owned()
            }
        }
        "key" => {
            helpers.mark_identity_value();
            "AxionIdentityValue".to_owned()
        }
        _ => "unknown".to_owned(),
    };

    if nullable && base != "null" && base != "unknown" {
        format!("{base} | null")
    } else {
        base
    }
}

fn render_object_type(ty: &LogicalType, mode: RenderMode, helpers: &mut HelperUsage) -> String {
    let is_open = ty.open.unwrap_or(ty.fields.is_empty());
    if ty.fields.is_empty() {
        if !is_open {
            return "Record<string, never>".to_owned();
        }
        let val_ty = ty
            .additional_type
            .as_deref()
            .map(|add| render_type(add, mode, add.nullable, helpers))
            .unwrap_or_else(|| "unknown".to_owned());
        return format!("{{ [key: string]: {val_ty} }}");
    }

    let mut members = Vec::with_capacity(ty.fields.len() + 1);
    let mut rendered_field_types = Vec::with_capacity(ty.fields.len());
    let mut has_optional = false;

    for (field_name, field_ty) in &ty.fields {
        let is_opt = ty.optional_fields.iter().any(|opt| opt == field_name);
        if is_opt {
            has_optional = true;
        }
        let field_ts = render_type(field_ty, mode, field_ty.nullable, helpers);
        let opt_mark = if is_opt { "?" } else { "" };
        members.push(format!(
            "{}{opt_mark}: {field_ts}",
            ts_string_literal(field_name)
        ));
        rendered_field_types.push(field_ts);
    }

    if is_open {
        if let Some(add) = ty.additional_type.as_deref() {
            let add_ts = render_type(add, mode, add.nullable, helpers);
            let mut index_parts = vec![add_ts];
            for ft in rendered_field_types {
                if !index_parts.contains(&ft) {
                    index_parts.push(ft);
                }
            }
            if has_optional && !index_parts.iter().any(|p| p == "undefined") {
                index_parts.push("undefined".to_owned());
            }
            members.push(format!("[key: string]: {}", index_parts.join(" | ")));
        } else {
            members.push("[key: string]: unknown".to_owned());
        }
    }

    format!("{{ {}; }}", members.join("; "))
}

fn write_json_helper(out: &mut String) {
    let _ = writeln!(out, "export type AxionJson =");
    let _ = writeln!(out, "  | string");
    let _ = writeln!(out, "  | number");
    let _ = writeln!(out, "  | boolean");
    let _ = writeln!(out, "  | null");
    let _ = writeln!(out, "  | Array<AxionJson>");
    let _ = writeln!(out, "  | {{ [key: string]: AxionJson }};");
}

fn write_identity_helpers(out: &mut String) {
    let _ = writeln!(out, "export interface AxionResourceId {{");
    let _ = writeln!(out, "  \"source\": string;");
    let _ = writeln!(out, "  \"namespace\": string;");
    let _ = writeln!(out, "  \"name\": string;");
    let _ = writeln!(out, "  \"kind\": string;");
    let _ = writeln!(out, "}}");
    out.push('\n');
    let _ = writeln!(out, "export interface AxionNamedIdentity {{");
    let _ = writeln!(out, "  \"name\": string;");
    let _ = writeln!(out, "  \"value\": AxionIdentityValue;");
    let _ = writeln!(out, "}}");
    out.push('\n');
    let _ = writeln!(
        out,
        "export interface AxionRecordRef<TResource extends AxionResourceId = AxionResourceId> {{"
    );
    let _ = writeln!(out, "  \"resource\": TResource;");
    let _ = writeln!(out, "  \"identity\": Array<AxionNamedIdentity>;");
    let _ = writeln!(out, "}}");
    out.push('\n');
    let _ = writeln!(out, "export type AxionIdentityValue =");
    let _ = writeln!(out, "  | {{ \"type\": \"null\"; \"value\": null }}");
    let _ = writeln!(out, "  | {{ \"type\": \"boolean\"; \"value\": boolean }}");
    let _ = writeln!(out, "  | {{ \"type\": \"integer\"; \"value\": string }}");
    let _ = writeln!(out, "  | {{ \"type\": \"number\"; \"value\": string }}");
    let _ = writeln!(out, "  | {{ \"type\": \"decimal\"; \"value\": string }}");
    let _ = writeln!(out, "  | {{ \"type\": \"string\"; \"value\": string }}");
    let _ = writeln!(out, "  | {{ \"type\": \"uuid\"; \"value\": string }}");
    let _ = writeln!(
        out,
        "  | {{ \"type\": \"record\"; \"value\": AxionRecordRef }}"
    );
    let _ = writeln!(out, "  | {{ \"type\": \"datetime\"; \"value\": string }}");
    let _ = writeln!(out, "  | {{ \"type\": \"date\"; \"value\": string }}");
    let _ = writeln!(out, "  | {{ \"type\": \"time\"; \"value\": string }}");
    let _ = writeln!(out, "  | {{ \"type\": \"duration\"; \"value\": string }}");
    let _ = writeln!(out, "  | {{ \"type\": \"binary\"; \"value\": string }}");
    let _ = writeln!(
        out,
        "  | {{ \"type\": \"tuple\"; \"value\": Array<AxionIdentityValue> }}"
    );
    let _ = writeln!(
        out,
        "  | {{ \"type\": \"array\"; \"value\": Array<AxionIdentityValue> }}"
    );
    let _ = writeln!(
        out,
        "  | {{ \"type\": \"object\"; \"value\": {{ [key: string]: AxionIdentityValue }} }};"
    );
}

fn write_schema_registry(out: &mut String, resources: &[EmittedResource]) {
    if resources.is_empty() {
        let _ = writeln!(out, "export type AxionSchema = Record<string, never>;");
        return;
    }

    // Group by exact namespace -> exact resource name -> exact resource kind.
    let mut tree: BTreeMap<&str, BTreeMap<&str, BTreeMap<&str, &EmittedResource>>> =
        BTreeMap::new();
    for res in resources {
        tree.entry(&res.id.namespace)
            .or_default()
            .entry(&res.id.name)
            .or_default()
            .insert(&res.id.kind, res);
    }

    let _ = writeln!(out, "export interface AxionSchema {{");
    for (ns, names) in tree {
        let _ = writeln!(out, "  {}: {{", ts_string_literal(ns));
        for (res_name, kinds) in names {
            let _ = writeln!(out, "    {}: {{", ts_string_literal(res_name));
            for (kind, entry) in kinds {
                let _ = writeln!(out, "      {}: {{", ts_string_literal(kind));
                let _ = writeln!(out, "        \"Row\": {};", entry.row);
                if let Some(ref create) = entry.create {
                    let _ = writeln!(out, "        \"Create\": {create};");
                }
                if let Some(ref update) = entry.update {
                    let _ = writeln!(out, "        \"Update\": {update};");
                }
                if let Some(ref identity) = entry.identity {
                    let _ = writeln!(out, "        \"Identity\": {identity};");
                }
                let _ = writeln!(out, "      }};");
            }
            let _ = writeln!(out, "    }};");
        }
        let _ = writeln!(out, "  }};");
    }
    let _ = writeln!(out, "}}");
}

/// Centralized TypeScript string literal quoting backed by `serde_json`,
/// also escaping U+2028 / U+2029 line/paragraph separators.
pub(crate) fn ts_string_literal(raw: &str) -> String {
    let encoded = serde_json::to_string(raw).unwrap_or_else(|_| "\"\"".to_owned());
    encoded
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// Neutralize comment terminators and control characters in developer descriptions.
fn write_doc_comment(out: &mut String, comment: Option<&str>, indent: &str) {
    let Some(raw) = comment else {
        return;
    };
    let sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_control() || c == '\u{2028}' || c == '\u{2029}' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let trimmed = sanitized.split_whitespace().collect::<Vec<_>>().join(" ");
    if trimmed.is_empty() {
        return;
    }
    let safe = trimmed.replace("*/", "*\\/");
    let _ = writeln!(out, "{indent}/** {safe} */");
}

fn pascal_segment(raw: &str) -> String {
    let mut out = String::new();
    let mut capitalize_next = true;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            if capitalize_next {
                out.push(ch.to_ascii_uppercase());
                capitalize_next = false;
            } else {
                out.push(ch);
            }
        } else {
            capitalize_next = true;
        }
    }
    out
}

fn sanitize_ident_tail(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        }
    }
    if out.is_empty() {
        stable_hex_tag(raw)
    } else {
        out
    }
}

fn ensure_valid_ident_start(ident: &str) -> String {
    if ident.is_empty() {
        "Item".to_owned()
    } else if ident.as_bytes()[0].is_ascii_digit() {
        format!("_{ident}")
    } else {
        ident.to_owned()
    }
}
