//! Shared schema exposure policy and graph filtering used by both HTTP (`axion-server`)
//! and gRPC (`axion-grpc`), guaranteeing `/dt/graph` and `GetGraph` publish the exact same
//! exposed [`SchemaGraph`] and revision.

use crate::contract::{Relationship, Resource, Routine, SchemaGraph};
use std::{collections::BTreeSet, sync::Arc};

pub type ResourcePredicate = Arc<dyn Fn(&Resource) -> bool + Send + Sync>;
pub type OperationPredicate = Arc<dyn Fn(&Resource, &str) -> bool + Send + Sync>;
pub type RoutinePredicate = Arc<dyn Fn(&Routine) -> bool + Send + Sync>;

/// Application exposure predicates applied before graph and route/service publication.
#[derive(Clone)]
pub struct ExposurePolicy {
    pub resource: ResourcePredicate,
    pub operation: OperationPredicate,
    pub routine: RoutinePredicate,
}

impl Default for ExposurePolicy {
    fn default() -> Self {
        Self {
            resource: Arc::new(|_| true),
            operation: Arc::new(|_, _| true),
            routine: Arc::new(|_| true),
        }
    }
}

impl ExposurePolicy {
    /// Disable create, update, delete, and all routine invocations (read-only).
    pub fn read_only(mut self) -> Self {
        self.routine = Arc::new(|_| false);
        let prev = self.operation.clone();
        self.operation = Arc::new(move |r, op| op == "read" && prev(r, op));
        self
    }

    /// Exclude resources by name (matches either `table` or `schema.table`).
    pub fn exclude_resources<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let blocked: BTreeSet<String> = names.into_iter().map(Into::into).collect();
        let prev = self.resource.clone();
        self.resource = Arc::new(move |r| {
            let qualified = format!("{}.{}", r.schema, r.name);
            !blocked.contains(&r.name) && !blocked.contains(&qualified) && prev(r)
        });
        self
    }

    /// Exclude entire schemas from resource and routine exposure.
    pub fn exclude_schemas<I, S>(mut self, schemas: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let blocked: BTreeSet<String> = schemas.into_iter().map(Into::into).collect();
        let prev_res = self.resource.clone();
        let blocked_res = blocked.clone();
        self.resource = Arc::new(move |r| !blocked_res.contains(&r.schema) && prev_res(r));
        let prev_rt = self.routine.clone();
        self.routine = Arc::new(move |r| !blocked.contains(&r.schema) && prev_rt(r));
        self
    }
}

/// Apply extra relationships, exposure predicates, and routine visibility rules to produce
/// the published [`SchemaGraph`], pruning relationships and triggers whose resources are hidden.
pub fn expose_graph(
    graph: &SchemaGraph,
    extra_relationships: &[Relationship],
    policy: &ExposurePolicy,
    include_extension_routines: bool,
    include_restricted_routines: bool,
) -> SchemaGraph {
    let mut graph = graph.clone();
    graph
        .relationships
        .extend(extra_relationships.iter().cloned());

    let known: BTreeSet<_> = graph
        .resources
        .iter()
        .map(|r| r.resource_id(&graph.source).key())
        .collect();

    graph.resources.retain(|r| (policy.resource)(r));
    for resource in &mut graph.resources {
        let original = resource.clone();
        resource
            .supported_operations
            .retain(|op| (policy.operation)(&original, op));
    }

    graph.routines.retain(|r| {
        (include_extension_routines || r.extension.is_none())
            && (include_restricted_routines || !r.is_restricted())
            && (policy.routine)(r)
    });

    let exposed: BTreeSet<_> = graph
        .resources
        .iter()
        .map(|r| r.resource_id(&graph.source).key())
        .collect();

    graph.relationships.retain(|r| {
        let target = r.target.key();
        exposed.contains(&r.source.key())
            && (!known.contains(&target) || exposed.contains(&target))
            && r.backing_resource
                .as_ref()
                .is_none_or(|id| exposed.contains(&id.key()))
    });

    graph.triggers.retain(|t| {
        graph
            .resources
            .iter()
            .any(|r| r.schema == t.schema && r.name == t.resource)
    });

    graph
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{ResourceId, Trigger};

    #[test]
    fn expose_graph_filters_resources_routines_relationships_and_triggers() {
        let mk_res = |schema: &str, name: &str| Resource {
            schema: schema.into(),
            name: name.into(),
            supported_operations: vec!["read".into(), "create".into(), "delete".into()],
            ..Default::default()
        };
        let pub_id = ResourceId {
            source: "default".into(),
            namespace: "app".into(),
            name: "posts".into(),
            kind: "table".into(),
        };
        let secret_id = ResourceId {
            source: "default".into(),
            namespace: "app".into(),
            name: "secrets".into(),
            kind: "table".into(),
        };
        let ext_id = ResourceId {
            source: "external".into(),
            namespace: "other".into(),
            name: "users".into(),
            kind: "table".into(),
        };

        let graph = SchemaGraph {
            source: "default".into(),
            namespaces: vec!["app".into()],
            resources: vec![mk_res("app", "posts"), mk_res("app", "secrets")],
            relationships: vec![
                Relationship {
                    id: "rel_hidden".into(),
                    name: "secret".into(),
                    source: pub_id.clone(),
                    target: secret_id.clone(),
                    ..Default::default()
                },
                Relationship {
                    id: "rel_external".into(),
                    name: "ext".into(),
                    source: pub_id.clone(),
                    target: ext_id.clone(),
                    ..Default::default()
                },
            ],
            routines: vec![
                Routine {
                    schema: "app".into(),
                    name: "public_fn".into(),
                    ..Default::default()
                },
                Routine {
                    schema: "app".into(),
                    name: "ext_fn".into(),
                    extension: Some("pgcrypto".into()),
                    ..Default::default()
                },
                Routine {
                    schema: "app".into(),
                    name: "restricted_fn".into(),
                    permissions: Some("none".into()),
                    ..Default::default()
                },
            ],
            triggers: vec![
                Trigger {
                    schema: "app".into(),
                    resource: "posts".into(),
                    name: "t_posts".into(),
                    ..Default::default()
                },
                Trigger {
                    schema: "app".into(),
                    resource: "secrets".into(),
                    name: "t_secrets".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let policy = ExposurePolicy::default().exclude_resources(["secrets"]);
        let exposed = expose_graph(&graph, &[], &policy, false, false);
        assert_eq!(exposed.resources.len(), 1);
        assert_eq!(exposed.resources[0].name, "posts");
        assert_eq!(exposed.routines.len(), 1);
        assert_eq!(exposed.routines[0].name, "public_fn");
        assert_eq!(exposed.relationships.len(), 1);
        assert_eq!(exposed.relationships[0].id, "rel_external");
        assert_eq!(exposed.triggers.len(), 1);
        assert_eq!(exposed.triggers[0].name, "t_posts");

        let ro = expose_graph(&graph, &[], &policy.read_only(), true, true);
        assert_eq!(ro.resources[0].supported_operations, vec!["read"]);
        assert!(ro.routines.is_empty());
    }
}
