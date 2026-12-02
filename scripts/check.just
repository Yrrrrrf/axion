[doc('Format Rust sources across the workspace')]
[group('check')]
fmt:
    ^cargo fmt --all

[doc('Run strict Clippy lints across all workspace targets (0 warnings policy)')]
[group('check')]
lint:
    ^cargo clippy --workspace --all-targets -- -D warnings

[doc('Check Cargo feature matrix (default, no-default-features, mssql, all-features)')]
[group('check')]
[script]
[positional-arguments]
types *args:
    def --wrapped main [...args: string] {
        let forwarded = ($args | where {|a| ($a | is-not-empty) })
        ^cargo check --workspace ...$forwarded
        ^cargo check -p axion --no-default-features ...$forwarded
        ^cargo check -p axion --features mssql --examples ...$forwarded
        ^cargo check -p axion --all-features --examples ...$forwarded
    }

[doc('Enforce zero #[allow(...)] policy and locked Cargo.lock integrity')]
[group('check')]
[script]
audit:
    ^cargo metadata --locked --format-version 1 | ignore
    let hits = (
        glob "src/**/*.rs"
        | each {|file|
            let matches = (open $file | lines | enumerate | where {|l| $l.item =~ '#\[allow\(' })
            if ($matches | is-not-empty) {
                $matches | each {|m| $"($file):($m.index + 1): ($m.item | str trim)" }
            }
        }
        | flatten
    )
    if ($hits | is-not-empty) {
        print ($hits | str join "\n")
        error make { msg: $"Found ($hits | length) forbidden #[allow(...)] attribute(s) in src/" }
    }
    print "Audit passed: Cargo.lock is valid and 0 #[allow(...)] attributes in src/."

[doc('Report workspace crate health (files, LOC, and TODO/FIXME count)')]
[group('check')]
[script]
health:
    let crates = [
        "src/axion",
        "src/axion-macros",
        "src/axion-core/axion-db",
        "src/axion-core/axion-server",
        "src/axion-drivers/axion-postgres",
        "src/axion-drivers/axion-sqlite",
        "src/axion-drivers/axion-turso",
        "src/axion-drivers/axion-surrealql",
        "src/axion-drivers/axion-mssql"
    ]
    let report = ($crates | each {|dir|
        let clean = ($dir | str replace --all '\' '/')
        let files = (glob $"($clean)/src/**/*.rs")
        let lines = ($files | each {|f| open $f | lines | length } | math sum)
        let todos = ($files | each {|f| open $f | lines | where {|l| $l =~ '(TODO|FIXME|todo!|unimplemented!)' } | length } | math sum)
        { crate: $dir, files: ($files | length), lines: $lines, markers: $todos }
    })
    print ($report | table)

[doc('Run formatting, lint, feature-matrix types, audit, and health gates')]
[group('check')]
check *args: fmt lint (types args) audit health
