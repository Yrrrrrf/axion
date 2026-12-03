# Axion for .NET

A REST API for your database, with no code to write: Axion reads the schema and serves every
table and view (list, read, create, update, delete, keyset pages, ETags) with OpenAPI 3.1 and
Scalar, Swagger and ReDoc docs.

The server is Axion's native executable, shipped inside the driver package. Your app starts and
stops it, and talks to it over HTTP. It works with Native AOT.

| Package | Database |
|---|---|
| `Axion.MSSql` | Microsoft SQL Server |
| `Axion.Core` | Shared runtime; installed with a driver package |

Linux x64 only for now.

## Serve a database

```csharp
#:package Axion.MSSql@0.0.5
using Axion;

await using var api = await GeneratedApi.ConnectMSSqlAsync(
    "Server=127.0.0.1,1433;Database=app;User Id=sa;Password=…;TrustServerCertificate=true",
    ["dbo"]);
api.PrintDetails();                 // tables, triggers and the route tree, with C# types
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

The server starts with the host and stops with it. `AxionHost` is registered for injection
(`axion.HttpClient` is already pointed at the server), and an `axion` health check is added.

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
