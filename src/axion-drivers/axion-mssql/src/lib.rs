//! Microsoft SQL Server driver for Axion (`mssql://`, `sqlserver://` or an ADO.NET connection
//! string), on tiberius and bb8.

mod adapter;
mod connection;
mod decode;
mod discover;
mod driver;
mod error;
mod query;
mod transaction;

pub use adapter::MssqlAdapter;
pub use connection::{MssqlConn, MssqlConnectionManager, MssqlPool, parse_config};
pub use driver::{MssqlDriver, MssqlEngineExt};
