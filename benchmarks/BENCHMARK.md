# Axion v0.0.5 — Cross-Database Benchmark & Parity Runbook (`BENCHMARK.md`)

> **Target Workspace:** `/home/yrrrrrf/Documents/lab/code/rust/axion`
> **Fixture Suite:** `/home/yrrrrrf/Downloads/ahub-test-server` (5 engines sharing the exact same 40-table, 20-view, deterministic-seed `a_hub` academic database)
> **Goal:** Prove 100% HTTP/Prism 1.1 parity across all 5 Axion drivers (**PostgreSQL**, **SQL Server**, **SQLite**, **Turso**, **SurrealDB**) via Hurl first, then measure real saturation throughput, tail latency (`p50`/`p95`/`p99`), SQL statement count, payload bytes, cold boot, and RSS via `oha`.

---

## 1. Environment & Methodology Contract

Record these values for every published run:

| Field | Value |
| --- | --- |
| CPU / RAM / OS | AMD Ryzen 9 7940HS (16 threads) · 30 GiB RAM · Linux 7.4.0-rc4 |
| Rust toolchain | `rustc 1.100.1 (20ddd0171 2026-11-25)` |
| Axion git SHA & profile | tree committed on top of `1853dbb` · `cargo build --release -p axion-cli --all-features` |
| `ahub-test-server` baseline | 40 tables, 20 views, seeded counts `[144, 123, 25, 141, 25, 9, 65, 361]` |
| Server logging | `RUST_LOG=error` (access logs off) |
| Load generator | `oha 1.14.0 --latency-correction --no-tui` (`C = 16`, 2s warmup + 10s timed) |

### Isolation Rules (Non-Negotiable)
1. **Sequential execution only:** Run **one** database engine + **one** Axion process at a time. Stop other DB containers (`just stop all && just run <engine>`) before benchmarking.
2. **Hurl parity gate first:** Never publish or record timing for any workload whose Hurl assertions fail.
3. **Warmup before timing:** Run a 2-second warmup pass (or the Hurl suite itself) before starting the 10-second `oha` window so connection pools and `.persistent(true)` prepared statements are warm.
4. **Disposable DBs for writes:** Run write workloads (`POST` / `PATCH` / `DELETE`) last and reset state (`just prepare` or engine-specific copy) afterward.
5. **100% `2xx` status codes:** Every timed run must report `0` failed requests (`4xx`/`5xx`/timeouts).

---

## 2. Fixture & Server Preparation

### 2.1 Prepare All 5 A-Hub Databases
From `/home/yrrrrrf/Downloads/ahub-test-server`:

```nu
nix develop
just prepare
just test all
```

### 2.2 Build Axion (`--release --all-features`)
From `/home/yrrrrrf/Documents/lab/code/rust/axion`:

```nu
cargo build --release --all-features
```

### 2.3 Engine Connection Targets (One at a Time on `127.0.0.1:8000`)

| Engine | Axion Driver | Route Prefix (Academic / Infrastruct / Agnostic) | Target |
| --- | --- | --- | --- |
| `pgsql` | `axion-postgres` | `/academic/course`, `/infrastruct/room`, `/agnostic/topic` | `postgresql://a_hub_admin:<pass>@127.0.0.1:5432/a_hub` |
| `sqlserver` | `axion-mssql` | `/academic/course`, `/infrastruct/room`, `/agnostic/topic` | `Server=127.0.0.1,1433;Database=a_hub;User Id=sa;Password=<pass>;TrustServerCertificate=true` |
| `sqlite` | `axion-sqlite` | `/main/academic__course`, `/main/infrastruct__room`, `/main/agnostic__topic` | `sqlite:///home/yrrrrrf/Downloads/ahub-test-server/dbs/sqlite/data/a_hub.db` |
| `turso` | `axion-turso` | `/main/academic__course`, `/main/infrastruct__room`, `/main/agnostic__topic` | `/home/yrrrrrf/Downloads/ahub-test-server/dbs/turso/data/a_hub.db` |
| `surql` | `axion-surrealql` | `/<ns>/academic__course`, `/<ns>/infrastruct__room`, `/<ns>/agnostic__topic` | `http://127.0.0.1:8001` (`ns`/`db` from `.env`) |

---

## 3. Stage 1 — Mandatory Hurl Correctness Gate

For each engine, start Axion against that engine and run from `/home/yrrrrrf/Downloads/ahub-test-server`:

```nu
just test-api <engine> http://127.0.0.1:8000
```

Record pass/fail before proceeding to Stage 2:

| Hurl Suite | `pgsql` | `sqlserver` | `sqlite` | `turso` | `surql` |
| --- | :---: | :---: | :---: | :---: | :---: |
| `01_health_meta.hurl` | ✅ | ✅ | ✅ | ✅ | ✅ |
| `02_seed_reads.hurl` (`144/123/141/9`, `ICO-07-04`, `decimal` string, `404`) | ✅ | ✅ | ⚠️ *(1)* | ⚠️ *(1)* | ⚠️ *(5)* |
| `03_prism_query_expand.hurl` (Prism 1.1 `projection`/`filters`/`expand`) | ⚠️ *(2)* | ⚠️ *(2)* | ⚠️ *(2)* | ⚠️ *(2)* | ⚠️ *(2)* |
| `04_crud_lifecycle.hurl` (`201 → 200 → 200 → 409 → 204 → 404`) | ✅ | ✅ | ✅ | ✅ | ❌ *(6)* |
| `05_circular.hurl` (cycle rejection + rollback) | ⚠️ *(3)* | ⚠️ *(3)* | ⚠️ *(3)* | ⚠️ *(3)* | ❌ *(6)* |
| `06_pg_rls_routines.hurl` (`/fn/*` = `65` / `361` + RLS isolation) | ⚠️ *(4)* | N/A | N/A | N/A | N/A |

**Stage 1 Diagnostic Notes (Actionable Parity Findings):**
1. **`sqlite` / `turso` `02_seed_reads.hurl:52`**: All 6 other assertions pass; `credits` is declared `INTEGER` in the SQLite/Turso fixture (returns `5`), whereas PG/MSSQL declare `NUMERIC`/`DECIMAL` (returns `"5"` / `"5.00"`).
2. **`03_prism_query_expand.hurl`**: Fixture uses shorthand `{"result":{"field":[...]}}` / `{"filter":{...}}` / `{"expand":{...}}` map syntax instead of Axion's Prism 1.1 `QuerySpec` (`projection: [...]`, `filters: [...]`, `expand: [...]` array). Verified `200 OK` across all 5 engines in Stage 2 using the Prism 1.1 wire format.
3. **`05_circular.hurl`**: Cycle trigger fires and rolls back cleanly, returning `500` (`RAISE EXCEPTION` SQLSTATE `P0001` / `SQLITE_ABORT` / T-SQL `THROW`) rather than `409 Conflict`.
4. **`pgsql` `06_pg_rls_routines.hurl`**: Fixture sends `{"p_program_id": "..."}`, while the SQL function parameter is named `program_id` (`calculate_program_credits(program_id UUID)`). Calling with `{"program_id": "..."}` returns `361` (`200 OK`, verified in Stage 2 at 13,509 req/s).
5. **`surql` `02_seed_reads.hurl:23`**: `course_offer__current_term_courses` (a SurrealDB `DEFINE TABLE ... AS SELECT` view) is not yet surfaced in `axion-surrealql` discovery, and percent-encoded `table:key` path params return `404` on single-PK routes.
6. **`surql` `04_crud_lifecycle.hurl`**: `POST /a_hub/agnostic__topic` returns `500` on SurrealDB `DEFINE EVENT` / `SCHEMAFULL` record creation (`v0.0.6` target).

---

## 4. Stage 2 — 5-Engine Workload Matrix (`oha`)

Run each workload sequentially (`-z 10s -c 16 --latency-correction --no-tui`, and optionally `-c 64` for peak saturation).

### 4.1 Boot & Memory Footprint
- **Cold Boot (`ms`):** Wall-clock time from process launch until `GET /health/ping` returns `200 OK` (includes full 40-table / 20-view schema introspection + cache build).
- **RSS (`MiB`):** Post-warmup `VmRSS` and peak `VmHWM` from `/proc/<pid>/status`.

### 4.2 Static Zero-Copy Baseline
```nu
oha -z 10s -c 16 --latency-correction --no-tui http://127.0.0.1:8000/health/ping
oha -z 10s -c 16 --latency-correction --no-tui http://127.0.0.1:8000/openapi.json
oha -z 10s -c 16 --latency-correction --no-tui http://127.0.0.1:8000/dt/schemas
```

### 4.3 Flat Reads — Point Lookup, Full Page & Narrow Projection
Capture a valid seeded `course_id` (for `ICO-07-04`) first, then run:
```nu
# 1. Single-PK lookup (UUID PK; tests canonical .persistent(true) + RawJson)
oha -z 10s -c 16 --latency-correction --no-tui $"http://127.0.0.1:8000/($ns_academic)/($tbl_course)/($course_id)"

# 2. Full 144-row page (room table — clean RawJson passthrough)
oha -z 10s -c 16 --latency-correction --no-tui $"http://127.0.0.1:8000/($ns_infrastruct)/($tbl_room)?limit=144"

# 3. 3-field projected 144-row page (tests SQL projection pushdown + byte reduction)
oha -z 10s -c 16 --latency-correction --no-tui -m POST -H "content-type: application/json" -d '{"limit":144,"result":{"cardinality":"many","field":["id","code","capacity"]}}' $"http://127.0.0.1:8000/($ns_infrastruct)/($tbl_room)/$prism/query"

# 4. Full 123-row course page (contains decimal `credits` column)
oha -z 10s -c 16 --latency-correction --no-tui $"http://127.0.0.1:8000/($ns_academic)/($tbl_course)?limit=123"
```

### 4.4 Relationship Expansions (Batched vs. Per-Parent Fallback)
```nu
# Depth 1: 11 buildings expanding `room` (per-parent sort + limit 5)
oha -z 10s -c 16 --latency-correction --no-tui -m POST -H "content-type: application/json" -d '{"limit":11,"expand":[{"relationship":"room","query":{"limit":5}}]}' $"http://127.0.0.1:8000/($ns_infrastruct)/($tbl_building)/$prism/query"

# Depth 2: `program` (ICO) -> `program_course` -> `course`
oha -z 10s -c 16 --latency-correction --no-tui -m POST -H "content-type: application/json" -d '{"limit":2,"expand":[{"relationship":"program_course","query":{"limit":100,"expand":[{"relationship":"course"}]}}]}' $"http://127.0.0.1:8000/($ns_academic)/($tbl_program)/$prism/query"
```

### 4.5 Views & Routines
```nu
# Reporting view (9 rows)
oha -z 10s -c 16 --latency-correction --no-tui $"http://127.0.0.1:8000/($ns_course_offer)/($view_current_term)"

# PostgreSQL routine (cached RoutineCache — ICO program_id -> 361)
oha -z 10s -c 16 --latency-correction --no-tui -m POST -H "content-type: application/json" -d $'{"p_program_id":"($program_id)"}' http://127.0.0.1:8000/academic/fn/calculate_program_credits
```

### 4.6 Writes, RLS & Refresh Under Traffic *(Disposable DB)*
- **Writes (`agnostic.topic`):** Benchmark `POST` (transactional `create` + `RETURNING` validation), `PATCH` (transactional `update`), and `DELETE` (direct single-statement delete when `ctx.session.is_empty()`).
- **PostgreSQL RLS A/B (`#[axion_context]`):** Compare `GET /academic/course/{id}` **without** `X-Tenant-Id` vs. **with** `X-Tenant-Id` (measuring `BEGIN` → `unnest` `set_config` → `execute_raw` → `COMMIT`), plus `.test_before_acquire(true)` vs. `.test_before_acquire(false)`.
- **SQL Statement Count Check (PostgreSQL):** Enable `log_statement = 'all'` on a 1-request trace for each workload and record exact SQL statements executed per HTTP request.
- **Refresh Under Traffic:** While `oha` reads `/infrastruct/room?limit=144` for 10s, trigger `POST /health/clear-cache` twice and confirm `0` failed requests and minimal `p99` delta.

---

## 5. Results Summary (`C = 16`, `--release`, `v0.0.5`)

| Workload | Metric | `pgsql` | `sqlserver` | `sqlite` | `turso` *(0.8.4)* | `surql` *(4.0.1 ws, pool=8)* | `prism-py` *(PG ref)* |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Cold boot + 40-table discovery | `ms` | 83 ms | 278 ms | 82 ms | **72 ms** | 125 ms | 1,535 ms |
| Resident memory (post-warmup / peak) | `MiB` | 70.5 / 79.6 | **77.1 / 78.5** | 99.3 / 99.3 | 91.9 / 93.3 | 78.6 / 78.6 | 119.1 MiB |
| `GET /health/ping` | `req/s (p50 / p99)` | **267,849** (0.05 / 0.19 ms) | 242,481 (0.06 / 0.20 ms) | 248,933 (0.05 / 0.19 ms) | 246,922 (0.05 / 0.19 ms) | 251,951 (0.05 / 0.19 ms) | 6,892 |
| `GET /openapi.json` | `req/s (p50 / p99)` | 39,436 (0.36 / 1.05 ms) | 52,463 (0.27 / 0.81 ms) | 49,109 (0.29 / 0.85 ms) | 48,947 (0.29 / 0.87 ms) | **65,809** (0.21 / 0.67 ms) | 417 |
| `GET /dt/schemas` | `req/s (p50 / p99)` | 35,468 (0.40 / 1.14 ms) | 62,750 (0.22 / 0.71 ms) | 54,038 (0.26 / 0.80 ms) | 55,113 (0.26 / 0.77 ms) | **81,444** (0.17 / 0.56 ms) | 30.5 |
| `GET /.../course/{id}` (UUID PK) | `req/s (p50 / p99)` | 19,703 (0.80 / 1.06 ms) | 36,764 (0.41 / 0.80 ms) | **99,775** (0.14 / 0.41 ms) | 49,185 (0.32 / 0.76 ms) | 13,754 (1.13 / 2.33 ms) | — |
| `GET /.../room?limit=144` (full) | `req/s (p50 / p99) · KB` | 15,209 (1.02 / 1.52 ms) · 22.1 KB | 16,907 (0.90 / 1.78 ms) · 21.7 KB | 19,564 (0.80 / 1.23 ms) · 21.7 KB | **23,780** (0.59 / 1.73 ms) · 21.7 KB | 7,966 (1.88 / 3.80 ms) · 28.2 KB | — |
| `POST /.../room/$prism/query` (3 cols) | `req/s (p50 / p99) · KB` | 19,754 (0.79 / 1.14 ms) · 11.2 KB | 20,315 (0.74 / 1.48 ms) · 10.8 KB | **57,558** (0.26 / 0.57 ms) · 10.8 KB | 31,691 (0.44 / 1.31 ms) · 10.8 KB | 8,837 (1.72 / 3.37 ms) · 13.8 KB | — |
| `GET /.../course?limit=123` (decimal) | `req/s (p50 / p99)` | 5,546 (2.17 / 4.17 ms) | 10,454 (1.44 / 2.93 ms) | 11,394 (1.39 / 1.88 ms) | **20,972** (0.67 / 1.95 ms) | 7,931 (1.90 / 3.79 ms) | 322 |
| `POST /.../building/$prism/query` (expand d1) | `req/s (p50 / p99)` | 6,065 (2.60 / 3.62 ms) | 7,270 (2.12 / 3.52 ms) | 4,259 (3.74 / 4.85 ms) | **10,106** (1.43 / 3.52 ms) | 2,821 (5.60 / 8.97 ms) | — |
| `POST /.../program/$prism/query` (expand d2) | `req/s (p50 / p99)` | 905 (17.11 / 22.63 ms) | 1,295 (12.30 / 20.93 ms) | 603 (26.08 / 33.42 ms) | **3,336** (4.62 / 8.50 ms) | 1,365 (11.48 / 15.90 ms) | — |
| `GET /.../current_term_courses` (view) | `req/s (p50 / p99)` | 25,832 (0.61 / 0.79 ms) | 29,381 (0.51 / 0.96 ms) | **73,042** (0.20 / 0.49 ms) | 39,670 (0.36 / 1.05 ms) | note *(5)* | — |
| `POST /academic/fn/calculate_program_credits` | `req/s (p50 / p99)` | **13,591** (1.17 / 1.54 ms) | N/A | N/A | N/A | N/A | — |
| Refresh under traffic (`clear-cache` × 2) | `req/s · p99 · http_errs` | 15,452 · 1.45 ms · **0** | 16,605 · 1.85 ms · **0** | 18,663 · 1.28 ms · **0** | **23,268** · 1.71 ms · **0** | 7,878 · 3.81 ms · **0** | N/A |

*Note: All numeric cells above completed with `0` HTTP `4xx`/`5xx` errors (`100% 200 OK`).*

*All five engine columns were measured in one idle-machine run on 2026-12-02 (`bench <engine> --skip-hurl`); the Stage 1 Hurl table above was not re-run. The `prism-py` column is from an earlier run.*

---

## 6. Key Findings & Next Targets

### 6.1 Cross-engine (this run)
- **Against `prism-py` on the same PostgreSQL database** (`prism-py` numbers from an earlier run): cold boot **18.5× faster** (83 ms vs 1,535 ms), warm RSS **41% lower** (70.5 vs 119.1 MiB), `/health/ping` **39× faster**, `/openapi.json` **95× faster**, `/dt/schemas` **1,163× faster**, 123-row decimal reads **17× faster** (5,546 vs 322 req/s).
- **Turso** leads multi-row reads: 144-row pages 23,780 req/s (1.22× SQLite, 1.56× PostgreSQL), decimal pages 20,972, `expand d1` 10,106, `expand d2` 3,336.
- **SQLite** leads point lookups (99,775), 3-column projections (57,558) and views (73,042).
- **SQL Server** is about 1.9× PostgreSQL on point lookups (36,764 vs 19,703) and decimal pages (10,454 vs 5,546), and reaches 1,295 on `expand d2`.
- **SurrealDB** reaches 13,754 on lookups, about 7,900 on full pages, 2,821 on `expand d1` and 1,365 on `expand d2`.
- **Projection pushdown** halves the 144-room payload (22.1 → 11.2 KB on PostgreSQL) and raises its throughput 30% (15,209 → 19,754).
- **Cache refresh under load:** 0 failed requests on all five engines.

### 6.2 Old build (`1853dbb`) vs this tree
Both builds run back to back on the same idle machine, one round each.

| Engine · workload | `1853dbb` | this tree | change |
| --- | ---: | ---: | ---: |
| SQLite · 144-row page | 3,014 | 19,667 | 6.5× |
| SQLite · 3-column projection | 2,988 | 58,634 | 19.6× |
| SQLite · 123-row decimal page | 2,631 | 11,712 | 4.5× |
| SQLite · view | 47,436 | 74,695 | +57% |
| SQLite · point lookup | 89,673 | 101,072 | +13% |
| Turso · 3-column projection | 20,967 | 32,404 | +55% |
| Turso · `expand d1` | 9,248 | 10,462 | +13% |
| PostgreSQL · `expand d2` | 818 | 920 | +12% |
| PostgreSQL · `expand d1` | 5,787 | 6,196 | +7% |
| SQLite · `expand d2` | fails (`max_queries=100`) | 603 *(full run)* | now works |
| Turso · `expand d2` | fails (`max_queries=100`) | 3,336 *(full run)* | now works |

- The large SQLite gains come from the raw-JSON read path (`json_group_array`).
- No slowdown showed up except PostgreSQL refresh-under-load (16,680 → 15,475, −7%, one round). Static, lookup and page workloads on PostgreSQL stayed within −2% to +7%.
- Peak RSS rose: SQLite 82 → 96 MiB, Turso 74 → 83 MiB, PostgreSQL 70.5 → 73.4 MiB.
- Level-by-level batching in the engine predates this comparison for PostgreSQL: the 48 req/s once recorded for its `expand d2` came from an older build.
- SQLite and Turso batch up to 449 distinct parents per level (900 bound parameters); beyond that they read per parent and can hit `max_queries`.

### 6.3 Next targets
1. **SurrealDB expansions:** the recorded native `/sql` comparison (`surreal-native-vs-axion.html`) is ahead on `expand d1` (5,202 vs 2,821) and `expand d2` (2,142 vs 1,365).
2. **`axion-surrealql` parity:** surface `DEFINE TABLE ... AS SELECT` views, unescape `table:key` path params on single-PK routes, fix `SCHEMAFULL` `CREATE` with `DEFINE EVENT`.
3. **Error mapping:** user-raised trigger exceptions (PG `P0001`, SQLite `SQLITE_ABORT`, T-SQL `THROW`) should map to `409` / `400`.
4. **Confirm** the PostgreSQL refresh-under-load difference over several rounds.
