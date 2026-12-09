# Axion CLI Reference (`axion`)

The `axion` binary (`src/axion-cli`) serves databases over HTTP and gRPC, inspects schemas, exports `SchemaGraph` snapshots, and generates typed client declarations offline.

---

## 1. Subcommands

| Command | Requires Feature | Purpose |
| --- | --- | --- |
| `axion serve` | `serve` + driver (`grpc` for `--grpc-bind`) | Start a standalone HTTP (and optionally gRPC) server from `axion.toml` or `.json`. |
| `axion full` | `serve` + driver (`grpc` for `--grpc-bind`) | Start a server from `.env` / environment variables with full docs & reporting defaults. |
| `axion generate` | *(always enabled)* | Generate TypeScript, client, C#, Protobuf (`.proto` + lockfile), settings schema, or launcher contract offline. |
| `axion schema export` | `remote` | Fetch and validate `GET /dt/graph` from a running Axion server. |
| `axion db check` | `serve` + driver | Validate config, connect to the database, and run a liveness ping. |
| `axion db inspect` | `serve` + driver | Connect and print discovered schema metadata (or `--json` for contract 1.1). |

---

## 2. `axion serve`

```bash
# HTTP only
axion serve --config axion.toml --bind 127.0.0.1:3000

# HTTP + gRPC sharing one Engine & DB pool, with persistent ProtoLock
axion serve \
  --config axion.toml \
  --bind 127.0.0.1:3000 \
  --grpc-bind 127.0.0.1:50051 \
  --proto-lock proto/axion-proto.lock.json
```

### Configuration File (`axion.toml` or `*.json`)

```toml
[server]
bind = "127.0.0.1:3000"
grpc_bind = "127.0.0.1:50051"          # optional; requires `--features grpc`
proto_lock = "proto/axion-proto.lock.json"  # optional; persisted on startup & ReloadCache

[database]
driver = "postgres"                    # sqlite | postgres | turso | surrealql | mssql
url_env = "AXION_DATABASE_URL"         # specify exactly one of `url` or `url_env`
schemas = ["public"]                   # optional; omit to discover all non-system schemas
# namespace = "prod"                   # required for surrealql
# database = "app"                     # required for surrealql
# max_connections = 16                 # optional pool settings (postgres, sqlite, mssql)
# min_connections = 2
# acquire_timeout_secs = 10
# idle_timeout_secs = 300
# test_before_acquire = true

[api]
title = "My API"
cors = true
# See bindings/dotnet/settings.schema.json for all supported [api] keys
```

Use `exclude_resources` under `[api]` to keep database helpers out of REST and gRPC. For example, an A-Hub SurrealDB configuration can hide the scheduling guard and the intermediate reporting view while leaving them available to database triggers and routines.

```toml
[api]
exclude_resources = ["a_hub.internal__schedule_slot", "a_hub.internal__room_totals"]
```

The [A-Hub test config](../tests/fixtures/ahub-surrealdb.toml) runs both listeners with this policy.

**Precedence:** CLI flags (`--bind`, `--grpc-bind`, `--proto-lock`, `--log-level`) override config file values, which override `GeneratedOptions::default()`.

---

## 3. `axion full`

Designed for quick local runs and the polyglot binding examples:

```bash
axion full .env --driver postgres --listen 127.0.0.1:8000 --grpc-bind 127.0.0.1:50051
axion full --driver surrealql --namespace prod --database app --grpc-bind 127.0.0.1:50051
```

Key environment variables recognized by `axion full`:
- `AXION_DRIVER` (`postgres`, `mssql`, `sqlite`, `turso`, `surrealql`)
- `DATABASE_URL` (or driver-specific `POSTGRES_*`, `MSSQL_*`, `DB_*` variables)
- `AXION_SCHEMAS` (comma-separated)
- `AXION_LISTEN`, `AXION_GRPC_BIND`, `AXION_PROTO_LOCK`
- `AXION_SURREAL_NAMESPACE` / `SURREAL_NS`, `AXION_SURREAL_DATABASE` / `SURREAL_DB`
- `RUST_LOG`

---

## 4. `axion generate`

```bash
# TypeScript declarations & typed HTTP client
axion generate --graph axion.schema.json --target typescript --out src/axion.d.ts
axion generate --graph axion.schema.json --target client     --out src/axion-client.ts

# C# declarations
axion generate --graph axion.schema.json --target csharp     --out Data/Axion.g.cs

# Protobuf3 schema + wire-stability lockfile
axion generate --graph axion.schema.json --target proto \
  --out proto/schema.proto \
  --proto-lock proto/axion-proto.lock.json

# CI drift check (exits 3 if output or lockfile is stale)
axion generate --graph axion.schema.json --target proto \
  --out proto/schema.proto \
  --proto-lock proto/axion-proto.lock.json \
  --check
```

Other targets: `settings-schema`, `csharp-options`, `launcher-contract` (these take no `--graph`).

---

## 5. Launcher Protocol (`--ready-json` & `--exit-on-stdin-close`)

Language bindings (`.NET`, `TypeScript`, `Python`, `Go`, and `Kotlin`) spawn `axion serve --ready-json --exit-on-stdin-close`:
- Emits a single-line JSON `ready` event on stdout once bound:
  ```json
  {"event":"ready","protocol_version":1,"version":"0.0.6","driver":"postgres","url":"http://127.0.0.1:41234","grpc_url":"http://127.0.0.1:41235"}
  ```
  (`grpc_url` is included whenever gRPC is enabled.)
- Shuts down both HTTP and gRPC cleanly on `SIGINT`, `SIGTERM`, or stdin EOF.
- See [bindings/_shared/README.md](../bindings/_shared/README.md) for the full contract.
