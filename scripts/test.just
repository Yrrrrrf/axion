[doc('Run workspace unit, integration, and trybuild UI tests')]
[group('test')]
[script]
[positional-arguments]
test *args:
    def --wrapped main [...args: string] {
        let non_empty = ($args | where {|a| ($a | is-not-empty) })
        let forwarded = if ($non_empty | is-not-empty) and (($non_empty | first) == "--") {
            $non_empty | skip 1
        } else {
            $non_empty
        }
        if ($forwarded | is-empty) {
            ^cargo test --workspace
        } else if ($forwarded | any {|a| $a == "-p" or $a == "--package" }) {
            ^cargo test ...$forwarded
        } else {
            ^cargo test --workspace ...$forwarded
        }
    }

[doc('Run full feature-matrix test suite (including turso, surrealql-mem, mssql)')]
[group('test')]
[script]
[positional-arguments]
coverage *args:
    def --wrapped main [...args: string] {
        let forwarded = ($args | where {|a| ($a | is-not-empty) })
        if ($forwarded | is-empty) {
            ^cargo test --workspace --all-features
        } else {
            ^cargo test --workspace --all-features ...$forwarded
        }
    }

[doc('Run black-box Hurl HTTP contract tests against the compiled axion CLI binary')]
[group('test')]
hurl:
    #!/usr/bin/env bash
    set -euo pipefail
    command -v hurl >/dev/null 2>&1 || { echo "error: 'hurl' is not installed on PATH" >&2; exit 1; }
    cargo build --quiet -p axion-cli
    tmpdir="$(mktemp -d)"
    server_pid=""
    cleanup() {
        [[ -n "$server_pid" ]] && kill "$server_pid" 2>/dev/null || true
        rm -rf "$tmpdir"
    }
    trap cleanup EXIT
    seed_sql="CREATE TABLE items (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, note TEXT); INSERT INTO items (name, note) VALUES ('Sample item', 'seeded');"
    if command -v sqlite3 >/dev/null 2>&1; then
        sqlite3 "$tmpdir/contract.db" "$seed_sql"
    elif command -v python3 >/dev/null 2>&1; then
        python3 -c "import sqlite3, sys; c = sqlite3.connect(sys.argv[1]); c.executescript(sys.argv[2]); c.commit()" "$tmpdir/contract.db" "$seed_sql"
    elif command -v bun >/dev/null 2>&1; then
        bun -e "import { Database } from 'bun:sqlite'; const db = new Database(process.argv[1]); db.exec(process.argv[2]); db.close();" "$tmpdir/contract.db" "$seed_sql"
    else
        echo "error: need 'sqlite3', 'python3', or 'bun' to seed the temporary SQLite fixture" >&2
        exit 1
    fi
    cat > "$tmpdir/axion.toml" <<EOF
    [server]
    bind = "127.0.0.1:0"

    [database]
    driver = "sqlite"
    url = "sqlite:$tmpdir/contract.db"

    [api]
    title = "Axion Hurl Contract"
    metadata = true
    health = true
    EOF
    ./target/debug/axion serve --config "$tmpdir/axion.toml" >"$tmpdir/stdout.log" 2>"$tmpdir/stderr.log" &
    server_pid=$!
    base_url=""
    for _ in $(seq 1 50); do
        # The summary header: `<title> <version> at http://… (N routes mounted)`
        if grep -q " at http://.* routes mounted)" "$tmpdir/stderr.log"; then
            base_url="$(grep -m1 -o " at http://[^ ]*" "$tmpdir/stderr.log" | sed "s/^ at //")"
            break
        fi
        sleep 0.1
    done
    if [[ -z "$base_url" ]]; then
        echo "error: axion serve failed to become ready" >&2
        cat "$tmpdir/stderr.log" >&2
        exit 1
    fi
    hurl --test --variable "base=$base_url" tests/contract/api.hurl

[doc('Run the cross-database Axion benchmark CLI (e.g. `just bench surql --only expand_d1 --diff`)')]
[group('test')]
[script]
[positional-arguments]
bench *args:
    def --wrapped main [...args: string] {
        let forwarded = ($args | where {|a| ($a | is-not-empty) })
        ^cargo run --release --bin bench -- ...$forwarded
    }

[doc('Build and verify the Rust CLI and installed bindings against disposable A-Hub databases')]
[group('test')]
[script]
[positional-arguments]
verify-ahub *args:
    def --wrapped main [...args: string] {
        ^uv run --no-project python -B tests/bindings/ahub.py ...$args
    }

[doc('Rehearse the PostgreSQL pilot with packaged Axion, role isolation, and restart tests')]
[group('test')]
[script]
[positional-arguments]
verify-postgres-pilot *args:
    def --wrapped main [...args: string] {
        ^uv run --no-project python -B tests/bindings/postgres_pilot.py ...$args
    }

