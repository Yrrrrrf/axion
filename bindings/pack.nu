#!/usr/bin/env nu
# Build the all-driver executable once for the Go, Python, TypeScript, and Kotlin packages.

use _shared/native.nu [AXION_ALL_FEATURES axion-workspace-version axion-build-native]

const here = (path self | path dirname)

def main [target: string = "all"] {
    if $target not-in ["all" "go" "kotlin"] {
        print -e "usage: pack.nu [all|go|kotlin]"
        exit 2
    }
    let repo = ($here | path dirname)
    let version = (axion-workspace-version $repo)
    let dist = ($here | path join "dist")
    let work = (mktemp -d)
    try {
        let native = ($work | path join "native")
        mkdir $dist $native
        axion-build-native $repo $native axion $AXION_ALL_FEATURES
        let server = ($native | path join "axion")

        if $target == "all" {
            pack-typescript $repo $work $server $version $dist
            pack-python $repo $work $server $version $dist
        }
        if $target in ["all" "kotlin"] {
            pack-kotlin $repo $work $server $version $dist
        }
        if $target in ["all" "go"] {
            pack-go $repo $work $server $version $dist
        }
    } finally {
        rm -r -f $work
    }
}

def pack-typescript [repo: path, work: path, server: path, version: string, dist: path] {
    let source = ($here | path join "typescript")
    let out = ($work | path join "typescript")
    mkdir ($out | path join "bin")
    for file in ["package.json" "package-lock.json" "tsconfig.json" "README.md"] {
        cp ($source | path join $file) $out
    }
    cp -r ($source | path join "src") $out
    cp ($repo | path join "LICENSE") $out
    ^install -m 755 $server ($out | path join "bin" "axion")

    cd $out
    # Redirect rather than `| ignore`, which would hide a failure.
    ^npm version $version --allow-same-version --no-git-tag-version o> /dev/null
    ^npm ci
    ^npm run build
    ^npm pack --pack-destination $dist
}

def pack-python [repo: path, work: path, server: path, version: string, dist: path] {
    let source = ($here | path join "python")
    let out = ($work | path join "python")
    let module = ($out | path join "src" "axion")
    mkdir ($module | path join "bin")
    for file in ["pyproject.toml" "setup.py" "README.md"] {
        cp ($source | path join $file) $out
    }
    for file in ["__init__.py" "_launcher_generated.py" "py.typed"] {
        cp ($source | path join "src" "axion" $file) $module
    }
    cp ($repo | path join "LICENSE") $out
    ^install -m 755 $server ($module | path join "bin" "axion")

    let manifest = ($out | path join "pyproject.toml")
    open --raw $manifest
    | str replace --all --regex '(?m)^version = .*' $'version = "($version)"'
    | save -f $manifest
    ^uv build --wheel --out-dir $dist $out
}

def pack-kotlin [repo: path, work: path, server: path, version: string, dist: path] {
    let source = ($here | path join "kotlin")
    let out = ($work | path join "kotlin")
    mkdir $out
    for file in ["build.gradle.kts" "settings.gradle.kts"] {
        cp ($source | path join $file) $out
    }
    cp -r ($source | path join "src") $out
    let maven = ($dist | path join "maven")
    ^gradle --no-daemon -p $out publishAxionPublicationToBindingsRepository $"-PaxionVersion=($version)" $"-PaxionExecutable=($server)" $"-PaxionLicense=($repo | path join 'LICENSE')" $"-PaxionRepository=($maven)"
    print $"Built ($maven)/io/github/yrrrrrf/axion-kotlin/($version)"
}

def pack-go [repo: path, work: path, server: path, version: string, dist: path] {
    let source = ($here | path join "go")
    let module = $"axion-go-($version)"
    let out = ($work | path join $module)
    mkdir $out
    for file in (ls $source | where name ends-with ".go" | get name) {
        cp $file $out
    }
    for file in ["go.mod" "README.md"] {
        cp ($source | path join $file) $out
    }
    cp ($repo | path join "LICENSE") $out
    cp -r ($source | path join "examples") $out
    ^install -m 644 $server ($out | path join "axion-linux-amd64")
    r#'package axion

import _ "embed"

//go:embed axion-linux-amd64
var nativeServer []byte

func init() { bundledExecutable = nativeServer }
'# | save ($out | path join "bundled_linux_amd64.go")

    let archive = $"($module).tar.gz"
    ^tar -C $work -czf ($work | path join $archive) $module
    mv -f ($work | path join $archive) $dist
    print $"Built ($dist | path join $archive)"
}
