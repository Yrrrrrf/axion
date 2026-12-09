# `axion-grpc` — Technical Reference & Usage Guide

> **One-liner:** Standalone, driver-agnostic gRPC transport (`src/axion-core/axion-grpc`) and Protobuf3 schema compiler (`axion_db::proto` + `axion generate --target proto`) that serve both a dynamic GraphQL-like `EngineService` (Layer 1) and zero-codegen binary Protobuf services per schema (Layer 2), plus `grpc.health.v1` and `grpc.reflection.v1`, over any Axion `Engine`.

---

## 1. Crate Topology & Dependency Boundaries

```text
axion/
└── src/
    ├── axion/                            # Facade: opt-in `grpc` feature re-exports `axion_grpc`
    ├── axion-cli/                        # `axion generate --target proto [--proto-lock <PATH>] [--check]`
    ├── axion-codegen/                    # `Target::Proto`, `generate_proto_with_lock`
    └── axion-core/
        ├── axion-db/src/
        │   ├── proto.rs                  # Shared `ProtoPlan` + `ProtoLock`/`EnumLock` IR (ZERO tonic/prost/tokio deps)
        │   ├── exposure.rs               # Shared HTTP/gRPC `ExposurePolicy` & `expose_graph`
        │   └── cursor.rs                 # Shared keyset cursor, sort, and filter parsing (`in` / `notin`, etc.)
        ├── axion-server/                 # Axum HTTP/REST + OpenAPI runtime (untouched when `grpc` is off)
        └── axion-grpc/                   # Standalone `tonic` 0.14 + `prost` 0.14 gRPC runtime
            ├── proto/axion/v1/engine.proto
            └── src/
                ├── lib.rs                # Public API re-exports
                ├── server.rs             # `GrpcServer`, `GrpcGeneration`, `ArcSwap` hot reload, readiness cache
                ├── options.rs            # `GrpcOptions`, `ExposurePolicy` re-export, auth/context hooks, `proto_lock_path`
                ├── error.rs              # `ErrorCode` / `EngineError` -> `tonic::Status` + `axion-error-code`
                ├── cursor.rs             # Thin gRPC wrapper around `axion_db::cursor`
                ├── engine_service.rs     # Layer 1: `axion.v1.EngineService` + `EngineServiceClient<T>`
                ├── dynamic.rs            # Layer 2: `DynamicTypedRouter` + `RawBytesCodec`
                ├── wire.rs               # Layer 2: binary Protobuf3 wire encoder/decoder (`WireSchema`)
                ├── descriptor.rs         # Live `prost_types::FileDescriptorSet` builder (verified against `protoc` in tests)
                ├── health.rs             # `grpc.health.v1.Health` (`Check`, live `Watch` transitions, `HealthClient<T>`)
                └── reflection.rs         # `grpc.reflection.v1.ServerReflection` (`ServerReflectionInfo`)
```

**Invariants:**
- `axion-db` and `axion-server` have **zero** `tonic` or `prost` dependencies (`cargo check --no-default-features -p axion` compiles neither).
- `axion-grpc` requires **no `protoc` binary** at compile time or runtime.
- One copy of the Protobuf schema and field-number rules lives in `axion_db::proto`, so offline `axion generate --target proto`, runtime Layer 2 binary framing, and `grpc.reflection.v1` descriptors can never drift.
- Every database driver (`postgres`, `sqlite`, `turso`, `surrealql`, `mssql`) works over gRPC automatically through `axion_db::engine::Engine`.

---

## 2. Two Runtime Layers Side-by-Side

Both layers are enabled by default on `GrpcOptions` and share one atomic `ArcSwap<GrpcGeneration>` snapshot:

### Layer 1: Dynamic `axion.v1.EngineService` (`engine_service.rs`)
Fixed contract (`proto/axion/v1/engine.proto`) with a built-in Rust `EngineServiceClient<T>` for runtime/ad-hoc queries, generic workers, and multi-hop traversals:

| RPC | Purpose |
| --- | --- |
| `GetGraph` | Returns the published `SchemaGraph` wire JSON (`Bytes`) and SHA-256 `revision`. |
| `ReloadCache` | Re-introspects the database and atomically swaps `ArcSwap<GrpcGeneration>` (requires `authorize_admin` if set). |
| `List` | Filtered, sorted, offset- or keyset-paginated (`cursor` → `next_cursor`) collection read; preserves `HttpResult::RawJson` zero-parse passthrough. |
| `StreamList` | Server-streaming `stream RecordChunk` for large result sets. |
| `Get` | Single-record lookup by scalar key, `{ col: val }` object, or full `RecordRef` JSON. |
| `Create` | Insert a record and return the normalized created row. |
| `Update` | Partial update by identity with explicit `unset` support. |
| `Delete` | Delete by identity and return `deleted` count. |
| `Query` | Full portable `QuerySpec` execution: arbitrary runtime filter trees, sparse `projection`, and multi-hop `expand` graph traversals in one round-trip. |
| `Invoke` | Calls PostgreSQL `/fn/*`, `/proc/*`, and SurrealDB `fn::*` routines (honoring `include_extension_routines`, `include_restricted_routines`, and `GrpcExposurePolicy`). |

### Layer 2: Schema-Compiled Typed Services (`dynamic.rs` + `wire.rs`)
For every namespace with exposed resources or routines, `ProtoPlan` synthesizes `<Namespace>Service` in package `axion.generated` (configurable via `GrpcOptions::proto_package`):

- **Per readable resource `<Res>`** (named via `axion_db::naming::TypeNames`):
  - `List<Res>(AxionListQuery) returns (<Row>ListResponse)`
  - `StreamList<Res>(AxionListQuery) returns (stream <Row>)`
  - `Get<Res>(<Identity>) returns (<Row>)` *(when addressable)*
  - `Create<Res>(<Create>) returns (<Row>)` *(when `create` is supported)*
  - `Update<Res>(<Update>) returns (<Row>)` *(when addressable & `update` is supported; carries `identity`, optional writable columns, and `repeated string unset` when `unset_fields` is supported)*
  - `Delete<Res>(<Identity>) returns (AxionDeleteResponse)` *(when addressable & `delete` is supported)*
- **Per exposed routine:**
  - `CallFn<Name>(<RoutineArgs>) returns (<RoutineResult>)` (or `CallProc<Name>`; overloaded signatures disambiguate with `_<signature_id>`).

#### How Layer 2 Runs Without `protoc` or Codegen Rebuilds
1. `DynamicTypedRouter` intercepts `/{package}.{Service}/{Method}` on the underlying `tonic::service::Routes` router and looks up the `ProtoMethod` in the current `GrpcGeneration`.
2. `RawBytesCodec` hands the framed Protobuf message `Bytes` directly to `WireSchema` (`wire.rs`).
3. `WireSchema` decodes varints (`int32`, `int64`, `uint64`, `bool`, enums), IEEE-754 `double`, length-delimited `string`/`bytes`, packed & unpacked `repeated` fields, `map<string, string>`, nested messages, and `google.protobuf.Value` directly into `Engine` inputs—applying proto3 implicit-presence defaults on `Plain` fields while preserving explicit presence on `optional` fields.
4. `Engine` executes the normalized operation/routine inside its standard transaction/fast-path pipeline, and `WireSchema::encode_message` writes native binary Protobuf frames back out—100% wire-compatible with standard `protoc` / `prost` / Go / C# / Python generated stubs.

---

## 3. `LogicalType` → Protobuf3 Mapping & `ProtoLock`

| `LogicalType::kind` | Protobuf3 Type | Wire Notes |
| --- | --- | --- |
| `integer` (`bits <= 32`) | `int32` | Sign-extended varint |
| `integer` (`bits > 32` or unknown) | `int64` | Varint |
| `number` | `double` | 64-bit IEEE-754 |
| `boolean` | `bool` | Varint |
| `string`, `decimal`, `uuid`, `date`, `time`, `datetime`, `duration`, `record` | `string` | Lossless text (preserves exact decimal scale, timezone offsets, calendar durations, and SurrealDB `table:id`) |
| `binary` | `bytes` | Raw bytes on Protobuf wire ↔ base64url in `Engine` |
| `enum` | Generated `enum <Schema><Name>Enum` | `<PREFIX>_UNSPECIFIED = 0` + `<PREFIX>_<VAL> = 1..N` |
| 1-D `array` / `set` of non-null scalar | `repeated <T>` | Packed wire encoding for numerics/bools/enums |
| `object`, `json`, `union`, `tuple`, nested arrays, `unknown` | `google.protobuf.Value` | Automatically adds `import "google/protobuf/struct.proto";` |

### Field-Number Stability (`ProtoLock`)
Protobuf wire tags (`= 1`, `= 2`) must never change or be reused when columns are dropped. `ProtoLock` (`axion_db::proto::ProtoLock`) tracks per-message state:

```json
{
  "version": 1,
  "messages": {
    "DboOrders": {
      "next_tag": 7,
      "fields": {
        "id": 1,
        "status": 2,
        "total": 3,
        "meta": 4,
        "coupon_code": 6
      },
      "reserved_tags": [5],
      "reserved_names": ["legacy_note"]
    }
  }
}
```

- Existing columns and enum values keep their assigned numbers regardless of reordering.
- Dropped columns and retired enum variants move their numbers into `reserved` ranges and names into `reserved "..."` (both in `.proto` output and live `EnumDescriptorProto` / `DescriptorProto` reflection).
- Tags `19000..=19999` (Protobuf's internal reserved range) are skipped automatically.
- **Persistence across reloads and restarts:** `ReloadCache` seeds each new generation from the previous `ProtoLock`. When `proto_lock_path` (or CLI `--proto-lock` / `[server] proto_lock`) is set, `GrpcServer` loads the lockfile on startup and atomically persists updates on startup and every `ReloadCache`.

---

## 4. Canonical Error Mapping (`ErrorCode` → `tonic::Status`)

`axion-grpc` maps `axion_db::contract::ErrorCode` (and `EngineError::code()`) to `tonic::Code` and attaches `axion-error-code` response metadata on every error:

| `ErrorCode` | `axion-error-code` Metadata | `tonic::Code` | HTTP Counterpart |
| --- | --- | --- | :---: |
| `InvalidArgument` | `invalid_argument` | `INVALID_ARGUMENT` | `422` |
| `Unauthenticated` | `unauthenticated` | `UNAUTHENTICATED` | `401` |
| `PermissionDenied` | `permission_denied` | `PERMISSION_DENIED` | `403` |
| `NotFound` | `not_found` | `NOT_FOUND` | `404` |
| `MethodNotAllowed` | `method_not_allowed` | `UNIMPLEMENTED` | `405` |
| `Conflict` | `conflict` | `ALREADY_EXISTS` | `409` |
| `PreconditionFailed` | `precondition_failed` | `FAILED_PRECONDITION` | `412` |
| `PayloadTooLarge` | `payload_too_large` | `RESOURCE_EXHAUSTED` | `413` |
| `Unsupported` | `unsupported` | `UNIMPLEMENTED` | `501` |
| `Unavailable` | `unavailable` | `UNAVAILABLE` | `503` |
| `Internal` | `internal` | `INTERNAL` | `500` |

---

## 5. Standard Health & Server Reflection

- **`grpc.health.v1.Health` (`health.rs`):** Supports `Check` and live-polling `Watch` (emitting status transitions as DB readiness changes, and `SERVICE_UNKNOWN` for unknown service names per `grpc.health.v1`). Database pings are bounded to a 2-second timeout, coalesced under a lock, cached for `ready_cache_ms` (`1000` ms default; `0` probes on every call), and invalidated on `ReloadCache`.
- **`grpc.reflection.v1.ServerReflection` (`reflection.rs` & `descriptor.rs`):** Serves `ListServices`, `FileByFilename`, and `FileContainingSymbol` directly from an in-memory `prost_types::FileDescriptorSet` built per generation (including transitive `google/protobuf/struct.proto` descriptors when JSON columns exist), gated on `enable_reflection` and verified against `protoc` in `axion-grpc` unit tests.

---

## 6. Usage

### CLI: Serve HTTP + gRPC Together (`axion serve` / `axion full`)
Build `axion-cli` with `--features grpc` (plus your database driver feature):

```bash
# Start both HTTP (:3000) and gRPC (:50051) sharing one Engine & DB pool
axion serve --config axion.toml --grpc-bind 127.0.0.1:50051 --proto-lock proto/axion-proto.lock.json

# Or via axion full (also reads AXION_GRPC_BIND / AXION_PROTO_LOCK)
axion full --driver postgres --grpc-bind 127.0.0.1:50051 --proto-lock proto/axion-proto.lock.json
```

Or configure `[server]` in `axion.toml`:
```toml
[server]
bind = "127.0.0.1:3000"
grpc_bind = "127.0.0.1:50051"
proto_lock = "proto/axion-proto.lock.json"
```

When `--ready-json` is enabled, the launcher `Ready` event includes `"grpc_url": "http://127.0.0.1:<port>"`. All four language bindings expose this directly:
- **Python:** `Axion.start(..., grpc_listen="127.0.0.1:0")` → `server.grpc_url`
- **TypeScript:** `startAxion({ ..., grpcListen: "127.0.0.1:0" })` → `server.grpcUrl`
- **Go:** `axion.Start(ctx, axion.Options{ ..., GrpcListen: "127.0.0.1:0" })` → `server.GrpcURL`
- **Kotlin:** `Axion.start(AxionOptions(..., grpcListen = "127.0.0.1:0"))` → `server.grpcUrl`
- **.NET:** `api.StartAsync(grpcAddress: "127.0.0.1:0")` → `api.GrpcAddress`

### CLI: Generate `.proto` + Maintain Lockfile
```bash
# Export schema snapshot from a running server or DB
axion schema export --url http://127.0.0.1:3000 --out axion.schema.json

# Generate schema.proto and create/update axion-proto.lock.json
axion generate \
  --graph axion.schema.json \
  --target proto \
  --out proto/schema.proto \
  --proto-lock proto/axion-proto.lock.json

# CI drift check (exits 3 if either schema.proto or the lockfile is stale)
axion generate \
  --graph axion.schema.json \
  --target proto \
  --out proto/schema.proto \
  --proto-lock proto/axion-proto.lock.json \
  --check
```

### Rust: Standalone gRPC Server (or Alongside `axion-server`)
Enable `features = ["grpc"]` on `axion`:

```rust
use axion::prelude::*;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let db = surrealdb::engine::any::connect("ws://127.0.0.1:8000").await?;
    db.use_ns("prod").use_db("app").await?;
    let engine = Engine::surreal(db, "prod", "app", vec![]).await?;

    // Share one Engine across HTTP (:3000) and gRPC (:50051), forwarding Bearer tokens to SurrealDB `$auth`:
    let grpc = GrpcServer::with_options(
        engine.clone(),
        GrpcOptions::new().forward_bearer_token(),
    )?;
    let http = GeneratedApi::with_options(
        engine,
        GeneratedOptions::new().with_cors(true),
    )?;

    tokio::try_join!(
        http.serve("127.0.0.1:3000"),
        grpc.serve("127.0.0.1:50051"),
    )?;
    Ok(())
}
```
