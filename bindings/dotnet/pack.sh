#!/usr/bin/env bash
# Build and pack an Axion server for .NET.
#
#   ./pack.sh <mssql|all> [version]  writes dist/linux-x64/ and dist/nuget/
#
# The executable is built in Debian bookworm so it runs on stock Linux images; a binary built
# under Nix would look for its loader in /nix/store.
set -euo pipefail

driver=${1:?usage: pack.sh <mssql|all> [version]}
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
native="$here/../_shared/native.nu"
axion_all_features=$(nu "$native" all-features)
case "$driver" in
  mssql) package=Axion.MSSql; features=mssql,remote,grpc ;;
  all) package=Axion.All; features=$axion_all_features ;;
  *) echo "usage: pack.sh <mssql|all> [version]" >&2; exit 2 ;;
esac
base=$(nu "$native" version "$repo")
version=${2:-$base-local.$(date -u +%Y%m%d%H%M%S)}
dotnet_image=${AXION_DOTNET_IMAGE:-mcr.microsoft.com/dotnet/sdk:10.0}

mkdir -p "$here/dist/linux-x64" "$here/dist/nuget"

nu "$native" build "$repo" "$here/dist/linux-x64" "axion-$driver" "$features"

echo "==> NuGet packages $version ($dotnet_image)"
podman run --rm -v "$here:/work" -v axion-nuget:/root/.nuget/packages -w /work "$dotnet_image" bash -euc "
    dotnet pack Axion.Core -c Release -o dist/nuget -p:Version=$version
    dotnet pack $package -c Release -o dist/nuget -p:Version=$version \
      -p:RestoreAdditionalProjectSources=/work/dist/nuget"

echo "$version" > "$here/dist/version"
echo "==> packed $package $version into $here/dist/nuget"
