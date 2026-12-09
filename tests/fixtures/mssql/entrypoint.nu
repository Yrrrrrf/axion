#!/usr/bin/nu
# Load the fixture schema from a detached process, then become SQL Server so it receives the
# container's signals directly.

def find-sqlcmd []: nothing -> record {
    if ("/opt/mssql-tools18/bin/sqlcmd" | path exists) {
        {bin: "/opt/mssql-tools18/bin/sqlcmd", flags: ["-C"]}
    } else if ("/opt/mssql-tools/bin/sqlcmd" | path exists) {
        {bin: "/opt/mssql-tools/bin/sqlcmd", flags: []}
    } else {
        error make {msg: "sqlcmd not found in image"}
    }
}

# SQL Server is process 1 by the time this is needed.
def stop-server [reason: string] {
    print -e $reason
    kill --signal 15 1
    exit 1
}

def "main init" [] {
    let sqlcmd = (find-sqlcmd)
    let args = ($sqlcmd.flags ++ ["-S" "localhost" "-U" "sa" "-l" "2" "-b"])
    print "Waiting for SQL Server..."
    for _ in 1..60 {
        if (do { ^$sqlcmd.bin ...$args -Q "SELECT 1" } | complete).exit_code == 0 {
            let load = (do { ^$sqlcmd.bin ...$args -i /opt/axion-db/schema.sql } | complete)
            print $load.stdout
            if $load.exit_code != 0 {
                stop-server $"Fixture schema failed to load.\n($load.stderr)"
            }
            print "Axion SQL Server fixture initialized."
            return
        }
        sleep 1sec
    }
    stop-server "SQL Server did not become ready."
}

def main [] {
    let password = ([$env.MSSQL_SA_PASSWORD? $env.DB_PASSWORD?] | where {|p| $p | is-not-empty } | get -o 0)
    if $password == null {
        print -e "Set DB_PASSWORD or MSSQL_SA_PASSWORD at container startup"
        exit 1
    }
    $env.MSSQL_SA_PASSWORD = $password
    $env.SQLCMDPASSWORD = $password
    find-sqlcmd | ignore

    ^setsid --fork $nu.current-exe /opt/axion-db/entrypoint.nu init
    exec /opt/mssql/bin/sqlservr
}
