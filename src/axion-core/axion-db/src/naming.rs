//! Names of the types generated for a schema graph: one contract for every language.
//!
//! Generators declare these names and the startup report prints them, so what the log says
//! is what the code contains.
//!
//! - A resource's row type is its PascalCase `schema` + `name`: `dbo.items` is `DboItems`.
//!   `DboItemsCreate`, `DboItemsUpdate`, `DboItemsIdentity` and `DboItemsResource` are reserved
//!   with it whether or not they are emitted, so a name never depends on which operations are
//!   enabled.
//! - A namespace is `<Schema>Schema`; a routine is `<Schema><Kind><Name>_<signature>` with
//!   `Args` and `Result`.
//! - Names are allocated in a fixed order: resources by key, then namespaces, then routines.
//!   A name already taken gets a stable hash of the object's key appended, then a counter.

use crate::contract::{Resource, ResourceId, Routine, SchemaGraph};
use std::collections::{BTreeMap, HashSet};

/// Names the runtimes of every language declare themselves.
pub const RESERVED: &[&str] = &[
    "AxionClient",
    "AxionException",
    "AxionHttp",
    "AxionIdentityValue",
    "AxionJson",
    "AxionJsonContext",
    "AxionList",
    "AxionNamedIdentity",
    "AxionPage",
    "AxionRecordRef",
    "AxionResourceId",
    "AxionSchema",
    "AxionWrite",
];

/// Suffixes reserved with every resource's row name.
pub const RESOURCE_SUFFIXES: &[&str] = &["", "Create", "Update", "Identity", "Resource"];

/// The types of one resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceNames {
    /// A record as read.
    pub row: String,
    /// The values accepted on create.
    pub create: String,
    /// The values accepted on update.
    pub update: String,
    /// The key that locates one record.
    pub identity: String,
    /// The client class or object for the resource.
    pub client: String,
}

/// The types of one routine signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutineNames {
    pub schema: String,
    pub name: String,
    pub object_type: String,
    pub signature_id: String,
    pub args: String,
    pub result: String,
}

/// Every type name a schema graph produces.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TypeNames {
    /// In allocation order.
    resources: Vec<(ResourceId, ResourceNames)>,
    namespaces: BTreeMap<String, String>,
    routines: Vec<RoutineNames>,
}

impl TypeNames {
    pub fn for_graph(graph: &SchemaGraph) -> Self {
        let mut names = Allocator::default();
        for reserved in RESERVED {
            names.reserve(&[""], reserved);
        }

        let mut resources: Vec<(ResourceId, &Resource)> = graph
            .resources
            .iter()
            .filter(|r| supports(graph, r, "read"))
            .map(|r| (r.resource_id(&graph.source), r))
            .collect();
        resources.sort_by_key(|(id, _)| id.key());
        let resources = resources
            .into_iter()
            .map(|(id, _)| {
                let base = identifier(&format!(
                    "{}{}",
                    pascal_segment(&id.namespace),
                    pascal_segment(&id.name)
                ));
                let row = names.allocate(&base, RESOURCE_SUFFIXES, &id.key());
                let entry = ResourceNames {
                    create: format!("{row}Create"),
                    update: format!("{row}Update"),
                    identity: format!("{row}Identity"),
                    client: format!("{row}Resource"),
                    row,
                };
                (id, entry)
            })
            .collect::<Vec<_>>();

        let namespaces: BTreeMap<String, String> = resources
            .iter()
            .map(|(id, _)| id.namespace.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .map(|namespace| {
                let base = identifier(&pascal_segment(&namespace));
                let prefix = names.allocate(&base, &["Schema"], &namespace);
                (namespace, format!("{prefix}Schema"))
            })
            .collect();

        let mut routines = Vec::new();
        if graph
            .capabilities
            .operations
            .iter()
            .any(|op| op == "invoke")
        {
            let mut callable: Vec<&Routine> = graph
                .routines
                .iter()
                .filter(|r| {
                    r.supported && matches!(r.object_type.as_str(), "function" | "procedure")
                })
                .collect();
            callable.sort_by(|a, b| {
                (&a.schema, &a.object_type, &a.name, &a.signature_id).cmp(&(
                    &b.schema,
                    &b.object_type,
                    &b.name,
                    &b.signature_id,
                ))
            });
            for routine in callable {
                let base = identifier(&format!(
                    "{}{}{}_{}",
                    pascal_segment(&routine.schema),
                    pascal_segment(&routine.object_type),
                    pascal_segment(&routine.name),
                    identifier_tail(&routine.signature_id),
                ));
                let key = format!(
                    "{}:{}:{}:{}",
                    routine.schema, routine.object_type, routine.name, routine.signature_id
                );
                let prefix = names.allocate(&base, &["Args", "Result"], &key);
                routines.push(RoutineNames {
                    schema: routine.schema.clone(),
                    name: routine.name.clone(),
                    object_type: routine.object_type.clone(),
                    signature_id: routine.signature_id.clone(),
                    args: format!("{prefix}Args"),
                    result: format!("{prefix}Result"),
                });
            }
        }

        Self {
            resources,
            namespaces,
            routines,
        }
    }

    /// The types of a readable resource.
    pub fn resource(&self, id: &ResourceId) -> Option<&ResourceNames> {
        self.resources
            .iter()
            .find_map(|(key, names)| (key == id).then_some(names))
    }

    pub fn resources(&self) -> impl Iterator<Item = (&ResourceId, &ResourceNames)> {
        self.resources.iter().map(|(id, names)| (id, names))
    }

    /// The class grouping a namespace's resources.
    pub fn namespace(&self, namespace: &str) -> Option<&str> {
        self.namespaces.get(namespace).map(String::as_str)
    }

    /// Callable routines, in allocation order.
    pub fn routines(&self) -> &[RoutineNames] {
        &self.routines
    }
}

fn supports(graph: &SchemaGraph, resource: &Resource, op: &str) -> bool {
    graph.capabilities.operations.iter().any(|o| o == op)
        && resource.supported_operations.iter().any(|o| o == op)
}

#[derive(Default)]
struct Allocator {
    used: HashSet<String>,
}

impl Allocator {
    /// A prefix for which every `<prefix><suffix>` is still free, reserved before returning.
    fn allocate(&mut self, base: &str, suffixes: &[&str], key: &str) -> String {
        let hashed = format!("{base}_{}", stable_tag(key));
        let candidate = std::iter::once(base.to_owned())
            .chain(std::iter::once(hashed.clone()))
            .chain((2..).map(|n| format!("{hashed}_{n}")))
            .find(|prefix| {
                suffixes
                    .iter()
                    .all(|s| !self.used.contains(&format!("{prefix}{s}")))
            })
            .unwrap_or_default();
        self.reserve(suffixes, &candidate);
        candidate
    }

    fn reserve(&mut self, suffixes: &[&str], prefix: &str) {
        for suffix in suffixes {
            self.used.insert(format!("{prefix}{suffix}"));
        }
    }
}

/// Deterministic 64-bit FNV-1a hash folded to 8 lowercase hex characters.
pub fn stable_tag(input: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{:08x}", (hash >> 32) as u32 ^ (hash as u32))
}

/// `order_items` and `order-items` are both `OrderItems`; other characters are dropped.
pub fn pascal_segment(raw: &str) -> String {
    let mut out = String::new();
    let mut capitalize = true;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(if capitalize {
                ch.to_ascii_uppercase()
            } else {
                ch
            });
            capitalize = false;
        } else {
            capitalize = true;
        }
    }
    out
}

/// A valid identifier start: empty becomes `Item`, a leading digit gets `_`.
pub fn identifier(raw: &str) -> String {
    match raw.as_bytes().first() {
        None => "Item".to_owned(),
        Some(b) if b.is_ascii_digit() => format!("_{raw}"),
        Some(_) => raw.to_owned(),
    }
}

fn identifier_tail(raw: &str) -> String {
    let kept: String = raw.chars().filter(char::is_ascii_alphanumeric).collect();
    if kept.is_empty() {
        stable_tag(raw)
    } else {
        kept
    }
}
