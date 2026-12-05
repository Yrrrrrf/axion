"""Full Axion CLI example, with the same options as the Rust and C# examples."""

import argparse
import os
from pathlib import Path
import signal
import sys
from urllib.parse import quote

from axion import Axion, AxionStartError, Driver


def env(*names: str) -> str | None:
    return next((value for name in names if (value := os.environ.get(name, "").strip())), None)


def required(*names: str) -> str:
    value = env(*names)
    if value is None:
        raise ValueError(f"Missing {' or '.join(names)}")
    return value


def load_env_file(named: Path | None) -> None:
    cwd = Path.cwd()
    path = named or next(
        (candidate for folder in (cwd, *cwd.parents) if (candidate := folder / ".env").is_file()),
        None,
    )
    if path is None:
        return
    for line in path.read_text(encoding="utf-8").splitlines():
        name, separator, value = line.strip().removeprefix("export ").partition("=")
        name, value = name.strip(), value.strip()
        if not separator or not name or name.startswith("#"):
            continue
        if len(value) >= 2 and value[0] in "\"'" and value[0] == value[-1]:
            value = value[1:-1]
        else:
            value = value.partition(" #")[0].rstrip()
        if named is not None:
            os.environ[name] = value
        else:
            os.environ.setdefault(name, value)
    print(f"Loaded environment from {path}", flush=True)


def database_host(driver: Driver) -> str:
    host = (env("DB_HOST", "POSTGRES_HOST") if driver == "postgres" else env("DB_HOST")) or "localhost"
    if host in ("db", driver, "host.docker.internal", "host.containers.internal"):
        print(f"DB_HOST='{host}' is a container hostname; connecting to 'localhost' instead", file=sys.stderr)
        return "localhost"
    return host


def database_url(driver: Driver) -> str:
    url = env("DATABASE_URL", "MSSQL_URL") if driver == "mssql" else env("DATABASE_URL")
    if url:
        return url
    if driver == "mssql":
        def quoted(value: str) -> str:
            return '"' + value.replace('"', '""') + '"'

        server = env("DB_SERVER") or f"{database_host(driver)},{env('DB_PORT') or '1433'}"
        return (
            f"Server={server};Database={quoted(required('DB_NAME'))};User Id={quoted(required('DB_USER'))};"
            f"Password={quoted(env('DB_PASSWORD') or '')};Encrypt={env('DB_ENCRYPT') or 'true'};"
            f"TrustServerCertificate={env('DB_TRUST_CERTIFICATE') or 'false'}"
        )
    user = quote(required("DB_OWNER_ADMIN", "POSTGRES_USER", "DB_USER"), safe="")
    password = env("DB_OWNER_PWORD", "POSTGRES_PASSWORD", "DB_PASSWORD")
    auth = f"{user}:{quote(password, safe='')}" if password else user
    port = env("DB_PORT", "POSTGRES_PORT") or "5432"
    database = quote(required("DB_NAME", "POSTGRES_DB"), safe="")
    return f"postgresql://{auth}@{database_host(driver)}:{port}/{database}"


def main() -> int:
    log_filter = env("RUST_LOG") or "info,tower_http=info"
    parser = argparse.ArgumentParser(prog="full", usage="full [ENV_FILE] [OPTIONS]", allow_abbrev=False)
    parser.add_argument("env_file", metavar="ENV_FILE", type=Path, nargs="?")
    parser.add_argument("-e", "--env-file", dest="named_env_file", type=Path, metavar="PATH")
    parser.add_argument("--driver", choices=("postgres", "mssql"), help="default: AXION_DRIVER or postgres")
    parser.add_argument("-s", "--schemas", metavar="CSV", help="default: all non-system schemas")
    parser.add_argument("-l", "--listen", metavar="ADDR", help="default: 127.0.0.1:8000, falls back to :3000")
    parser.add_argument("--scalar-only", dest="docs", action="store_const", const="scalar")
    parser.add_argument("--no-docs", dest="docs", action="store_const", const="none")
    parser.add_argument("--full", action="store_true", help="list every column and route")
    parser.add_argument("-q", "--summary-only", action="store_true", help="skip column and route details")
    args = parser.parse_args()
    if args.named_env_file is not None and args.env_file is not None:
        parser.error("provide a single .env file")
    load_env_file(args.named_env_file or args.env_file)
    driver = args.driver or env("AXION_DRIVER") or "postgres"
    if driver not in ("postgres", "mssql"):
        parser.error(f"unknown driver: {driver}")
    url = database_url(driver)
    raw_schemas = args.schemas if args.schemas is not None else env("AXION_SCHEMAS") or ""
    schemas = [schema for name in raw_schemas.split(",") if (schema := name.strip())]
    database = "PostgreSQL" if driver == "postgres" else "SQL Server"
    print(
        f"Discovering schemas: {', '.join(schemas)}" if schemas
        else f"No AXION_SCHEMAS specified; discovering all non-system {database} schemas",
        flush=True,
    )
    settings: dict[str, object] = {"cors": True, "full_report": args.full}
    if args.docs:
        scalar = args.docs == "scalar"
        settings["docs"] = dict(openapi=scalar, scalar=scalar, swagger=False, redoc=False, studio=False)

    def serve(address: str) -> int:
        with Axion.start(
            url, driver=driver, schemas=schemas, listen=address, settings=settings,
            details=not args.summary_only, summary=True, log_filter=log_filter,
        ) as server:
            return server.wait()

    listen = args.listen if args.listen is not None else env("AXION_LISTEN")
    if listen is not None:
        return serve(listen)
    try:
        return serve("127.0.0.1:8000")
    except AxionStartError as error:
        if not error.address_in_use:
            raise
        print("127.0.0.1:8000 is already in use; falling back to 127.0.0.1:3000", file=sys.stderr)
        return serve("127.0.0.1:3000")


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(0)
    except (AxionStartError, OSError, ValueError) as error:
        print(f"Error: {error}", file=sys.stderr)
        sys.exit(1)
