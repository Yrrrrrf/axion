# Database Drivers & Parity Matrix

Axion is driver-agnostic: every database driver implements `axion_db::driver::{Driver, BackendAdapter}` and compiles its live catalog into the same **SchemaGraph (contract 1.1)**. Both HTTP (`axion-server`) and gRPC (`axion-grpc`) run identically over any driver.

---

## 1. Driver Matrix

| Driver | Crate | Cargo Feature | Default | Backend SDK | Connection URL Example |
| --- | --- | --- | :---: | --- | --- |
| **PostgreSQL** | `axion-postgres` | `postgres` | Yes | `sqlx` (`postgres`) | `postgresql://user:pass@localhost:5432/app` |
| **SQLite** | `axion-sqlite` | `sqlite` | Yes | `sqlx` (`sqlite`) | `sqlite:./app.db` or `sqlite::memory:` |
| **SQL Server** | `axion-mssql` | `mssql` | No | `tiberius` 0.13 + `bb8` + `rustls` | `mssql://sa:pass@127.0.0.1:1433/app?trust_server_certificate=true` (or ADO.NET string) |
| **Turso** | `axion-turso` | `turso` | No | `turso` 0.8.4 | `file:./app.db` or `:memory:` |
| **SurrealDB** | `axion-surrealql` | `surrealql` / `surrealql-mem` | No | `surrealdb` 4.0.1 | `ws://127.0.0.1:8000`, `http://127.0.0.1:8000`, or `mem://` |

---

## 2. Feature & Capability Parity

| Capability | PostgreSQL | SQL Server | SQLite | Turso | SurrealDB |
| --- | :---: | :---: | :---: | :---: | :---: |
| Tables & Views CRUD | Yes | Yes | Yes | Yes | Yes |
| Composite Primary Keys | Yes | Yes | Yes | Yes | Native `record<T>` |
| Keyset Cursor Pagination | Yes | Yes | Yes | Yes | No |
| Filters (`eq`, `ne`, `gt`, `gte`, `lt`, `lte`, `in`, `notin`, `like`, `ilike`, `isnull`, `contains`) | Yes | Yes | Yes | Yes | Yes |
| `$query` + Projection + Multi-hop `expand` | Yes | Yes | Yes | Yes | Yes |
| Conditional reads (`ETag` / `If-None-Match`) | Yes | Yes | Yes | Yes | Yes |
| Conditional writes (`If-Match`) | Yes | Yes | Yes | Yes | No (`501`) |
| Explicit `unset` fields | No | No | No | No | Yes (`UNSET`) |
| Functions & Procedures (`/fn/*`, `/proc/*`, gRPC `Invoke`) | Yes | No | N/A | N/A | Yes (`fn::*`, `PERMISSIONS NONE` filtered) |
| Row-Level Security / Session Context (`ExecutionContext`) | `set_config(...)` | `sp_set_session_context` | N/A | N/A | `$auth` Bearer token |
| Connection Pool Settings (`PoolConfig`) | Yes | Yes | Yes | N/A | N/A |
| Vector / Embedding Columns | `pgvector` | — | — | `F32_BLOB(N)` | Array/Object |

---

## 3. Driver-Specific Notes

### PostgreSQL (`axion-postgres`)
- Introspects `pg_catalog` / `information_schema` for tables, views, enums, foreign keys, check constraints, triggers, functions, and procedures.
- Extension-owned routines (e.g. `pgcrypto`, `pg_trgm`) are excluded by default unless `include_extension_routines` is enabled.
- Supports `ExecutionContext` session variables via `set_config(..., is_local => true)` inside transactions for RLS.
- PostgreSQL connection interruptions and database shutdowns return HTTP `503` or gRPC `UNAVAILABLE`. A disconnected write can have an unknown commit outcome. Use a stable request key when retrying it.

### SQL Server (`axion-mssql`)
- Introspects `sys.*` catalogs (`sys.tables`, `sys.views`, `sys.columns`, `sys.foreign_keys`, etc.).
- Uses `OUTPUT INSERTED.*` for atomic create/update row returns and `sp_set_session_context` for RLS session variables.
- Accepts both `mssql://...` URLs and standard ADO.NET connection strings.

### SQLite (`axion-sqlite`)
- Introspects `sqlite_master` + `PRAGMA` metadata and parses DDL constraints (`CHECK`, `UNIQUE`, `GENERATED`, `DEFAULT`).
- Automatically preserves `:memory:` single-connection pool semantics so in-memory databases never lose state across pooled connections.

### Turso (`axion-turso`)
- Supports Turso Database v0.8.4 (`STRICT` tables, `F32_BLOB(N)` vector columns, and MVCC `BusySnapshot` mapped cleanly to transient/retryable errors).

### SurrealDB (`axion-surrealql`)
- Requires `namespace` and `database` (configured via `[database] namespace` / `database` in `axion.toml`, `--namespace` / `--database` on `axion full`, or `AXION_SURREAL_NAMESPACE` / `AXION_SURREAL_DATABASE` / `SURREAL_NS` / `SURREAL_DB`).
- Introspects `INFO FOR DB` and `INFO FOR TABLE`, including `record<T>` typed references, `TYPE RELATION` graph edges, and `fn::*` routines.
- Routines marked `PERMISSIONS NONE` are excluded by default unless `include_restricted_routines` is enabled.
- Supports forwarding `Authorization: Bearer <token>` to SurrealDB `$auth` on both HTTP and gRPC (`GrpcOptions::forward_bearer_token()`).

### Exact decimals over HTTP

Drivers can expose equivalent values using different JSON types when the database column types differ. Axion serializes exact decimals as strings to preserve precision. In A-Hub, SQLite and Turso expose course credits as JSON numbers, while PostgreSQL, SQL Server, and SurrealDB expose them as strings. String scale can follow the database column definition.
