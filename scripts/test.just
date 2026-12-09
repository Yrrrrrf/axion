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
[script]
hurl:
    if (which hurl | is-empty) { error make {msg: "'hurl' is not installed on PATH"} }
    ^cargo build --quiet -p axion-cli
    let tmp = (mktemp -d)
    try {
        let db = ($tmp | path join "contract.db")
        stor open | query db "CREATE TABLE items (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, note TEXT)"
        stor open | query db "INSERT INTO items (name, note) VALUES ('Sample item', 'seeded')"
        stor export --file-name $db | ignore

        let config = ($tmp | path join "axion.toml")
        {
            server: {bind: "127.0.0.1:0"}
            database: {driver: "sqlite", url: $"sqlite:($db)"}
            api: {title: "Axion Hurl Contract", metadata: true, health: true}
        } | to toml | save $config

        let log = ($tmp | path join "stderr.log")
        let server = (job spawn { ^./target/debug/axion serve --config $config o> ($tmp | path join "stdout.log") e> $log })
        try {
            mut base = ""
            for _ in 1..50 {
                sleep 100ms
                # The summary header: `<title> <version> at http://… (N routes mounted)`
                let found = if ($log | path exists) {
                    open --raw $log | parse --regex ' at (?<url>http://\S+) .*routes mounted\)'
                } else { [] }
                if ($found | is-not-empty) {
                    $base = $found.0.url
                    break
                }
            }
            if ($base | is-empty) {
                let output = if ($log | path exists) { open --raw $log } else { "" }
                error make {msg: $"axion serve failed to become ready\n($output)"}
            }
            ^hurl --test --variable $"base=($base)" tests/contract/api.hurl
        } finally {
            # The job is already gone if the server exited on its own.
            if $server in (job list | get id) { job kill $server }
        }
    } finally {
        rm -r -f $tmp
    }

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

