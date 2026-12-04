#!/usr/bin/env bash
# Point a .NET project at the packages pack.sh just built.
#
#   ./consume.sh <project-dir> [package]     default package: Axion.MSSql
#
# Copies them into <project>/vendor/nuget (so container builds see them) and sets the
# PackageReference to that exact version, adding a nuget.config with that feed if there is none.
set -euo pipefail

project=$(cd "${1:?usage: consume.sh <project-dir> [package]}" && pwd)
package=${2:-Axion.MSSql}
here=$(cd "$(dirname "$0")" && pwd)
version=$(cat "$here/dist/version")
csproj=$(find "$project" -maxdepth 1 -name '*.csproj' | head -1)
[ -n "$csproj" ] || { echo "no .csproj in $project" >&2; exit 1; }

mkdir -p "$project/vendor/nuget"
rm -f "$project/vendor/nuget"/Axion.*.nupkg

# Restore needs the local feed; a version NuGet has never seen is found nowhere else.
config=$(find "$project" -maxdepth 1 -iname 'nuget.config' | head -1)
if [ -z "$config" ]; then
  cat > "$project/nuget.config" <<'EOF'
<?xml version="1.0" encoding="utf-8"?>
<configuration>
  <packageSources>
    <add key="axion-local" value="vendor/nuget" />
    <add key="nuget.org" value="https://api.nuget.org/v3/index.json" />
  </packageSources>
</configuration>
EOF
  echo "==> wrote $project/nuget.config with the vendor/nuget feed"
elif ! grep -q 'vendor/nuget' "$config"; then
  echo "warning: $config has no vendor/nuget source; restore will not find $package" >&2
fi
cp "$here/dist/nuget/Axion.Core.$version.nupkg" "$here/dist/nuget/$package.$version.nupkg" \
  "$project/vendor/nuget/"

if grep -q "Include=\"$package\"" "$csproj"; then
  sed -i "s|\(Include=\"$package\" Version=\"\)[^\"]*\"|\1$version\"|" "$csproj"
else
  sed -i "0,/<PackageReference /s||<PackageReference Include=\"$package\" Version=\"$version\" />\n    <PackageReference |" "$csproj"
fi
# The executable too, so types can be generated before the app has ever been built.
mkdir -p "$project/vendor/bin"
for binary in "$here"/dist/linux-x64/axion-*; do install -m 755 "$binary" "$project/vendor/bin/"; done
echo "==> $project now references $package $version"
