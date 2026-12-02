#!/usr/bin/env bash
set -euo pipefail

export MSSQL_SA_PASSWORD="${MSSQL_SA_PASSWORD:-${DB_PASSWORD:-}}"
: "${MSSQL_SA_PASSWORD:?Set DB_PASSWORD or MSSQL_SA_PASSWORD at container startup}"
export SQLCMDPASSWORD="$MSSQL_SA_PASSWORD"

if [[ -x /opt/mssql-tools18/bin/sqlcmd ]]; then
    sqlcmd=(/opt/mssql-tools18/bin/sqlcmd -C)
elif [[ -x /opt/mssql-tools/bin/sqlcmd ]]; then
    sqlcmd=(/opt/mssql-tools/bin/sqlcmd)
else
    echo "sqlcmd not found in image" >&2
    exit 1
fi

/opt/mssql/bin/sqlservr &
sql_pid=$!
trap 'kill -TERM "$sql_pid" 2>/dev/null || true; wait "$sql_pid" 2>/dev/null || true' EXIT
trap 'exit 143' TERM
trap 'exit 130' INT
client=("${sqlcmd[@]}" -S localhost -U sa -l 2 -b)

echo "Waiting for SQL Server..."
for ((attempt = 1; attempt <= 60; attempt++)); do
    if "${client[@]}" -Q "SELECT 1" >/dev/null 2>&1; then
        "${client[@]}" -i /opt/axion-db/schema.sql
        echo "Axion SQL Server fixture initialized."
        wait "$sql_pid"
        exit 0
    fi
    if ! kill -0 "$sql_pid" 2>/dev/null; then
        echo "SQL Server exited before initialization." >&2
        exit 1
    fi
    sleep 1
done

echo "SQL Server did not become ready." >&2
exit 1
