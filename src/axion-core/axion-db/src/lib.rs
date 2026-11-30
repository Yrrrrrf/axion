//! Driver-agnostic schema discovery contract, validation, plugin traits, and execution engine for Axion.

pub mod contract;
#[cfg(feature = "display")]
mod display;
pub mod driver;
pub mod engine;
pub mod resource;
#[doc(hidden)]
pub mod validation;

#[cfg(feature = "display")]
pub use display::rust_type_name;

/// Common database types and traits for Axion consumers and driver authors.
pub mod prelude {
    pub use crate::contract::{
        Capabilities, Column, EnumInfo, Filter, LogicalType, Operation, QuerySpec, ReadLimits,
        RecordRef, Relationship, Resource, ResourceId, ResultSpec, Routine, SchemaGraph, Sort,
        Traverse, Trigger,
    };
    pub use crate::driver::Driver;
    pub use crate::engine::{
        BackendAdapter, BackendResult, BackendTransaction, Engine, EngineError, ExecutionContext,
    };
    pub use crate::resource::AxionResource;
}
