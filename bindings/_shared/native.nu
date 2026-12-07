#!/usr/bin/env nu
# Portable native executable build helper used by the package recipes.

export const AXION_ALL_FEATURES = "postgres,sqlite,mssql,surrealql,turso,remote,grpc"

# Read the workspace package version from `<repo>/Cargo.toml`.
export def axion-workspace-version [repo: path]: nothing -> string {
    let cargo = (open ($repo | path join "Cargo.toml"))
    let version = ($cargo | get -o workspace.package.version)
    if ($version | is-empty) {
        error make {msg: "no Axion workspace version found"}
    }
    $version
}

# Build a portable Linux x64 `axion` executable inside Debian bookworm and copy it to `output`.
export def axion-build-native [
    repo: path
    output: path
    executable: string
    features: string
] {
    mkdir $output
    let image = ($env.AXION_RUST_IMAGE? | default "docker.io/library/rust:1-bookworm")
    # Keep the build and copy under one lock. Other packers can use different driver features.
    ^podman run --rm --platform linux/amd64 ...[
        -v $"($repo):/src:ro"
        -v $"($output):/out"
        -v "axion-cargo-registry:/usr/local/cargo/registry"
        -v "axion-target-bookworm:/target"
        -w /src
        -e "CARGO_TARGET_DIR=/target"
        $image
        flock /target/.axion-package.lock bash -euc '
          cargo build --locked --release -p axion-cli --no-default-features --features "$1" --bin axion
          install -m 755 /target/release/axion "/out/$2"
          strip "/out/$2"
        ' bash $features $executable
    ]
}

# CLI entrypoints so bash packers can also call `nu bindings/_shared/native.nu <all-features|version|build> ...`.
export def "main all-features" [] {
    print $AXION_ALL_FEATURES
}

export def "main version" [repo: path] {
    print (axion-workspace-version $repo)
}

export def "main build" [
    repo: path
    output: path
    executable: string
    features: string
] {
    axion-build-native $repo $output $executable $features
}

def main [] {
    error make {msg: "usage: native.nu <version <repo> | build <repo> <output> <executable> <features>>"}
}
