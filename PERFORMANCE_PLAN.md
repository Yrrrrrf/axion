# Axion Performance Plan (`PERFORMANCE_PLAN.md`)

> **Target Workspace:** `/home/yrrrrrf/Documents/lab/code/rust/axion` (`v0.0.5-dev`)
> **Baseline Already Shipped:** Cached `ResourceMeta` (`casts`, `O(1)` column index, pre-quoted SQL idents), batched `unnest` RLS `set_config`, zero-parse `RawJson` passthrough (`json_agg` / `row_to_json`), and canonical `.persistent(true)` prepared statements.
> **Goal:** Close every remaining gap between the fast path and real-world workloads—`decimal`/`binary` tables, PostgreSQL routines, pool round-trips, single-statement writes, and per-request allocations. *(Full comparative benchmarking will live in a separate `BENCHMARK.md` afterward.)*

---

## 0. Hard Invariants

1. **Zero warnings & zero `#[allow(...)]`:** `cargo clippy --workspace --all-targets -- -D warnings` must pass with 0 warnings.
2. **Prism 1.1 byte-compatibility:** Every new fast path must produce identical JSON output to the decoded Rust path (`NULL`, trailing zeros, `NaN`, empty/large `bytea`, etc.).
3. **Zero-bloat DAG preserved:** No new dependencies in `axion-db`. If `arc-swap` is added in Phase 9, it lives in `axion-server` only. `mimalloc` (if added) is opt-in on `examples/full` only—never forced by any library crate.
4. **Cache invalidation on schema refresh:** Every new cache (`MetaCache`, `RoutineCache`) must be cleared/rebuilt on `discover()`, `fork()`, and `POST /health/clear-cache`.

---

## 1. Phase 5 — SQL-Side Decoding (`decimal` & `binary`) *(Biggest Win)*

**Problem:** Tables with `decimal` (`NUMERIC`) or `binary` (`BYTEA`) columns currently set `needs_post_decode = true`, disqualifying them from both `RawJson` passthrough and `.persistent(true)` prepared statements.

**Implementation (`src/axion-drivers/axion-postgres/src/{lib,backend}.rs`):**
- Split `needs_post_decode` into `needs_rust_decode`:
  - Returns `true` **only** for `duration` (`interval`) columns or nested `array`/`set`/`object`/`tuple`/`union` columns containing `decimal`, `binary`, or `duration`.
  - Top-level `decimal` and `binary` columns **no longer** set `needs_rust_decode = true`.
- In `ResourceMeta::build`, precompute `select_list: Box<str>` once per resource (for resources where `!needs_rust_decode`):
  - `decimal`: `"col"::text AS "col"` *(matches `serde_json` `arbitrary_precision` `Number::to_string()`, including trailing zeros, huge scales, `NULL`, and `NaN`)*
  - `binary`: `translate(replace(encode("col", 'base64'), E'\n', ''), '+/', '-_') AS "col"` *(matches `base64::URL_SAFE.encode(...)` with `=` padding byte-for-byte, including empty `bytea` and `NULL`)*
  - All other columns: `"col"` (using pre-quoted identifiers)
- Rebuild `pk_lookup_raw_sql`, `default_list_raw_sql`, and dynamic `RawJson` queries on top of `select_list`:
  - Single-PK lookup:
    ```sql
    SELECT pg_catalog.row_to_json(t)::text
    FROM (SELECT <select_list> FROM <quoted_table> WHERE <qpk> = $1::<pk_cast> LIMIT 1) AS t
    ```
  - Default paginated list:
    ```sql
    SELECT coalesce(pg_catalog.json_agg(t), '[]'::json)::text
    FROM (SELECT <select_list> FROM <quoted_table> <order_by> LIMIT $1 OFFSET $2) AS t
    ```
  - Dynamic filtered/sorted `RawJson` read:
    ```sql
    SELECT coalesce(pg_catalog.json_agg(t), '[]'::json)::text
    FROM (SELECT <select_list> FROM <quoted_table> AS "axion_row" WHERE TRUE ... ) AS t
    ```
    *(Keep the `op.query.result.field.is_empty() && matches!(op.query.result.cardinality.as_str(), "one" | "many")` guard intact!)*

**Verification:**
- Add a differential test comparing the SQL-side `RawJson` output against the Rust `decode_record` output for the exact same rows, asserting identical JSON for:
  - `NUMERIC`: `0`, `12.50` (trailing zeros), `99999999999999999999.123456789`, `-0.0001`, `NaN`, `NULL`
  - `BYTEA`: empty (`\x`), short bytes producing `=` / `==` padding, >76-byte payload (verifying `\n` stripping), bytes containing `+`/`/` in standard base64 (verifying `-`/`_` translation), `NULL`
  - `INTERVAL`: confirm tables with `duration` columns still route through `needs_rust_decode = true`.

---

## 2. Phase 6 — Routine Arg-Cast Cache

**Problem:** `backend::invoke` executes `routine_arg_casts(...)` (a `pg_catalog` query) on every `/fn/*` and `/proc/*` call.

**Implementation (`src/axion-drivers/axion-postgres/src/{lib,catalog,backend}.rs`):**
- Add `RoutineCache = Arc<RwLock<HashMap<String, Arc<Vec<String>>>>>` (keyed by routine `native_id`) onto `PostgresAdapter`.
- Bulk-load routine arg casts during `catalog::discover` in a single catalog pass alongside table casts.
- In `backend::invoke`, check `RoutineCache` first; fall back to `routine_arg_casts(...)` and insert on cache miss.
- In `PostgresAdapter::fork()`, return a fresh empty `RoutineCache` so `POST /health/clear-cache` picks up altered function/procedure signatures.

**Verification:**
- Unit/integration test confirming cached routine invocation and signature reload after `fork()` / `rediscover()`.

---

## 3. Phase 7 — Pool & Round-Trip Tuning

**Implementation (`src/axion-drivers/axion-postgres/src/{lib,backend}.rs`):**
1. **`test_before_acquire` pool toggle:**
   - Expose `.test_before_acquire(bool)` on `PostgresDriver` (default `true` to preserve `sqlx`'s safe default; document that setting `false` removes 1 ping round-trip per `pool.acquire()` on healthy local/VPC pools at the cost of surfacing stale closed connections on first use).
2. **Pool sizing documentation:**
   - Document `PostgresDriver::new().max_connections(...)` tuning relative to HTTP concurrency (`C`).
3. **Guarded `.persistent(true)` for filtered/sorted reads:**
   - Enable `.persistent(true)` on dynamic `RawJson` reads **only** when the query shape is low-cardinality (e.g., `op.query.filters.len() <= 2` and no `in` / `notin` list operators), so ad-hoc multi-filter combinations never thrash `sqlx`'s per-connection LRU statement cache (default 100 entries) or evict canonical PK/list plans.

---

## 4. Phase 8 — Single-Statement Direct Writes *(No `BEGIN`/`COMMIT` Without RLS)*

**Problem:** Single-row `POST` / `PUT` / `PATCH` / `DELETE` currently open an explicit transaction (`BEGIN` → statement → `COMMIT` = 3 DB round-trips) even when `ExecutionContext::session` is empty.

**Implementation (`src/axion-core/axion-db/src/engine.rs`, `src/axion-drivers/axion-postgres/src/lib.rs`):**
- Note: PostgreSQL executes single `INSERT ... RETURNING`, `UPDATE ... RETURNING`, and `DELETE` statements atomically with full constraint/trigger enforcement, and Axion already validates all input fields before execution.
- Extend `Engine` + `PostgresAdapter::execute_direct` to allow single-statement `create`, `update`, and `delete` on an acquired pool connection (1 round-trip instead of 3) **only when**:
  - `ctx.session.is_empty()` (any RLS session variable still runs through transactional `begin_with`), AND
  - The operation is a single-statement CRUD op (no multi-hop `expand` or routine).
- Keep full transactional `begin_with` → `commit` / `rollback` for RLS requests, routines, and `expand` traversals.

**Verification:**
- Verify `POST`, `PUT`, `PATCH`, `DELETE`, constraint `409 Conflict`, missing `404`, and RLS `begin_with` tests all pass with identical HTTP status codes and payloads.

---

## 5. Phase 9 — Hot-Path Allocations, Lock-Free Snapshot & Release Profile

1. **Zero-allocation `MetaCache` lookup (`src/axion-drivers/axion-postgres/src/backend.rs`):**
   - Replace `let key = (resource.schema.clone(), resource.name.clone());` with a borrowed lookup key (e.g., a small `TableKey` trait / `Borrow` wrapper or nested `HashMap<String, HashMap<String, Arc<ResourceMeta>>>`) to eliminate 2 `String` heap allocations on every PostgreSQL query.
2. **Zero-allocation `decode_path` (`src/axion-core/axion-server/src/api/generated/transport.rs`):**
   - Change `decode_path(path: &str) -> Cow<'_, str>`: fast-path `if !path.as_bytes().contains(&b'%') { return Cow::Borrowed(path); }`, avoiding a `String` allocation on ~99% of HTTP requests.
3. **Lock-free `Generation` snapshot (`src/axion-core/axion-server/src/api/generated/mod.rs`):**
   - Replace `RwLock<Arc<Generation>>` in `Published` with `arc_swap::ArcSwap<Generation>` (`axion-server` dependency only) to eliminate shared reader cache-line bouncing under high concurrency.
4. **Release profile (`Cargo.toml`):**
   - Add workspace `[profile.release]` with `lto = "thin"` (or `"fat"` for final release builds) and `codegen-units = 1`.
5. **Opt-in `mimalloc` (`src/axion/examples/full.rs` only, optional):**
   - Keep strictly opt-in behind a feature/example flag if desired; never set `#[global_allocator]` in any library crate.

---

## 6. Verification Checklist

Run from `/home/yrrrrrf/Documents/lab/code/rust/axion` after each phase:

```nu
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo check -p axion --no-default-features
```

All checks must pass with **0 warnings**, **0 `#[allow(...)]`**, and all unit, differential, and integration tests green.
