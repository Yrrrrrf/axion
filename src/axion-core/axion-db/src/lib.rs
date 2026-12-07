//! Driver-agnostic schema discovery contract, validation, plugin traits, and execution engine for Axion.

pub mod contract;
pub mod cursor;
#[cfg(feature = "display")]
mod display;
pub mod driver;
pub mod engine;
pub mod exposure;
mod language;
pub mod naming;
pub mod proto;
pub mod resource;
pub mod sql;
#[doc(hidden)]
pub mod validation;

#[cfg(feature = "display")]
pub use display::{Paint, color_enabled, heading, routine_result, styles};
pub use language::{Language, csharp_type, csharp_type_of, rust_type_name, typescript_scalar};

/// Common database types and traits for Axion consumers and driver authors.
pub mod prelude {
    pub use crate::contract::{
        Capabilities, Column, EnumInfo, ErrorCode, ErrorEnvelope, Filter, LogicalType, Operation,
        QuerySpec, ReadLimits, RecordRef, Relationship, Resource, ResourceId, ResultSpec, Routine,
        SchemaGraph, Sort, Traverse, Trigger,
    };
    pub use crate::driver::Driver;
    pub use crate::engine::{
        BackendAdapter, BackendResult, BackendTransaction, Engine, EngineError, ExecutionContext,
    };
    pub use crate::resource::AxionResource;
}
