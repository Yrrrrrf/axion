# Axion for Go

The Go module starts Axion as a child process and exposes an HTTP client. The local package
embeds the Linux x64 glibc executable with PostgreSQL, SQLite, SQL Server, SurrealDB, and Turso enabled.

From the Axion checkout, run `just pkg-bindings go`. Extract the resulting archive and add the
module to an existing Go project.

```sh
tar -xzf /path/to/axion/bindings/dist/axion-go-0.0.6.tar.gz
go mod edit -replace github.com/Yrrrrrf/axion/bindings/go=./axion-go-0.0.6
go get github.com/Yrrrrrf/axion/bindings/go@v0.0.6
```

```go
import "github.com/Yrrrrrf/axion/bindings/go"

server, err := axion.Start(ctx, axion.Options{
    Driver:      axion.Postgres,
    DatabaseURL: os.Getenv("DATABASE_URL"),
    Schemas:     []string{"public"},
})
if err != nil {
    return err
}
defer server.Close()

var rows []struct {
    ID   int64
    Name string
}
return server.Request(ctx, http.MethodGet, "/public/items", nil, &rows)
```

`Start` waits for the ready event and defaults to a free loopback port. Call `Close` to stop
Axion. `Request` decodes JSON into your structs and returns an `*axion.HTTPError` with status,
code, and detail for unsuccessful responses. Use `BaseURL` and `Client` for custom HTTP requests.
The `Settings` map accepts the keys under `api` in
[`settings.schema.json`](../dotnet/settings.schema.json).

For SurrealDB, use `axion.SurrealQL` and set `Options.Namespace` and `Options.Database`.

Run [`examples/full.go`](examples/full.go) from the extracted module or copy it into your project.

```sh
go run ./examples/full.go /path/to/.env --schemas public --listen 127.0.0.1:8000
go run ./examples/full.go /path/to/mssql.env --driver mssql --schemas dbo --summary-only
```

For a source checkout, set `AXION_BIN` to a local Axion CLI build with the required database
driver. The binding also looks for `axion` on `PATH` when the module has no embedded executable.
