# Axion v0.0.6 — Dense Technical Architecture & System Reference

> **One-liner:** High-performance, driver-agnostic Rust engine that introspects live database schemas into a portable `SchemaGraph` (contract 1.1) and compiles both an Axum REST + Graph + OpenAPI 3.1 API (`axion-server`) and a dual-layer gRPC + Protobuf3 API (`axion-grpc`) at runtime with zero ORM boilerplate, zero-copy metadata snapshots, procedural ergonomics macros, and pluggable database driver crates.

---

## 1. Workspace Topology & Dependency DAG (12 Crates, Rust 2024 Edition)

```text
axion/
├── Cargo.toml                            # Workspace root (v0.0.6, resolver = "3")
├── docs/                                 # Deep-dive docs: grpc.md, cli.md, drivers.md, packaging.md
├── bindings/                             # Polyglot native launchers sharing `_shared/launcher.json` (docs/packaging.md)
│   ├── _shared/                          # Canonical launcher contract (`launcher.json` + `generate.rs` + `native.nu`)
│   ├── dotnet/                           # Axion.Core, Axion.MSSql, and Axion.All NuGet packages (Native AOT, ASP.NET Core hosting)
│   ├── go/                               # Go module embedding the native server + HTTP/gRPC launcher
│   ├── python/                           # Python wheel (`axion-db`) + HTTP/gRPC launcher
│   └── typescript/                       # Node.js / TypeScript package (`@yrrrrrf/axion`) + HTTP/gRPC launcher
└── src/
    ├── axion-cli/                        # `axion` binary: serve (HTTP + gRPC, TOML/JSON settings, launcher contract), full, schema export, db, generate
    ├── axion-codegen/                    # TypeScript, client, C#, Protobuf (`--target proto`), settings-schema, csharp-options, launcher-contract generators
    ├── axion/                            # Thin public facade (re-exports, prelude, __private, macro_rules! GeneratedApiConnectExt, examples/, tests/)
    ├── axion-macros/                     # Proc-macro crate (#[axion_authorizer], #[axion_context], #[derive(AxionResource)] — ZERO runtime deps)
    ├── axion-core/
    │   ├── axion-db/                     # Pure core: schema contract 1.1, validation, exposure, cursor, proto (`ProtoPlan`/`ProtoLock`), Engine, Driver/BackendAdapter traits, `sql` helpers (ZERO sqlx/tokio/axum/tonic/prost/proc-macros)
    │   ├── axion-server/                 # Driver-agnostic HTTP runtime: Axum, matchit radix router, Bytes cache, ContextExtractor, modular docs/*
    │   └── axion-grpc/                   # Standalone tonic/prost gRPC runtime: Layer 1 `EngineService`, Layer 2 dynamic binary Protobuf services, `grpc.health.v1`, `grpc.reflection.v1` (docs/grpc.md)
    └── axion-drivers/
        ├── axion-postgres/               # PostgreSQL driver (sqlx/postgres, catalog introspection, pool builder, RLS set_config, array/interval/routine codecs)
        ├── axion-sqlite/                 # SQLite driver (sqlx/sqlite, PRAGMA introspection, pool builder, :memory: safety, DDL constraint parsing)
        ├── axion-turso/                  # Turso v0.8.4 driver (STRICT tables, F32_BLOB(N) vectors, MVCC BusySnapshot -> Transient)
        ├── axion-surrealql/              # SurrealDB 4.0.1 driver (INFO FOR DB/TABLE, record<T> IDs, TYPE RELATION edges, UNSET, $auth, PERMISSIONS NONE filtering)
        └── axion-mssql/                  # Microsoft SQL Server driver (tiberius 0.13 + rustls + bb8, sys.* introspection, OUTPUT INSERTED.*, sp_set_session_context RLS)
```

```mermaid
flowchart TD
    axion["axion (facade)"]
    macros["axion-macros (proc-macro = true)\nsyn + quote + proc-macro2 ONLY"]
    server["axion-server (Axum + matchit + docs/*)"]
    grpc["axion-grpc (tonic + prost)\nLayer 1 + Layer 2 + Health + Reflection"]
    pg["axion-postgres"]
    sq["axion-sqlite"]
    tu["axion-turso"]
    su["axion-surrealql"]
    ms["axion-mssql"]
    db["axion-db (pure contract + Engine + exposure + cursor + proto + traits)"]

    axion --> server & pg & sq & tu & su & ms
    axion -. "feature `grpc` (opt-in)" .-> grpc
    axion -. "feature `macros` (default-on)" .-> macros
    server --> db
    grpc --> db
    pg & sq & tu & su & ms --> db
```

**Invariants:**
- `axion-db` has **zero** driver, HTTP, gRPC (`tonic`/`prost`), runtime-executor (`tokio`), or proc-macro dependencies.
- `axion-macros` depends **only** on `syn` (`full`), `quote`, and `proc-macro2` — zero dependency on `axion-db`, `axion-server`, `axion-grpc`, `tokio`, `axum`, or any driver.
- `axion-server` and `axion-grpc` have **zero** driver dependencies and **zero** dependency on each other — both share `axion-db::{exposure, cursor, contract, engine}` and connect to any backend through `Engine`.
- Driver crates depend **only** on `axion-db` + their own SDK; editing one driver never recompiles any other driver, `axion-server`, `axion-grpc`, or `axion-macros`.

---

## 2. Core Data Contract (`axion-db`, contract v1.1)

| Primitive | Module | Responsibility |
| --- | --- | --- |
| `SchemaGraph` | `contract.rs` | Canonical wire-serializable snapshot: `source`, `namespaces`, `resources`, `relationships`, `routines`, `enums`, `triggers`, `capabilities`, `diagnostics`, SHA-256 `revision()`. |
| `Resource` / `ResourceId` | `contract.rs` | Scoped `(source, namespace, name, kind)` table/view descriptor with `columns`, `identity_spec`, `constraints`, `supported_operations`, `is_view`. |
| `LogicalType` | `contract.rs` | Recursive portable type AST: `integer`, `number`, `decimal`, `boolean`, `string`, `uuid`, `date`, `time`, `datetime`, `duration`, `binary`, `enum`, `array`, `set`, `tuple`, `object`, `union`, `record`, `json`, `null`, `unknown`. Integers carry `bits` (16/32/64) from every driver: the same name means different widths (`INTEGER` is 32 bits in PostgreSQL, 64 in SQLite). |
| `Routine` | `contract.rs` | Function or procedure signature (`signature_id`, `identity_arguments`, parameters with modes, `output_fields`, `returns_set`); `extension` names the database extension that owns it. |
| `TypeNames` | `naming.rs` | The type names every generator declares and the startup report prints: `dbo.items` → `DboItems` (+ `Create`, `Update`, `Identity`, `Resource`, all reserved whether emitted or not), `<Ns>Schema`, routine `Args`/`Result`; collisions get a stable FNV tag. |
| `Language` | `language.rs` | Rust, C# and TypeScript type names of a `LogicalType`, shared by the generators and the report. |
| `IdentitySpec` / `RecordRef` | `contract.rs` | Separates resource identity from typed record keys (`strategy`: `"columns"` \| `"native"` \| `"none"`). Supports scalar, composite, and native (`record<T>`) keys losslessly. |
| `FieldBehavior` | `contract.rs` | Explicit per-column lifecycle: `create_allowed`, `update_allowed`, `required_on_create`, `immutable`, `default_on`, `read_only` (`GENERATED ALWAYS` / `READONLY`). |
| `Relationship` / `Traverse` | `contract.rs` | Directed/undirected `foreign_key` links and property-bearing `edge` resources (`backing_resource`, `source_fields`, `target_fields`, `with_edge`). |
| `QuerySpec` / `Operation` | `contract.rs` | Portable CRUD + structured query AST with fluent builders (`QuerySpec::new().filter(...).sort(...).limit(...).offset(...)`), projection, bounded `expand`, `result` (`many` \| `one` \| `scalar`), `unset`. |
| `AxionResource` | `resource.rs` | Typed struct ↔ contract metadata trait (`SCHEMA`, `TABLE`, `PRIMARY_KEY`, `READONLY_FIELDS`, `record_ref`, `to_write_values`, `to_update_values`, `from_record`) paired with typed `Engine` CRUD (`list_typed`, `get_typed`, `create_typed`, `update_typed`, `delete_typed` + `*_with_context`). |
| `validation` | `validation.rs` | Strict/coercing input & output normalization (`normalize_record`, `normalize_filters`, `normalize_routine_args`, `validate_unset`, `decode_binary`, `duration_to_micros`). |
| `display` *(feat `display`)* | `display.rs` | The startup report's blocks in any `Language`: enums, tables and views (aligned columns, or one line per table past ten), routines (inputs, result, `rows(…)`), triggers with timing, the counts table. One style scheme (`styles`, `Paint`), off when not a terminal or with `NO_COLOR`, forced with `CLICOLOR_FORCE`. |

---

## 3. Plugin & Execution Layer (`axion-db/src/{driver,engine}.rs`)

### Plugin Traits
- **`Driver`** (`driver/mod.rs`): `name() -> &'static str`, `schemes() -> &'static [&'static str]`, `async connect(url) -> Result<Arc<dyn BackendAdapter>, EngineError>`.
- **`BackendAdapter`**: `discover(namespaces, source)`, `begin()`, `begin_with(ctx)`, `execute_direct(resource, op, ctx)` (optional single-round-trip fast path), `exec_raw(query, params)`, `ping()`, `fork()`, `as_any() -> Option<&dyn Any>`.
- **`BackendTransaction`**: `execute(resource, op) -> BackendResult`, `traverse(source, target, backing, rel, op)`, `invoke(routine, args)`, `commit()`, `rollback()`.
- **`ExecutionContext`**: Per-request `token` (e.g. SurrealDB `$auth`), `claims`, `namespace`, `database`, `session: BTreeMap<String, Value>` (e.g. Postgres `SET LOCAL` via `set_config($1, $2, true)` / SurrealQL `LET`).

### `Engine` Execution Model
- Holds `Arc<dyn BackendAdapter>`, `Arc<SchemaGraph>`, **`Arc<HashMap<ResourceId, usize>>`** (`O(1)` resource lookup), `ReadLimits` (`max_depth: 3`, `max_nodes: 1000`, `max_queries: 100`).
- **Fast-path direct reads:** Simple `read` operations (`expand.is_empty()`) call `adapter.execute_direct(...)` directly on an acquired connection — **skipping `BEGIN`/`COMMIT`** (1 DB round-trip instead of 3) and normalizing via zero-clone `shape_flat_rows`. Automatically bypassed when `PostgresAdapter` sees non-empty `ExecutionContext::session` so transaction-scoped RLS applies.
- **Transactional writes, routines & expansions:** Mutations, routine invocations (`invoke_with`), and multi-hop `expand` traversals open a `BackendTransaction` via `begin_with(ctx)`, validate output records *before* `commit()`, and roll back on any failure.
- **Error taxonomy (`EngineError`):** `Invalid` (422), `Missing` (404), `Conflict` (409), `Transient` (503 retryable pool timeout / MVCC / OCC / lock conflict), `Unsupported` (501), `InvalidRecord` (500), `Backend(Box<dyn Error + Send + Sync>)` (500, opaque to HTTP clients).
- **Driver escape hatch:** `engine.adapter::<T>()` downcasts to concrete adapters; each driver crate exposes its own `*EngineExt` trait (`PostgresEngineExt`, `SqliteEngineExt`, `TursoEngineExt`, `SurrealEngineExt`) re-exported in `axion::prelude`.

---

## 4. Driver Matrix (`src/axion-drivers/*`)

| Crate | SDK | Introspection | Special Capabilities | Error Mapping |
| --- | --- | --- | --- | --- |
| `axion-postgres` | `sqlx` (`postgres`) | Repeatable-read `pg_catalog` snapshot (tables, views, matviews, enums, domains, arrays, composite types, routines, triggers) | Configurable pool builder (`PostgresDriver`), cached `ResourceMeta` (`casts`, `O(1)` column index, pre-quoted SQL idents), zero-parse `RawJson` passthrough (`json_agg` / `row_to_json`), canonical `.persistent(true)` prepared statements, batched `unnest` RLS (`begin_with` → `set_config`), overloaded `/fn/*` & `/proc/*`, native array/interval/decimal/JSONB codecs, `pg_pool()`, `pg_transaction()` | SQLSTATE `23*` → `Conflict`; `40001`/`40P01`/`55P03`/`PoolTimedOut` → `Transient` |
| `axion-sqlite` | `sqlx` (`sqlite`) | `PRAGMA database_list`, `sqlite_master`, `table_xinfo`, `index_list`, `foreign_key_list` + DDL constraint parser | Configurable pool builder (`SqliteDriver`), automatic `max_connections(1)` + disabled idle/lifetime eviction for `sqlite::memory:`, `sqlite_pool()`, `sqlite_transaction()` | Constraint (`1299`/`23*`) → `Conflict`; busy/locked (`5`/`6`/`517`/`PoolTimedOut`) → `Transient` |
| `axion-turso` | `turso` `0.8.4` | `PRAGMA` + `list_types` + DDL vector enrichment | `STRICT` tables, `F32_BLOB(N)` / `F64_BLOB(N)` vector columns, `RETURNING *`, guaranteed `Rows` drain/drop before commit, `turso_db()` | `Busy` / `BusySnapshot` / MVCC write-write → `Transient`; constraints → `Conflict` |
| `axion-surrealql` | `surrealdb` `=4.0.1` | `INFO FOR DB` + `INFO FOR TABLE` DDL parser (tables, fields, indexes, `fn::*` functions) | `SCHEMAFULL`/`SCHEMALESS`, `record<T>` native IDs, `TYPE RELATION` graph edges (`->rel->` / `<-rel<-` + `with_edge`), `UNSET` (`unset_fields: true`), `ExecutionContext` (`namespace`/`database`/`token`/`session`), `.check()?` on every query, `surreal_client()` | `AlreadyExists` / unique → `Conflict`; `TransactionConflict` → `Transient` |
| `axion-mssql` | `tiberius` `0.13` (`rustls`) + `bb8` | `sys.schemas`, `sys.objects`, `sys.columns`, `sys.types`, `sys.indexes`, `sys.foreign_keys`, `sys.check_constraints`, `sys.triggers` | Configurable `bb8` pool builder (`MssqlDriver`), `mssql://` / `sqlserver://` & ADO.NET parser, `OUTPUT INSERTED.*` mutations, `OFFSET ... FETCH NEXT`, `sp_set_session_context` RLS (auto-cleared on commit/rollback), `mssql_pool()` | Error `2601`/`2627`/`547` → `Conflict`; `1205`/`1222`/`4060`/`40197`/`40501`/`40613`/`49918`/pool timeout → `Transient` |

### Driver layout

Every driver crate has the same files, so one name means one job in each of them; a driver leaves out what it does not need.

```text
src/
├── lib.rs            # module list and public re-exports only
├── driver.rs         # XDriver: connection URL, pool, `Driver` impl, `XEngineExt`
├── adapter.rs        # XAdapter: `BackendAdapter` (discover, begin, ping, fork, direct reads)
├── transaction.rs    # `BackendTransaction`: dispatches to query/ and routine.rs; commit, rollback, session values
├── error.rs          # native errors → `EngineError` (shorthands are `EngineError::invalid`, `::unsupported`, …)
├── discover/
│   ├── mod.rs        # discover(): reads the catalog and builds the `SchemaGraph`
│   ├── queries.rs    # catalog SQL and the rows it returns (SurrealDB: ddl.rs, its DEFINE parser)
│   └── types.rs      # native type → `LogicalType`, and the driver's `Capabilities`
├── query/
│   ├── builder.rs    # statement builder, quoting, binding values (SQLite, Turso: shared statements → SDK values)
│   ├── filter.rs     # WHERE, keyset seek, ORDER BY, paging, the bind budget (not in SQLite or Turso)
│   ├── read.rs       # reads, including the raw-JSON fast paths
│   ├── write.rs      # create, update, delete
│   └── traverse.rs   # relationship traversal, one parent or a batch
├── decode.rs         # rows → JSON (SurrealDB: value.rs, both directions and record ids)
├── routine.rs        # functions and procedures (PostgreSQL)
└── tests.rs          # whole-driver tests; unit tests sit next to their code
```

Driver-specific files keep to the same idea: PostgreSQL's `cache.rs` (per-resource statement metadata) and `discover/routines.rs`, SQL Server's `connection.rs` (URL and ADO.NET connection strings, the bb8 manager). PostgreSQL and SQL Server still run every operation through one function, `query/execute.rs`, instead of `read.rs` + `write.rs`.

Code the SQL drivers share lives in `axion_db::sql`: ANSI quoting (`quote_ident`, `qualified`, `table`, `field`), `order_keys`, `bind_count`, `join_predicate` (with the driver's quoting), catalog ids (`hash_prefix`, `tuple_repr`) and the catalog foreign-key `Relationship` (`foreign_key`), `session_value`, and `sql::ddl`, which reads constraint names and expressions back out of `CREATE TABLE` text for SQLite and Turso. SQL Server quotes with brackets, so it keeps its own quoting and its own relationship ids.

SQLite and Turso speak the same dialect, so `axion_db::sql::lite` builds their statements: `SqlBuilder` with numbered placeholders (`?1`, `?2`, …) and SDK-free `SqlValue`s, the WHERE / seek / ORDER BY / LIMIT clauses, and whole statements (`read_query`, `write_query`, `traverse_query`, `traverse_batch_query`, `lock_query`), plus `decode_cell` for result cells. Each of the two drivers only converts values to its SDK, runs the statement and reads rows, so it has no `query/filter.rs`.

Also shared, in the contract: `EngineError::{invalid, invalid_record, unsupported}`, `Relationship::oriented` (the join fields walked in a direction), `Capabilities::complete` (every driver starts from it), and `ExecutionContext::is_scoped`.

---

## 5. HTTP Runtime & Modular Docs (`axion-server`)

```text
axion-server/src/api/
├── mod.rs
├── docs/
│   ├── mod.rs          # DocsConfig { openapi, scalar, swagger, redoc, studio } (all / none / scalar_only / swagger_only)
│   ├── studio.html     # /studio: single-file schema diagram + $query playground
│   ├── openapi.rs      # OpenAPI 3.1.0 JSON builder (Cargo.toml metadata + components.securitySchemes)
│   ├── scalar.rs       # /scalar (@scalar/api-reference)
│   ├── swagger.rs      # /docs + /docs/oauth2-redirect
│   └── redoc.rs        # /redoc
└── generated/
    ├── mod.rs          # GeneratedApi, Published (atomic RwLock<Arc<Generation>>), Generation, serve() with SIGINT/SIGTERM graceful shutdown
    ├── options.rs      # GeneratedOptions (.title, .limits, .docs, .with_cors, .cors_origins, .read_only, .exclude_*, .authorize, .context_extractor, .with_bearer_auth, .with_api_key_header)
    ├── report.rs       # print_details_as / write_routes_as: the startup report and route tree, in any Language
    ├── router.rs       # compile_routes, RouteTable (per-method matchit::Router<usize> radix tree + collision detection)
    ├── dispatch.rs     # O(path_len) matchit lookup, O(1) resource_index, zero-copy Bytes responses, Authorizer + ContextExtractor -> Engine::*_with
    └── transport.rs    # Query/filter/sort/body parser, FastAPI-compatible 422 validation arrays, trailing-slash redirects
```

### Mounted HTTP Surface (all groups toggleable on `GeneratedOptions`)
- **CRUD:** `GET/POST /{ns}/{table}`, `GET/PUT/PATCH/DELETE /{ns}/{table}/{key}` (composite keys via collection query params; views & keyless tables read-only)
- **Query & record routes (`enable_query_routes`):** `POST /{ns}/{res}/$query` (filters, projection, bounded expansion), `POST /{ns}/{res}/$lookup` (`RecordRef`), `PATCH/DELETE /{ns}/{res}/$record` (supports `unset`). The 0.0.5 paths `/$prism/{query,lookup,record}` are rewritten to these in dispatch, answer with `Deprecation: true`, and are not in OpenAPI.
- **Routines (Postgres, SurrealDB):** `POST /{ns}/fn/{name}`, `POST /{ns}/proc/{name}`, `POST /{ns}/{fn|proc}/{name}/{signature_id}` (ambiguous base returns `409` with choices). Functions owned by an extension (pgcrypto, pg_trgm, …) are discovered with `Routine::extension` and left unpublished unless `include_extension_routines`. SurrealDB's `DEFINE FUNCTION fn::…` (nested names like `fn::stats::count` included) are read from `INFO FOR DB` and served under `/{db}/fn/{name}`; an optional parameter (`option<T>`, `none | T`) may be left out, and is passed as `NONE`.
- **Metadata (`enable_metadata`, zero-copy `Bytes`):** `GET /dt/graph`, `GET /dt/schemas`, `GET /dt/{ns}/{tables|views|enums|functions|procedures|triggers}`
- **Health (`enable_health`):** `GET /health/` and `GET /health/ready` (`503` when DB down; the last check is reused for `ready_cache_ms`, 1 s by default, so probes do not each hit the database), `GET /health/ping`, `GET /health/cache`, `POST /health/clear-cache` (atomic staged generation reload; failed reload retains previous snapshot)
- **CORS (`.with_cors`, off by default):** any origin, or only the `.cors_origins([...])` listed (setting them turns CORS on; an origin with a path or trailing slash is refused at startup)
- **Docs (`DocsConfig`):** `GET /openapi.json` (zero-copy `Bytes`, with optional `components.securitySchemes`), `GET /scalar`, `GET /docs`, `GET /redoc`, `GET /studio` (needs metadata)
- **Pagination:** `?cursor=` (empty for the first page) returns `x-next-cursor`; keys must be non-null and of a type the driver lists in `Capabilities::keyset_types` (SurrealDB lists none)
- **Conditional requests (`.with_etag`, off by default):** `ETag` on single records, `If-None-Match` → `304`, `If-Match` on update/delete → `412` (SurrealDB: `501`)
- **Compression (`.with_compression`, cargo feature `compression`):** br/zstd/gzip for bodies over 1 KiB
- **Metrics (`.with_metrics`, cargo feature `metrics`):** `GET /metrics`, behind the authorizer
- **Typed clients:** `axion generate --target client` (TypeScript) and `--target csharp` (records, write models, resource classes, AOT `JsonSerializerContext`); both use `TypeNames`
- **Startup report:** `print_details_as(Language)` (enums, tables, routines, triggers, route tree), `write_counts`, `write_summary`; `full_report` lists every column and route past ten resources
- **CLI `[api]` keys:** `compression`, `etag`, `metrics` (all default `false`)

### Hot-Path Engineering
1. **`O(path_len)` Radix Routing:** Per-method `matchit::Router<usize>` built once per generation; `405 Allow` check only runs on miss.
2. **Zero-Copy Static Snapshots:** `/openapi.json`, `/dt/graph`, `/dt/schemas`, and every `/dt/{ns}/{label}` are pre-serialized to `bytes::Bytes` at `Generation::build()` time → `O(1)` refcounted clone per request.
3. **Zero-Parse `RawJson` Passthrough & Prepared Plans (PostgreSQL):** For tables without `decimal`/`binary`/`duration` post-decoding, `PostgresAdapter` caches `ResourceMeta` (`pg_catalog` casts, `O(1)` column index, pre-quoted identifiers) at discovery time, executes canonical PK lookups/deletes and default paginated lists with `.persistent(true)` prepared statements, and streams `json_agg` / `row_to_json` text directly into `HttpResult::RawJson` → `Bytes` with zero `serde_json::Value` parsing or re-serialization. Multi-key RLS `ExecutionContext::session` bindings batch into a single `unnest($1::text[], $2::text[])` `set_config` round-trip.
4. **Atomic Generation Swap:** `POST /health/clear-cache` stages a full new `Generation` (graph + routes + `matchit` + `Bytes`) and swaps `Arc<Generation>` atomically under a mutex gate; in-flight requests finish on the previous snapshot.
5. **Graceful Shutdown:** `serve()` / `serve_listener()` drains in-flight requests and database transactions cleanly on `SIGINT` (`Ctrl+C`) and Unix `SIGTERM`.

---

## 6. Procedural Macros (`src/axion-macros`, feature `macros`)

| Macro | Kind | Responsibility |
| --- | --- | --- |
| `#[axion_authorizer]` | Attribute | Turns `async fn([state...,] parts: &Parts) -> Result<(), Response>` into an `Authorizer`-returning constructor (supports stateless & stateful capture, optional `crate = "..."`). |
| `#[axion_context]` | Attribute | Turns `async fn([state...,] parts: &Parts) -> Result<ExecutionContext, Response>` into a `ContextExtractor`-returning constructor for HTTP → Postgres RLS / SurrealDB `$auth`. |
| `#[derive(AxionResource)]` | Derive | Implements `axion_db::resource::AxionResource` with `#[axion(schema = "...", table = "...", crate = "...")]` and field attributes `#[axion(pk, readonly, rename = "...")]`. |

All macros expand through `axion::__private` (overridable via `crate = "..."`), accumulate diagnostics via `syn::Error::combine`, enforce `syn 3` `Modifiers::require_empty()`, never panic, and emit zero `#[allow(...)]` attributes.

---

## 7. Feature Flags (`axion` Facade)

| Feature | Default | Pulls In |
| --- | :---: | --- |
| `postgres` | Yes | `axion-postgres`, `sqlx/postgres` |
| `sqlite` | Yes | `axion-sqlite`, `sqlx/sqlite` |
| `display` | Yes | `owo-colors`, `comfy-table` |
| `macros` | Yes | `axion-macros` (`syn 3`, `quote`, `proc-macro2`) |
| `turso` | No | `axion-turso`, `turso 0.8.4` |
| `surrealql` | No | `axion-surrealql`, `surrealdb =4.0.1` (`protocol-http`, `protocol-ws` — remote client only, fast build) |
| `surrealql-mem` | No | `surrealql` + `surrealdb/kv-mem` (embedded in-memory SurrealDB engine) |
| `mssql` | No | `axion-mssql`, `tiberius 0.13` (`rustls` + `bb8` — zero OpenSSL) |

`--no-default-features` compiles `axion` + `axion-server` + `axion-db` with **zero `sqlx` / `turso` / `surrealdb` / `tiberius` / `axion-macros` dependencies**.

---

## 8. Measured 3-Way Benchmark (`prism-py 0.1.0` vs `axion v0.0.4` vs `axion v0.0.5`)

Sequential, apples-to-apples against the same live PostgreSQL 16 database (`a-hub-db`, 10 schemas, 174 objects, `C = 16` keep-alive workers, 10s per endpoint, access logs off, 0 errors):

| Metric | `prism-py` (0.1.0, CPython 3.14) | `axion v0.0.4` (`--release`) | `axion v0.0.5` (`--release`) | `v0.0.5` vs `v0.0.4` | `v0.0.5` vs `prism-py` |
| --- | ---: | ---: | ---: | ---: | ---: |
| Cold boot + 10-schema discovery | 1,535 ms | **69 ms** | **102 ms** *(incl. bulk cast cache)* | — | **15.0x faster** |
| Resident Memory (RSS, post-warmup) | 119.1 MiB | 31.6 MiB | **31.0 MiB** *(38.5 MiB peak)* | **1.02x less** | **3.8x less RAM** |
| `GET /health/ping` | 6,892 req/s (`2.25 ms` p50) | 422,092 req/s (`0.03 ms` p50) | **310,091 req/s** (`0.04 ms` p50) | ~parity *(client-bound)* | **45.0x faster** |
| `GET /openapi.json` *(500 KB)* | 417 req/s (`37.50 ms` p50) | 63,530 req/s (`0.17 ms` p50) | **53,616 req/s** (`0.24 ms` p50) | ~parity *(500 KB copy)* | **128.6x faster** |
| `GET /dt/schemas` *(530 KB)* | 30.5 req/s (`519.17 ms` p50) | 79,224 req/s (`0.16 ms` p50) | **46,255 req/s** (`0.29 ms` p50) | ~parity *(530 KB copy)* | **1,517x faster** |
| `GET /academic/course` *(PG table, `decimal` col)* | 322 req/s (`46.23 ms` p50 / `135.75 ms` p99) | 5,774 req/s (`2.65 ms` p50 / `4.35 ms` p99) | **6,790 req/s** (`2.31 ms` p50 / `3.67 ms` p99) | **1.18x faster** | **21.1x faster** |
| `GET /academic/active_programs_with_course_count` *(PG view, `RawJson` + `.persistent(true)`)* | 1,075 req/s (`13.52 ms` p50 / `25.35 ms` p99) | 13,514 req/s (`1.16 ms` p50 / `2.69 ms` p99) | **29,303 req/s** (`0.55 ms` p50 / `0.83 ms` p99) | **2.17x faster** (**3.2x** lower p99) | **27.3x faster** |
| `GET /academic/course/{id}` *(PG single-PK lookup)* | — | — | **21,557 req/s** (`0.75 ms` p50 / `1.08 ms` p99) | *new baseline* | — |

---

## 9. Minimal Usage & Examples

```rust
use axion::prelude::*;
use serde_json::json;

#[axion_authorizer]
async fn require_bearer(parts: &Parts) -> Result<(), Response> {
    if parts.headers.contains_key("authorization") {
        Ok(())
    } else {
        Err(StatusCode::UNAUTHORIZED.into_response())
    }
}

#[axion_context]
async fn tenant_context(parts: &Parts) -> Result<ExecutionContext, Response> {
    let mut ctx = ExecutionContext::new();
    if let Some(tenant) = parts.headers.get("x-tenant-id").and_then(|v| v.to_str().ok()) {
        ctx = ctx.with_var("app.tenant_id", json!(tenant));
    }
    Ok(ctx)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let options = GeneratedOptions::new()
        .title("My API")
        .scalar_only()
        .with_cors(true)
        .with_bearer_auth()
        .authorize(require_bearer())
        .context_extractor(tenant_context());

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
- `cargo run --example mssql --features mssql` — SQL Server (`MSSQL_URL`)
- `cargo run --example full /path/to/.env` — full CLI server (`.env`, `--schemas`, `--listen`, `--scalar-only`, `--no-docs`, `--summary-only`, `--full`, CORS, HTTP tracing); `bindings/dotnet/examples/full.cs` is its C# counterpart

---

## 10. Post-v0.0.5 Roadmap
- **SQL Server routines:** discover functions and procedures (`sys.objects`, `sys.parameters`), served like PostgreSQL's and typed in the C# client.
- **One `full` example for any driver:** pick the driver from the URL, so `full.rs` and `full.cs` run against the same database.
- **Automated cross-language checks:** SQL Server trigger timing, the C# vs Rust report comparison, and compiling the code generated for a large schema, as end-to-end tests.
- **`axion-sql-common` internal crate:** Deduplicate shared SQLite/Turso SQL query building and DDL constraint parsing behind a `SqlWriter` trait.
- **Typed contract enums:** Replace stringly-typed `LogicalType::kind`, `Operation::kind`, and `Filter::operator` with serde enums (`#[serde(rename_all = "lowercase")]`).
