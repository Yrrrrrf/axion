# Axion for .NET

A REST API for your database, with no code to write: Axion reads the schema and serves every
table and view (list, read, create, update, delete, keyset pages, ETags) with OpenAPI 3.1 and
Scalar, Swagger and ReDoc docs.

The server is Axion's native executable, shipped inside the driver package. Your app starts and
stops it, and talks to it over HTTP. It works with Native AOT.

| Package | Database |
|---|---|
| `Axion.MSSql` | Microsoft SQL Server |
| `Axion.All` | PostgreSQL, SQLite, SQL Server, SurrealDB, and Turso |
| `Axion.Core` | Shared runtime; installed with a driver package |

Linux x64 only for now.

## Serve a database

```csharp
#:package Axion.MSSql@0.0.6
using Axion;

await using var api = await GeneratedApi.ConnectMSSqlAsync(
    "Server=127.0.0.1,1433;Database=app;User Id=sa;Password=…;TrustServerCertificate=true",
    ["dbo"]);
api.PrintDetails();                 // tables, triggers and the route tree, with C# types
await api.ServeAsync("127.0.0.1:8000");
```

Build `Axion.All` locally with `just pkg all`. With this package, use `GeneratedApi.ConnectAsync("axion-all", driver, databaseUrl)` for PostgreSQL, SQLite, SQL Server, or Turso. For SurrealDB, pass the namespace and database explicitly.

```csharp
await using var api = await GeneratedApi.ConnectSurrealAsync("axion-all", databaseUrl, "a_hub", "a_hub");
await api.ServeAsync("127.0.0.1:8000");
```

## Inside an ASP.NET Core app

```csharp
builder.Services.AddAxion(cancellationToken =>
    GeneratedApi.ConnectMSSqlWithOptionsAsync(
        connectionString, ["dbo"],
        new GeneratedOptions().Title("My API"),
        cancellationToken: cancellationToken));
```

The server runs with the host and stops with it. `AxionHost` is registered for injection
(`axion.HttpClient` is already pointed at the server), and an `axion` health check is added.

It starts in the background, so the app listens (and answers its liveness probe) while the
database is still unreachable:

- the `axion` check is Unhealthy, with the reason, until the server runs;
- `axion.HttpClient` answers `503 Service Unavailable` meanwhile, so generated clients throw
  `AxionException` with `Status == 503` (map it to 503 in your error handling);
- a failed start is retried, waiting 1s, 2s, 4s... up to 30s, and a server that exits is restarted;
- `await axion.WaitUntilReadyAsync()` waits for the first start, and `axion.Status` says what
  the host is doing.

To make host startup wait for the server and fail when it cannot start, as before 0.0.6:

```csharp
builder.Services.AddAxion(connect, options => options.StartInBackground = false);
```

## Typed client

Generate C# records and a client for your schema, then call it through `AxionHost`:

```bash
axion generate --graph axion.schema.json --target csharp --out Axion.g.cs
```

```csharp
var items = new AxionClient(axion.HttpClient).Dbo.Items;
List<DboItems> all = await items.ListAsync(new AxionList { Sort = "id" });
DboItems one = await items.GetAsync(42);
```

Type names follow one rule for every language: `dbo.items` is `DboItems`, with `DboItemsCreate`,
`DboItemsUpdate` and `DboItemsResource`. The startup report prints the same names.

## Options

`GeneratedOptions` sets everything the server accepts: title, docs, CORS, read-only mode,
excluded tables, limits, logging, and `WithFullReport()` to list every column and route in
`PrintDetails` whatever the size of the schema.

Source, issues and the Rust crates: <https://github.com/Yrrrrrf/axion>
