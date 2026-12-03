//! SurrealQL for resource operations, and the dispatch between them.

pub(crate) mod builder;
pub(crate) mod filter;
pub(crate) mod read;
pub(crate) mod traverse;
pub(crate) mod write;

use crate::query::{
    builder::QueryRunner,
    read::execute_read,
    write::{execute_create, execute_delete, execute_update},
};
use axion_db::{
    contract::{Operation, Resource},
    engine::{BackendResult, EngineError},
};

/// Execute a CRUD [`Operation`] against either a direct client or a transaction.
pub(crate) async fn execute_operation(
    runner: &QueryRunner<'_>,
    resource: &Resource,
    operation: &Operation,
) -> Result<BackendResult, EngineError> {
    match operation.kind.as_str() {
        "read" => execute_read(runner, resource, operation).await,
        "create" => execute_create(runner, resource, operation).await,
        "update" => execute_update(runner, resource, operation).await,
        "delete" => execute_delete(runner, resource, operation).await,
        _ => Err(EngineError::Unsupported("Operation unsupported".into())),
    }
}
