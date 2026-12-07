# Axion verification against the five A-Hub engines

## Packaged follow-up

The Linux x64 Axion 0.0.6 all-driver build passed A-Hub's native workflow and persistence checks on all five engines. The Rust CLI and installed Go, TypeScript, Python, and C# packages passed **25 of 25 engine and language combinations**, covering **1,110 HTTP requests**. SurrealDB passed programmatic startup with its namespace and database configured. The SQL Server topic cycle still returned `409` and restored the topic data, and the run produced no rollback error `3903`.

| Engine | Native A-Hub | HTTP across the five languages | gRPC verification | Production rehearsal and remaining gaps |
| --- | --- | --- | --- | --- |
| PostgreSQL | Pass | 5/5 · 230 requests | Health, reflection, typed reads, writes, and access boundaries | Passed TLS, two-tenant isolation, and mixed-load recovery at 200 requests per second. |
| SQL Server | Pass | 5/5 · 220 requests | Health, reflection, and typed reads | Rollback and session reuse passed. Production rehearsal is pending. Axion does not expose SQL Server stored routines. |
| SQLite | Pass | 5/5 · 220 requests | Health, reflection, and typed reads | Local file persistence passed. Concurrent write load and Axion recovery under load remain unverified. |
| Turso | Pass | 5/5 · 220 requests | Health, reflection, and typed reads | Local file persistence passed. Hosted or sync deployments and recovery under load remain unverified. |
| SurrealDB | Pass | 5/5 · 220 requests | Health, reflection, and typed reads | Keyset pagination is unavailable and conditional writes return `501`. A rejected schedule overlap returned `500` and preserved the stored rows. Production rehearsal is pending. |

The standalone A-Hub gRPC suite passed health, reflection, and graph checks on every engine. Its client then failed to encode a pagination request with `order_by` because the current `ListRequest` uses `sort`. Direct calls to the generated course services returned `CALC-01` for a matching filter and an empty result for a missing code on all five engines. [EngineService contract](src/axion-core/axion-grpc/proto/axion/v1/engine.proto)

The PostgreSQL rehearsal sustained 200.09 requests per second with zero steady-state errors. The deliberate database outage returned HTTP `503` and gRPC `UNAVAILABLE`. Readiness returned in 0.525 seconds from the database restart command and 1.016 seconds from the Axion restart command. All 8,374 acknowledged writes were preserved, and a retry using the same ID did not duplicate the row. The same packaged server executable was used for the A-Hub run and the PostgreSQL rehearsal. [Verification commands](tests/bindings/README.md) · [Driver capabilities](docs/drivers.md)

## Original source audit

I built Axion 0.0.6 from an isolated snapshot of commit `4a79d37a0675c641ce5b35eeb91cc47368987f0d` with the local source changes present when testing began. The build enabled PostgreSQL, SQLite, SQL Server, SurrealDB, Turso, remote schema export, and gRPC. A-Hub supplied temporary databases and the external Hurl contract. The audit used a temporary source snapshot and disposable database storage. The evidence links point to the captured test output. [Architecture at test start](/tmp/axion-audit-current.9GWPe9/source/ARCHITECTURE.md) · [Previous bindings audit](/tmp/axion-audit-current.9GWPe9/source/BINDINGS_AUDIT.md)

## Launch and binding matrix

Pass means startup, the A-Hub Hurl suite, and process shutdown succeeded. The language columns use the current source bindings' programmatic startup APIs with the same all-driver binary.

| Database | CLI `serve --config` | CLI `full` | Go | TypeScript | Python | C# |
| --- | --- | --- | --- | --- | --- | --- |
| PostgreSQL | Pass | Pass | Pass | Pass | Pass | Pass |
| SQLite | Pass | Pass | Pass | Pass | Pass | Pass |
| SQL Server | Pass | Pass | Pass | Pass | Pass | Pass |
| SurrealDB | Pass | Pass with namespace and database | Blocked | Blocked | Blocked | Blocked |
| Turso | Pass | Pass | Pass | Pass | Pass | Pass |

Across the main matrix and the SurrealDB follow-up launch tests, **31 HTTP runs passed all 1,376 Hurl requests**. All 62 circular scenarios restored their topic snapshots. All five databases still matched the 17 seeded tables after the HTTP tests. [Launch results](/tmp/axion-audit-current.9GWPe9/matrix.jsonl) · [Fixture and HTTP run log](/tmp/axion-audit-current.9GWPe9/matrix.log)

## Differences from the previous audit

- **SurrealDB foreground starts now work.** Rust `axion full` passed with `--namespace a_hub --database a_hub` and also with `AXION_SURREAL_NAMESPACE` and `AXION_SURREAL_DATABASE`. All four language bindings' foreground launchers passed when given the two CLI flags. The control run with neither setting exited with `invalid_config`. [Current full command](/tmp/axion-audit-current.9GWPe9/source/src/axion-cli/src/commands/full.rs) · [Configuration error control](/tmp/axion-audit-current.9GWPe9/surql.full_missing_namespace.stdout)
- **SurrealDB programmatic starts remain blocked in all four bindings.** Their startup APIs cannot supply the required namespace and database to the config they generate. Go, TypeScript, Python, and C# all exited reporting that `database.namespace` is required. The explicitly configured CLI passed on the same database. [Go constructor](/tmp/axion-audit-current.9GWPe9/source/bindings/go/axion.go) · [TypeScript constructor](/tmp/axion-audit-current.9GWPe9/source/bindings/typescript/src/index.ts) · [Python constructor](/tmp/axion-audit-current.9GWPe9/source/bindings/python/src/axion/__init__.py) · [C# constructor](/tmp/axion-audit-current.9GWPe9/source/bindings/dotnet/Axion.Core/GeneratedApi.cs)
- **The source bindings can use more drivers than their public packaging exposes.** SQLite and Turso passed from all four source bindings with the all-driver CLI. TypeScript and Python still declare only `postgres` and `mssql` as driver choices. The Go, npm, and wheel build recipe selects PostgreSQL and SQL Server. The tested .NET source can use a custom CLI, while the NuGet recipe builds an SQL Server package. These packaging observations come from the recipes. The audit used source bindings and did not rebuild distributable packages. [Shared package recipe](/tmp/axion-audit-current.9GWPe9/source/bindings/pack.sh) · [.NET package recipe](/tmp/axion-audit-current.9GWPe9/source/bindings/dotnet/pack.sh)
- **The SQL Server rollback warning persists.** All six SQL Server launch paths returned the expected HTTP `409` for a topic cycle and restored the topic data. Each logged `Operation rollback failed` with SQL Server error `3903`, because the trigger had already ended the transaction. The session recovered and the HTTP suite passed. [SQL Server CLI log](/tmp/axion-audit-current.9GWPe9/sqlserver.serve.stderr) · [Rollback implementation](/tmp/axion-audit-current.9GWPe9/source/src/axion-drivers/axion-mssql/src/transaction.rs)

## Observed differences across database engines

The REST probes below used `serve --config` with ETags enabled. Every engine served OpenAPI 3.1.0 and schema contract 1.1, returned `304` for a matching `If-None-Match`, and served the legacy query route with `Deprecation: true`.

| Database | `CALC-01` credits on the wire | Graph resources | Graph relationships | Discovered routines | Cursor request | Write with stale `If-Match` |
| --- | --- | ---: | ---: | ---: | --- | --- |
| PostgreSQL | JSON string `"7"` | 60 | 44 | 30 | `200`, next cursor | `412` |
| SQLite | JSON number `7` | 72 | 44 | 0 | `200`, next cursor | `412` |
| SQL Server | JSON decimal string with 36 fractional zeros | 60 | 44 | 0 | `200`, next cursor | `412` |
| SurrealDB | JSON string `"7"` | 42 | 43 | 60 | `422 invalid_argument` | `501` |
| Turso | JSON number `7` | 70 | 44 | 0 | `200`, next cursor | `412` |

The credit value is numerically equal in all five. Consumers still see two JSON types and different string scales. Metadata differs because the engine ports expose different views, routines, and helper objects. In particular, SurrealDB publishes two `internal__` tables in its graph. SQL Server's discovered routine count remains zero even with A-Hub routines installed, consistent with the architecture's SQL Server roadmap. SurrealDB's cursor and conditional-write responses match the documented driver capability differences, and the rejected conditional write left its test row unchanged on every engine. [REST probe values](/tmp/axion-audit-current.9GWPe9/matrix.jsonl) · [SurrealDB graph](/tmp/axion-audit-current.9GWPe9/surql.graph.json) · [Architecture and driver capabilities](/tmp/axion-audit-current.9GWPe9/source/ARCHITECTURE.md)

## gRPC and generated clients

- gRPC health returned `SERVING` and reflection returned the Axion services on all five engines. The 16 successful programmatic binding starts also reported usable gRPC URLs.
- Each generated, typed course-list RPC returned `CALC-01` with the matching filter and an empty successful response for an unknown code. The service names follow the engine namespaces. PostgreSQL and SQL Server used `AcademicService`, SQLite and Turso used `MainService`, and SurrealDB used `AHubService`. An unknown service in the unary health check returned `NOT_FOUND`, as specified by gRPC. [gRPC probe log](/tmp/axion-audit-current.9GWPe9/grpc-data.log) · [gRPC health protocol](https://github.com/grpc/grpc-proto/blob/master/grpc/health/v1/health.proto)
- The TypeScript declarations, TypeScript client, C# client, and Protobuf output generated and passed `generate --check` against all five graphs. The TypeScript and C# outputs also compiled. The Axion CLI and selected core crates passed 45 Rust tests. The five driver suites added 35 passing tests and one explicitly ignored PostgreSQL test that requires its own database. [Generated files](/tmp/axion-audit-current.9GWPe9/generated) · [CLI test log](/tmp/axion-audit-current.9GWPe9/cli-tests.log) · [Core test log](/tmp/axion-audit-current.9GWPe9/core-tests.log) · [Driver test log](/tmp/axion-audit-current.9GWPe9/driver-tests.log)

## Architecture document drift

The architecture snapshot at the start of the audit listed 11 crates and Turso SDK 0.7.2. The tested workspace has 12 crates with `axion-grpc`, and its lockfile resolves Turso 0.8.4. [Workspace manifest](/tmp/axion-audit-current.9GWPe9/source/Cargo.toml) · [Dependency lockfile](/tmp/axion-audit-current.9GWPe9/source/Cargo.lock)

## Scope

The audit tested the prepared fixtures and observable Axion contracts. Package recipes were inspected, and the test binaries and binding probes were built from the source snapshot. Benchmark claims and the full driver-feature matrix were outside this run.
