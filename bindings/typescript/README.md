# Axion for TypeScript

The package starts Axion's Rust server from Node.js and exposes its HTTP address. It
ships a Linux x64 glibc executable with PostgreSQL, SQLite, SQL Server, SurrealDB, and Turso enabled.

Build a local tarball from the repository root with `just pkg-bindings`, then install
it into your project with `npm install /path/to/axion/bindings/dist/yrrrrrf-axion-0.0.6.tgz`.

```ts
import { startAxion } from "@yrrrrrf/axion";

const server = await startAxion({
  driver: "postgres",
  databaseUrl: process.env.DATABASE_URL!,
  schemas: ["public"],
});
try {
  const response = await fetch(`${server.baseUrl}/health/ready`);
  console.log(response.status);
} finally {
  await server.close();
}
```

`startAxion` waits for the Rust server to announce its address. By default Axion binds
to a free loopback port. Settings are the keys in the `api` section of
[`settings.schema.json`](../dotnet/settings.schema.json). Set `AXION_BIN` to use a
local build of the executable.

For SurrealDB, set `driver: "surrealql"` and pass `namespace` and `database` to `startAxion`.

Use `axion generate --graph axion.schema.json --target client --out axion.ts`
and pass `server.baseUrl` to the generated `createAxionClient({ baseUrl })` for
typed access to your schema.

Copy [`examples/full.ts`](examples/full.ts) into your project and run
`node full.ts /path/to/.env --schemas public --listen 127.0.0.1:8000`.
Use `--driver mssql` for a SQL Server connection string.
