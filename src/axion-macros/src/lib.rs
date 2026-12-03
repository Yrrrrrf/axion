//! Procedural macros for Axion:
//! - [`axion_authorizer`] — ergonomic async request authorization hooks
//! - [`axion_context`] — ergonomic async HTTP → `ExecutionContext` extractors
//! - [`axion_routine`] — typed async wrappers for SQL routines (`/fn/*`)
//! - [`AxionResource`] — typed Rust struct ↔ `axion_db::contract` resource bridge

mod authorizer;
mod context;
mod resource;
mod routine;
mod util;

use proc_macro::TokenStream;

/// Transform an `async fn` into a constructor returning an Axion `Authorizer`.
///
/// The last parameter must be `&Parts` (or a pattern binding `&Parts`). Any leading
/// parameters are captured as per-hook state (cloned per request into the async future).
///
/// Optional attribute argument: `#[axion_authorizer(crate = "my_axion")]`.
#[proc_macro_attribute]
pub fn axion_authorizer(args: TokenStream, item: TokenStream) -> TokenStream {
    authorizer::expand(args.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Transform an `async fn` into a constructor returning an Axion `ContextExtractor`.
///
/// The last parameter must be `&Parts`, and the return type must be
/// `Result<ExecutionContext, Response>`. Any leading parameters are captured as state.
///
/// Optional attribute argument: `#[axion_context(crate = "my_axion")]`.
#[proc_macro_attribute]
pub fn axion_context(args: TokenStream, item: TokenStream) -> TokenStream {
    context::expand(args.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Derive `AxionResource` for a struct with named fields.
///
/// Struct attributes (`#[axion(...)]`):
/// - `table = "..."` *(required)* — database table/view name
/// - `schema = "..."` *(optional, defaults to `"public"`)* — database schema/namespace
/// - `crate = "..."` *(optional, defaults to `::axion`)* — path to the `axion` crate
///
/// Field attributes (`#[axion(...)]`):
/// - `pk` — primary-key column (at least one required; supports composite keys)
/// - `readonly` — stripped on create/update writes
/// - `rename = "..."` — database column name override (pair with matching `#[serde(rename = "...")]`
///   so JSON serialization matches `PRIMARY_KEY` and `READONLY_FIELDS`)
#[proc_macro_derive(AxionResource, attributes(axion))]
pub fn derive_axion_resource(input: TokenStream) -> TokenStream {
    resource::expand(input.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Generate typed async wrappers for invoking a discovered SQL routine via `Engine`.
///
/// Attribute arguments (`#[axion_routine(...)]`):
/// - `schema = "..."` *(optional, defaults to `"public"`)*
/// - `name = "..."` *(optional, defaults to the Rust function name)*
/// - `crate = "..."` *(optional, defaults to `::axion`)*
#[proc_macro_attribute]
pub fn axion_routine(args: TokenStream, item: TokenStream) -> TokenStream {
    routine::expand(args.into(), item.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}
