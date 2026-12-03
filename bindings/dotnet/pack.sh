#!/usr/bin/env bash
# Build one driver's server in a container and pack it for .NET.
#
#   ./pack.sh mssql [version]      writes dist/linux-x64/ and dist/nuget/
#
# The executable is built in Debian bookworm so it runs on stock Linux images; a binary built
# under Nix would look for its loader in /nix/store.
set -euo pipefail

driver=${1:?usage: pack.sh <driver> [version]}
case "$driver" in
  mssql) package=Axion.MSSql ;;
  *) echo "no .NET package for driver '$driver' yet" >&2; exit 2 ;;
esac
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
base=$(sed -nE 's/^(package\.)?version = "([^"]+)".*/\2/p' "$repo/Cargo.toml" | head -1)
[ -n "$base" ] || { echo "no workspace version found" >&2; exit 1; }
version=${2:-$base-local.$(date -u +%Y%m%d%H%M%S)}
rust_image=${AXION_RUST_IMAGE:-docker.io/library/rust:1-bookworm}
dotnet_image=${AXION_DOTNET_IMAGE:-mcr.microsoft.com/dotnet/sdk:10.0}

mkdir -p "$here/dist/linux-x64" "$here/dist/nuget"

echo "==> axion-$driver ($rust_image)"
podman run --rm \
  -v "$repo:/src:ro" -v "$here/dist/linux-x64:/out" \
  -v axion-cargo-registry:/usr/local/cargo/registry -v axion-target-bookworm:/target \
  -w /src -e CARGO_TARGET_DIR=/target "$rust_image" bash -euc "
    cargo build --locked --release -p axion-cli --no-default-features --features $driver,remote
    install -m 755 /target/release/axion /out/axion-$driver
    strip /out/axion-$driver"

echo "==> NuGet packages $version ($dotnet_image)"
podman run --rm -v "$here:/work" -v axion-nuget:/root/.nuget/packages -w /work "$dotnet_image" bash -euc "
    dotnet pack Axion.Core -c Release -o dist/nuget -p:Version=$version
    dotnet pack $package -c Release -o dist/nuget -p:Version=$version \
      -p:RestoreAdditionalProjectSources=/work/dist/nuget"

echo "$version" > "$here/dist/version"
echo "==> packed $package $version into $here/dist/nuget"
