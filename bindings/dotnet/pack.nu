#!/usr/bin/env nu
# Build and pack an Axion server for .NET.
#
#   ./pack.nu <mssql|all> [version]  writes dist/linux-x64/ and dist/nuget/
#
# The executable is built in Debian bookworm so it runs on stock Linux images; a binary built
# under Nix would look for its loader in /nix/store.

use ../_shared/native.nu [AXION_ALL_FEATURES axion-workspace-version axion-build-native]

const here = (path self | path dirname)

def main [driver?: string, version?: string] {
    let choice = match $driver {
        "mssql" => {package: "Axion.MSSql", features: "mssql,remote,grpc"}
        "all" => {package: "Axion.All", features: $AXION_ALL_FEATURES}
        _ => {
            print -e "usage: pack.nu <mssql|all> [version]"
            exit 2
        }
    }
    let repo = ($here | path dirname | path dirname)
    let version = if ($version | is-empty) {
        let stamp = (date now | date to-timezone utc | format date "%Y%m%d%H%M%S")
        $"(axion-workspace-version $repo)-local.($stamp)"
    } else {
        $version
    }
    let image = if ($env.AXION_DOTNET_IMAGE? | is-empty) {
        "mcr.microsoft.com/dotnet/sdk:10.0"
    } else {
        $env.AXION_DOTNET_IMAGE
    }
    let binaries = ($here | path join "dist" "linux-x64")
    let feed = ($here | path join "dist" "nuget")
    mkdir $binaries $feed

    axion-build-native $repo $binaries $"axion-($driver)" $choice.features

    print $"==> NuGet packages ($version) \(($image)\)"
    # The SDK image has no Nushell, so the two commands inside it run under its own shell.
    let commands = ([
        $"dotnet pack Axion.Core -c Release -o dist/nuget -p:Version=($version)"
        $"dotnet pack ($choice.package) -c Release -o dist/nuget -p:Version=($version) -p:RestoreAdditionalProjectSources=/work/dist/nuget"
    ] | str join "\n")
    ^podman run --rm -v $"($here):/work" -v "axion-nuget:/root/.nuget/packages" -w /work $image bash -euc $commands

    $"($version)\n" | save -f ($here | path join "dist" "version")
    print $"==> packed ($choice.package) ($version) into ($feed)"
}
