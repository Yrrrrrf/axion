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
