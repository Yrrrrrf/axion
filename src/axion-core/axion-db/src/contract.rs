//! Driver-independent schema graph and portable operation contract.
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD as BASE64, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write,
};

pub const CONTRACT_VERSION: &str = "1.1";

/// Transport-independent machine-readable error code shared across HTTP, client SDKs, and gRPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidArgument,
    Unauthenticated,
    PermissionDenied,
    NotFound,
    MethodNotAllowed,
    Conflict,
    PreconditionFailed,
    PayloadTooLarge,
    Unsupported,
    Unavailable,
    Internal,
}

impl ErrorCode {
    pub const ALL: &'static [Self] = &[
        Self::InvalidArgument,
        Self::Unauthenticated,
        Self::PermissionDenied,
        Self::NotFound,
        Self::MethodNotAllowed,
        Self::Conflict,
        Self::PreconditionFailed,
        Self::PayloadTooLarge,
        Self::Unsupported,
        Self::Unavailable,
        Self::Internal,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArgument => "invalid_argument",
            Self::Unauthenticated => "unauthenticated",
            Self::PermissionDenied => "permission_denied",
            Self::NotFound => "not_found",
            Self::MethodNotAllowed => "method_not_allowed",
            Self::Conflict => "conflict",
            Self::PreconditionFailed => "precondition_failed",
            Self::PayloadTooLarge => "payload_too_large",
            Self::Unsupported => "unsupported",
            Self::Unavailable => "unavailable",
            Self::Internal => "internal",
        }
    }

    pub const fn http_status(self) -> u16 {
        match self {
            Self::InvalidArgument => 422,
            Self::Unauthenticated => 401,
            Self::PermissionDenied => 403,
            Self::NotFound => 404,
            Self::MethodNotAllowed => 405,
            Self::Conflict => 409,
            Self::PreconditionFailed => 412,
            Self::PayloadTooLarge => 413,
            Self::Unsupported => 501,
            Self::Unavailable => 503,
            Self::Internal => 500,
        }
    }

    pub const fn from_http_status(status: u16) -> Self {
        match status {
            400 | 422 => Self::InvalidArgument,
            401 => Self::Unauthenticated,
            403 => Self::PermissionDenied,
            404 => Self::NotFound,
            405 => Self::MethodNotAllowed,
            409 => Self::Conflict,
            412 => Self::PreconditionFailed,
            413 => Self::PayloadTooLarge,
            501 => Self::Unsupported,
            503 => Self::Unavailable,
            _ => Self::Internal,
        }
    }
}

impl std::fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Canonical wire error envelope: machine-readable `code` plus human/structured `detail`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorEnvelope {
    pub code: ErrorCode,
    pub detail: Value,
}

impl ErrorEnvelope {
    pub fn new(code: ErrorCode, detail: Value) -> Self {
        Self { code, detail }
    }

    pub fn message(code: ErrorCode, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: Value::String(detail.into()),
        }
    }
}

pub type Fields = Vec<(String, Value)>;
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ContractError(pub &'static str);
fn bad(message: &'static str) -> ContractError {
    ContractError(message)
}
fn unique<T: Eq + std::hash::Hash>(values: impl IntoIterator<Item = T>) -> bool {
    let mut seen = HashSet::new();
    values.into_iter().all(|v| seen.insert(v))
}
fn table_kind() -> String {
    "table".into()
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceId {
    pub source: String,
    pub namespace: String,
    pub name: String,
    #[serde(default = "table_kind")]
    pub kind: String,
}
impl Default for ResourceId {
    fn default() -> Self {
        Self {
            source: String::new(),
            namespace: String::new(),
            name: String::new(),
            kind: table_kind(),
        }
    }
}
impl ResourceId {
    pub fn key(&self) -> String {
        canonical_json(&json!([self.source, self.namespace, self.kind, self.name]))
    }
    pub fn validate(&self) -> Result<(), ContractError> {
        if self.source.is_empty() || self.name.is_empty() || self.kind.is_empty() {
            return Err(bad("Invalid resource identity"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LogicalType {
    pub kind: String,
    pub nullable: bool,
    pub element: Option<Box<LogicalType>>,
    pub fields: Vec<(String, LogicalType)>,
    pub values: Vec<String>,
    pub max_length: Option<u64>,
    pub precision: Option<i32>,
    pub scale: Option<i32>,
    pub native: Option<String>,
    pub native_namespace: Option<String>,
    pub min_length: Option<u64>,
    pub optional_fields: Vec<String>,
    pub open: Option<bool>,
    pub additional_type: Option<Box<LogicalType>>,
    pub variants: Vec<LogicalType>,
    pub items: Vec<LogicalType>,
    pub reference: Option<ResourceId>,
    /// For an `integer`, how many bits it holds; unknown means up to 64.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bits: Option<u8>,
}
impl Default for LogicalType {
    fn default() -> Self {
        Self {
            kind: "unknown".into(),
            nullable: true,
            element: None,
            fields: vec![],
            values: vec![],
            max_length: None,
            precision: None,
            scale: None,
            native: None,
            native_namespace: None,
            min_length: None,
            optional_fields: vec![],
            open: None,
            additional_type: None,
            variants: vec![],
            items: vec![],
            reference: None,
            bits: None,
        }
    }
}
impl LogicalType {
    pub fn new(kind: impl Into<String>, nullable: bool) -> Self {
        Self {
            kind: kind.into(),
            nullable,
            ..Self::default()
        }
    }
    pub fn validate(&self) -> Result<(), ContractError> {
        self.validate_at(0)
    }
    fn validate_at(&self, depth: usize) -> Result<(), ContractError> {
        if depth > 64 {
            return Err(bad("Logical type nesting exceeds limit"));
        }
        let names: HashSet<_> = self.fields.iter().map(|(n, _)| n).collect();
        if names.len() != self.fields.len()
            || self.optional_fields.iter().any(|n| !names.contains(n))
        {
            return Err(bad("Invalid object fields"));
        }
        if matches!((self.min_length,self.max_length),(Some(min),Some(max)) if min>max) {
            return Err(bad("Invalid length constraint"));
        }
        if self.kind == "union" && self.variants.is_empty() {
            return Err(bad("A union requires variants"));
        }
        if self.additional_type.is_some() && self.open != Some(true) {
            return Err(bad("Additional object values require an open object"));
        }
        if let Some(reference) = &self.reference {
            reference.validate()?
        }
        for ty in self
            .element
            .iter()
            .map(Box::as_ref)
            .chain(self.additional_type.iter().map(Box::as_ref))
            .chain(self.fields.iter().map(|(_, ty)| ty))
            .chain(&self.variants)
            .chain(&self.items)
        {
            ty.validate_at(depth + 1)?
        }
        Ok(())
    }
    pub(crate) fn infer_sql(sql: &str, nullable: bool) -> Self {
        let name = sql.trim().to_ascii_lowercase();
        let mut ty = Self {
            nullable,
            native: Some(sql.into()),
            ..Self::default()
        };
        if let Some(element) = sql.strip_suffix("[]") {
            ty.kind = "array".into();
            ty.element = Some(Box::new(Self::infer_sql(element, true)));
            return ty;
        }
        ty.kind = match name.as_str() {
            "smallint" | "int2" | "int" | "integer" | "int4" | "bigint" | "int8" | "serial"
            | "bigserial" => "integer",
            "real" | "float4" | "double precision" | "float8" => "number",
            "boolean" | "bool" => "boolean",
            "text" => "string",
            "date" => "date",
            "interval" => "duration",
            "uuid" => "uuid",
            "json" | "jsonb" => "json",
            "bytea" => "binary",
            _ if name.starts_with("decimal") || name.starts_with("numeric") => "decimal",
            _ if name.starts_with("character")
                || name.starts_with("varchar")
                || name.starts_with("char") =>
            {
                "string"
            }
            _ if name.starts_with("timestamp") => "datetime",
            _ if name.starts_with("time") => "time",
            _ => "unknown",
        }
        .into();
        ty
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ColumnReference {
    pub schema: String,
    pub table: String,
    pub column: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FieldBehavior {
    pub create_allowed: bool,
    pub update_allowed: bool,
    pub required_on_create: Option<bool>,
    pub required_on_read: bool,
    pub unset_allowed: bool,
    pub immutable: bool,
    pub default_on: Option<String>,
    pub derived_on: Option<String>,
    pub stored: bool,
    pub expression: Option<String>,
}
impl Default for FieldBehavior {
    fn default() -> Self {
        Self {
            create_allowed: true,
            update_allowed: true,
            required_on_create: None,
            required_on_read: true,
            unset_allowed: false,
            immutable: false,
            default_on: None,
            derived_on: None,
            stored: true,
            expression: None,
        }
    }
}
impl FieldBehavior {
    pub fn validate(&self) -> Result<(), ContractError> {
        if !matches!(
            self.default_on.as_deref(),
            None | Some("create" | "missing")
        ) || !matches!(self.derived_on.as_deref(), None | Some("write" | "read"))
        {
            return Err(bad("Unknown field behavior"));
        }
        if self.derived_on.as_deref() == Some("read")
            && (self.stored || self.create_allowed || self.update_allowed)
        {
            return Err(bad("Read-derived fields must be virtual and non-writable"));
        }
        if self.unset_allowed && (!self.update_allowed || self.immutable) {
            return Err(bad("An immutable field cannot be unset"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EnumInfo {
    pub name: String,
    pub schema: String,
    pub values: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Column {
    pub name: String,
    pub sql_type: String,
    pub is_nullable: bool,
    pub is_pk: bool,
    pub default_value: Option<String>,
    pub comment: Option<String>,
    pub max_length: Option<u64>,
    pub foreign_key: Option<ColumnReference>,
    pub enum_info: Option<EnumInfo>,
    pub logical_type: LogicalType,
    pub generated: bool,
    pub read_only: bool,
    pub identity: Option<String>,
    pub native: Option<String>,
    pub behavior: Option<FieldBehavior>,
}
impl Column {
    pub fn field_behavior(&self) -> FieldBehavior {
        let mut behavior = self.behavior.clone().unwrap_or_else(|| FieldBehavior {
            create_allowed: !self.read_only,
            update_allowed: !self.read_only && !self.is_pk,
            required_on_create: Some(
                !self.generated && self.default_value.is_none() && !self.is_nullable,
            ),
            immutable: self.is_pk,
            default_on: self.default_value.as_ref().map(|_| "create".into()),
            ..Default::default()
        });
        behavior.update_allowed &= !behavior.immutable;
        behavior
    }
    // The rules below read `behavior` by reference: they agree with `field_behavior()` without
    // building a copy, so per-row validation can use them.
    /// Whether a create may set this column.
    pub fn create_allowed(&self) -> bool {
        self.behavior
            .as_ref()
            .map_or(!self.read_only, |b| b.create_allowed)
    }
    /// Whether an update may set this column (identity aside: see [`Resource::is_identity`]).
    pub fn update_allowed(&self) -> bool {
        self.behavior
            .as_ref()
            .map_or(!self.read_only && !self.is_pk, |b| {
                b.update_allowed && !b.immutable
            })
    }
    /// Whether a create must give this column: as declared, else when the database can fill
    /// nothing in (not generated, no default, not nullable).
    pub fn required_on_create(&self) -> bool {
        self.behavior
            .as_ref()
            .and_then(|b| b.required_on_create)
            .unwrap_or(!self.generated && self.default_value.is_none() && !self.is_nullable)
    }
}

/// Identity types that can be written into a URL path. The server mounts `/{id}` routes only
/// for these, and the generated clients must agree; the rest go through `$lookup` and `$record`.
pub const URL_KEY_KINDS: &[&str] = &[
    "string", "integer", "number", "decimal", "boolean", "uuid", "date", "datetime", "time",
    "duration", "enum",
];
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IdentityComponent {
    pub name: String,
    pub r#type: LogicalType,
    pub generated: bool,
    pub native: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IdentitySpec {
    pub strategy: String,
    pub components: Vec<IdentityComponent>,
    pub equality: String,
}
impl Default for IdentitySpec {
    fn default() -> Self {
        Self {
            strategy: "none".into(),
            components: vec![],
            equality: "backend".into(),
        }
    }
}
impl IdentitySpec {
    /// Whether every component can be written into a URL ([`URL_KEY_KINDS`]); false when
    /// there is no identity.
    pub fn url_addressable(&self) -> bool {
        !self.components.is_empty()
            && self
                .components
                .iter()
                .all(|c| URL_KEY_KINDS.contains(&c.r#type.kind.as_str()))
    }
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.components.iter().map(|c| c.name.as_str())
    }
    pub fn validate(&self) -> Result<(), ContractError> {
        if !matches!(self.strategy.as_str(), "none" | "columns" | "native")
            || self.components.is_empty() != (self.strategy == "none")
            || !unique(self.names())
        {
            return Err(bad("Invalid identity specification"));
        }
        for component in &self.components {
            if component.name.is_empty() || component.r#type.nullable {
                return Err(bad("Identity components must be named and non-nullable"));
            }
            component.r#type.validate()?;
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Constraint {
    pub name: String,
    pub kind: String,
    pub fields: Vec<String>,
    pub expression: Option<String>,
    pub native: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Resource {
    pub name: String,
    pub schema: String,
    pub columns: Vec<Column>,
    pub primary_key_columns: Vec<String>,
    pub is_view: bool,
    pub comment: Option<String>,
    pub kind: String,
    pub constraints: Vec<Constraint>,
    pub supported_operations: Vec<String>,
    pub native: Option<String>,
    pub identity_spec: IdentitySpec,
}
impl Default for Resource {
    fn default() -> Self {
        Self {
            name: String::new(),
            schema: String::new(),
            columns: vec![],
            primary_key_columns: vec![],
            is_view: false,
            comment: None,
            kind: table_kind(),
            constraints: vec![],
            supported_operations: ["read", "create", "update", "delete"]
                .map(str::to_owned)
                .to_vec(),
            native: None,
            identity_spec: Default::default(),
        }
    }
}
impl Resource {
    pub fn resource_id(&self, source: &str) -> ResourceId {
        ResourceId {
            source: source.into(),
            namespace: self.schema.clone(),
            name: self.name.clone(),
            kind: if self.is_view && self.kind == "table" {
                "view".into()
            } else {
                self.kind.clone()
            },
        }
    }
    /// Whether `column` is one of the identity components.
    pub fn is_identity(&self, column: &str) -> bool {
        self.identity_spec
            .components
            .iter()
            .any(|c| c.name == column)
    }
    pub fn column(&self, field: &str) -> Option<&Column> {
        self.columns.iter().find(|column| column.name == field)
    }
    pub fn infer_identity(&mut self) -> Result<(), ContractError> {
        if self.identity_spec.strategy == "none" && !self.primary_key_columns.is_empty() {
            let components = self
                .primary_key_columns
                .iter()
                .map(|name| {
                    let field = self
                        .column(name)
                        .ok_or(bad("Invalid resource fields or identity"))?;
                    let mut r#type = field.logical_type.clone();
                    if r#type.kind == "unknown" && r#type.native.is_none() {
                        r#type = LogicalType::infer_sql(&field.sql_type, false);
                    } else {
                        r#type.nullable = false;
                    }
                    Ok(IdentityComponent {
                        name: name.clone(),
                        r#type,
                        generated: field.generated,
                        native: field.identity.clone(),
                    })
                })
                .collect::<Result<_, ContractError>>()?;
            self.identity_spec = IdentitySpec {
                strategy: "columns".into(),
                components,
                ..Default::default()
            };
        }
        self.validate()
    }
    pub fn validate(&self) -> Result<(), ContractError> {
        if !unique(self.columns.iter().map(|column| &column.name))
            || !unique(&self.primary_key_columns)
            || self
                .primary_key_columns
                .iter()
                .any(|name| self.column(name).is_none())
        {
            return Err(bad("Invalid resource fields or identity"));
        }
        self.identity_spec.validate()?;
        if self.identity_spec.strategy == "columns" {
            if !self
                .identity_spec
                .names()
                .eq(self.primary_key_columns.iter().map(String::as_str))
            {
                return Err(bad("Column identity must match the ordered primary key"));
            }
        } else if !self.primary_key_columns.is_empty() {
            return Err(bad(
                "Native identity cannot also declare a column primary key",
            ));
        }
        for column in &self.columns {
            column.logical_type.validate()?;
            if let Some(behavior) = &column.behavior {
                behavior.validate()?
            }
        }
        Ok(())
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Relationship {
    pub id: String,
    pub name: String,
    pub source: ResourceId,
    pub target: ResourceId,
    pub source_fields: Vec<String>,
    pub target_fields: Vec<String>,
    pub kind: String,
    pub cardinality: String,
    pub enforced_by: String,
    pub provenance: String,
    pub properties: Vec<(String, LogicalType)>,
    pub on_delete: Option<String>,
    pub on_update: Option<String>,
    pub backing_resource: Option<ResourceId>,
    pub backing_source_fields: Vec<String>,
    pub backing_target_fields: Vec<String>,
    pub source_role: String,
    pub target_role: String,
    pub directed: bool,
    pub unique_endpoints: Option<bool>,
}
impl Default for Relationship {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            source: Default::default(),
            target: Default::default(),
            source_fields: vec![],
            target_fields: vec![],
            kind: "reference".into(),
            cardinality: "unknown".into(),
            enforced_by: "unknown".into(),
            provenance: "declared".into(),
            properties: vec![],
            on_delete: None,
            on_update: None,
            backing_resource: None,
            backing_source_fields: vec![],
            backing_target_fields: vec![],
            source_role: "source".into(),
            target_role: "target".into(),
            directed: true,
            unique_endpoints: None,
        }
    }
}
impl Relationship {
    /// The join fields walked in `direction` (`"out"` from source to target, `"in"` back):
    /// `[from, to, edge_from, edge_to]`, the edge pair empty unless a backing resource carries it.
    pub fn oriented(&self, direction: &str) -> Result<[&[String]; 4], crate::engine::EngineError> {
        match direction {
            "out" => Ok([
                &self.source_fields,
                &self.target_fields,
                &self.backing_source_fields,
                &self.backing_target_fields,
            ]),
            "in" => Ok([
                &self.target_fields,
                &self.source_fields,
                &self.backing_target_fields,
                &self.backing_source_fields,
            ]),
            _ => Err(crate::engine::EngineError::invalid(
                "Invalid traversal direction",
            )),
        }
    }
    pub fn validate(&self) -> Result<(), ContractError> {
        self.source.validate()?;
        self.target.validate()?;
        if !unique(&self.source_fields)
            || !unique(&self.target_fields)
            || !unique(&self.backing_source_fields)
            || !unique(&self.backing_target_fields)
        {
            return Err(bad("Repeated relationship field"));
        }
        if self.source_role.is_empty()
            || self.target_role.is_empty()
            || self.source_role == self.target_role
        {
            return Err(bad("Endpoint roles must be distinct"));
        }
        if !unique(self.properties.iter().map(|(name, _)| name)) {
            return Err(bad("Repeated edge property"));
        }
        if self.kind == "foreign_key"
            && (self.source_fields.is_empty()
                || self.source_fields.len() != self.target_fields.len())
        {
            return Err(bad("Foreign-key fields must be nonempty ordered pairs"));
        }
        self.properties.iter().try_for_each(|(_, ty)| ty.validate())
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RoutineParameter {
    pub name: String,
    pub r#type: String,
    pub mode: String,
    pub has_default: bool,
    pub default_value: Option<Value>,
    pub logical_type: LogicalType,
    pub native_name: Option<String>,
}
impl Default for RoutineParameter {
    fn default() -> Self {
        Self {
            name: String::new(),
            r#type: String::new(),
            mode: "IN".into(),
            has_default: false,
            default_value: None,
            logical_type: Default::default(),
            native_name: None,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Routine {
    pub schema: String,
    pub name: String,
    pub r#type: String,
    pub object_type: String,
    pub parameters: Vec<RoutineParameter>,
    pub return_type: Option<String>,
    pub is_strict: bool,
    pub description: Option<String>,
    pub signature_id: String,
    pub identity_arguments: String,
    pub result_type: LogicalType,
    pub output_fields: Vec<RoutineParameter>,
    pub supported: bool,
    pub volatility: String,
    pub native_id: Option<u64>,
    pub returns_set: bool,
    pub native_defaults: Option<String>,
    /// The database extension that owns the routine (PostgreSQL's pgcrypto, ...), if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extension: Option<String>,
    /// Database-level routine permission marker (e.g. SurrealDB `"none"` or `"where"`), if restricted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions: Option<String>,
}
impl Routine {
    /// Whether the database restricts direct calls to this routine (e.g. SurrealDB `PERMISSIONS NONE`).
    pub fn is_restricted(&self) -> bool {
        self.permissions.as_deref() == Some("none")
    }
}
impl Default for Routine {
    fn default() -> Self {
        Self {
            schema: String::new(),
            name: String::new(),
            r#type: "scalar".into(),
            object_type: "function".into(),
            parameters: vec![],
            return_type: None,
            is_strict: false,
            description: None,
            signature_id: String::new(),
            identity_arguments: String::new(),
            result_type: Default::default(),
            output_fields: vec![],
            supported: true,
            volatility: "unknown".into(),
            native_id: None,
            returns_set: false,
            native_defaults: None,
            extension: None,
            permissions: None,
        }
    }
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Trigger {
    pub schema: String,
    pub resource: String,
    pub name: String,
    pub routine_id: u64,
    pub native: String,
    pub enabled: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Capabilities {
    pub operations: Vec<String>,
    pub filter_operators: Vec<String>,
    pub relationships: Vec<String>,
    pub transactions: bool,
    pub native_queries: bool,
    pub sorting: bool,
    pub projection: bool,
    pub expansion: bool,
    pub unset_fields: bool,
    /// Logical kinds this backend can use as keyset-pagination sort keys: it returns their
    /// values exactly as it compares them. Empty when keyset pagination is unsupported.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub keyset_types: Vec<String>,
}
impl Default for Capabilities {
    fn default() -> Self {
        Self {
            operations: vec!["read".into()],
            filter_operators: vec![],
            relationships: vec![],
            transactions: false,
            native_queries: false,
            sorting: false,
            projection: false,
            expansion: false,
            unset_fields: false,
            keyset_types: vec![],
        }
    }
}
impl Capabilities {
    /// A backend with every operation but `invoke`, every filter operator, both relationship
    /// kinds and every query feature but `unset_fields`, sorting by the given keyset kinds.
    pub fn complete(keyset_types: &[&str]) -> Self {
        let owned = |values: &[&str]| values.iter().map(|&v| v.to_owned()).collect();
        Self {
            operations: owned(&["read", "create", "update", "delete"]),
            filter_operators: owned(&[
                "eq", "ne", "neq", "gt", "gte", "lt", "lte", "like", "ilike", "in", "notin",
                "isnull",
            ]),
            relationships: owned(&["foreign_key", "edge"]),
            transactions: true,
            native_queries: true,
            sorting: true,
            projection: true,
            expansion: true,
            unset_fields: false,
            keyset_types: owned(keyset_types),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct SchemaGraph {
    pub source: String,
    pub namespaces: Vec<String>,
    pub resources: Vec<Resource>,
    pub relationships: Vec<Relationship>,
    pub routines: Vec<Routine>,
    pub enums: Vec<EnumInfo>,
    pub triggers: Vec<Trigger>,
    pub capabilities: Capabilities,
    pub diagnostics: Vec<String>,
    pub contract_version: String,
}
impl Default for SchemaGraph {
    fn default() -> Self {
        Self {
            source: "default".into(),
            namespaces: vec![],
            resources: vec![],
            relationships: vec![],
            routines: vec![],
            enums: vec![],
            triggers: vec![],
            capabilities: Default::default(),
            diagnostics: vec![],
            contract_version: CONTRACT_VERSION.into(),
        }
    }
}
impl Serialize for SchemaGraph {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_wire().serialize(serializer)
    }
}
impl SchemaGraph {
    pub fn resource(&self, id: &ResourceId) -> Option<&Resource> {
        if self.source != id.source {
            return None;
        }
        self.resources.iter().find(|r| {
            r.schema == id.namespace
                && r.name == id.name
                && (if r.is_view && r.kind == "table" {
                    "view"
                } else {
                    &r.kind
                }) == id.kind
        })
    }
    /// Whether both the resource and the backend allow `operation`.
    pub fn supports(&self, resource: &Resource, operation: &str) -> bool {
        resource.supported_operations.iter().any(|o| o == operation)
            && self.capabilities.operations.iter().any(|o| o == operation)
    }
    /// Whether listing `resource` offers keyset pagination (`cursor`): the backend can page by
    /// key, the resource has an identity, and no column is itself called `cursor`.
    pub fn keyset_pageable(&self, resource: &Resource) -> bool {
        !self.capabilities.keyset_types.is_empty()
            && !resource.identity_spec.components.is_empty()
            && resource.column("cursor").is_none()
    }
    pub fn relationship(&self, id: &str) -> Option<&Relationship> {
        self.relationships.iter().find(|r| r.id == id)
    }
    pub fn validate(&self) -> Result<(), ContractError> {
        if self.contract_version != CONTRACT_VERSION {
            return Err(bad("Unsupported schema graph contract version"));
        }
        if !unique(&self.namespaces) {
            return Err(bad("Duplicate namespaces"));
        }
        let mut known = HashMap::new();
        for resource in &self.resources {
            resource.validate()?;
            if !self.namespaces.contains(&resource.schema) {
                return Err(bad("Resource namespace is missing"));
            }
            let id = resource.resource_id(&self.source);
            id.validate()?;
            if known.insert(id, resource).is_some() {
                return Err(bad("Duplicate resource identity"));
            }
        }
        if !unique(self.relationships.iter().map(|r| &r.id)) {
            return Err(bad("Duplicate relationship identity"));
        }
        for r in &self.relationships {
            r.validate()?;
            if !known.contains_key(&r.source) {
                return Err(bad("Relationship source is missing"));
            }
            for (endpoint, fields) in [(&r.source, &r.source_fields), (&r.target, &r.target_fields)]
            {
                if let Some(resource) = known.get(endpoint)
                    && fields.iter().any(|field| resource.column(field).is_none())
                {
                    return Err(bad("Relationship refers to a missing field"));
                }
            }
            if let Some(id) = &r.backing_resource {
                let Some(backing) = known.get(id).filter(|_| r.kind == "edge") else {
                    return Err(bad("Edge backing resource is missing"));
                };
                if backing.identity_spec.components.is_empty() {
                    return Err(bad("An edge resource needs its own identity"));
                }
                let bindings: HashSet<_> = r
                    .backing_source_fields
                    .iter()
                    .chain(&r.backing_target_fields)
                    .collect();
                if r.source_fields.is_empty()
                    || r.target_fields.is_empty()
                    || r.source_fields.len() != r.backing_source_fields.len()
                    || r.target_fields.len() != r.backing_target_fields.len()
                    || bindings.iter().any(|field| backing.column(field).is_none())
                {
                    return Err(bad("Invalid edge endpoint bindings"));
                }
                if r.properties
                    .iter()
                    .any(|(name, _)| backing.column(name).is_none())
                {
                    return Err(bad("Edge property is missing from backing resource"));
                }
                if r.unique_endpoints == Some(true)
                    && r.enforced_by == "database"
                    && !backing.constraints.iter().any(|c| {
                        !c.fields.is_empty()
                            && matches!(c.kind.as_str(), "primary_key" | "unique")
                            && c.fields.iter().all(|f| bindings.contains(f))
                    })
                {
                    return Err(bad("Endpoint uniqueness has no database constraint"));
                }
            }
        }
        for routine in &self.routines {
            routine.result_type.validate()?;
            for param in routine.parameters.iter().chain(&routine.output_fields) {
                param.logical_type.validate()?
            }
        }
        Ok(())
    }
    fn contents(&self) -> Value {
        json!({"source":self.source,"namespaces":self.namespaces,"resources":self.resources,"relationships":self.relationships,
            "routines":self.routines,"enums":self.enums,"triggers":self.triggers,"capabilities":self.capabilities,
            "diagnostics":self.diagnostics,"contract_version":self.contract_version})
    }
    pub fn revision(&self) -> String {
        format!(
            "{:x}",
            Sha256::digest(canonical_json(&self.contents()).as_bytes())
        )
    }
    pub fn to_wire(&self) -> Value {
        let mut value = self.contents();
        let revision = format!("{:x}", Sha256::digest(canonical_json(&value).as_bytes()));
        if let Some(resources) = value["resources"].as_array_mut() {
            for (wire, resource) in resources.iter_mut().zip(&self.resources) {
                wire["id"] = json!(resource.resource_id(&self.source));
            }
        }
        value["revision"] = Value::String(revision);
        value
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filter {
    pub field: String,
    pub operator: String,
    pub value: Value,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sort {
    pub field: String,
    #[serde(default)]
    pub descending: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum FieldPath {
    Single(String),
    Multiple(Vec<String>),
}
impl FieldPath {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::Single(s) => vec![s],
            Self::Multiple(v) => v,
        }
    }
}
fn deserialize_path<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Vec<String>, D::Error> {
    Ok(FieldPath::deserialize(de)?.into_vec())
}
fn deserialize_paths<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Vec<Vec<String>>, D::Error> {
    Ok(Vec::<FieldPath>::deserialize(de)?
        .into_iter()
        .map(FieldPath::into_vec)
        .collect())
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResultSpec {
    pub cardinality: String,
    #[serde(deserialize_with = "deserialize_path")]
    pub field: Vec<String>,
}
impl Default for ResultSpec {
    fn default() -> Self {
        Self {
            cardinality: "many".into(),
            field: vec![],
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QuerySpec {
    pub filters: Vec<Filter>,
    pub sort: Vec<Sort>,
    pub limit: u64,
    pub offset: u64,
    #[serde(deserialize_with = "deserialize_paths")]
    pub projection: Vec<Vec<String>>,
    pub expand: Vec<Expand>,
    pub result: ResultSpec,
    /// Keyset cursor: one value per `sort` entry, taken from the last row already seen.
    /// Only rows strictly after it are returned. Empty means start from the beginning.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<Value>,
}
impl Default for QuerySpec {
    fn default() -> Self {
        Self {
            filters: vec![],
            sort: vec![],
            limit: 100,
            offset: 0,
            projection: vec![],
            expand: vec![],
            result: Default::default(),
            after: vec![],
        }
    }
}
impl QuerySpec {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn filter(mut self, filter: Filter) -> Self {
        self.filters.push(filter);
        self
    }
    pub fn sort(mut self, sort: Sort) -> Self {
        self.sort.push(sort);
        self
    }
    pub fn limit(mut self, limit: u64) -> Self {
        self.limit = limit;
        self
    }
    pub fn offset(mut self, offset: u64) -> Self {
        self.offset = offset;
        self
    }
    /// The condition "strictly after the `after` cursor in `sort` order", as alternatives of
    /// conjunctions: a row matches if every filter of any one group holds. For sort keys
    /// `a, b` this is `a > x OR (a = x AND b > y)`. Empty when there is no cursor.
    ///
    /// Drivers that declare [`Capabilities::keyset_types`] must apply it to collection reads.
    pub fn keyset(&self) -> Vec<Vec<Filter>> {
        let filter = |sort: &Sort, operator: &str, value: &Value| Filter {
            field: sort.field.clone(),
            operator: operator.into(),
            value: value.clone(),
        };
        let keys: Vec<_> = self.sort.iter().zip(&self.after).collect();
        (0..keys.len())
            .map(|last| {
                let (sort, value) = keys[last];
                let beyond = if sort.descending { "lt" } else { "gt" };
                keys[..last]
                    .iter()
                    .map(|(sort, value)| filter(sort, "eq", value))
                    .chain([filter(sort, beyond, value)])
                    .collect()
            })
            .collect()
    }
    pub fn validate(&self) -> Result<(), ContractError> {
        self.validate_at(0)
    }
    fn validate_at(&self, depth: usize) -> Result<(), ContractError> {
        if depth > 64 {
            return Err(bad("Query nesting exceeds limit"));
        }
        if self.limit == 0 {
            return Err(bad("Invalid pagination"));
        }
        if !matches!(self.result.cardinality.as_str(), "many" | "one" | "scalar") {
            return Err(bad("Invalid result cardinality"));
        }
        let scalar = self.result.cardinality == "scalar";
        if self.result.field.is_empty() == scalar {
            return Err(bad("Only a scalar result requires a field"));
        }
        if scalar && (!self.projection.is_empty() || !self.expand.is_empty()) {
            return Err(bad("Scalar selection cannot also project or expand"));
        }
        if self.result.field.iter().any(String::is_empty)
            || self
                .projection
                .iter()
                .any(|p| p.is_empty() || p.iter().any(String::is_empty))
        {
            return Err(bad("Invalid field path"));
        }
        if !unique(&self.projection) {
            return Err(bad("Repeated projection field"));
        }
        let mut sorted: Vec<_> = self.projection.iter().collect();
        sorted.sort_unstable();
        if sorted.windows(2).any(|p| p[1].starts_with(p[0])) {
            return Err(bad("Overlapping projection paths"));
        }
        for e in &self.expand {
            if e.alias.is_empty()
                || !matches!(e.direction.as_str(), "in" | "out")
                || e.query.result.cardinality != "many"
            {
                return Err(bad("Invalid relationship expansion"));
            }
            e.query.validate_at(depth + 1)?;
        }
        Ok(())
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Expand {
    pub alias: String,
    pub relationship: String,
    pub direction: String,
    pub query: QuerySpec,
    pub edge_filters: Vec<Filter>,
    pub with_edge: bool,
}
impl Default for Expand {
    fn default() -> Self {
        Self {
            alias: String::new(),
            relationship: String::new(),
            direction: "out".into(),
            query: Default::default(),
            edge_filters: vec![],
            with_edge: false,
        }
    }
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Operation {
    pub kind: String,
    pub resource: ResourceId,
    pub query: QuerySpec,
    pub identity: Fields,
    pub values: Fields,
    pub unset: Vec<String>,
}
impl Operation {
    pub fn read(resource: ResourceId, query: QuerySpec) -> Self {
        Self {
            kind: "read".into(),
            resource,
            query,
            identity: Vec::new(),
            values: Vec::new(),
            unset: Vec::new(),
        }
    }

    pub fn single_read(resource: ResourceId, identity: Fields) -> Self {
        Self {
            kind: "read".into(),
            resource,
            query: QuerySpec {
                limit: 2,
                result: ResultSpec {
                    cardinality: "one".into(),
                    field: Vec::new(),
                },
                ..Default::default()
            },
            identity,
            values: Vec::new(),
            unset: Vec::new(),
        }
    }

    pub fn create(resource: ResourceId, values: Fields) -> Self {
        Self {
            kind: "create".into(),
            resource,
            query: Default::default(),
            identity: Vec::new(),
            values,
            unset: Vec::new(),
        }
    }

    pub fn update(resource: ResourceId, identity: Fields, values: Fields, unset: Vec<String>) -> Self {
        Self {
            kind: "update".into(),
            resource,
            query: Default::default(),
            identity,
            values,
            unset,
        }
    }

    pub fn delete(resource: ResourceId, identity: Fields) -> Self {
        Self {
            kind: "delete".into(),
            resource,
            query: Default::default(),
            identity,
            values: Vec::new(),
            unset: Vec::new(),
        }
    }

    pub fn validate(&self) -> Result<(), ContractError> {
        self.resource.validate()?;
        self.query.validate()?;
        validate_names(&self.identity)?;
        validate_names(&self.values)?;
        let supplied: HashSet<_> = self.values.iter().map(|(name, _)| name).collect();
        if !unique(&self.unset)
            || self
                .unset
                .iter()
                .any(|name| name.is_empty() || supplied.contains(name))
        {
            return Err(bad("Invalid or conflicting field removal"));
        }
        if !self.unset.is_empty() && self.kind != "update" {
            return Err(bad("Field removal requires an update"));
        }
        Ok(())
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Traverse {
    pub relationship: String,
    pub identity: Fields,
    pub query: QuerySpec,
    pub direction: String,
    pub edge_filters: Vec<Filter>,
    pub with_edge: bool,
}
impl Default for Traverse {
    fn default() -> Self {
        Self {
            relationship: String::new(),
            identity: vec![],
            query: Default::default(),
            direction: "out".into(),
            edge_filters: vec![],
            with_edge: false,
        }
    }
}
impl Traverse {
    pub fn validate(&self) -> Result<(), ContractError> {
        self.query.validate()?;
        validate_names(&self.identity)?;
        if !matches!(self.direction.as_str(), "in" | "out") {
            return Err(bad("Invalid traversal direction"));
        }
        Ok(())
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReadLimits {
    pub max_depth: usize,
    pub max_nodes: usize,
    pub max_queries: usize,
    pub max_limit: u64,
}
impl Default for ReadLimits {
    fn default() -> Self {
        Self {
            max_depth: 3,
            max_nodes: 1000,
            max_queries: 100,
            max_limit: 1000,
        }
    }
}
impl ReadLimits {
    pub fn validate(&self) -> Result<(), ContractError> {
        if self.max_depth == 0
            || self.max_nodes == 0
            || self.max_queries == 0
            || self.max_limit == 0
        {
            return Err(bad("Read limits must be positive integers"));
        }
        Ok(())
    }
}
fn validate_names(fields: &[(String, Value)]) -> Result<(), ContractError> {
    if fields.iter().any(|(name, _)| name.is_empty())
        || !unique(fields.iter().map(|(name, _)| name))
    {
        return Err(bad("Duplicate or invalid fields"));
    }
    Ok(())
}

/// A tagged identity distinguishes values sharing ordinary JSON syntax, such as
/// decimals and strings, and preserves large integers and signed float zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "value",
    rename_all = "lowercase",
    deny_unknown_fields
)]
pub enum IdentityValue {
    Null(()),
    Boolean(bool),
    Integer(String),
    Number(String),
    Decimal(String),
    String(String),
    Uuid(String),
    Record(Box<RecordRef>),
    Datetime(String),
    Date(String),
    Time(String),
    Duration(String),
    Binary(String),
    Tuple(Vec<IdentityValue>),
    Array(Vec<IdentityValue>),
    Object(BTreeMap<String, IdentityValue>),
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamedIdentity {
    pub name: String,
    pub value: IdentityValue,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordRef {
    pub resource: ResourceId,
    pub identity: Vec<NamedIdentity>,
}

impl RecordRef {
    pub fn validate(&self) -> Result<(), ContractError> {
        self.canonicalized().map(|_| ())
    }
    pub fn canonicalized(&self) -> Result<Self, ContractError> {
        self.canonicalize(0)
    }
    fn canonicalize(&self, depth: usize) -> Result<Self, ContractError> {
        self.resource.validate()?;
        if self.identity.is_empty()
            || self
                .identity
                .iter()
                .any(|part| part.name.is_empty() || matches!(part.value, IdentityValue::Null(())))
            || !unique(self.identity.iter().map(|part| &part.name))
        {
            return Err(bad("A record reference needs a non-null, unique identity"));
        }
        Ok(Self {
            resource: self.resource.clone(),
            identity: self
                .identity
                .iter()
                .map(|part| {
                    Ok(NamedIdentity {
                        name: part.name.clone(),
                        value: part.value.canonicalize(depth)?,
                    })
                })
                .collect::<Result<_, ContractError>>()?,
        })
    }
    pub fn transport_key(&self) -> Result<String, ContractError> {
        Ok(canonical_json(&json!(self.canonicalized()?)))
    }
    pub fn decoded_identity(&self) -> Result<Fields, ContractError> {
        self.canonicalized()?
            .identity
            .into_iter()
            .map(|part| Ok((part.name, part.value.json_value()?)))
            .collect()
    }
    /// Validate tags before decoding to plain record values.
    pub fn decoded_identity_for_spec(&self, spec: &IdentitySpec) -> Result<Fields, ContractError> {
        let reference = self.canonicalized()?;
        if reference.identity.len() != spec.components.len() || spec.components.is_empty() {
            return Err(bad("Complete non-null identity required"));
        }
        spec.components
            .iter()
            .map(|component| {
                let part = reference
                    .identity
                    .iter()
                    .find(|part| part.name == component.name)
                    .ok_or(bad("Complete non-null identity required"))?;
                Ok((
                    part.name.clone(),
                    part.value.json_for_type(&component.r#type)?,
                ))
            })
            .collect()
    }
    pub fn from_values(resource: ResourceId, values: Fields) -> Result<Self, ContractError> {
        validate_names(&values)?;
        let identity = values
            .into_iter()
            .map(|(name, value)| {
                Ok(NamedIdentity {
                    name,
                    value: IdentityValue::from_logical(&LogicalType::default(), value)?,
                })
            })
            .collect::<Result<_, ContractError>>()?;
        Self { resource, identity }.canonicalized()
    }
    pub fn from_identity(
        resource: ResourceId,
        spec: &IdentitySpec,
        values: &[(String, Value)],
    ) -> Result<Self, ContractError> {
        validate_names(values)?;
        if values.len() != spec.components.len() || spec.components.is_empty() {
            return Err(bad("Complete non-null identity required"));
        }
        let identity = spec
            .components
            .iter()
            .map(|component| {
                let (_, value) = values
                    .iter()
                    .find(|(n, v)| *n == component.name && !v.is_null())
                    .ok_or(bad("Complete non-null identity required"))?;
                Ok(NamedIdentity {
                    name: component.name.clone(),
                    value: IdentityValue::from_json(&component.r#type, value)?,
                })
            })
            .collect::<Result<_, ContractError>>()?;
        Self { resource, identity }.canonicalized()
    }
}
impl IdentityValue {
    pub fn from_logical(ty: &LogicalType, value: Value) -> Result<Self, ContractError> {
        Self::from_json(ty, &value)
    }
    pub fn from_json(ty: &LogicalType, value: &Value) -> Result<Self, ContractError> {
        Self::from_json_at(ty, value, 0)?.canonicalized()
    }
    fn from_json_at(ty: &LogicalType, value: &Value, depth: usize) -> Result<Self, ContractError> {
        check_depth(depth)?;
        if value.is_null() {
            return Ok(Self::Null(()));
        }
        let invalid = || bad("Invalid typed identity");
        let string = || value.as_str().map(str::to_owned).ok_or_else(invalid);
        Ok(match ty.kind.as_str() {
            "integer" => Self::Integer(integer(
                &value.as_number().ok_or_else(invalid)?.to_string(),
            )?),
            "number" => Self::Number(float_hex(value.as_f64().ok_or_else(invalid)?)?),
            "decimal" => Self::Decimal(
                value
                    .as_number()
                    .map(ToString::to_string)
                    .map_or_else(string, Ok)?,
            ),
            "boolean" => Self::Boolean(value.as_bool().ok_or_else(invalid)?),
            "string" | "enum" => Self::String(string()?),
            "uuid" => Self::Uuid(string()?),
            "date" => Self::Date(string()?),
            "time" => Self::Time(string()?),
            "datetime" => Self::Datetime(string()?),
            "duration" => Self::Duration(duration_micros(
                value.as_str().unwrap_or(&value.to_string()),
            )?),
            "binary" => {
                let data = string()?;
                let bytes = BASE64
                    .decode(&data)
                    .or_else(|_| URL_SAFE.decode(&data))
                    .or_else(|_| STANDARD_NO_PAD.decode(&data))
                    .or_else(|_| URL_SAFE_NO_PAD.decode(&data))
                    .map_err(|_| invalid())?;
                Self::Binary(BASE64.encode(bytes))
            }
            "record" => Self::Record(Box::new(
                serde_json::from_value(value.clone()).map_err(|_| invalid())?,
            )),
            "key"
                if value.as_object().is_some_and(|o| {
                    o.len() == 2 && o.contains_key("type") && o.contains_key("value")
                }) =>
            {
                serde_json::from_value(value.clone()).map_err(|_| invalid())?
            }
            "array" | "set" => {
                let default = LogicalType::default();
                let child = ty.element.as_deref().unwrap_or(&default);
                Self::Array(
                    value
                        .as_array()
                        .ok_or_else(invalid)?
                        .iter()
                        .map(|v| Self::from_json_at(child, v, depth + 1))
                        .collect::<Result<_, _>>()?,
                )
            }
            "tuple" => {
                let values = value.as_array().ok_or_else(invalid)?;
                if values.len() != ty.items.len() {
                    return Err(invalid());
                }
                Self::Tuple(
                    ty.items
                        .iter()
                        .zip(values)
                        .map(|(ty, v)| Self::from_json_at(ty, v, depth + 1))
                        .collect::<Result<_, _>>()?,
                )
            }
            "object" => {
                let default = LogicalType::default();
                Self::Object(
                    value
                        .as_object()
                        .ok_or_else(invalid)?
                        .iter()
                        .map(|(name, v)| {
                            let child = ty
                                .fields
                                .iter()
                                .find(|(n, _)| n == name)
                                .map(|(_, t)| t)
                                .or(ty.additional_type.as_deref())
                                .unwrap_or(&default);
                            Ok((name.clone(), Self::from_json_at(child, v, depth + 1)?))
                        })
                        .collect::<Result<_, ContractError>>()?,
                )
            }
            "union" => {
                let integer = |ty: &&LogicalType| {
                    ty.kind == "integer"
                        && value
                            .as_number()
                            .is_some_and(|n| self::integer(&n.to_string()).is_ok())
                };
                let string = |ty: &&LogicalType| ty.kind == "string" && value.is_string();
                ty.variants
                    .iter()
                    .find(integer)
                    .or_else(|| ty.variants.iter().find(string))
                    .and_then(|v| Self::from_json_at(v, value, depth).ok())
                    .or_else(|| {
                        ty.variants.iter().find_map(|v| {
                            Self::from_json_at(v, value, depth)
                                .and_then(|x| x.canonicalize(depth))
                                .ok()
                        })
                    })
                    .ok_or_else(invalid)?
            }
            _ => match value {
                Value::Null => Self::Null(()),
                Value::Bool(v) => Self::Boolean(*v),
                Value::Number(v) => {
                    if let Ok(i) = integer(&v.to_string()) {
                        Self::Integer(i)
                    } else {
                        Self::Number(float_hex(v.as_f64().ok_or_else(invalid)?)?)
                    }
                }
                Value::String(v) => Self::String(v.clone()),
                Value::Array(items) => {
                    let default = LogicalType::default();
                    Self::Array(
                        items
                            .iter()
                            .map(|v| Self::from_json_at(&default, v, depth + 1))
                            .collect::<Result<_, _>>()?,
                    )
                }
                Value::Object(items) => {
                    let default = LogicalType::default();
                    Self::Object(
                        items
                            .iter()
                            .map(|(n, v)| {
                                Ok((n.clone(), Self::from_json_at(&default, v, depth + 1)?))
                            })
                            .collect::<Result<_, ContractError>>()?,
                    )
                }
            },
        })
    }
    pub fn validate(&self) -> Result<(), ContractError> {
        self.canonicalized().map(|_| ())
    }
    pub fn canonicalized(&self) -> Result<Self, ContractError> {
        self.canonicalize(0)
    }
    fn canonicalize(&self, depth: usize) -> Result<Self, ContractError> {
        check_depth(depth)?;
        let invalid = || bad("Invalid typed identity");
        Ok(match self {
            Self::Integer(v) => Self::Integer(integer(v)?),
            Self::Number(v) => Self::Number(float_hex(parse_float_hex(v)?)?),
            Self::Decimal(v) => Self::Decimal(decimal(v)?),
            Self::Uuid(v) => {
                Self::Uuid(uuid::Uuid::parse_str(v).map_err(|_| invalid())?.to_string())
            }
            Self::Date(v) => Self::Date(parse_date(v)?),
            Self::Datetime(v) => Self::Datetime(parse_datetime(v)?),
            Self::Time(v) => Self::Time(parse_time(v)?),
            Self::Duration(v) => Self::Duration(checked_duration(v)?),
            Self::Binary(v) => {
                Self::Binary(BASE64.encode(BASE64.decode(v).map_err(|_| invalid())?))
            }
            Self::Array(items) => Self::Array(
                items
                    .iter()
                    .map(|v| v.canonicalize(depth + 1))
                    .collect::<Result<_, _>>()?,
            ),
            Self::Tuple(items) => Self::Tuple(
                items
                    .iter()
                    .map(|v| v.canonicalize(depth + 1))
                    .collect::<Result<_, _>>()?,
            ),
            Self::Object(items) => Self::Object(
                items
                    .iter()
                    .map(|(n, v)| Ok((n.clone(), v.canonicalize(depth + 1)?)))
                    .collect::<Result<_, ContractError>>()?,
            ),
            Self::Record(r) => Self::Record(Box::new(r.canonicalize(depth + 1)?)),
            _ => self.clone(),
        })
    }
    pub fn to_json_value(&self) -> Result<Value, ContractError> {
        self.canonicalized()?.json_value()
    }
    fn json_value(&self) -> Result<Value, ContractError> {
        Ok(match self {
            Self::Null(()) => Value::Null,
            Self::Boolean(v) => Value::Bool(*v),
            Self::Integer(v) => {
                Value::Number(v.parse().map_err(|_| bad("Invalid typed identity"))?)
            }
            Self::Number(v) => json!(parse_float_hex(v)?),
            Self::Decimal(v)
            | Self::String(v)
            | Self::Uuid(v)
            | Self::Datetime(v)
            | Self::Date(v)
            | Self::Time(v)
            | Self::Duration(v)
            | Self::Binary(v) => Value::String(v.clone()),
            Self::Record(v) => json!(v),
            Self::Array(items) | Self::Tuple(items) => Value::Array(
                items
                    .iter()
                    .map(Self::json_value)
                    .collect::<Result<_, _>>()?,
            ),
            Self::Object(items) => Value::Object(
                items
                    .iter()
                    .map(|(n, v)| Ok((n.clone(), v.json_value()?)))
                    .collect::<Result<_, ContractError>>()?,
            ),
        })
    }
    fn json_for_type(&self, ty: &LogicalType) -> Result<Value, ContractError> {
        use IdentityValue as V;
        let invalid = || bad("Invalid typed identity for resource");
        if matches!(self, V::Null(())) {
            return if ty.nullable {
                Ok(Value::Null)
            } else {
                Err(invalid())
            };
        }
        let default = LogicalType::default();
        match (ty.kind.as_str(), self) {
            ("key", _) => Ok(json!(self)),
            ("union", _) => ty
                .variants
                .iter()
                .find_map(|variant| self.json_for_type(variant).ok())
                .ok_or_else(invalid),
            ("tuple", V::Tuple(items)) if items.len() == ty.items.len() => Ok(Value::Array(
                items
                    .iter()
                    .zip(&ty.items)
                    .map(|(v, t)| v.json_for_type(t))
                    .collect::<Result<_, _>>()?,
            )),
            ("array" | "set", V::Array(items)) => Ok(Value::Array(
                items
                    .iter()
                    .map(|v| v.json_for_type(ty.element.as_deref().unwrap_or(&default)))
                    .collect::<Result<_, _>>()?,
            )),
            ("object", V::Object(items)) => Ok(Value::Object(
                items
                    .iter()
                    .map(|(n, v)| {
                        let child = ty
                            .fields
                            .iter()
                            .find(|(key, _)| key == n)
                            .map(|(_, t)| t)
                            .or(ty.additional_type.as_deref())
                            .unwrap_or(&default);
                        Ok((n.clone(), v.json_for_type(child)?))
                    })
                    .collect::<Result<_, ContractError>>()?,
            )),
            ("duration", V::Duration(v)) => Ok(Value::String(duration_iso(v)?)),
            ("binary", V::Binary(v)) => Ok(Value::String(v.replace('+', "-").replace('/', "_"))),
            ("number", V::Integer(_) | V::Number(_))
            | ("integer", V::Integer(_))
            | ("decimal", V::Decimal(_))
            | ("boolean", V::Boolean(_))
            | ("string" | "enum", V::String(_))
            | ("uuid", V::Uuid(_))
            | ("date", V::Date(_))
            | ("time", V::Time(_))
            | ("datetime", V::Datetime(_))
            | ("record", V::Record(_)) => self.json_value(),
            (
                "tuple" | "array" | "set" | "object" | "number" | "integer" | "decimal" | "boolean"
                | "string" | "enum" | "uuid" | "date" | "time" | "datetime" | "binary" | "duration"
                | "record",
                _,
            ) => Err(invalid()),
            _ => self.json_value(),
        }
    }
}
fn check_depth(depth: usize) -> Result<(), ContractError> {
    if depth > 32 {
        return Err(bad("Identity nesting exceeds limit"));
    }
    Ok(())
}

fn integer(value: &str) -> Result<String, ContractError> {
    let value = value.trim();
    let (minus, digits) = match value.as_bytes().first() {
        Some(b'-') => (true, &value[1..]),
        Some(b'+') => (false, &value[1..]),
        _ => (false, value),
    };
    let mut normalized = String::with_capacity(digits.len());
    let mut previous = false;
    for byte in digits.bytes() {
        if byte.is_ascii_digit() {
            normalized.push(char::from(byte));
            previous = true;
        } else if byte == b'_' && previous {
            previous = false;
        } else {
            return Err(bad("Invalid typed integer"));
        }
    }
    if !previous {
        return Err(bad("Invalid typed integer"));
    }
    let n = normalized.trim_start_matches('0');
    Ok(if n.is_empty() {
        "0".into()
    } else if minus {
        format!("-{n}")
    } else {
        n.into()
    })
}

fn decimal(value: &str) -> Result<String, ContractError> {
    let invalid = || bad("Invalid typed decimal");
    let compact = value.trim().replace('_', "");
    let (minus, number) = match compact.as_bytes().first() {
        Some(b'-') => (true, &compact[1..]),
        Some(b'+') => (false, &compact[1..]),
        _ => (false, compact.as_str()),
    };
    let (mantissa, exponent) = number
        .split_once(['e', 'E'])
        .map_or(Ok((number, 0i64)), |(v, e)| {
            e.parse::<i64>().map(|e| (v, e)).map_err(|_| invalid())
        })?;
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if (whole.is_empty() && fraction.is_empty())
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return Err(invalid());
    }
    let coefficient = format!("{whole}{fraction}");
    let digits = coefficient.trim_start_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    let exponent = exponent
        .checked_sub(fraction.len() as i64)
        .ok_or_else(invalid)?;
    let adjusted = exponent
        .checked_add(digits.len() as i64 - 1)
        .ok_or_else(invalid)?;
    let mut result = if minus { "-".to_owned() } else { String::new() };
    if exponent <= 0 && adjusted >= -6 {
        let point = adjusted + 1;
        if point <= 0 {
            result.push_str("0.");
            result.push_str(&"0".repeat((-point) as usize));
            result.push_str(digits);
        } else if point as usize == digits.len() {
            result.push_str(digits);
        } else {
            let (a, b) = digits.split_at(point as usize);
            result.push_str(a);
            result.push('.');
            result.push_str(b);
        }
    } else {
        result.push_str(&digits[..1]);
        if digits.len() > 1 {
            result.push('.');
            result.push_str(&digits[1..]);
        }
        let _ = write!(result, "E{adjusted:+}");
    }
    Ok(result)
}

fn float_hex(value: f64) -> Result<String, ContractError> {
    if !value.is_finite() {
        return Err(bad("Non-finite identity"));
    }
    let sign = if value.is_sign_negative() { "-" } else { "" };
    let bits = value.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    let fraction = bits & ((1 << 52) - 1);
    Ok(if exponent == 0 {
        if fraction == 0 {
            format!("{sign}0x0.0p+0")
        } else {
            format!("{sign}0x0.{fraction:013x}p-1022")
        }
    } else {
        format!("{sign}0x1.{fraction:013x}p{:+}", exponent - 1023)
    })
}

fn parse_float_hex(input: &str) -> Result<f64, ContractError> {
    let invalid = || bad("Invalid typed float");
    let input = input.trim();
    let (sign, value) = match input.as_bytes().first() {
        Some(b'-') => (-1.0, &input[1..]),
        Some(b'+') => (1.0, &input[1..]),
        _ => (1.0, input),
    };
    let value = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    let (number, exp) = value
        .split_once(['p', 'P'])
        .map_or(Ok((value, 0i32)), |(v, e)| {
            e.parse::<i32>().map(|e| (v, e)).map_err(|_| invalid())
        })?;
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    if whole.is_empty() && fraction.is_empty() {
        return Err(invalid());
    }
    // Round the finite hexadecimal significand once, including subnormals.
    let mut bits = Vec::with_capacity(number.len().saturating_mul(4));
    for digit in whole.chars().chain(fraction.chars()) {
        let digit = digit.to_digit(16).ok_or_else(invalid)?;
        for shift in (0..4).rev() {
            bits.push((digit >> shift) & 1 == 1);
        }
    }
    let Some(initial) = bits.iter().position(|v| *v) else {
        return Ok(sign * 0.0);
    };
    let mut power = whole.len() as i64 * 4 - initial as i64 - 1 + i64::from(exp);
    if power > 1023 {
        return Err(invalid());
    }
    if power < -1075 {
        return Ok(sign * 0.0);
    }
    let limit = if power >= -1022 {
        53
    } else {
        (power + 1075) as usize
    };
    let significand = &bits[initial..];
    let mut encoded = 0u64;
    for i in 0..limit {
        encoded = (encoded << 1) | u64::from(significand.get(i).copied().unwrap_or(false));
    }
    if significand.get(limit).copied().unwrap_or(false)
        && (encoded & 1 == 1 || significand.iter().skip(limit + 1).any(|v| *v))
    {
        encoded += 1;
    }
    if power >= -1022 {
        if encoded == 1 << 53 {
            encoded >>= 1;
            power += 1;
        }
        if power > 1023 {
            return Err(invalid());
        }
        encoded = (((power + 1023) as u64) << 52) | (encoded & ((1 << 52) - 1));
    }
    Ok(sign * f64::from_bits(encoded))
}

fn parse_date(value: &str) -> Result<String, ContractError> {
    use chrono::{Datelike as _, NaiveDate};
    for format in ["%Y-%m-%d", "%Y%m%d", "%G-W%V-%u", "%GW%V%u"] {
        if let Ok(parsed) = NaiveDate::parse_from_str(value, format)
            && (1..=9999).contains(&parsed.year())
        {
            return Ok(parsed.format("%Y-%m-%d").to_string());
        }
    }
    if let Ok(parsed) = NaiveDate::parse_from_str(&format!("{value}-1"), "%G-W%V-%u")
        && (1..=9999).contains(&parsed.year())
    {
        return Ok(parsed.format("%Y-%m-%d").to_string());
    }
    Err(bad("Invalid typed date"))
}
fn parse_datetime(value: &str) -> Result<String, ContractError> {
    for (i, _) in value
        .char_indices()
        .filter(|(i, _)| matches!(i, 7 | 8 | 10))
    {
        if let Ok(date) = parse_date(&value[..i])
            && let Ok(time) = parse_time(&value[i..].chars().skip(1).collect::<String>())
        {
            return Ok(format!("{date}T{time}"));
        }
    }
    parse_date(value).map(|d| format!("{d}T00:00:00"))
}
fn parse_time(value: &str) -> Result<String, ContractError> {
    let value = value.strip_prefix('T').unwrap_or(value);
    let (clock, zone) = if let Some(clock) = value.strip_suffix('Z') {
        (clock, Some((false, "00:00")))
    } else {
        value.find(['+', '-']).map_or((value, None), |i| {
            (
                &value[..i],
                Some((&value[i..i + 1] == "-", &value[i + 1..])),
            )
        })
    };
    let (hours, minutes, seconds, fraction) = parse_clock(clock)?;
    let mut result = format!("{hours:02}:{minutes:02}:{seconds:02}");
    if fraction > 0 {
        let _ = write!(result, ".{fraction:06}");
    }
    if let Some((minus, offset)) = zone {
        let (h, m, s, f) = parse_clock(offset)?;
        let sign = if minus && (h != 0 || m != 0 || s != 0 || f != 0) {
            '-'
        } else {
            '+'
        };
        let _ = write!(result, "{sign}{h:02}:{m:02}");
        if s != 0 || f != 0 {
            let _ = write!(result, ":{s:02}");
        }
        if f != 0 {
            let _ = write!(result, ".{f:06}");
        }
    }
    Ok(result)
}
fn parse_clock(value: &str) -> Result<(u8, u8, u8, u32), ContractError> {
    let invalid = || bad("Invalid typed time");
    let (clock, fraction) = value
        .split_once(['.', ','])
        .map_or((value, None), |(a, b)| (a, Some(b)));
    let fields: Vec<_> = if clock.contains(':') {
        clock.split(':').collect()
    } else {
        if !clock.is_ascii() || !matches!(clock.len(), 2 | 4 | 6) {
            return Err(invalid());
        }
        (0..clock.len())
            .step_by(2)
            .map(|i| &clock[i..i + 2])
            .collect()
    };
    if fields.len() > 3 {
        return Err(invalid());
    }
    let mut v = [0u8; 3];
    for (i, p) in fields.iter().enumerate() {
        if p.len() != 2 || !p.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        v[i] = p.parse().map_err(|_| invalid())?;
    }
    if v[0] >= 24 || v[1] >= 60 || v[2] >= 60 {
        return Err(invalid());
    }
    let fraction = match fraction {
        Some(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => s
            .bytes()
            .chain(std::iter::repeat(b'0'))
            .take(6)
            .fold(0u32, |sum, n| sum * 10 + u32::from(n - b'0')),
        Some(_) => return Err(invalid()),
        None => 0,
    };
    Ok((v[0], v[1], v[2], fraction))
}
const DAY_MICROS: i128 = 86_400_000_000;
fn checked_duration(number: &str) -> Result<String, ContractError> {
    let invalid = || bad("Invalid typed duration");
    let n = integer(number)?.parse::<i128>().map_err(|_| invalid())?;
    if !(-999_999_999 * DAY_MICROS..1_000_000_000 * DAY_MICROS).contains(&n) {
        return Err(invalid());
    }
    Ok(n.to_string())
}
fn duration_micros(value: &str) -> Result<String, ContractError> {
    if let Ok(micros) = checked_duration(value) {
        return Ok(micros);
    }
    let invalid = || bad("Invalid typed duration");
    let (sign, value) = value.strip_prefix('-').map_or((1, value), |v| (-1, v));
    let mut rest = value.strip_prefix('P').ok_or_else(invalid)?;
    let mut total = 0i128;
    let mut time = false;
    let mut has_component = false;
    while !rest.is_empty() {
        if let Some(next) = rest.strip_prefix('T').filter(|_| !time) {
            rest = next;
            time = true;
            continue;
        }
        let index = rest
            .find(|c: char| c.is_ascii_alphabetic())
            .ok_or_else(invalid)?;
        let factor = match (time, rest.as_bytes()[index]) {
            (false, b'Y') => 365 * DAY_MICROS,
            (false, b'W') => 7 * DAY_MICROS,
            (false, b'D') => DAY_MICROS,
            (true, b'H') => 3_600_000_000,
            (true, b'M') => 60_000_000,
            (true, b'S') => 1_000_000,
            _ => return Err(invalid()),
        };
        let (whole, fraction) = rest[..index]
            .split_once('.')
            .unwrap_or((&rest[..index], ""));
        if whole.is_empty()
            || !whole.bytes().all(|b| b.is_ascii_digit())
            || !fraction.bytes().all(|b| b.is_ascii_digit())
            || fraction.len() > 6
        {
            return Err(invalid());
        }
        let whole = whole.parse::<i128>().map_err(|_| invalid())?;
        let fraction = if fraction.is_empty() {
            0
        } else {
            fraction.parse::<i128>().map_err(|_| invalid())? * factor
                / 10i128.pow(fraction.len() as u32)
        };
        total = total
            .checked_add(whole.checked_mul(factor).ok_or_else(invalid)?)
            .and_then(|v| v.checked_add(fraction))
            .ok_or_else(invalid)?;
        rest = &rest[index + 1..];
        has_component = true;
    }
    if !has_component {
        return Err(invalid());
    }
    checked_duration(&(total * sign).to_string())
}
fn duration_iso(value: &str) -> Result<String, ContractError> {
    let n = value
        .parse::<i128>()
        .map_err(|_| bad("Invalid typed duration"))?;
    let (seconds, fraction) = (n.abs() / 1_000_000, n.abs() % 1_000_000);
    let sign = if n < 0 { "-" } else { "" };
    if fraction == 0 {
        Ok(format!("{sign}PT{seconds}S"))
    } else {
        let fraction = format!("{fraction:06}");
        Ok(format!(
            "{sign}PT{seconds}.{}S",
            fraction.trim_end_matches('0')
        ))
    }
}

/// Python's compact sorted-key, ASCII-escaped JSON encoding for keys and hashes.
pub fn canonical_json(value: &Value) -> String {
    fn encode(value: &Value, out: &mut String) {
        match value {
            Value::Null => out.push_str("null"),
            Value::Bool(v) => out.push_str(if *v { "true" } else { "false" }),
            Value::Number(v) => {
                let repr = v.to_string();
                if let Some(number) = repr.contains(['.', 'e', 'E']).then(|| v.as_f64()).flatten() {
                    let python = format!("{number:?}");
                    if let Some((significand, power)) = python.split_once('e') {
                        if let Ok(power) = power.parse::<i32>() {
                            let _ = write!(out, "{significand}e{power:+03}");
                        } else {
                            out.push_str(&python);
                        }
                    } else {
                        out.push_str(&python);
                    }
                } else {
                    out.push_str(&repr);
                }
            }
            Value::String(v) => quote(v, out),
            Value::Array(items) => {
                out.push('[');
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    encode(v, out);
                }
                out.push(']');
            }
            Value::Object(items) => {
                out.push('{');
                let mut items: Vec<_> = items.iter().collect();
                items.sort_unstable_by_key(|(a, _)| *a);
                for (i, (n, v)) in items.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    quote(n, out);
                    out.push(':');
                    encode(v, out);
                }
                out.push('}');
            }
        }
    }
    fn quote(value: &str, out: &mut String) {
        out.push('"');
        for c in value.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\u{0008}' => out.push_str("\\b"),
                '\u{000c}' => out.push_str("\\f"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                ' '..='~' => out.push(c),
                _ => {
                    for unit in c.encode_utf16(&mut [0u16; 2]) {
                        let _ = write!(out, "\\u{unit:04x}");
                    }
                }
            }
        }
        out.push('"');
    }
    let mut out = String::new();
    encode(value, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn id() -> ResourceId {
        ResourceId {
            source: "é🦀".into(),
            namespace: "x.y".into(),
            name: "ns.名".into(),
            kind: "table".into(),
        }
    }
    #[test]
    fn python_graph_revision_and_resource_key() {
        assert_eq!(
            id().key(),
            r#"["\u00e9\ud83e\udd80","x.y","table","ns.\u540d"]"#
        );
        assert_eq!(
            SchemaGraph::default().revision(),
            "765271f30cf71d117ebb6661ae15a2e477459d036ccec64c1d34642ba247ebe9"
        );
        let graph = SchemaGraph {
            source: "é🦀".into(),
            namespaces: vec!["ns".into()],
            resources: vec![Resource {
                name: "mé".into(),
                schema: "ns".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        graph.validate().unwrap();
        assert_eq!(
            graph.revision(),
            "6f417f37d2381709fe3f2e6aa336bcc6826bf1fcf94b22e1a96da06a650ff378"
        );
        let wire = graph.to_wire();
        assert_eq!(wire["resources"][0]["id"]["name"], "mé");
        assert_eq!(wire["revision"], graph.revision());
        assert_eq!(serde_json::from_value::<SchemaGraph>(wire).unwrap(), graph);
    }
    #[test]
    fn typed_identity_preserves_reference_golden_values() {
        let reference:RecordRef=serde_json::from_value(json!({
            "resource":id(),"identity":[{"name":"x","value":{"type":"tuple","value":[
                {"type":"integer","value":"0"},{"type":"string","value":""},
                {"type":"object","value":{"p":{"type":"array","value":[
                    {"type":"decimal","value":"0.100"},{"type":"number","value":"-0x0.0p+0"},
                    {"type":"duration","value":"-86399999999"},{"type":"binary","value":"8I8="},{"type":"null","value":null}
                ]}}}
            ]}}]})).unwrap();
        let expected = r#"{"identity":[{"name":"x","value":{"type":"tuple","value":[{"type":"integer","value":"0"},{"type":"string","value":""},{"type":"object","value":{"p":{"type":"array","value":[{"type":"decimal","value":"0.100"},{"type":"number","value":"-0x0.0p+0"},{"type":"duration","value":"-86399999999"},{"type":"binary","value":"8I8="},{"type":"null","value":null}]}}}]}}],"resource":{"kind":"table","name":"ns.\u540d","namespace":"x.y","source":"\u00e9\ud83e\udd80"}}"#;
        assert_eq!(reference.transport_key().unwrap(), expected);
        let huge = "1267650600228229401496703205376";
        assert_eq!(
            IdentityValue::Integer(huge.into())
                .to_json_value()
                .unwrap()
                .to_string(),
            huge
        );
        assert_eq!(
            IdentityValue::Date("2026-10-02".into())
                .canonicalized()
                .unwrap(),
            IdentityValue::Date("2026-10-02".into())
        );
        assert_eq!(
            IdentityValue::Datetime("2026-10-02T00:00:00Z".into())
                .canonicalized()
                .unwrap(),
            IdentityValue::Datetime("2026-10-02T00:00:00+00:00".into())
        );
        assert_eq!(
            float_hex(f64::from_bits(1)).unwrap(),
            "0x0.0000000000001p-1022"
        );
        assert_eq!(
            parse_float_hex("0x0.0000000000001p-1022")
                .unwrap()
                .to_bits(),
            1
        );
        assert_eq!(
            parse_float_hex("-0x0.0p+0").unwrap().to_bits(),
            (-0.0f64).to_bits()
        );
        for malformed in [
            json!({"type":"integer","value":42}),
            json!({"type":"integer","value":"42","extra":true}),
            json!({"type":"number","value":"inf"}),
            json!({"type":"decimal","value":"NaN"}),
            json!({"type":"binary","value":"!!!"}),
            json!({"type":"unknown","value":"1"}),
        ] {
            assert!(
                serde_json::from_value::<IdentityValue>(malformed)
                    .ok()
                    .is_none_or(|typed| typed.validate().is_err())
            );
        }
    }
    #[test]
    fn typed_reference_resolves_in_component_order_and_rejects_retagging() {
        let uuid = "12345678-1234-1234-1234-123456789abc";
        let spec = IdentitySpec {
            strategy: "columns".into(),
            components: vec![
                IdentityComponent {
                    name: "n".into(),
                    r#type: LogicalType::new("integer", false),
                    ..Default::default()
                },
                IdentityComponent {
                    name: "u".into(),
                    r#type: LogicalType::new("uuid", false),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut reference = RecordRef::from_identity(
            id(),
            &spec,
            &[("u".into(), json!(uuid)), ("n".into(), json!(0))],
        )
        .unwrap();
        assert_eq!(reference.identity[0].name, "n");
        assert_eq!(
            reference.identity[1].value,
            IdentityValue::Uuid(uuid.into())
        );
        assert_eq!(
            reference.decoded_identity_for_spec(&spec).unwrap(),
            vec![("n".into(), json!(0)), ("u".into(), json!(uuid))]
        );
        reference.identity[1].value = IdentityValue::String(uuid.into());
        assert!(reference.decoded_identity_for_spec(&spec).is_err());
    }
    #[test]
    fn projection_and_presence_invariants() {
        let query: QuerySpec =
            serde_json::from_value(json!({"projection":["a.b",["a","b"]]})).unwrap();
        assert_eq!(
            query.projection,
            vec![vec!["a.b".to_owned()], vec!["a".to_owned(), "b".to_owned()]]
        );
        query.validate().unwrap();
        let overlap: QuerySpec =
            serde_json::from_value(json!({"projection":["a",["a","b"]]})).unwrap();
        assert!(overlap.validate().is_err());
        let operation = Operation {
            resource: id(),
            kind: "update".into(),
            values: vec![("a".into(), Value::Null)],
            unset: vec!["a".into()],
            ..Default::default()
        };
        assert!(operation.validate().is_err());
    }
}
