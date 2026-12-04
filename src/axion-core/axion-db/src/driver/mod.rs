//! Plugin trait and shared plumbing helpers for database drivers.
//!
//! External and built-in driver crates (`axion-postgres`, `axion-sqlite`, `axion-turso`,
//! `axion-surrealql`, `axion-mssql`, etc.) depend only on `axion-db` and implement [`Driver`],
//! [`crate::engine::BackendAdapter`], and [`crate::engine::BackendTransaction`].

use crate::{
    contract::{Operation, Resource},
    engine::{BackendAdapter, EngineError, ExecutionContext},
};
use async_trait::async_trait;
use serde_json::Value;
use std::{sync::Arc, time::Duration};

/// Factory trait for pluggable Axion database drivers.
#[async_trait]
pub trait Driver: Send + Sync {
    /// Human-readable driver identifier (e.g. `"postgresql"`, `"sqlite"`, `"turso"`, `"surrealql"`).
    fn name(&self) -> &'static str;

    /// URL schemes handled by this driver (e.g. `&["postgresql", "postgres"]`).
    fn schemes(&self) -> &'static [&'static str];

    /// Open a connection from a URL/endpoint string and return a boxed [`BackendAdapter`].
    async fn connect(&self, url: &str) -> Result<Arc<dyn BackendAdapter>, EngineError>;
}

/// Shared connection-pool tuning options reused across pooled Axion drivers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PoolConfig {
    pub max_connections: Option<u32>,
    pub min_connections: Option<u32>,
    pub acquire_timeout: Option<Duration>,
    pub idle_timeout: Option<Duration>,
    pub max_lifetime: Option<Duration>,
    pub test_before_acquire: Option<bool>,
}

impl PoolConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn max_connections(mut self, max: u32) -> Self {
        self.max_connections = Some(max);
        self
    }

    pub fn min_connections(mut self, min: u32) -> Self {
        self.min_connections = Some(min);
        self
    }

    pub fn acquire_timeout(mut self, timeout: Duration) -> Self {
        self.acquire_timeout = Some(timeout);
        self
    }

    pub fn idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = Some(timeout);
        self
    }

    pub fn max_lifetime(mut self, lifetime: Duration) -> Self {
        self.max_lifetime = Some(lifetime);
        self
    }

    pub fn test_before_acquire(mut self, test: bool) -> Self {
        self.test_before_acquire = Some(test);
        self
    }
}

/// Generate standard chainable pool-tuning builder methods on a driver struct holding
/// a `pool: axion_db::driver::PoolConfig` field.
#[macro_export]
macro_rules! impl_pool_config_builders {
    ($driver:ty, $field:ident) => {
        impl $driver {
            /// Replace every pool setting at once, e.g. from a configuration file.
            pub fn pool_config(mut self, pool: $crate::driver::PoolConfig) -> Self {
                self.$field = pool;
                self
            }

            /// Maximum number of concurrent connections in the pool.
            pub fn max_connections(mut self, max: u32) -> Self {
                self.$field = self.$field.max_connections(max);
                self
            }

            /// Minimum number of idle connections maintained by the pool.
            pub fn min_connections(mut self, min: u32) -> Self {
                self.$field = self.$field.min_connections(min);
                self
            }

            /// Timeout while waiting to acquire a connection from the pool.
            pub fn acquire_timeout(mut self, timeout: ::std::time::Duration) -> Self {
                self.$field = self.$field.acquire_timeout(timeout);
                self
            }

            /// Maximum idle duration before a connection is closed.
            pub fn idle_timeout(mut self, timeout: ::std::time::Duration) -> Self {
                self.$field = self.$field.idle_timeout(timeout);
                self
            }

            /// Maximum lifetime of a pooled connection.
            pub fn max_lifetime(mut self, lifetime: ::std::time::Duration) -> Self {
                self.$field = self.$field.max_lifetime(lifetime);
                self
            }

            /// Toggle connection liveness checks on pool checkout.
            pub fn test_before_acquire(mut self, test: bool) -> Self {
                self.$field = self.$field.test_before_acquire(test);
                self
            }
        }
    };
}

/// Verify that `identity` supplies non-null values for every primary-key column of `resource`.
pub fn complete_identity(
    resource: &Resource,
    identity: &[(String, Value)],
) -> Result<(), EngineError> {
    if resource.primary_key_columns.is_empty()
        || identity.len() != resource.primary_key_columns.len()
        || !resource
            .primary_key_columns
            .iter()
            .all(|pk| identity.iter().any(|(k, v)| k == pk && !v.is_null()))
    {
        return Err(EngineError::Invalid(
            "Complete primary key identity required".into(),
        ));
    }
    Ok(())
}

/// The checks the SQL drivers make before running `op`: no field removal (named after
/// `dialect`), a complete identity for updates and deletes, an operation the resource supports,
/// and only known, writable fields (a primary key is not writable on update).
pub fn check_write(resource: &Resource, op: &Operation, dialect: &str) -> Result<(), EngineError> {
    if !op.unset.is_empty() {
        return Err(EngineError::unsupported(format!(
            "Field removal is unsupported in {dialect}"
        )));
    }
    if matches!(op.kind.as_str(), "update" | "delete") {
        complete_identity(resource, &op.identity)?;
    }
    if !resource.supported_operations.contains(&op.kind) {
        return Err(EngineError::unsupported(
            "Operation unsupported on resource",
        ));
    }
    for (name, _) in &op.values {
        let field = resource
            .column(name)
            .ok_or_else(|| EngineError::invalid("Unknown write field"))?;
        if field.read_only || (op.kind == "update" && resource.primary_key_columns.contains(name)) {
            return Err(EngineError::invalid("Field cannot be written"));
        }
    }
    Ok(())
}

/// Pre-validated flat read plan for driver `execute_direct_raw` fast paths.
///
/// Covers `kind == "read"`, no expansions, empty session/context overrides, single-segment
/// SQL-pushable projections, and either `cardinality == "many"` or complete-PK `cardinality == "one"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlatReadPlan<'a> {
    /// Projected column names (`empty` means all columns / `SELECT *`).
    pub columns: Vec<&'a str>,
    /// True when `cardinality == "one"` with a complete primary-key identity.
    pub is_single: bool,
}

impl<'a> FlatReadPlan<'a> {
    /// Classify whether `operation` is eligible for a driver's flat `RawJson` fast path.
    ///
    /// Returns `None` when the operation should use the standard shaped execution path,
    /// `Some(Err(_))` when a requested projection column is invalid, or `Some(Ok(plan))`.
    pub fn try_new(
        resource: &Resource,
        operation: &'a Operation,
        ctx: &ExecutionContext,
        allow_implicit_id: bool,
    ) -> Option<Result<Self, EngineError>> {
        if operation.kind != "read" || ctx.is_scoped() || !operation.query.expand.is_empty() {
            return None;
        }
        if !operation.query.projection.iter().all(|p| p.len() == 1) {
            return None;
        }
        let is_single = match operation.query.result.cardinality.as_str() {
            "many" => false,
            "one" => {
                if allow_implicit_id {
                    if operation.identity.is_empty() {
                        return None;
                    }
                } else if complete_identity(resource, &operation.identity).is_err() {
                    return None;
                }
                true
            }
            _ => return None,
        };

        let mut columns = Vec::with_capacity(operation.query.projection.len());
        for path in &operation.query.projection {
            let Some(name) = path.first().map(String::as_str) else {
                return Some(Err(EngineError::Invalid("Empty projection path".into())));
            };
            if !(allow_implicit_id && name == "id") && resource.column(name).is_none() {
                return Some(Err(EngineError::Invalid(format!(
                    "Unknown projection field '{name}'"
                ))));
            }
            columns.push(name);
        }

        Some(Ok(Self { columns, is_single }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{Column, QuerySpec, ResultSpec};
    use serde_json::json;

    fn sample_resource() -> Resource {
        Resource {
            name: "room".into(),
            schema: "public".into(),
            columns: vec![
                Column {
                    name: "id".into(),
                    is_pk: true,
                    ..Column::default()
                },
                Column {
                    name: "code".into(),
                    ..Column::default()
                },
            ],
            primary_key_columns: vec!["id".into()],
            ..Resource::default()
        }
    }

    #[test]
    fn flat_read_plan_accepts_many_and_complete_pk_one() {
        let res = sample_resource();
        let ctx = ExecutionContext::default();
        let mut op = Operation {
            kind: "read".into(),
            query: QuerySpec {
                projection: vec![vec!["id".into()], vec!["code".into()]],
                ..QuerySpec::default()
            },
            ..Operation::default()
        };
        let plan = FlatReadPlan::try_new(&res, &op, &ctx, false)
            .unwrap()
            .unwrap();
        assert_eq!(plan.columns, vec!["id", "code"]);
        assert!(!plan.is_single);

        op.query.result = ResultSpec {
            cardinality: "one".into(),
            ..ResultSpec::default()
        };
        assert!(FlatReadPlan::try_new(&res, &op, &ctx, false).is_none());

        op.identity = vec![("id".into(), json!(42))];
        let single = FlatReadPlan::try_new(&res, &op, &ctx, false)
            .unwrap()
            .unwrap();
        assert!(single.is_single);
    }

    #[test]
    fn flat_read_plan_rejects_unknown_projection_column() {
        let res = sample_resource();
        let ctx = ExecutionContext::default();
        let op = Operation {
            kind: "read".into(),
            query: QuerySpec {
                projection: vec![vec!["nope".into()]],
                ..QuerySpec::default()
            },
            ..Operation::default()
        };
        let err = FlatReadPlan::try_new(&res, &op, &ctx, false)
            .unwrap()
            .unwrap_err();
        assert!(matches!(err, EngineError::Invalid(_)));
    }
}
