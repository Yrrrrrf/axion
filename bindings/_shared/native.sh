#!/usr/bin/env bash
# Portable native executable build used by the package recipes.

axion_workspace_version() {
  local version
  version=$(sed -nE '/^\[workspace\.package\]/,/^\[/s/^version = "([^"]+)".*/\1/p' "$1/Cargo.toml")
  if [ -z "$version" ]; then
    echo "no Axion workspace version found" >&2
    return 1
  fi
  printf '%s\n' "$version"
}

axion_build_native() {
  local repo=$1 output=$2 executable=$3 features=$4
  mkdir -p "$output"
  # Keep the build and copy under one lock. Other packers can use different driver features.
  podman run --rm --platform linux/amd64 \
    -v "$repo:/src:ro" -v "$output:/out" \
    -v axion-cargo-registry:/usr/local/cargo/registry -v axion-target-bookworm:/target \
    -w /src -e CARGO_TARGET_DIR=/target \
    "${AXION_RUST_IMAGE:-docker.io/library/rust:1-bookworm}" \
    flock /target/.axion-package.lock bash -euc '
      cargo build --locked --release -p axion-cli --no-default-features --features "$1" --bin axion
      install -m 755 /target/release/axion "/out/$2"
      strip "/out/$2"
    ' bash "$features" "$executable"
}
