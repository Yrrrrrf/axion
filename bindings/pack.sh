#!/usr/bin/env bash
# Build the PostgreSQL and SQL Server executable once for all bindings.
set -euo pipefail

target=${1:-all}
case "$target" in
  all|go) ;;
  *) echo "usage: pack.sh [all|go]" >&2; exit 2 ;;
esac

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/.." && pwd)
version=$(sed -nE 's/^version = "([^"]+)".*/\1/p' "$repo/Cargo.toml" | head -1)
dist="$here/dist"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$dist" "$work/native"

# Build outside Nix so the executable can run on stock glibc-based distributions.
podman run --rm --platform linux/amd64 \
  -v "$repo:/src:ro" -v "$work/native:/out" \
  -v axion-cargo-registry:/usr/local/cargo/registry -v axion-target-bookworm:/target \
  -w /src -e CARGO_TARGET_DIR=/target \
  "${AXION_RUST_IMAGE:-docker.io/library/rust:1-bookworm}" bash -euc '
    cargo build --locked --release -p axion-cli --no-default-features --features postgres,mssql,remote
    install -m 755 /target/release/axion /out/axion
    strip /out/axion
  '

if [[ "$target" == all ]]; then
  mkdir -p "$work/typescript/bin" "$work/python/src/axion/bin"
  cp "$here/typescript/"{package.json,package-lock.json,tsconfig.json,README.md} "$work/typescript/"
  cp -r "$here/typescript/src" "$work/typescript/"
  cp "$here/python/"{pyproject.toml,setup.py,README.md} "$work/python/"
  cp "$here/python/src/axion/"{__init__.py,py.typed} "$work/python/src/axion/"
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
