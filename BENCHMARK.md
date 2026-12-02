# Axion v0.0.5 — Cross-Database Benchmark & Parity Runbook (`BENCHMARK.md`)

> **Target Workspace:** `/home/yrrrrrf/Documents/lab/code/rust/axion`
> **Fixture Suite:** `/home/yrrrrrf/Downloads/ahub-test-server` (5 engines sharing the exact same 40-table, 20-view, deterministic-seed `a_hub` academic database)
> **Goal:** Prove 100% HTTP/Prism 1.1 parity across all 5 Axion drivers (**PostgreSQL**, **SQL Server**, **SQLite**, **Turso**, **SurrealDB**) via Hurl first, then measure real saturation throughput, tail latency (`p50`/`p95`/`p99`), SQL statement count, payload bytes, cold boot, and RSS via `oha`.

---

## 1. Environment & Methodology Contract

Record these values for every published run:

| Field | Value |
| --- | --- |
| CPU / RAM / OS | *(fill in: `lscpu`, `free -h`, `uname -a`)* |
| Rust toolchain | *(fill in: `rustc --version`)* |
| Axion git SHA & profile | *(fill in: `git rev-parse --short HEAD`, `--release --all-features`)* |
| `ahub-test-server` baseline | 40 tables, 20 views, seeded counts `[144, 123, 25, 141, 25, 9, 65, 361]` |
| Server logging | `RUST_LOG=error` (access logs off) |
| Load generator | `oha --latency-correction --no-tui` (`C = 16` and `C = 64`, 10s per workload) |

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
| `01_health_meta.hurl` | ⬜ | ⬜ | ⬜ | ⬜ | ⬜ |
| `02_seed_reads.hurl` (`144/123/141/9`, `ICO-07-04`, `decimal` string, `404`) | ⬜ | ⬜ | ⬜ | ⬜ | ⬜ |
| `03_prism_query_expand.hurl` (3-field projection, `one` + `422`, `expand`) | ⬜ | ⬜ | ⬜ | ⬜ | ⬜ |
| `04_crud_lifecycle.hurl` (`201 → 200 → 200 → 409 → 204 → 404`) | ⬜ | ⬜ | ⬜ | ⬜ | ⬜ |
| `05_circular.hurl` (cycle rejection + rollback) | ⬜ | ⬜ | ⬜ | ⬜ | ⬜ |
| `06_pg_rls_routines.hurl` (`/fn/*` = `65` / `361` + RLS isolation) | ⬜ | N/A | N/A | N/A | ⬜ *(opt)* |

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

## 5. Results Summary (`C = 16`, `--release`)

| Workload | Metric | `pgsql` | `sqlserver` | `sqlite` | `turso` | `surql` | `prism-py` *(PG ref)* |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Cold boot + 40-table discovery | `ms` | — | — | — | — | — | 1,535 ms |
| Resident memory (post-warmup / peak) | `MiB` | — | — | — | — | — | 119.1 MiB |
| `GET /health/ping` | `req/s (p50 / p99)` | — | — | — | — | — | 6,892 |
| `GET /openapi.json` | `req/s (p50 / p99)` | — | — | — | — | — | 417 |
| `GET /dt/schemas` | `req/s (p50 / p99)` | — | — | — | — | — | 30.5 |
| `GET /.../course/{id}` (UUID PK) | `req/s (p50 / p99)` | — | — | — | — | — | — |
| `GET /.../course/{id}` (+ RLS) | `req/s (p50 / p99)` | — | — | N/A | N/A | — | N/A |
| `GET /.../room?limit=144` (full) | `req/s (p50 / p99) · KB` | — | — | — | — | — | — |
| `POST /.../room/$prism/query` (3 cols) | `req/s (p50 / p99) · KB` | — | — | — | — | — | — |
| `GET /.../course?limit=123` (decimal) | `req/s (p50 / p99)` | — | — | — | — | — | 322 |
| `POST /.../building/$prism/query` (expand d1) | `req/s (p50 / p99) · SQLs` | — | — | — | — | — | — |
| `POST /.../program/$prism/query` (expand d2) | `req/s (p50 / p99) · SQLs` | — | — | — | — | — | — |
| `GET /.../current_term_courses` (view) | `req/s (p50 / p99)` | — | — | — | — | — | — |
| `POST /academic/fn/calculate_program_credits` | `req/s (p50 / p99)` | — | — | N/A | N/A | — | — |
| `POST /.../topic` (write) | `req/s (p50 / p99)` | — | — | — | — | — | — |
| `DELETE /.../topic/{id}` (delete) | `req/s (p50 / p99)` | — | — | — | — | — | — |
| Refresh under traffic (`clear-cache`) | `errors · p99` | — | — | — | — | — | N/A |

---

## 6. Key Findings & `v0.0.6` Optimization Targets

*(Fill in after completing Stage 1 + Stage 2 across all 5 engines:)*
- **Fastest embedded vs. networked read paths:** …
- **Projection pushdown savings (full vs. 3-field payload bytes & RPS):** …
- **Expansion scaling (Postgres `traverse_batch` SQL count vs. per-parent fallback on SQLite/Turso/SurrealQL/MSSQL):** …
- **Next `v0.0.6` priorities:** Full-frontier BFS batching across depth ≥ 2, `traverse_batch` for SQLite/Turso/MSSQL/SurrealQL, and shaped-path projection pushdown.
