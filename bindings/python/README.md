# Axion for Python

The package starts Axion's Rust server from Python and exposes its HTTP API. It ships a
Linux x64 glibc executable with PostgreSQL, SQLite, SQL Server, SurrealDB, and Turso enabled.

Build a local wheel from the repository root with `just pkg-bindings`, then install
it with `uv add /path/to/axion/bindings/dist/axion_db-0.0.6-py3-none-linux_x86_64.whl`.

```python
import os
from axion import Axion

with Axion.start(os.environ["DATABASE_URL"], driver="postgres", schemas=["public"]) as server:
    print(server.request("GET", "/public/items"))
```

`Axion.start` waits for the Rust server to announce its address. By default Axion binds
to a free loopback port. `request` gives you decoded JSON and raises `AxionError`
with the HTTP status, error code, and detail. Settings are the keys in the `api`
section of [`settings.schema.json`](../dotnet/settings.schema.json). Set `AXION_BIN`
to use a local build of the executable.

For SurrealDB, call `Axion.start` with `driver="surrealql"` and the `namespace` and `database` keyword arguments.

Copy [`examples/full.py`](examples/full.py) into your project and run
`uv run full.py /path/to/.env --schemas public --listen 127.0.0.1:8000`.
Use `--driver mssql` for a SQL Server connection string.
