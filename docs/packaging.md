# Packaging plan

How a Rust change reaches a consumer in another language. Follow the stages in order and
do not start one until the previous gate passes.

**Status:** stages 0 to 6 are done and pass locally on Linux x64 across `.NET`, `TypeScript`, `Python`, and `Go` (sharing [`bindings/_shared/launcher.json`](../bindings/_shared/launcher.json)). Stage 7 (public registry publishing) has not started yet.

## Shape

```text
axion-server/settings.rs ─┬─> GeneratedOptions            (Rust)
  one settings! block     ├─> [api] section of the config (CLI)
                          ├─> settings.schema.json        (contract)
                          └─> GeneratedOptions, DocsConfig (C#, later Python, TS, Go)

Axion.<Driver> nupkg ───── exact version ─────> Axion.Core nupkg
  axion-<driver> executable                       process lifecycle, HttpClient,
  Connect<Driver>Async                            GeneratedApi, GeneratedOptions
```

Consumers install only `Axion.<Driver>`; `Axion.Core` arrives with it. There is no standalone
`Axion` package. Each driver package adds its own connect methods to `GeneratedApi` with C#
static extension members, as `GeneratedApiConnectExt` does in Rust. Names mirror Rust in C#
casing, and `full.cs` mirrors `examples/full.rs`.

| Generated | From | When | Lives in |
|---|---|---|---|
| Option types | `settings.rs` | packaging | `Axion.Core` |
| Table types and client | the database schema | `axion-<driver> generate` | consumer project |

`Axion.MSSql` builds the SQL Server driver with `remote` and `grpc`. `Axion.All` packages the same all-driver build as Go, Python, TypeScript, and Kotlin and makes it available to .NET as `axion-all`.

`just pkg-bindings kotlin` packages the JVM library and native executable as
`io.github.yrrrrrf:axion-kotlin` in `bindings/dist/maven`. The recipe uses Gradle and the JDK.

```text
bindings/dotnet/Axion.Core/      hand-written helper and generated option types
bindings/dotnet/Axion.MSSql/     connect methods and native executable
bindings/dotnet/Axion.All/       all-driver native executable
```

## Precedence

Later wins. A layer that does not mention a setting leaves it unchanged.

1. `GeneratedOptions::default()` — the only place defaults are written
2. Config file (`axion.toml` or `axion.json`)
3. CLI flags (`--bind`, `--log-level`)

The database URL comes from `url` or `url_env`, never both. Language helpers always use
`url_env`, so no password is written to disk. A C# option that was never set is not written to
the config file.

## What a change must touch

| Change | Must also update | Caught by |
|---|---|---|
| New `GeneratedOptions` field | `settings!` (`mapped` or `rust_only`) | compile error |
| New or changed setting | schema and generated language types | `--check` in CI |
| Launcher contract (flags, ready line) | every language helper | shared launcher tests |
| Any Rust change that ships | all packages, same version | package version check |

## Stages

| # | Stage | Output | Gate |
|---|---|---|---|
| 0 | Finish the performance work: idle-aware connection ping, tests, commit | clean `main` | `cargo test --workspace`, `just hurl`, clippy, `just audit` |
| 1 | `settings.rs`; move the CLI onto it | CORS, docs and the rest configurable | old `axion.toml` files still load; test per setting |
| 2 | Launcher contract: JSON config, `--ready-json`, `--log-level`, `--exit-on-stdin-close` | CLI flags | CLI tests for each, including exit on closed stdin |
| 3 | Option types, and a `csharp` target in `axion-codegen` | `settings.schema.json`, `GeneratedOptions.g.cs` | `--check` fails on a stale file |
| 4 | Build the executable in a container | `dist/linux-x64/axion-mssql` | starts in a stock .NET image and answers `/health/ping` |
| 5 | C# helper and `dotnet pack` | `Axion.Core`, `Axion.MSSql` in `dist/nuget/` | AOT publish of `full.cs` with no warnings |
| 6 | Consume it in the test project, run under podman | running app and database | raw HTTP checks first, then the same through generated types |
| 7 | Release build matrix (other platforms and drivers) | GitHub release, published packages | each artifact smoke-tested on its platform |

The generated client is built on the same `HttpClient` the helper exposes.

Stages 0 to 6 are local. Stage 7 and anything published need a separate go-ahead.

## Startup report

Rendered by the Rust server, so every language shows the same thing.

| Block | Launcher flag | `full` examples | Hosted in an app |
|---|---|---|---|
| Tables, with the caller's type names (`--types`) | `--details` | unless `-q` | only with `PrintDetails()` |
| Route tree, from the mounted routes | `--details` | unless `-q` | only with `PrintDetails()` |
| Counts table | `--details` or `--summary` | always | only with `PrintDetails()` |
| Endpoint links | `--summary` | always | never: the address is private |

Past ten resources the tree shows one line each; the `full_report` setting (`WithFullReport()` in C#) lists everything.
A language helper passes its own `--types` value; type names come from `axion-db`'s
`Language`, which the generators also use.

## Local build rules

The .NET, TypeScript, Python, Go, and Kotlin launchers use the [shared launcher contract](../bindings/_shared/README.md).
`just gen-bindings --check` verifies their generated constants against the Rust CLI.

- **Build in a container.** Binaries built under Nix load from `/nix/store` and will not run
  elsewhere. Use the `rust:*-bookworm` image with a separate target directory.
- **New version every pack.** NuGet caches by version, so a rebuilt package with the same
  number is silently ignored. Use `0.0.6-local.<timestamp>`.
- **Local feed only.** The test project gets a `nuget.config` pointing at `vendor/nuget/`.
- **No secrets in images or files.** Credentials come from the project's `.env` at run time.

## First target: `dotnet-web-example` with SQL Server

- Test project: `~/Downloads/dotnet-web-example` (.NET 10, `PublishAot`, not under git, so copy
  it before the first edit).
- Integration: one `Data` feature beside `Items` and `Health`. It starts Axion, reads
  `dbo.items` through it, and adds a readiness check. The existing `/items` sample stays.
- Containers: SQL Server from the project's `db/Containerfile`, and the AOT-published app, in
  their own podman pod. An already running `template-db` is left alone.

End-to-end checks:

1. `/health/ready` is healthy only while Axion and the database answer.
2. Reading `dbo.items` through the app returns the seeded row.
3. Create, update and delete a row, then confirm it with `sqlcmd`.
4. The project's existing `test/api.hurl` still passes.
5. Stopping the app leaves no `axion-mssql` process.
6. Restarting the database does not require restarting the app.

## Recipes

| Recipe | Does |
|---|---|
| `just gen` / `just gen --check` | write or verify the schema and generated types |
| `just pkg mssql` / `just pkg all` | container build, then `dotnet pack` into `dist/nuget/` |
| `just consume <project>` | copy the packages into `<project>/vendor/` and pin their version |
| `just e2e <project>` | run the project's `test/axion/e2e.sh`: pod, checks, teardown |

## Decided for the first version

1. `read_only` disables writes and routines, in Rust and in the config file.
2. The app only calls Axion; it does not expose Axion's routes to its own clients.
3. Authorization and row-level security are not configurable from C#.

## Known limits

- Only `linux-x64` is packaged.
- The generated C# client covers tables and views, not routines.
- An app that calls `Microsoft.Data.SqlClient` itself gets that library's trim and AOT warnings.
  The test project builds its connection string without it.

## DX ideas (proposed, not yet agreed)

Rule: nothing hand-written per table or per setting.

| Idea | Gives | Size | Suggested |
|---|---|---|---|
| `csharp` target in `axion-codegen` | records, AOT-safe JSON context, typed client | large | stage 3 |
| `AddAxion(...)` for .NET | lifecycle, health check, injected client in one line | medium | stage 5 |
| Editor completion from `settings.schema.json` | autocomplete and checks in `axion.toml` | small | stage 3 |
| `axion generate --config` | types straight from the database, no saved snapshot step | small | stage 3 |
| Regenerate on `dotnet build` from a committed snapshot | no manual codegen step; builds work offline | medium | after stage 6 |
| Helper errors carry the server's output | failed starts explain themselves | small | stage 5 |
| `axion init` | starter config and `.env.example` | small | later |
| `axion dev` | serve, watch the schema, regenerate | medium | later |
