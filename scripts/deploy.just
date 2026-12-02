[doc('Run tests first, then all check gates')]
[group('ci')]
ci *args: (test args) (check args)

[doc('Run CI, then build the optimized workspace release binaries')]
[group('deploy')]
[script]
[positional-arguments]
build *args: (ci args)
    def --wrapped main [...args: string] {
        let forwarded = ($args | where {|a| ($a | is-not-empty) })
        if ($forwarded | is-empty) {
            ^cargo build --release --workspace
        } else {
            ^cargo build --release --workspace ...$forwarded
        }
    }

[doc('Run the gated release build, then launch the sqlite example server')]
[group('deploy')]
[script]
[positional-arguments]
preview *args: (build args)
    def --wrapped main [...args: string] {
        let forwarded = ($args | where {|a| ($a | is-not-empty) })
        ^cargo run --release --example sqlite -- ...$forwarded
    }

[doc('Prepare a clean workspace, then run the gated release build')]
[group('deploy')]
cycle *args: prepare (build args)
