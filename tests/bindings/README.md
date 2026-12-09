# Cross-language example checks

## A-Hub verification

Run the main five-engine check from the Axion repo root. Pass your local A-Hub test-server checkout.

```sh
just verify-ahub ~/Downloads/ahub-test-server
```

The recipe builds the Go archive, npm package, Python wheel, Kotlin Maven package, and `Axion.All` NuGet package, then installs them in temporary consumers. It runs A-Hub’s native verification and tests Rust, Go, TypeScript, Python, C#, and Kotlin against each selected engine. Each launch runs the HTTP contract, checks gRPC health, and shuts down. The SurrealDB checks also verify resource exclusion and schedule writes. Run logs and `matrix.json` are kept in the temporary log directory printed at startup. Disposable databases and consumers are removed when the run ends.

Use Linux x64 with Podman, Nushell, Hurl, `curl` with HTTP/2 support, Node.js and npm, Go, uv, a JDK 17 or newer, Gradle 8.14, and the .NET 10 SDK or newer. Use A-Hub’s existing SQL Server license setting in its `.env`, or set `ACCEPT_EULA=Y` after accepting the license.

Pass engine names for a targeted run. Use `--bindings-dir` to test existing packages from a directory containing `dist/` and `dotnet/dist/`.

```sh
just verify-ahub ~/Downloads/ahub-test-server sqlserver surql --bindings-dir ./bindings
```

## PostgreSQL pilot rehearsal

Build the local release candidates with `just pkg-bindings` and `just pkg all`, then run:

```sh
just verify-postgres-pilot --bindings-dir ./bindings --ahub ~/Downloads/ahub-test-server
```

The optional `--ahub` check installs those exact Linux x64 artifacts in clean consumers, runs the PostgreSQL binding matrix, and verifies that each package contains the same Axion executable. The rehearsal extracts that executable from `Axion.All` and runs it in Debian bookworm. It starts PostgreSQL, two Axion instances, and a Caddy gateway on a disposable Podman network. The gateway is the only listener published to the host, on loopback. It uses test bearer tokens and routes each identity to an Axion instance with its own PostgreSQL role. The first role starts with SELECT-only grants and Axion’s `read_only` setting. The script verifies that path before switching it to the write role for the remaining checks.

The rehearsal uses OpenSSL to generate a disposable CA and server certificates. Clients connect to Caddy over HTTPS, with HTTP/2 for gRPC. Caddy forwards requests over the private container network, and Axion connects to PostgreSQL with `sslmode=verify-full`. The checks reject plaintext, untrusted certificates, and wrong hostnames at the gateway and database boundaries. The database checks also verify that both role pools use TLS after each restart. [Caddy TLS settings](https://caddyserver.com/docs/caddyfile/directives/tls) · [PostgreSQL TLS settings](https://www.postgresql.org/docs/16/ssl-tcp.html)

REST and gRPC EngineService checks cover row isolation, relationship expansion, invoker routines, metadata, and admin route denial. The restart drill sends mixed HTTP traffic, interrupts a transaction after it has written a row and its audit record, and restarts PostgreSQL and Axion separately. It checks PostgreSQL outage responses (`503` over HTTP and `UNAVAILABLE` over gRPC), persistence of acknowledged writes, and atomicity of interrupted writes. Replaying the same ID must leave one row and one audit record.

The printed log directory contains `report.json` with artifact hashes, image identifiers, TLS checks, recovery times, pool connection counts, throughput, and latency percentiles. The default run uses six HTTP workers. Set `--grpc-workers` to send part of the load through gRPC List and Create. The following values are example rehearsal budgets.

```sh
just verify-postgres-pilot --bindings-dir ./bindings --workers 32 --grpc-workers 8 --target-rps 200 \
  --steady-seconds 20 --min-steady-rps 180 --max-p99-ms 250 --max-recovery-seconds 10
```

The recovery budget measures from the restart command until HTTP and gRPC respond successfully. The report records the full outage separately. The rehearsal uses disposable bearer tokens and explicit client-generated IDs. Use the intended deployment's identity policy, certificates, workload, and retry strategy for the rollout decision.

## Foreground launcher parity

`parity.py` installs the selected packages in a temporary directory and builds the Go example
from a separate consumer module. Podman starts isolated PostgreSQL and SQL Server fixtures on free
loopback ports. The suite compares `full.ts`, `full.py`, `full.go`, and `full.kt` against `full.rs` on
PostgreSQL and the Native AOT build of `full.cs` on SQL Server.

It checks the startup report, route counts, schema graph, seeded rows, readiness, CORS, docs
settings, and shutdown. Report checks use the language's type heading and compare the shared
summary with the allocated port normalized.

Before using the database fixtures, the runner checks the programmatic launchers through the
small programs in [probes](probes). They verify the protocol and driver, bind-error classification,
legacy ready events, credential handling, SurrealDB namespace and database forwarding,
stdin shutdown, and config cleanup. Pass
`--launcher-only` to run these cases without starting the database containers.

From the repository root, build the packages and the Rust baseline.

```sh
just pkg-bindings
just pkg mssql
cargo build --locked -p axion --example full --features compression,metrics
```

With a .NET 10 SDK and Native AOT toolchain, publish the C# baseline from its example directory.

```sh
cd bindings/dotnet/examples
dotnet publish full.cs -c Release -o ../dist/parity-csharp \
  --source ../dist/nuget --source https://api.nuget.org/v3/index.json
cd ../../..
```

To include C# in launcher conformance, publish its probe from the repository root.

```sh
dotnet publish tests/bindings/probes/launcher.cs -c Release \
  -o bindings/dotnet/dist/parity-probe \
  --source "$PWD/bindings/dotnet/dist/nuget" --source https://api.nuget.org/v3/index.json
```

On NixOS, include ICU's `lib` directory in `LD_LIBRARY_PATH` when running the AOT executable.
You can supply other baseline executable paths with `--rust` and `--csharp`.

```sh
uv run --no-project tests/bindings/parity.py \
  --npm bindings/dist/yrrrrrf-axion-0.0.6.tgz \
  --wheel bindings/dist/axion_db-0.0.6-py3-none-linux_x86_64.whl \
  --go-package bindings/dist/axion-go-0.0.6.tar.gz \
  --kotlin-repo bindings/dist/maven \
  --csharp-probe bindings/dotnet/dist/parity-probe/launcher
```

To check Go by itself, build with `just pkg-bindings go` and pass only `--go-package`.

To check Kotlin's launcher protocol and the Java SQLite smoke test independently, run:

```sh
just pkg-bindings kotlin
uv run --no-project tests/bindings/parity.py --launcher-only --kotlin-repo bindings/dist/maven
```
