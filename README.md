<h1 align="center">
<img src="resources/img/arrow.svg" alt="Axion Icon" width="128" height="128" description="An icon representing Axion: transforming a single data source (database) into a spectrum of API endpoints.">
<div align="center">AXION</div>
</h1>

<div align="center">

[![GitHub: Axion](https://img.shields.io/badge/GitHub-axion-181717?logo=github)](https://github.com/Yrrrrrf/axion)
[![crates.io](https://img.shields.io/crates/v/axion.svg)](https://crates.io/crates/axion)
[![docs.rs](https://docs.rs/axion/badge.svg)](https://docs.rs/axion)
[![Crates.io Downloads](https://img.shields.io/crates/d/axion)](https://crates.io/crates/axion)

</div>

High-performance Rust library for automatic API generation from database schemas. It empowers you to create a blazingly fast REST API that mirrors your database structure, effortlessly handling tables, views, functions, and procedures with Rust's renowned memory safety and zero-cost abstractions. Focused on speed and resource efficiency, it's the ideal solution for microservices and high-traffic APIs.

The name axion not only hints at its foundation on [Axum](https://axum.rs/) but also resonates with the Spanish word "*acción*" (action), reflecting its core promise: to take decisive action in transforming your **database schema into a fully functional API** with minimal effort.


> Note: This library is part of a broader ecosystem aimed at simplifying database-to-client workflows, which also includes Python ([prism-py](https://github.com/Yrrrrrf/prism-py)) and TypeScript ([prism-ts](https://github.com/Yrrrrrf/prism-ts)) variants. **Axion represents the high-performance Rust engine** within this ecosystem.

> Note: This is an early version of the library. While functional, it may not be fully stable. Please report any issues you encounter.

# Key Features

🚀 High Performance: Built on [Tokio](https://tokio.rs/) and [Hyper](https://hyper.rs/) for maximum throughput.  
🔒 Memory Safety: Rust's ownership model guarantees thread safety.  
⚡ Async Everything: Fully asynchronous I/O operations without blocking.  
🔄 Automatic Route Generation: Create CRUD endpoints for database objects.  
🌐 Database Independence: PostgreSQL, SQL Server, SQLite, Turso and SurrealDB.  
🧩 Schema-Based Organization: Routes organized by database schemas for clean API structure.  
📊 Enhanced Filtering: Sorting, pagination, and complex query support.  
🔍 Metadata API: Explore your database structure programmatically.  
🏥 Health Monitoring: Built-in health check endpoints.  
📦 Zero Boilerplate: **Generate complete APIs with minimal code – true "acción"!**  
📉 Low Resource Usage: Minimal memory footprint and CPU utilization.  
🧾 Typed Clients: TypeScript and C# declarations generated from the live schema.  
🟣 .NET Packages: Serve a database from C# with `Axion.MSSql`, Native AOT included.  

# Installation
Add to your Cargo.toml
```sh
cargo add axion
```

# Quick Start

### Run an example right away

```sh
# Zero-setup embedded databases
cargo run --example sqlite
cargo run --example turso --features turso
cargo run --example surrealql --features surrealql-mem

# PostgreSQL (minimal)
DATABASE_URL=postgresql://user:pass@localhost:5432/app cargo run --example postgres

# SQL Server
MSSQL_URL="mssql://sa:…@127.0.0.1:1433/app?trust_server_certificate=true" cargo run --example mssql --features mssql

# PostgreSQL (full CLI with .env file, --scalar-only, --schemas, --listen, --summary-only, --full)
cargo run --example full /path/to/.env
```

### Embed in your Rust app

```rust
use axion::api::{GeneratedApi, GeneratedOptions};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let options = GeneratedOptions::new()
        .title("My API")
        .scalar_only()
        .cors_origins(["https://app.example.com"]);

    GeneratedApi::connect_postgres_with_options("postgresql://localhost/app", vec![], options)
        .await?
        .serve("127.0.0.1:3000")
        .await?;
    Ok(())
}
```

### Feature Flags

| Feature | Default | Description |
| --- | :---: | --- |
| `postgres` | Yes | PostgreSQL driver (`axion_db::driver::postgresql`) |
| `sqlite` | Yes | SQLite driver (`axion_db::driver::sqlite`) |
| `display` | Yes | Terminal SQL → Rust schema/type tables (`owo-colors`, `comfy-table`) |
| `turso` | No | Turso Database v0.8.4 driver (`STRICT` tables, `F32_BLOB` vectors, MVCC) |
| `surrealql` | No | SurrealDB 4.0.1 remote client (`ws://`, `http://`, graph `TYPE RELATION` edges, `UNSET`) |
| `surrealql-mem` | No | Adds embedded in-memory SurrealDB (`kv-mem`) on top of `surrealql` |
| `mssql` | No | Microsoft SQL Server driver (`tiberius`, `bb8` pool, ADO.NET connection strings) |
| `macros` | Yes | `#[derive(AxionResource)]`, `#[axion_routine]` and the authorizer/context macros |
| `grpc` | No | Standalone gRPC server (`axion-grpc`: `EngineService`, typed Protobuf3 services, `grpc.health.v1`, `grpc.reflection.v1`) |
| `compression` | No | Compressed responses |
| `metrics` | No | Prometheus metrics at `/metrics` |
| `settings` | No | `ServerSettings`: every option from TOML or JSON, as the CLI and .NET packages use |

With `--no-default-features`, `axion-db` compiles with **zero `sqlx` dependencies** — only the portable schema contract (1.1) and `BackendAdapter` trait for custom drivers.

- `/scalar`, `/docs` (Swagger UI), `/redoc`, and `/openapi.json` are modular via `DocsConfig`.
- `/dt/graph` and `/dt/schemas` publish pre-serialized zero-copy `Bytes` snapshots (contract 1.1).
- `GeneratedApi::engine()` exposes `exec_raw`, `pg_pool()`, `sqlite_pool()`, `turso_db()`, `surreal_client()`, and native transactions.

### What gets served

For every table and view, under `/{schema}/{name}`:

- `GET` the collection (filters, sorting, limit/offset or keyset pages with `cursor`), `POST` to create.
- `GET`, `PUT`, `PATCH` and `DELETE` one record by key, with `ETag` and `If-Match`.
- `POST …/$query` (filters, projection, bounded expansion of relationships), `POST …/$lookup` and
  `PATCH`/`DELETE …/$record` for records with composite or non-URL keys. The `/$prism/…` paths of
  0.0.5 still answer, with a `Deprecation: true` header.

Functions and procedures are served under `/{schema}/fn/{name}` and `/{schema}/proc/{name}`
(PostgreSQL; an overloaded name gets one route per signature). Functions that belong to a database
extension, such as pgcrypto's, are left out unless `include_extension_routines` is set.

### The startup report

`print_details()` prints what was discovered and what is served: enums, tables and views with their
SQL and Rust types, routines, triggers, the route tree and the counts per schema. With more than ten
tables it shows one line per table; `full_report` lists every column and route. Colors turn off when
the output is not a terminal, or with `NO_COLOR`.

### Typed clients & Protobuf schemas

```sh
axion generate --graph axion.schema.json --target typescript --out src/axion.d.ts
axion generate --graph axion.schema.json --target client     --out src/axion-client.ts
axion generate --graph axion.schema.json --target csharp     --out Data/Axion.g.cs
axion generate --graph axion.schema.json --target proto      --out proto/schema.proto --proto-lock proto/axion-proto.lock.json
```

Every language names its types the same way, and the startup report prints those names: `dbo.items`
is `DboItems`, with `DboItemsCreate`, `DboItemsUpdate` and `DboItemsResource`.

### gRPC (`axion-grpc`)

Enable `--features grpc` to run gRPC alongside HTTP over the same `Engine` and database pool — exposing Layer 1 (`axion.v1.EngineService`), Layer 2 (schema-compiled binary Protobuf3 services with `ProtoLock` tag stability), `grpc.health.v1`, and `grpc.reflection.v1`:

```sh
axion serve --config axion.toml --grpc-bind 127.0.0.1:50051 --proto-lock proto/axion-proto.lock.json
```

See [docs/grpc.md](docs/grpc.md) for the full gRPC architecture, wire mapping, and Rust/CLI usage.

### From C# and .NET

`Axion.MSSql` runs the Axion server next to your app, with a typed client and ASP.NET Core
hosting. `Axion.All` includes all five database drivers. See [bindings/dotnet/README.md](bindings/dotnet/README.md), and
[docs/packaging.md](docs/packaging.md) for how the packages are built.

### From Node.js, Python, and Go

The local npm package, Python wheel, and Go module archive include Axion for Linux x64
with all five database drivers. The [TypeScript binding](bindings/typescript/README.md)
works with the generated client. The [Python binding](bindings/python/README.md) runs with `uv`
and provides a JSON HTTP client. The [Go binding](bindings/go/README.md) uses the Go standard library.

### From Kotlin and Java

`just pkg-bindings kotlin` builds `io.github.yrrrrrf:axion-kotlin` into `bindings/dist/maven`.
The JVM binding uses JDK 17 or later and packages the same all-driver Linux x64 executable.
Run `just pkg-bindings` to build the npm, Python, Go, and JVM packages together.
[Kotlin and Java examples](bindings/kotlin/README.md)

### Documentation

| Document | Contents |
| --- | --- |
| [ARCHITECTURE.md](ARCHITECTURE.md) | 12-crate topology, dependency DAG, SchemaGraph 1.1, and runtime internals |
| [docs/grpc.md](docs/grpc.md) | `axion-grpc` Layer 1/2 runtime, `ProtoLock`, reflection, health, and CLI/binding usage |
| [docs/cli.md](docs/cli.md) | `axion` CLI subcommands (`serve`, `full`, `generate`, `schema`, `db`), config, and launcher protocol |
| [docs/drivers.md](docs/drivers.md) | Driver parity matrix and backend notes (PostgreSQL, SQL Server, SQLite, Turso, SurrealDB) |
| [docs/packaging.md](docs/packaging.md) | Native binary and polyglot package build & release pipeline |
| [benchmarks/BENCHMARK.md](benchmarks/BENCHMARK.md) | 5-database HTTP parity and throughput benchmark runbook |
| [tests/bindings/README.md](tests/bindings/README.md) | `just verify-ahub` for the installed bindings across five engines, plus foreground launcher parity |
| [resources/attributions.md](resources/attributions.md) | Project asset attributions |

Run the test suite with:

```sh
cargo test --workspace
# Or include Turso + embedded SurrealDB end-to-end tests:
cargo test --workspace --all-features
```

# Plans for the Future
- Full feature parity with prism-py and prism-ts.
- Stored procedures and functions for SQL Server, typed in the C# client.
- Comprehensive support for all database types (PostgreSQL, MySQL, SQLite, etc.).
- Support for all query types (CRUD, JOIN, etc.).
- Robust authentication mechanisms (JWT, OAuth, etc.).
- Flexible authorization models (RBAC, ABAC, etc.).
- Advanced error handling strategies (HTTP, custom, etc.).
- Versatile logging options (file, console, etc.).
- Customizable API routes and endpoints.
- Advanced filtering and sorting capabilities.
- Custom pagination solutions.
- Support for various response formats (e.g., JSON, XML, etc.).
- Custom request validation and sanitization.

<!--
## Generated Routes (Example - To be defined for Axion)

Axion will automatically create the following types of routes:

### Table Routes
- `POST /{schema}/{table}` - Create a record
- `GET /{schema}/{table}` - Read records with filtering
- `PUT /{schema}/{table}` - Update records
- `DELETE /{schema}/{table}` - Delete records

### View Routes
- `GET /{schema}/{view}` - Read from view with optional filtering

### Function/Procedure Routes
- `POST /{schema}/fn/{function}` - Execute database function
- `POST /{schema}/proc/{procedure}` - Execute stored procedure

### Metadata Routes
- `GET /dt/schemas` - List all database schemas and structure
- `GET /dt/{schema}/tables` - List all tables in a schema
- `GET /dt/{schema}/views` - List all views in a schema
- `GET /dt/{schema}/functions` - List all functions in a schema
- `GET /dt/{schema}/procedures` - List all procedures in a schema

### Health Routes
- `GET /health` - Get API health status
- `GET /health/ping` - Basic connectivity check
- `GET /health/cache` - Check metadata cache status
- `POST /health/clear-cache` - Clear and reload metadata cache

## Usage Examples

See the `examples` directory for complete sample applications (once available):
-->

# Performance

axion is engineered for exceptional performance and minimal resource usage:

- Aims for significantly faster response times compared to equivalent dynamic language implementations.
- Minimal memory footprint with efficient connection pooling.
- High concurrency, capable of handling thousands of simultaneous connections.
- Low CPU usage, even under heavy load.

# License

This project is licensed under the MIT License. See the [LICENSE](LICENSE) file for details.
