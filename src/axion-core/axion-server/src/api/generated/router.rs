//! Route compilation, `matchit` radix-tree indexing, and namespace metadata helpers.
use super::GeneratedOptions;
use axion_db::{
    contract::{Resource, ResourceId, Routine as DbRoutine, SchemaGraph},
    engine::EngineError,
};
use axum::http::Method;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub(super) const META_LABELS: [&str; 6] = [
    "tables",
    "views",
    "enums",
    "functions",
    "procedures",
    "triggers",
];

#[derive(Clone, Debug)]
pub(crate) enum Action {
    Graph,
    Schemas,
    Metadata(&'static str),
    Health,
    Live,
    Ready,
    Ping,
    Cache,
    Refresh,
    OpenApi,
    Docs,
    Redoc,
    Scalar,
    Studio,
    Metrics,
    OAuthRedirect,
    Collection(ResourceId),
    ItemRead(ResourceId),
    Create(ResourceId),
    Update(ResourceId),
    Delete(ResourceId),
    Query(ResourceId),
    Lookup(ResourceId),
    MutateRef(ResourceId),
    DeleteRef(ResourceId),
    Routine(usize),
    Overloaded(Vec<String>),
}

pub(crate) struct Route {
    pub(crate) path: String,
    segments: Vec<Segment>,
    pub(crate) method: Method,
    pub(crate) action: Action,
}

enum Segment {
    Literal(String),
    Parameter,
}

impl Route {
    fn new(method: Method, path: String, action: Action) -> Self {
        let segments = path
            .strip_prefix('/')
            .unwrap_or(&path)
            .split('/')
            .map(|piece| {
                if piece.starts_with('{') && piece.ends_with('}') && piece.len() > 2 {
                    Segment::Parameter
                } else {
                    Segment::Literal(piece.into())
                }
            })
            .collect();
        Self {
            path,
            segments,
            method,
            action,
        }
    }

    pub(super) fn captures<'a>(&self, pieces: &[&'a str]) -> Option<Vec<&'a str>> {
        if pieces.len() != self.segments.len() {
            return None;
        }
        let mut captures = Vec::new();
        for (segment, &piece) in self.segments.iter().zip(pieces) {
            match segment {
                Segment::Literal(value) if value == piece => (),
                Segment::Parameter if !piece.is_empty() => captures.push(piece),
                _ => return None,
            }
        }
        Some(captures)
    }
}

/// Radix-tree route table (`matchit`) keyed by HTTP method for `O(path_len)` dispatch.
pub(super) struct RouteTable {
    by_method: HashMap<Method, matchit::Router<usize>>,
    fallback: Vec<usize>,
}

impl RouteTable {
    pub(super) fn build(routes: &[Route]) -> Self {
        let mut by_method: HashMap<Method, matchit::Router<usize>> = HashMap::new();
        let mut fallback = Vec::new();
        for (idx, route) in routes.iter().enumerate() {
            if by_method
                .entry(route.method.clone())
                .or_default()
                .insert(&route.path, idx)
                .is_err()
            {
                fallback.push(idx);
            }
        }
        Self {
            by_method,
            fallback,
        }
    }

    /// Look up a route in `O(path_len)` time, returning `(route_index, captured_param_values)`.
    pub(super) fn lookup<'a>(
        &self,
        routes: &[Route],
        method: &Method,
        path: &'a str,
    ) -> Option<(usize, Vec<&'a str>)> {
        let effective = if *method == Method::HEAD {
            &Method::GET
        } else {
            method
        };
        if let Some(router) = self.by_method.get(effective)
            && let Ok(matched) = router.at(path)
        {
            let idx = *matched.value;
            let route = &routes[idx];
            if *method != Method::HEAD || docs_action(&route.action) {
                let captures = matched.params.iter().map(|(_, v)| v).collect();
                return Some((idx, captures));
            }
        }
        if !self.fallback.is_empty() {
            let pieces: Vec<_> = path.strip_prefix('/').unwrap_or(path).split('/').collect();
            for &idx in &self.fallback {
                let route = &routes[idx];
                if (route.method == *method
                    || (*method == Method::HEAD && docs_action(&route.action)))
                    && let Some(captures) = route.captures(&pieces)
                {
                    return Some((idx, captures));
                }
            }
        }
        None
    }

    /// Slow-path check on miss: find any other HTTP method registered for `path` (for `405 Allow`).
    pub(super) fn allowed_method<'a>(
        &'a self,
        routes: &'a [Route],
        path: &str,
    ) -> Option<&'a Method> {
        for (method, router) in &self.by_method {
            if router.at(path).is_ok() {
                return Some(method);
            }
        }
        if !self.fallback.is_empty() {
            let pieces: Vec<_> = path.strip_prefix('/').unwrap_or(path).split('/').collect();
            for &idx in &self.fallback {
                if routes[idx].captures(&pieces).is_some() {
                    return Some(&routes[idx].method);
                }
            }
        }
        None
    }
}

pub(super) fn docs_action(action: &Action) -> bool {
    matches!(
        action,
        Action::Docs
            | Action::Redoc
            | Action::Scalar
            | Action::Studio
            | Action::OpenApi
            | Action::OAuthRedirect
    )
}

fn path_shape(path: &str) -> String {
    let mut out = String::new();
    let mut chars = path.chars();
    while let Some(c) = chars.next() {
        if c == '{' {
            for next in chars.by_ref() {
                if next == '}' {
                    break;
                }
            }
            out.push_str("{}");
        } else {
            out.push(c);
        }
    }
    out
}

fn has(resource: &Resource, op: &str) -> bool {
    resource.supported_operations.iter().any(|item| item == op)
}

pub(crate) fn scalar_key(resource: &Resource) -> bool {
    !resource.identity_spec.components.is_empty()
        && resource.identity_spec.components.iter().all(|c| {
            matches!(
                c.r#type.kind.as_str(),
                "string"
                    | "integer"
                    | "number"
                    | "decimal"
                    | "boolean"
                    | "uuid"
                    | "date"
                    | "datetime"
                    | "time"
                    | "duration"
                    | "enum"
            )
        })
}

pub(crate) fn key_path_name(resource: &Resource) -> &str {
    let name = &resource.identity_spec.components[0].name;
    let mut bytes = name.bytes();
    if bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        name
    } else {
        "pk_value"
    }
}

fn safe_name(s: &str) -> bool {
    !s.is_empty() && !s.contains(['/', '{', '}'])
}

pub(super) fn compile_routes(
    graph: &SchemaGraph,
    options: &GeneratedOptions,
) -> Result<Vec<Route>, EngineError> {
    use Action::*;
    let reserved = &options.reserved_routes;
    let mut routes = Vec::new();
    let mut add = |method, path: String, action| routes.push(Route::new(method, path, action));
    if options.enable_metadata {
        add(Method::GET, "/dt/graph".into(), Graph);
        add(Method::GET, "/dt/schemas".into(), Schemas);
        for label in META_LABELS {
            add(
                Method::GET,
                format!("/dt/{{schema}}/{label}"),
                Metadata(label),
            );
        }
    }
    if options.enable_health {
        add(Method::GET, "/health/".into(), Health);
        add(Method::GET, "/health/live".into(), Live);
        add(Method::GET, "/health/ready".into(), Ready);
        add(Method::GET, "/health/ping".into(), Ping);
        add(Method::GET, "/health/cache".into(), Cache);
        add(Method::POST, "/health/clear-cache".into(), Refresh);
    }
    if options.docs.needs_openapi() {
        add(Method::GET, "/openapi.json".into(), OpenApi);
    }
    if options.docs.swagger {
        add(Method::GET, "/docs".into(), Docs);
        add(Method::GET, "/docs/oauth2-redirect".into(), OAuthRedirect);
    }
    if options.docs.redoc {
        add(Method::GET, "/redoc".into(), Redoc);
    }
    if options.docs.studio && options.enable_metadata {
        add(Method::GET, "/studio".into(), Studio);
    }
    if options.enable_metrics {
        add(Method::GET, "/metrics".into(), Metrics);
    }
    if options.docs.scalar {
        add(Method::GET, "/scalar".into(), Scalar);
    }
    for namespace in &graph.namespaces {
        if !safe_name(namespace) || matches!(namespace.as_str(), "dt" | "health") {
            return Err(EngineError::Invalid(
                "Namespace cannot be represented safely as an API prefix".into(),
            ));
        }
    }
    for views in [false, true] {
        for r in graph
            .resources
            .iter()
            .filter(|r| r.is_view == views && has(r, "read"))
        {
            if !safe_name(&r.name) {
                return Err(EngineError::Invalid(
                    "Resource cannot be represented safely as an API path".into(),
                ));
            }
            let id = r.resource_id(&graph.source);
            let base = format!("/{}/{}", r.schema, r.name);
            add(Method::GET, base.clone(), Collection(id.clone()));
            if options.enable_prism_routes {
                if graph.capabilities.projection || graph.capabilities.expansion {
                    add(
                        Method::POST,
                        format!("{base}/$prism/query"),
                        Query(id.clone()),
                    );
                }
                if !r.identity_spec.components.is_empty() {
                    add(
                        Method::POST,
                        format!("{base}/$prism/lookup"),
                        Lookup(id.clone()),
                    );
                    if has(r, "update") {
                        add(
                            Method::PATCH,
                            format!("{base}/$prism/record"),
                            MutateRef(id.clone()),
                        );
                    }
                    if has(r, "delete") {
                        add(
                            Method::DELETE,
                            format!("{base}/$prism/record"),
                            DeleteRef(id.clone()),
                        );
                    }
                }
            }
            if has(r, "create") {
                add(Method::POST, base.clone(), Create(id.clone()));
            }
            if scalar_key(r) {
                let path = if r.identity_spec.components.len() == 1 {
                    let path = format!("{base}/{{{}}}", key_path_name(r));
                    add(Method::GET, path.clone(), ItemRead(id.clone()));
                    path
                } else {
                    base
                };
                if has(r, "update") {
                    add(Method::PUT, path.clone(), Update(id.clone()));
                    add(Method::PATCH, path.clone(), Update(id.clone()));
                }
                if has(r, "delete") {
                    add(Method::DELETE, path, Delete(id));
                }
            }
        }
    }
    let mut families = BTreeMap::<(&str, &str, &str), Vec<(usize, &DbRoutine)>>::new();
    for (i, r) in graph.routines.iter().enumerate() {
        let prefix = match r.object_type.as_str() {
            "function" => "fn",
            "procedure" => "proc",
            _ => continue,
        };
        if !safe_name(&r.name) || !safe_name(&r.schema) {
            return Err(EngineError::Invalid(
                "Routine cannot be represented safely as an API path".into(),
            ));
        }
        families
            .entry((&r.schema, prefix, &r.name))
            .or_default()
            .push((i, r));
    }
    for ((schema, prefix, name), family) in families {
        let base = format!("/{schema}/{prefix}/{name}");
        if family.len() > 1 {
            add(
                Method::POST,
                base.clone(),
                Overloaded(family.iter().map(|(_, r)| r.signature_id.clone()).collect()),
            );
            for (i, r) in family {
                if r.supported {
                    add(
                        Method::POST,
                        format!("{base}/{}", r.signature_id),
                        Routine(i),
                    );
                }
            }
        } else if let Some((i, r)) = family.into_iter().next()
            && r.supported
        {
            add(Method::POST, base, Routine(i));
        }
    }
    let mut seen: BTreeSet<(String, String)> = reserved
        .iter()
        .map(|(m, p)| (m.as_str().to_owned(), path_shape(p)))
        .collect();
    for route in &routes {
        let key = (route.method.as_str().to_owned(), path_shape(&route.path));
        if !seen.insert(key.clone()) {
            return Err(EngineError::Invalid(format!(
                "Route collision: {} {}",
                key.0, key.1
            )));
        }
    }
    Ok(routes)
}

pub(super) fn metadata(graph: &SchemaGraph, namespace: &str) -> Value {
    let mut out = json!({"name":namespace,"tables":{},"views":{},"enums":{},"functions":{},"procedures":{},"triggers":{},
        "relationships":[],"trigger_attachments":[]});
    for r in graph.resources.iter().filter(|r| r.schema == namespace) {
        out[if r.is_view { "views" } else { "tables" }][&r.name] = json!({
            "name":r.name,"schema":r.schema,"is_view":r.is_view,"kind":r.kind,"primary_key_columns":r.primary_key_columns,
            "comment":r.comment,"columns":r.columns,"constraints":r.constraints,"supported_operations":r.supported_operations,
            "identity_spec":r.identity_spec
        });
    }
    for e in graph.enums.iter().filter(|e| e.schema == namespace) {
        out["enums"][&e.name] = json!(e);
    }
    for r in graph.routines.iter().filter(|r| r.schema == namespace) {
        let bucket = if r.object_type == "procedure" {
            "procedures"
        } else {
            "functions"
        };
        let key = if out[bucket].get(&r.name).is_some() {
            format!("{}:{}", r.name, r.signature_id)
        } else {
            r.name.clone()
        };
        out[bucket][key] = json!(r);
    }
    out["relationships"] = json!(
        graph
            .relationships
            .iter()
            .filter(|r| r.source.namespace == namespace)
            .collect::<Vec<_>>()
    );
    out["trigger_attachments"] = json!(
        graph
            .triggers
            .iter()
            .filter(|t| t.schema == namespace)
            .collect::<Vec<_>>()
    );
    out
}
