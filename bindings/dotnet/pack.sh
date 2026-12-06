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
source "$here/../_shared/native.sh"
base=$(axion_workspace_version "$repo")
version=${2:-$base-local.$(date -u +%Y%m%d%H%M%S)}
dotnet_image=${AXION_DOTNET_IMAGE:-mcr.microsoft.com/dotnet/sdk:10.0}

mkdir -p "$here/dist/linux-x64" "$here/dist/nuget"

axion_build_native "$repo" "$here/dist/linux-x64" "axion-$driver" "$driver,remote"

echo "==> NuGet packages $version ($dotnet_image)"
podman run --rm -v "$here:/work" -v axion-nuget:/root/.nuget/packages -w /work "$dotnet_image" bash -euc "
    dotnet pack Axion.Core -c Release -o dist/nuget -p:Version=$version
    dotnet pack $package -c Release -o dist/nuget -p:Version=$version \
      -p:RestoreAdditionalProjectSources=/work/dist/nuget"

echo "$version" > "$here/dist/version"
echo "==> packed $package $version into $here/dist/nuget"
