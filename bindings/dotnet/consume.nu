#!/usr/bin/env nu
# Point a .NET project at the packages pack.nu just built.
#
#   ./consume.nu <project-dir> [package]     default package: Axion.MSSql
#
# Copies them into <project>/vendor/nuget (so container builds see them) and sets the
# PackageReference to that exact version, adding a nuget.config with that feed if there is none.

const here = (path self | path dirname)

def main [project: string, package: string = "Axion.MSSql"] {
    let project = ($project | path expand)
    if ($project | path type) != "dir" {
        error make {msg: $"not a directory: ($project)"}
    }
    let version = (open --raw ($here | path join "dist" "version") | str trim)
    let files = (ls -a $project | get name)
    let csproj = ($files | where {|f| $f ends-with ".csproj"} | get -o 0)
    if $csproj == null {
        error make {msg: $"no .csproj in ($project)"}
    }

    let vendor = ($project | path join "vendor" "nuget")
    mkdir $vendor
    for old in (ls -a $vendor | get name | where {|f| ($f | path basename) =~ '^Axion\..*\.nupkg$'}) {
        rm -f $old
    }

    # Restore needs the local feed; a version NuGet has never seen is found nowhere else.
    let config = ($files | where {|f| ($f | path basename | str lowercase) == "nuget.config"} | get -o 0)
    if $config == null {
        r#'<?xml version="1.0" encoding="utf-8"?>
<configuration>
  <packageSources>
    <add key="axion-local" value="vendor/nuget" />
    <add key="nuget.org" value="https://api.nuget.org/v3/index.json" />
  </packageSources>
</configuration>
'# | save ($project | path join "nuget.config")
        print $"==> wrote ($project)/nuget.config with the vendor/nuget feed"
    } else if not (open --raw $config | str contains "vendor/nuget") {
        print -e $"warning: ($config) has no vendor/nuget source; restore will not find ($package)"
    }
    let feed = ($here | path join "dist" "nuget")
    for name in ["Axion.Core" $package] {
        cp ($feed | path join $"($name).($version).nupkg") $vendor
    }

    let text = (open --raw $csproj)
    let updated = if ($text | str contains $'Include="($package)"') {
        let escaped = ($package | str replace --all "." '\.')
        let pattern = ('(Include="' + $escaped + '" Version=")[^"]*"')
        $text | str replace --all --regex $pattern ('${1}' + $version + '"')
    } else {
        let reference = $"<PackageReference Include=\"($package)\" Version=\"($version)\" />\n    <PackageReference "
        $text | str replace "<PackageReference " $reference
    }
    $updated | save -f $csproj

    # The executable too, so types can be generated before the app has ever been built.
    let tools = ($project | path join "vendor" "bin")
    mkdir $tools
    let binaries = (ls ($here | path join "dist" "linux-x64") | get name | where {|f| ($f | path basename) starts-with "axion-"})
    if ($binaries | is-empty) {
        error make {msg: "no built executable in dist/linux-x64; run pack.nu first"}
    }
    for binary in $binaries {
        ^install -m 755 $binary $"($tools)/"
    }
    print $"==> ($project) now references ($package) ($version)"
}
