set shell := ["nu", "-c"]
set script-interpreter := ["nu"]

import 'scripts/_shared.just'
import 'scripts/dev.just'
import 'scripts/test.just'
import 'scripts/check.just'
import 'scripts/deploy.just'
import 'scripts/dotnet.just'

# Build the local npm, Python, Go, and Kotlin packages. Pass "go" or "kotlin" for one.
[group('bindings')]
[script('bash')]
pkg-bindings target="all":
    bash bindings/pack.sh {{quote(target)}}

# Generate the launcher contract and binding constants, or pass --check.
[group('bindings')]
gen-bindings *args:
    ^cargo run --locked --quiet -p axion-cli --bin gen-bindings -- {{args}}
