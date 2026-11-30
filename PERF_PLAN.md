# Axion Performance Optimization Plan (`PERF_PLAN.md`)

> **Target Workspace:** `/home/yrrrrrf/Documents/lab/code/rust/axion` (`v0.0.5-dev`)
> **Goal:** Eliminate hidden per-request DB round-trips, `serde_json::Value` parse/re-serialize overhead, SQL re-planning, and hot-path heap allocations—targeting **2x–30x higher throughput** and **~90%+ lower allocation churn** while preserving 100% Prism 1.1 wire compatibility and zero compiler/clippy warnings.

---

## 0. Hard Invariants

1. **Zero warnings & zero `#[allow(...)]`:** `cargo clippy --workspace --all-targets -- -D warnings` must pass with 0 warnings.
2. **Exact Prism 1.1 contract fidelity:** Every fast path (cached `casts`, zero-parse `RawJson`, prepared statements) must produce **byte-compatible JSON semantics** for `decimal`, `binary`, `duration`, `null`, `array`, and `object` columns. Any resource needing post-decoding automatically falls back to the existing decoded path.
3. **Zero-bloat DAG preserved:** No new dependencies in `axion-db` (except `bytes` if needed for `BackendResult::RawJson`, or `Vec<u8>`/`String` converted to `Bytes` in `axion-server` to keep `axion-db` dependency-minimal!).
4. **Correctness across `POST /health/clear-cache` (schema refresh):** All per-resource caches (`casts`, pre-quoted SQL identifiers, prepared SQL templates, `needs_post_decode` flags) **must** be invalidated/rebuilt on `discover()` / `fork()` / `rediscover()`.

---

## 1. Phase 1 — Kill Wasted PostgreSQL Round-Trips *(Instant ~2x–3x Win, Smallest Diff)*

### 1.1 Cache `pg_catalog` Column Casts at Discovery Time
**Current bottleneck:** [src/axion-drivers/axion-postgres/src/backend.rs](src/axion-drivers/axion-postgres/src/backend.rs#L375) runs:
```rust
let casts = casts(conn, resource).await?;
```
on **every single** `read`, `create`, `update`, and `delete`—executing a 4-table `pg_catalog` JOIN (`pg_attribute` × `pg_class` × `pg_namespace` × `pg_type`) before every query!

**Implementation:**
- Add a per-adapter cache inside `PostgresAdapter` (in `src/axion-drivers/axion-postgres/src/lib.rs`):
  ```rust
  pub(crate) type CastMap = HashMap<String, (String, char)>;
  type CastCache = Arc<RwLock<HashMap<(String, String), Arc<CastMap>>>>;
  ```
  *(Note: update `PostgresAdapter` constructors/field accesses across `axion-postgres` and any workspace tests, keeping `PostgresAdapter::new(pool)` and `pub fn pool(&self) -> &PgPool` clean.)*
- Populate the cache in bulk during `catalog::discover` (1 single query for all discovered schemas instead of 1 query per HTTP request!).
- In `PostgresAdapter::fork()`, return a fresh adapter with a fresh/empty `CastCache` so `rediscover()` / `POST /health/clear-cache` always picks up altered column types.
- In `backend::execute`, check the cache first (`Arc::clone`), falling back to `casts(conn, resource)` + caching only on a cache miss (e.g. if `Engine::with_graph` injected a synthetic resource).

### 1.2 Batch PostgreSQL RLS `set_config` Into 1 Round-Trip
**Current bottleneck:** [src/axion-drivers/axion-postgres/src/lib.rs](src/axion-drivers/axion-postgres/src/lib.rs) loops over `ctx.session`, sending `N` sequential `SELECT set_config($1, $2, true)` round-trips per transaction.

**Implementation:**
- In `PostgresAdapter::begin_with`:
  - If `ctx.session.is_empty()`, skip completely.
  - If `ctx.session.len() == 1`, keep the single `SELECT set_config($1, $2, true)` call.
  - If `ctx.session.len() > 1`, collect `keys: Vec<&str>` and `vals: Vec<String>` and execute **one** batched statement:
    ```sql
    SELECT pg_catalog.set_config(k, v, true)
    FROM unnest($1::text[], $2::text[]) AS t(k, v)
    ```
- **Unit/integration test:** Verify multi-key `ExecutionContext::session` sets all `current_setting(...)` values within a single transaction and resets after commit/rollback.

---

## 2. Phase 2 — Zero-Parse JSON Passthrough ("PostgREST Fast Path") *(10x–30x on List Reads)*

### 2.1 Why It's Huge
Currently, `GET /public/users` returning 1,000 rows:
1. Postgres encodes 1,000 rows as `jsonb`
2. `sqlx` decodes 1,000 rows into heap-allocated `serde_json::Value` (`BTreeMap` + thousands of `String`s)
3. `decode_record` scans every column of every row even when no column needs conversion
4. `axum::Json` re-serializes all 1,000 `Value` trees back to JSON bytes

### 2.2 Implementation
1. **Add `BackendResult::RawJson(String)`** (or `Box<str>` / `Vec<u8>` to avoid adding `bytes` to `axion-db`) in `src/axion-core/axion-db/src/engine.rs`:
   - `Engine::execute_http_with` can return a lightweight enum `HttpResult::Json(Value) | HttpResult::RawJson(String)` (keeping `Engine::execute` / `execute_with` returning `Value` for embedded Rust callers, parsing `RawJson` only if an embedded caller invokes `execute()`).
   - In `axion-server/src/api/generated/dispatch.rs`: when `HttpResult::RawJson(raw)` is returned, convert directly into `Bytes::from(raw)` and respond with `json_bytes(...)` — **zero `serde_json` parse, zero `serde_json` serialize!**
2. **Precompute `needs_post_decode(resource: &Resource) -> bool`:**
   - Returns `true` **only** if any column (recursing into `array.element` / `object.fields`) has `kind` in `["decimal", "binary", "duration"]`.
   - When `needs_post_decode == false` and `op.kind == "read"` and `ctx` / query is a standard read:
     - **Collection read (multiple rows):**
       ```sql
       SELECT coalesce(pg_catalog.json_agg(axion_row), '[]'::json)::text
       FROM (
           SELECT * FROM "schema"."table" AS "axion_row"
           WHERE ... ORDER BY ... LIMIT $N OFFSET $M
       ) AS "axion_row"
       ```
     - **Single-row read (`ItemRead` / `Lookup`):**
       ```sql
       SELECT pg_catalog.row_to_json(axion_row)::text
       FROM "schema"."table" AS "axion_row"
       WHERE ... LIMIT 1
       ```
       (If no row is returned, return `BackendResult::Record(None)` so `404` behavior is identical!)
   - **SQLite equivalent (optional in same phase):** SQLite's `json_group_array(json_object(...))` works too, though Postgres gets the biggest win first because Postgres rows already traverse TCP + `to_jsonb`.

---

## 3. Phase 3 — Canonical `.persistent(true)` Prepared Statements *(2x–4x on Point Lookups & Deletes)*

**Current bottleneck:** Queries use `.persistent(false)`, forcing PostgreSQL to re-parse and re-plan every query on every request.

**Implementation:**
- Build a small `PreparedSqlCache` per `(schema, table)` at discovery time inside `PostgresAdapter` holding pre-formatted static SQL (`Arc<str>`) for the 3 fixed-shape, bounded-cardinality queries:
  1. **Single-PK lookup** (when `primary_key_columns.len() == 1` and `needs_post_decode == false`):
     ```sql
     SELECT pg_catalog.row_to_json(t)::text FROM "schema"."table" AS t WHERE t."id" = $1::<type> LIMIT 1
     ```
  2. **Single-PK delete:**
     ```sql
     DELETE FROM "schema"."table" WHERE "id" = $1::<type>
     ```
  3. **Default paginated collection read** (no filters, default PK order, `needs_post_decode == false`):
     ```sql
     SELECT coalesce(pg_catalog.json_agg(t), '[]'::json)::text
     FROM (SELECT * FROM "schema"."table" ORDER BY "id" ASC LIMIT $1 OFFSET $2) AS t
     ```
- Execute **only** these canonical static templates with `.persistent(true)` so `sqlx`'s per-connection prepared statement cache stays tiny and bounded (at most `3 × num_tables` statements), while ad-hoc filtered/sorted queries stay `.persistent(false)`.

---

## 4. Phase 4 — Hot-Path Allocations & Algorithmic Indexing

1. **`O(1)` Column Lookup on `Resource` (`axion-db/src/contract.rs`):**
   - Add a `#[serde(skip)]` lookup map or pre-indexed helper on `Engine` / `Resource` so `resource.column(name)` is `O(1)` instead of a linear scan over `resource.columns` on wide tables.
2. **Pre-Quoted SQL Identifiers (`axion-postgres` & `axion-sqlite`):**
   - Cache `quoted_table: Box<str>` and `quoted_columns: HashMap<String, Box<str>>` per resource at discovery time so `QueryBuilder` pushes borrowed `&str` slices instead of allocating new `String`s via `qualified(...)` and `quote_ident(...)` on every request.
3. **Skip `decode_record` No-Op Loop:**
   - Even on non-passthrough paths (e.g. embedded `Engine::read` or `create`/`update`), short-circuit `decode_record` immediately (`return Ok(value)`) when `!needs_post_decode(resource)`.
4. **Optional `mimalloc` Feature on `axion` / `examples/full`:**
   - Benchmark glibc `malloc` vs `mimalloc` under multi-threaded Tokio load (`wrk` / `oha`); expose as an opt-in feature or example setup (never force a global allocator from a library crate!).

---

## 5. Benchmarking & Verification Protocol

Before and after each phase, benchmark against a real local PostgreSQL table (100 rows and 1,000 rows) using `oha` or `wrk`:

```nu
# 1. Correctness & zero-warning gate
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo check -p axion --no-default-features

# 2. Micro-benchmark (run `cargo run --release --example full -- ...` in another terminal)
# Point lookup:
oha -z 10s -c 64 http://127.0.0.1:8000/public/users/1
# 100-row collection list:
oha -z 10s -c 64 "http://127.0.0.1:8000/public/users?limit=100"
# 1,000-row collection list (showcases Phase 2 RawJson passthrough):
oha -z 10s -c 64 "http://127.0.0.1:8000/public/users?limit=1000"
```

Record before/after RPS, p50, and p99 latency in `ARCHITECTURE.md` once Phases 1–3 land!
