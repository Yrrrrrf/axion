//! Typed resource metadata trait and strongly-typed [`Engine`] CRUD helpers.

use crate::{
    contract::{Operation, QuerySpec, RecordRef, ResourceId, ResultSpec},
    engine::{Engine, EngineError, ExecutionContext},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};

/// Contract metadata bridging a typed Rust struct to an Axion database resource.
///
/// Usually implemented via `#[derive(AxionResource)]`.
pub trait AxionResource: Serialize + DeserializeOwned + Sized {
    /// Database schema / namespace (e.g. `"public"`, `"main"`).
    const SCHEMA: &'static str;
    /// Database table or view name.
    const TABLE: &'static str;
    /// Primary-key column names in declaration order.
    const PRIMARY_KEY: &'static [&'static str];
    /// Read-only / generated column names stripped on create/update writes.
    const READONLY_FIELDS: &'static [&'static str];
    /// All mapped column names in declaration order (populated by `#[derive(AxionResource)]`).
    const COLUMNS: &'static [&'static str] = &[];

    /// Start a default [`QuerySpec`] for this resource.
    fn query() -> QuerySpec {
        QuerySpec::new()
    }

    /// Start a [`QuerySpec`] projecting only [`Self::COLUMNS`] (SQL-side projection pushdown).
    fn query_projected() -> QuerySpec {
        let mut spec = QuerySpec::new();
        spec.projection = Self::COLUMNS
            .iter()
            .map(|col| vec![(*col).to_owned()])
            .collect();
        spec
    }

    /// Build the default [`ResourceId`] (`source = "default"`, `kind = "table"`).
    fn resource_id() -> ResourceId {
        Self::resource_id_for("default")
    }

    /// Build a [`ResourceId`] scoped to a specific graph `source`.
    fn resource_id_for(source: impl Into<String>) -> ResourceId {
        ResourceId {
            source: source.into(),
            namespace: Self::SCHEMA.to_owned(),
            name: Self::TABLE.to_owned(),
            kind: "table".to_owned(),
        }
    }

    /// Extract the primary-key [`RecordRef`] for this record (supports composite keys).
    fn record_ref(&self) -> Result<RecordRef, EngineError>;

    /// Serialize to a JSON object, stripping [`Self::READONLY_FIELDS`] for create writes.
    fn to_write_values(&self) -> Result<Map<String, Value>, EngineError> {
        let mut map = match serde_json::to_value(self).map_err(EngineError::backend)? {
            Value::Object(m) => m,
            _ => {
                return Err(EngineError::Invalid(
                    "AxionResource must serialize to a JSON object".into(),
                ));
            }
        };
        for field in Self::READONLY_FIELDS {
            map.remove(*field);
        }
        Ok(map)
    }

    /// Serialize to a JSON object for update writes, stripping both [`Self::READONLY_FIELDS`]
    /// and immutable [`Self::PRIMARY_KEY`] columns.
    fn to_update_values(&self) -> Result<Map<String, Value>, EngineError> {
        let mut map = self.to_write_values()?;
        for pk in Self::PRIMARY_KEY {
            map.remove(*pk);
        }
        Ok(map)
    }

    /// Deserialize a record returned by [`Engine`].
    fn from_record(value: Value) -> Result<Self, EngineError> {
        serde_json::from_value(value).map_err(|e| EngineError::InvalidRecord(e.to_string()))
    }
}

impl Engine {
    /// List typed records matching `query` using the default [`ExecutionContext`].
    pub async fn list_typed<T: AxionResource>(
        &self,
        query: QuerySpec,
    ) -> Result<Vec<T>, EngineError> {
        self.list_typed_with_context(query, &ExecutionContext::default())
            .await
    }

    /// List typed records matching `query` using an explicit [`ExecutionContext`].
    pub async fn list_typed_with_context<T: AxionResource>(
        &self,
        query: QuerySpec,
        ctx: &ExecutionContext,
    ) -> Result<Vec<T>, EngineError> {
        let op = Operation {
            kind: "read".into(),
            resource: T::resource_id_for(self.graph().source.clone()),
            query,
            identity: Vec::new(),
            values: Vec::new(),
            unset: Vec::new(),
        };
        let value = self.execute_with(op, ctx).await?;
        let rows = value
            .as_array()
            .ok_or_else(|| EngineError::InvalidRecord("Expected array of records".into()))?;
        rows.iter().cloned().map(T::from_record).collect()
    }

    /// Fetch a single typed record by its [`RecordRef`].
    pub async fn get_typed<T: AxionResource>(
        &self,
        identity: RecordRef,
    ) -> Result<Option<T>, EngineError> {
        self.get_typed_with_context(identity, &ExecutionContext::default())
            .await
    }

    /// Resolve a typed [`RecordRef`] against the discovered `IdentitySpec` (preserving UUID/typed PKs).
    fn resolve_typed_identity(
        &self,
        resource: &ResourceId,
        reference: &RecordRef,
    ) -> Result<Vec<(String, Value)>, EngineError> {
        let mut scoped = reference.clone();
        scoped.resource = resource.clone();
        if let Ok(resolved) = self.resolve_ref(&scoped) {
            return Ok(resolved);
        }
        let decoded = scoped
            .decoded_identity()
            .map_err(|e| EngineError::Invalid(e.to_string()))?;
        let typed_ref = self.reference(resource.clone(), decoded)?;
        self.resolve_ref(&typed_ref)
    }

    /// Fetch a single typed record by its [`RecordRef`] with an explicit [`ExecutionContext`].
    pub async fn get_typed_with_context<T: AxionResource>(
        &self,
        identity: RecordRef,
        ctx: &ExecutionContext,
    ) -> Result<Option<T>, EngineError> {
        let resource = T::resource_id_for(self.graph().source.clone());
        let resolved = self.resolve_typed_identity(&resource, &identity)?;
        let op = Operation {
            kind: "read".into(),
            resource,
            query: QuerySpec {
                limit: 2,
                result: ResultSpec {
                    cardinality: "one".into(),
                    field: Vec::new(),
                },
                ..QuerySpec::default()
            },
            identity: resolved,
            values: Vec::new(),
            unset: Vec::new(),
        };
        let value = self.execute_with(op, ctx).await?;
        if value.is_null() {
            Ok(None)
        } else {
            T::from_record(value).map(Some)
        }
    }

    /// Insert a typed record (stripping [`AxionResource::READONLY_FIELDS`]) and return the stored record.
    pub async fn create_typed<T: AxionResource>(&self, item: &T) -> Result<T, EngineError> {
        self.create_typed_with_context(item, &ExecutionContext::default())
            .await
    }

    /// Insert a typed record with an explicit [`ExecutionContext`].
    pub async fn create_typed_with_context<T: AxionResource>(
        &self,
        item: &T,
        ctx: &ExecutionContext,
    ) -> Result<T, EngineError> {
        let values: Vec<(String, Value)> = item.to_write_values()?.into_iter().collect();
        let op = Operation {
            kind: "create".into(),
            resource: T::resource_id_for(self.graph().source.clone()),
            query: QuerySpec::default(),
            identity: Vec::new(),
            values,
            unset: Vec::new(),
        };
        let created = self.execute_with(op, ctx).await?;
        T::from_record(created)
    }

    /// Update a typed record by its [`AxionResource::record_ref`] (stripping read-only and PK fields)
    /// and return the updated record (or `None` if no matching row existed).
    pub async fn update_typed<T: AxionResource>(&self, item: &T) -> Result<Option<T>, EngineError> {
        self.update_typed_with_context(item, &ExecutionContext::default())
            .await
    }

    /// Update a typed record with an explicit [`ExecutionContext`].
    pub async fn update_typed_with_context<T: AxionResource>(
        &self,
        item: &T,
        ctx: &ExecutionContext,
    ) -> Result<Option<T>, EngineError> {
        let reference = item.record_ref()?;
        let resource = T::resource_id_for(self.graph().source.clone());
        let resolved = self.resolve_typed_identity(&resource, &reference)?;
        let values: Vec<(String, Value)> = item.to_update_values()?.into_iter().collect();
        let op = Operation {
            kind: "update".into(),
            resource,
            query: QuerySpec::default(),
            identity: resolved,
            values,
            unset: Vec::new(),
        };
        let updated = self.execute_with(op, ctx).await?;
        if updated.is_null() {
            Ok(None)
        } else {
            T::from_record(updated).map(Some)
        }
    }

    /// Delete a typed record using its [`AxionResource::record_ref`].
    pub async fn delete_typed<T: AxionResource>(&self, item: &T) -> Result<(), EngineError> {
        self.delete_typed_with_context(item, &ExecutionContext::default())
            .await
    }

    /// Delete a typed record with an explicit [`ExecutionContext`].
    pub async fn delete_typed_with_context<T: AxionResource>(
        &self,
        item: &T,
        ctx: &ExecutionContext,
    ) -> Result<(), EngineError> {
        let reference = item.record_ref()?;
        let resource = T::resource_id_for(self.graph().source.clone());
        let resolved = self.resolve_typed_identity(&resource, &reference)?;
        let op = Operation {
            kind: "delete".into(),
            resource,
            query: QuerySpec::default(),
            identity: resolved,
            values: Vec::new(),
            unset: Vec::new(),
        };
        self.execute_with(op, ctx).await?;
        Ok(())
    }

    /// Invoke a discovered SQL routine by `(schema, name)` with typed JSON arguments
    /// and deserialize the return value.
    pub async fn invoke_named_typed<R: DeserializeOwned>(
        &self,
        schema: &str,
        name: &str,
        arguments: Value,
        ctx: &ExecutionContext,
    ) -> Result<R, EngineError> {
        let routine = self
            .graph()
            .routines
            .iter()
            .find(|r| r.schema == schema && r.name == name)
            .ok_or(EngineError::Missing)?
            .clone();
        let value = self.invoke_with(&routine, arguments, ctx).await?;
        serde_json::from_value(value).map_err(|e| EngineError::InvalidRecord(e.to_string()))
    }
}
