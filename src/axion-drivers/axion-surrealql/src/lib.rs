//! SurrealDB driver for Axion (`ws://`, `http://`, and `mem://` with the `mem` feature).

mod adapter;
mod discover;
mod driver;
mod error;
mod query;
#[cfg(all(test, feature = "mem"))]
mod tests;
mod transaction;
mod value;

pub use adapter::SurrealAdapter;
pub use driver::{SurrealDriver, SurrealEngineExt};
