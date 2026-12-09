# Axion Launcher Contract

Axion’s .NET, TypeScript, Python, Go, and Kotlin bindings start the same CLI under their native process APIs. The CLI owns the launcher protocol and generates [launcher.json](launcher.json), which records the flags, environment variable, timeouts, startup codes, docs presets, and API settings schema.

## Start a server from a binding

Use the command and options in `executable` from the contract. The config file is JSON with `server`, `database`, and optional `api` sections. Put the database URL in the child’s environment using `database_url_env`, and refer to that variable as `database.url_env` in the config. The `api_schema` entry describes server settings.

For `database.driver = "surrealql"`, include `database.namespace` and `database.database`. The CLI validates these fields when it loads the config for both connection checks and server startup.

```json
{
  "server": { "bind": "127.0.0.1:0" },
  "database": {
    "driver": "postgres",
    "url_env": "AXION_DATABASE_URL",
    "schemas": ["public"]
  },
  "api": { "title": "My API" }
}
```

Drain both output streams while keeping stdin open. Stdout can contain report text before the JSON event. Recognize the exact `event` value in a JSON object and forward other lines as report output. The CLI sends one of these events during startup.

| Event | Fields | Behavior |
| --- | --- | --- |
| `ready` | `protocol_version`, `url`, `version`, `driver`, optional `grpc_url` | Check the protocol and requested driver before using the reported URLs. The CLI advertises loopback URLs for wildcard binds. |
| `startup_error` | `protocol_version`, `code`, `message` | Fail startup and use `code` for decisions such as whether to try a fallback port. Human diagnostics also go to stderr. |

Existing executables can emit the earlier `ready` event with no `protocol_version`. The adapters accept that form and normalize wildcard URLs when needed. A versioned event with an unsupported protocol version fails startup. The .NET binding also checks the executable’s Axion release version against the managed package.

Close the child’s stdin when the caller disposes or cancels startup. Wait for exit within the shutdown timeout, then terminate the child if needed. Clean up the temporary config on success, failure, or cancellation.

## Run a foreground example

The `full` examples forward their arguments to the bundled `axion full` command. The CLI loads `.env`, resolves PostgreSQL and SQL Server connection settings, selects docs, and handles the default port fallback once. A named file overrides inherited values. The nearest implicit `.env` fills in missing values.

Use a current Axion executable when overriding the binary for a foreground example. Programmatic launchers keep the config-based `serve` protocol and its legacy ready-event support.

## Add a binding

1. Choose its package format, executable location, supported drivers, and report language.
2. Add a renderer to [generate.rs](generate.rs) for the shared values. Use the same generated flags, environment variable, defaults, and event names in the new launcher.
3. Add the package to the [conformance runner](../../tests/bindings/README.md). It checks the installed runtime with a stand-in executable before running against live databases.

After changing the Rust protocol, run `just gen-bindings`. Use `just gen-bindings --check` to detect stale generated files. The [native build helper](native.nu) builds portable executables for both packaging recipes.
