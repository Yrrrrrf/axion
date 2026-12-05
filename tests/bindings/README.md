# Cross-language example checks

`parity.py` installs the selected packages in a temporary directory and builds the Go example
from a separate consumer module. Podman starts isolated PostgreSQL and SQL Server fixtures on free
loopback ports. The suite compares `full.ts`, `full.py`, and `full.go` against `full.rs` on
PostgreSQL and the Native AOT build of `full.cs` on SQL Server.

It checks the startup report, route counts, schema graph, seeded rows, readiness, CORS, docs
settings, and shutdown. Report checks use the language's type heading and compare the shared
summary with the allocated port normalized.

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

On NixOS, include ICU's `lib` directory in `LD_LIBRARY_PATH` when running the AOT executable.
You can supply other baseline executable paths with `--rust` and `--csharp`.

```sh
uv run --no-project tests/bindings/parity.py \
  --npm bindings/dist/yrrrrrf-axion-0.0.6.tgz \
  --wheel bindings/dist/axion_db-0.0.6-py3-none-linux_x86_64.whl \
  --go-package bindings/dist/axion-go-0.0.6.tar.gz
```

To check Go by itself, build with `just pkg-bindings go` and pass only `--go-package`.
