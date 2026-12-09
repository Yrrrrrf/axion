#!/usr/bin/env bash
# Build the all-driver executable once for the Go, Python, TypeScript, and Kotlin packages.
set -euo pipefail

target=${1:-all}
case "$target" in
  all|go|kotlin) ;;
  *) echo "usage: pack.sh [all|go|kotlin]" >&2; exit 2 ;;
esac

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/.." && pwd)
native="$here/_shared/native.nu"
axion_all_features=$(nu "$native" all-features)
version=$(nu "$native" version "$repo")
dist="$here/dist"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$dist" "$work/native"

nu "$native" build "$repo" "$work/native" axion "$axion_all_features"

if [[ "$target" == all ]]; then
  mkdir -p "$work/typescript/bin" "$work/python/src/axion/bin"
  cp "$here/typescript/"{package.json,package-lock.json,tsconfig.json,README.md} "$work/typescript/"
  cp -r "$here/typescript/src" "$work/typescript/"
  cp "$here/python/"{pyproject.toml,setup.py,README.md} "$work/python/"
  cp "$here/python/src/axion/"{__init__.py,_launcher_generated.py,py.typed} "$work/python/src/axion/"
  cp "$repo/LICENSE" "$work/typescript/"
  cp "$repo/LICENSE" "$work/python/"
  install -m 755 "$work/native/axion" "$work/typescript/bin/axion"
  install -m 755 "$work/native/axion" "$work/python/src/axion/bin/axion"

  (
    cd "$work/typescript"
    npm version "$version" --allow-same-version --no-git-tag-version >/dev/null
    npm ci
    npm run build
    npm pack --pack-destination "$dist"
  )
  sed -i -E "s/^version = .*/version = \"$version\"/" "$work/python/pyproject.toml"
  uv build --wheel --out-dir "$dist" "$work/python"
fi

if [[ "$target" == all || "$target" == kotlin ]]; then
  mkdir -p "$work/kotlin"
  cp "$here/kotlin/"{build.gradle.kts,settings.gradle.kts} "$work/kotlin/"
  cp -r "$here/kotlin/src" "$work/kotlin/"
  gradle --no-daemon -p "$work/kotlin" publishAxionPublicationToBindingsRepository \
    -PaxionVersion="$version" -PaxionExecutable="$work/native/axion" \
    -PaxionLicense="$repo/LICENSE" -PaxionRepository="$dist/maven"
  echo "Built $dist/maven/io/github/yrrrrrf/axion-kotlin/$version"
fi

if [[ "$target" == kotlin ]]; then
  exit 0
fi

module="axion-go-$version"
mkdir -p "$work/$module"
cp "$here/go/"{go.mod,*.go,README.md} "$repo/LICENSE" "$work/$module/"
cp -r "$here/go/examples" "$work/$module/"
install -m 644 "$work/native/axion" "$work/$module/axion-linux-amd64"
cat > "$work/$module/bundled_linux_amd64.go" <<'EOF'
package axion

import _ "embed"

//go:embed axion-linux-amd64
var nativeServer []byte

func init() { bundledExecutable = nativeServer }
EOF
tar -C "$work" -czf "$work/$module.tar.gz" "$module"
mv "$work/$module.tar.gz" "$dist/"
echo "Built $dist/$module.tar.gz"
