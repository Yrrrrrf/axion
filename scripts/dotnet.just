# dotnet.just — the C# packages (see PACKAGING.md)

# Write the files generated from ServerSettings; pass --check to verify them instead
[group('dotnet')]
gen *args:
    ^cargo run --quiet -p axion-cli -- generate --target settings-schema --out bindings/dotnet/settings.schema.json {{args}}
    ^cargo run --quiet -p axion-cli -- generate --target csharp-options --out bindings/dotnet/Axion.Core/GeneratedOptions.g.cs {{args}}

# Build a driver's server in a container and pack it into bindings/dotnet/dist/nuget
[group('dotnet')]
pkg driver:
    ^bash bindings/dotnet/pack.sh {{driver}}

# Point a .NET project at the freshly packed packages
[group('dotnet')]
consume project package="Axion.MSSql":
    ^bash bindings/dotnet/consume.sh {{project}} {{package}}

# Run a consumer project's end-to-end checks (podman)
[group('dotnet')]
e2e project:
    ^bash {{project}}/test/axion/e2e.sh
