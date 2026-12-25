//! The DuckDB driver. DuckDB is a file-based analytical engine: one `.duckdb` file is one
//! database, and a `.parquet` file can be opened directly as a read-only view backed by
//! `read_parquet(...)`.

mod connection;
mod driver;
mod helpers;

pub use connection::DuckDbConnection;
pub use driver::DuckDbDriver;
