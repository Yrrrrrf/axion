[doc('Run an Axion example target (sqlite, postgres, turso, surrealql, mssql, full)')]
[group('dev')]
[script]
[positional-arguments]
run target='' *args:
    def --wrapped main [target: string = "", ...args: string] {
        let targets = ["sqlite", "postgres", "turso", "surrealql", "mssql", "full"]
        let chosen = if ($target | is-empty) {
            if (is-terminal --stdin) {
                (^gum choose --header "Select Axion example target:" ...$targets | str trim)
            } else {
                error make { msg: $"No target supplied. Valid targets: ($targets | str join ', ')" }
            }
        } else {
            $target
        }

        if not ($chosen in $targets) {
            error make { msg: $"Unknown target '($chosen)'. Valid targets: ($targets | str join ', ')" }
        }

        match $chosen {
            "sqlite" => { ^cargo run --example sqlite -- ...$args }
            "postgres" => { ^cargo run --example postgres -- ...$args }
            "turso" => { ^cargo run --example turso --features turso -- ...$args }
            "surrealql" => { ^cargo run --example surrealql --features surrealql-mem -- ...$args }
            "mssql" => { ^cargo run --example mssql --features mssql -- ...$args }
            "full" => { ^cargo run --example full -- ...$args }
        }
    }

[doc('Prune build artifacts and local caches')]
[group('dev')]
[script]
prune:
    for path in ["target", ".justcache"] {
        if ($path | path exists) {
            rm -r -f $path
            print $"Removed ($path)"
        }
    }

[doc('Prune workspace state and fetch locked Cargo dependencies')]
[group('dev')]
prepare: prune
    ^cargo fetch --locked
