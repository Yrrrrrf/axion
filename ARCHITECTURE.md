# Axion (v0.0.5-dev) — Dense Technical Architecture & System Reference

> **One-liner:** High-performance, driver-agnostic Rust engine that introspects live database schemas into a portable Prism 1.1 `SchemaGraph` and compiles an Axum REST + Graph + OpenAPI 3.1 API at runtime with zero ORM boilerplate, zero-copy metadata snapshots, and pluggable database driver crates.

## 0. Ecosystem Identity & Security Boundary

- **Ecosystem role:** Axion is the high-performance Rust engine of a cross-language schema-first ecosystem (`prism-py`, `prism-ts`, `aether` client, `axion` Rust engine) unified around the **Prism 1.1 `SchemaGraph` contract** — treating the live database schema as the single source of truth across relational, embedded, and graph/document stores.
- **Explicit non-goals & security invariants:**
  - No ORM entity classes and no build-time codegen step.
  - **No raw-SQL/SurrealQL-over-HTTP endpoint** (`exec_raw` / `exec_raw_sql` are Rust-only escape hatches).
  - Never leak internal driver/SQL error strings to HTTP clients (`EngineError::Backend` → opaque `500`).
  - Never guess unknown semantics (`LogicalType::unknown`, explicit `Capabilities` negotiation, validated writes before `COMMIT`).
  - All query values are bound as parameters; all dynamic identifiers come from validated schema metadata and are dialect-escaped.

---

## 1. Workspace Topology & Dependency DAG (7 Crates, Rust 2024 Edition)

```text
axion/
├── Cargo.toml                            # Workspace root (v0.0.5, resolver = "2")
└── src/
    ├── axion/                            # Thin public facade (re-exports, prelude, GeneratedApiConnectExt, examples/, tests/)
    ├── axion-core/
    │   ├── axion-db/                     # Pure core: Prism 1.1 contract, validation, Engine, Driver/BackendAdapter traits (ZERO sqlx/tokio/axum)
    │   └── axion-server/                 # Driver-agnostic HTTP runtime: Axum, matchit radix router, Bytes cache, modular docs/*
    └── axion-drivers/
        ├── axion-postgres/               # PostgreSQL driver (sqlx/postgres, catalog introspection, array/interval/routine codecs)
        ├── axion-sqlite/                 # SQLite driver (sqlx/sqlite, PRAGMA introspection, DDL constraint parsing)
        ├── axion-turso/                  # Turso v0.7.2 driver (STRICT tables, F32_BLOB(N) vectors, MVCC BusySnapshot -> Transient)
        └── axion-surrealql/              # SurrealDB 4.0.1 driver (INFO FOR DB/TABLE, record<T> IDs, TYPE RELATION edges, UNSET, $auth)
```

```mermaid
flowchart TD
    axion["axion (facade)"]
    server["axion-server (Axum + matchit + docs/*)"]
    pg["axion-postgres"]
    sq["axion-sqlite"]
    tu["axion-turso"]
    su["axion-surrealql"]
    db["axion-db (pure contract + Engine + traits)"]

    axion --> server & pg & sq & tu & su
    server --> db
    pg & sq & tu & su --> db
```

**Invariants:**
- `axion-db` has **zero** driver, HTTP, or runtime-executor (`tokio`) dependencies.
- `axion-server` has **zero** driver dependencies — connects to any backend through `axion_db::driver::Driver` / `Engine`.
- Driver crates depend **only** on `axion-db` + their own SDK; editing one driver never recompiles any other driver or `axion-server`.

---

## 2. Core Data Contract (`axion-db`, Prism Contract v1.1)

| Primitive | Module | Responsibility |
| --- | --- | --- |
| `SchemaGraph` | `contract.rs` | Canonical wire-serializable snapshot: `source`, `namespaces`, `resources`, `relationships`, `routines`, `enums`, `triggers`, `capabilities`, `diagnostics`, SHA-256 `revision()`. |
| `Resource` / `ResourceId` | `contract.rs` | Scoped `(source, namespace, name, kind)` table/view descriptor with `columns`, `identity_spec`, `constraints`, `supported_operations`, `is_view`. |
| `LogicalType` | `contract.rs` | Recursive portable type AST: `integer`, `number`, `decimal`, `boolean`, `string`, `uuid`, `date`, `time`, `datetime`, `duration`, `binary`, `enum`, `array`, `set`, `tuple`, `object`, `union`, `record`, `json`, `null`, `unknown`. |
| `IdentitySpec` / `RecordRef` | `contract.rs` | Separates resource identity from typed record keys (`strategy`: `"columns"` \| `"native"` \| `"none"`). Supports scalar, composite, and native (`record<T>`) keys losslessly. |
| `FieldBehavior` | `contract.rs` | Explicit per-column lifecycle: `create_allowed`, `update_allowed`, `required_on_create`, `immutable`, `default_on`, `read_only` (`GENERATED ALWAYS` / `READONLY`). |
| `Relationship` / `Traverse` | `contract.rs` | Directed/undirected `foreign_key` links and property-bearing `edge` resources (`backing_resource`, `source_fields`, `target_fields`, `with_edge`). |
| `QuerySpec` / `Operation` | `contract.rs` | Portable CRUD + structured query AST: `filters` (`eq`, `ne`, `neq`, `gt`, `gte`, `lt`, `lte`, `like`, `ilike`, `in`, `notin`, `isnull`), `sort`, `limit`, `offset`, `projection`, bounded `expand`, `result` (`many` \| `one` \| `scalar`), `unset`. |
| `validation` | `validation.rs` | Strict/coercing input & output normalization (`normalize_record`, `normalize_filters`, `normalize_routine_args`, `validate_unset`, `decode_binary`, `duration_to_micros`). |
| `display` *(feat `display`)* | `display.rs` | `SchemaGraph::display_summary()` (`comfy-table`), `display_enums()`, `display_resources()` (SQL → Rust type mapping + PK/FK/NOT NULL/enum flags), `display_routines()`. |

---

## 3. Plugin & Execution Layer (`axion-db/src/{driver,engine}.rs`)

### Plugin Traits
- **`Driver`** (`driver/mod.rs`): `name() -> &'static str`, `schemes() -> &'static [&'static str]`, `async connect(url) -> Result<Arc<dyn BackendAdapter>, EngineError>`.
- **`BackendAdapter`**: `discover(namespaces, source)`, `begin()`, `begin_with(ctx)`, `execute_direct(resource, op, ctx)` (optional single-round-trip fast path), `exec_raw(query, params)`, `ping()`, `fork()`, `as_any() -> Option<&dyn Any>`.
- **`BackendTransaction`**: `execute(resource, op) -> BackendResult`, `traverse(source, target, backing, rel, op)`, `invoke(routine, args)`, `commit()`, `rollback()`.
- **`ExecutionContext`**: Per-request `token` (e.g. SurrealDB `$auth`), `claims`, `namespace`, `database`, `session: BTreeMap<String, Value>` (e.g. Postgres `SET LOCAL` / SurrealQL `LET`).

### `Engine` Execution Model
- Holds `Arc<dyn BackendAdapter>`, `Arc<SchemaGraph>`, **`Arc<HashMap<ResourceId, usize>>`** (`O(1)` resource lookup), `ReadLimits` (`max_depth: 3`, `max_nodes: 1000`, `max_queries: 100`).
- **Fast-path direct reads:** Simple `read` operations (`expand.is_empty()`) call `adapter.execute_direct(...)` directly on an acquired connection — **skipping `BEGIN`/`COMMIT`** (1 DB round-trip instead of 3) and normalizing via zero-clone `shape_flat_rows`.
- **Transactional writes & expansions:** Mutations and multi-hop `expand` traversals open a `BackendTransaction`, validate output records *before* `commit()`, and roll back on any failure.
- **Error taxonomy (`EngineError`):** `Invalid` (422), `Missing` (404), `Conflict` (409), `Transient` (503 retryable MVCC/OCC conflict), `Unsupported` (501), `InvalidRecord` (500), `Backend(Box<dyn Error + Send + Sync>)` (500, opaque to HTTP clients).
- **Driver escape hatch:** `engine.adapter::<T>()` downcasts to concrete adapters; each driver crate exposes its own `*EngineExt` trait (`PostgresEngineExt`, `SqliteEngineExt`, `TursoEngineExt`, `SurrealEngineExt`) re-exported in `axion::prelude`.

---

## 4. Driver Matrix (`src/axion-drivers/*`)

| Crate | SDK | Introspection | Special Capabilities | Error Mapping |
| --- | --- | --- | --- | --- |
| `axion-postgres` | `sqlx` (`postgres`) | Repeatable-read `pg_catalog` snapshot (tables, views, matviews, enums, domains, arrays, composite types, routines, triggers) | Overloaded `/fn/*` & `/proc/*`, native array/interval/decimal/JSONB codecs, `pg_pool()`, `pg_transaction()` | SQLSTATE `23*` → `Conflict` |
| `axion-sqlite` | `sqlx` (`sqlite`) | `PRAGMA database_list`, `sqlite_master`, `table_xinfo`, `index_list`, `foreign_key_list` + DDL constraint parser | Zero-setup `:memory:` or file DB, `sqlite_pool()`, `sqlite_transaction()` | SQLite constraint (`1299`/`23*`) → `Conflict` |
| `axion-turso` | `turso` `0.7.2` | `PRAGMA` + `list_types` + DDL vector enrichment | `STRICT` tables, `F32_BLOB(N)` / `F64_BLOB(N)` vector columns, `RETURNING *`, guaranteed `Rows` drain/drop before commit, `turso_db()` | `Busy` / `BusySnapshot` / MVCC write-write → `Transient`; constraints → `Conflict` |
| `axion-surrealql` | `surrealdb` `=4.0.1` | `INFO FOR DB` + `INFO FOR TABLE` DDL parser | `SCHEMAFULL`/`SCHEMALESS`, `record<T>` native IDs, `TYPE RELATION` graph edges (`->rel->` / `<-rel<-` + `with_edge`), `UNSET` (`unset_fields: true`), `ExecutionContext` (`namespace`/`database`/`token`/`session`), `.check()?` on every query, `surreal_client()` | `AlreadyExists` / unique → `Conflict`; `TransactionConflict` → `Transient` |

---

## 5. HTTP Runtime & Modular Docs (`axion-server`)

```text
axion-server/src/api/
├── mod.rs
├── docs/
│   ├── mod.rs          # DocsConfig { openapi, scalar, swagger, redoc } (all / none / scalar_only / swagger_only)
│   ├── openapi.rs      # OpenAPI 3.1.0 JSON builder (auto-populated from Cargo.toml: title, version, description, contact, license)
│   ├── scalar.rs       # /scalar (@scalar/api-reference)
│   ├── swagger.rs      # /docs + /docs/oauth2-redirect
│   └── redoc.rs        # /redoc
└── generated/
    ├── mod.rs          # GeneratedApi, Published (atomic RwLock<Arc<Generation>>), Generation, serve() / connect_driver()
    ├── options.rs      # GeneratedOptions fluent builders (.title, .limits, .docs, .with_cors, .read_only, .exclude_resources, .exclude_schemas, .authorize)
    ├── router.rs       # compile_routes, RouteTable (per-method matchit::Router<usize> radix tree + collision detection)
    ├── dispatch.rs     # O(path_len) matchit lookup, O(1) resource_index, zero-copy Bytes responses, auth hooks
    └── transport.rs    # Query/filter/sort/body parser, FastAPI-compatible 422 validation arrays, trailing-slash redirects
```

### Mounted HTTP Surface (all groups toggleable on `GeneratedOptions`)
- **CRUD:** `GET/POST /{ns}/{table}`, `GET/PUT/PATCH/DELETE /{ns}/{table}/{key}` (composite keys via collection query params; views & keyless tables read-only)
- **Prism Protocol (`enable_prism_routes`):** `POST /{ns}/{res}/$prism/query` (filters, projection, bounded expansion), `POST /{ns}/{res}/$prism/lookup` (`RecordRef`), `PATCH/DELETE /{ns}/{res}/$prism/record` (supports `unset`)
- **Routines (Postgres):** `POST /{ns}/fn/{name}`, `POST /{ns}/proc/{name}`, `POST /{ns}/{fn|proc}/{name}/{signature_id}` (ambiguous base returns `409` with choices)
- **Metadata (`enable_metadata`, zero-copy `Bytes`):** `GET /dt/graph`, `GET /dt/schemas`, `GET /dt/{ns}/{tables|views|enums|functions|procedures|triggers}`
- **Health (`enable_health`):** `GET /health/` (`503` when DB down), `GET /health/ping`, `GET /health/cache`, `POST /health/clear-cache` (atomic staged generation reload; failed reload retains previous snapshot)
- **Docs (`DocsConfig`):** `GET /openapi.json` (zero-copy `Bytes`), `GET /scalar`, `GET /docs`, `GET /redoc`

### Hot-Path Engineering
1. **`O(path_len)` Radix Routing:** Per-method `matchit::Router<usize>` built once per generation; `405 Allow` check only runs on miss.
2. **Zero-Copy Static Snapshots:** `/openapi.json`, `/dt/graph`, `/dt/schemas`, and every `/dt/{ns}/{label}` are pre-serialized to `bytes::Bytes` at `Generation::build()` time → `O(1)` refcounted clone per request.
3. **Atomic Generation Swap:** `POST /health/clear-cache` stages a full new `Generation` (graph + routes + `matchit` + `Bytes`) and swaps `Arc<Generation>` atomically under a mutex gate; in-flight requests finish on the previous snapshot.

---

## 6. Feature Flags (`axion` Facade)

| Feature | Default | Pulls In |
| --- | :---: | --- |
| `postgres` | Yes | `axion-postgres`, `sqlx/postgres` |
| `sqlite` | Yes | `axion-sqlite`, `sqlx/sqlite` |
| `display` | Yes | `owo-colors`, `comfy-table` |
| `turso` | No | `axion-turso`, `turso 0.7.2` |
| `surrealql` | No | `axion-surrealql`, `surrealdb =4.0.1` (`protocol-http`, `protocol-ws` — remote client only, fast build) |
| `surrealql-mem` | No | `surrealql` + `surrealdb/kv-mem` (embedded in-memory SurrealDB engine) |

`--no-default-features` compiles `axion` + `axion-server` + `axion-db` with **zero `sqlx` / `turso` / `surrealdb` dependencies**.

---

## 7. Measured Benchmark (`axion` `--release` vs `prism-py` 0.1.0)

Sequential, apples-to-apples against the same live PostgreSQL 16 database (10 schemas, 174 objects, `C = 16` keep-alive workers, access logs off):

| Metric | `axion` (Rust `--release`) | `prism-py` (CPython 3.14 / FastAPI / Uvicorn) | Ratio |
| --- | ---: | ---: | ---: |
| Cold boot + 10-schema discovery | **69 ms** | 1,535 ms | **22.2x faster** |
| Resident Memory (RSS) | **31.6 MiB** | 119.1 MiB | **3.8x less RAM** |
| `GET /health/ping` | **422,092 req/s** (`0.03 ms` p50) | 6,892 req/s (`2.25 ms` p50) | **61.2x faster** |
| `GET /openapi.json` | **63,530 req/s** (`0.17 ms` p50) | 417 req/s (`37.50 ms` p50) | **152.2x faster** |
| `GET /dt/schemas` | **79,224 req/s** (`0.16 ms` p50) | 30.5 req/s (`519.17 ms` p50) | **2,597x faster** |
| `GET /academic/course` (live PG table) | **5,774 req/s** (`2.65 ms` p50 / `4.35 ms` p99) | 322 req/s (`46.23 ms` p50 / `135.75 ms` p99) | **17.9x faster** |
| `GET /academic/active_programs_with_course_count` (PG view) | **13,514 req/s** (`1.16 ms` p50 / `2.69 ms` p99) | 1,075 req/s (`13.52 ms` p50 / `25.35 ms` p99) | **12.6x faster** |

---

## 8. Minimal Usage & Examples

```rust
use axion::prelude::*;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let options = GeneratedOptions::new()
        .title("My API")
        .scalar_only()
        .with_cors(true);

    GeneratedApi::connect_postgres_with_options("postgresql://localhost/app", vec![], options)
        .await?
        .serve("127.0.0.1:3000")
        .await?;
    Ok(())
}
```

- `cargo run --example sqlite` — zero-setup in-memory SQLite
- `cargo run --example turso --features turso` — embedded Turso (`STRICT` + `F32_BLOB`)
- `cargo run --example surrealql --features surrealql-mem` — SurrealDB 4.0.1 (`TYPE RELATION` graph edges)
- `cargo run --example postgres` — minimal PostgreSQL
- `cargo run --example full /path/to/.env` — full CLI server (`.env`, `--schemas`, `--listen`, `--scalar-only`, `--no-docs`, `--summary-only`, CORS, HTTP tracing)

---

## 9. Planned Next Layer
- **`src/axion-macros`** (proc-macro crate using `syn`/`quote`/`proc-macro2`): `#[axion_authorizer]`, `#[derive(AxionResource)]`, and declarative API/driver boilerplate reduction.
- **HTTP → `ExecutionContext` extractor hook** on `GeneratedOptions` to forward per-request bearer tokens / tenant headers into SurrealDB `$auth` and PostgreSQL RLS.
