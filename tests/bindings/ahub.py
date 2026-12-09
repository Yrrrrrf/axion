"""Verify the packaged Axion launchers against a local A-Hub checkout."""

import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import signal
import socket
import subprocess
import sys
from tempfile import TemporaryDirectory, mkdtemp
import tomllib
from urllib.error import HTTPError
from urllib.parse import quote, urlencode
from urllib.request import Request, urlopen

from parity import ROOT, get, poll, prepare_go_consumer, prepare_kotlin_consumer


DRIVERS = {
    "pgsql": "postgres", "sqlite": "sqlite", "sqlserver": "mssql",
    "surql": "surrealql", "turso": "turso",
}
PROBES = ROOT / "tests/bindings/probes/ahub"
SURREAL_CONFIG = ROOT / "tests/fixtures/ahub-surrealdb.toml"
SURREAL = tomllib.loads(SURREAL_CONFIG.read_text())
EXCLUDED = SURREAL["api"]["exclude_resources"]


def run_logged(command, log: Path, *, cwd: Path, env=None, timeout=None, check=True):
    with log.open("w") as output:
        result = subprocess.run(command, cwd=cwd, env=env, timeout=timeout,
                                stdout=output, stderr=subprocess.STDOUT)
    if check and result.returncode:
        raise RuntimeError(f"{command[0]} {command[1]} failed with status {result.returncode}. See {log}")
    return result.returncode


def install_consumers(bindings: Path, work: Path, logs: Path):
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    dist = bindings / "dist"
    dotnet = bindings / "dotnet/dist"
    dotnet_version = (dotnet / "version").read_text().strip()
    if dotnet_version.split("-")[0] != version:
        raise RuntimeError(f"Expected Axion {version}, found NuGet version {dotnet_version}.")

    go, _ = prepare_go_consumer(dist / f"axion-go-{version}.tar.gz", work)
    shutil.copy(PROBES / "start.go", go)
    go_bin = work / "go-axion"
    run_logged(["go", "build", "-o", go_bin, "start.go"], logs / "go-build.log", cwd=go,
               env={**os.environ, "GOWORK": "off"})

    ts = work / "ts"
    ts.mkdir()
    run_logged(["npm", "install", "--no-audit", "--no-fund", dist / f"yrrrrrf-axion-{version}.tgz"],
               logs / "npm-install.log", cwd=ts)
    shutil.copy(PROBES / "start.mts", ts)

    python = work / "venv/bin/python"
    run_logged(["uv", "venv", python.parent.parent], logs / "python-venv.log", cwd=work)
    wheel = dist / f"axion_db-{version}-py3-none-linux_x86_64.whl"
    run_logged(["uv", "pip", "install", "--python", python, wheel], logs / "python-install.log", cwd=work)
    shutil.copy(PROBES / "start.py", work)

    cs = work / "cs"
    cs.mkdir()
    sdk_major = subprocess.check_output(["dotnet", "--version"], cwd=ROOT, text=True).split(".")[0]
    shutil.copy(PROBES / "Program.cs", cs)
    (cs / "Consumer.csproj").write_text(f"""<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <OutputType>Exe</OutputType>
    <TargetFramework>net{sdk_major}.0</TargetFramework>
    <ImplicitUsings>enable</ImplicitUsings>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Axion.All" Version="{dotnet_version}" />
  </ItemGroup>
</Project>
""")
    run_logged(["dotnet", "restore", "--source", dotnet / "nuget", "--source", "https://api.nuget.org/v3/index.json",
                "--ignore-failed-sources"], logs / "dotnet-restore.log", cwd=cs)
    run_logged(["dotnet", "build", "--no-restore", "--output", "out"], logs / "dotnet-build.log", cwd=cs)
    with (logs / "kotlin-build.log").open("w") as output:
        java = prepare_kotlin_consumer(dist / "maven", work, PROBES / "Start.kt", output=output)
    return {
        "Rust": [dotnet / "linux-x64/axion-all"],
        "Go": [go_bin],
        "TypeScript": ["node", ts / "start.mts"],
        "Python": [python, work / "start.py"],
        "C#": ["dotnet", cs / "out/Consumer.dll"],
        "Kotlin": [*java, "axion.probe.StartKt"],
    }


def fixture_env(work: Path):
    host = "127.0.0.1"
    with socket.socket() as pg, socket.socket() as sql, socket.socket() as surreal:
        for listener in (pg, sql, surreal):
            listener.bind((host, 0))
        pg_port, sql_port, surreal_port = (str(listener.getsockname()[1]) for listener in (pg, sql, surreal))
    name = "axion-ahub-" + secrets.token_hex(8)
    env = {key: value for key, value in os.environ.items()
           if not key.startswith(("AHUB_", "AXION_")) and key != "PYTHONPATH"}
    return env | {
        "AHUB_DATABASE": SURREAL["database"]["database"],
        "AHUB_PG_CONTAINER": name + "-pg", "AHUB_PG_VOLUME": name + "-pg-data", "AHUB_PG_PORT": pg_port,
        "AHUB_SQLSERVER_CONTAINER": name + "-sql", "AHUB_SQLSERVER_PORT": sql_port,
        "AHUB_SURREAL_CONTAINER": name + "-surql", "AHUB_SURREAL_VOLUME": name + "-surql-data",
        "AHUB_SURREAL_PORT": surreal_port,
        "AHUB_SQLITE_DATA_DIR": str(work / "sqlite"), "AHUB_TURSO_DATA_DIR": str(work / "turso"),
        "POSTGRES_USER": "a_hub_admin", "POSTGRES_PASSWORD": secrets.token_hex(16),
        "MSSQL_SA_PASSWORD": "Aa1!" + secrets.token_hex(16),
        "SURREAL_USER": "root", "SURREAL_PASS": secrets.token_hex(16),
        "SURREAL_NAMESPACE": SURREAL["database"]["namespace"],
    }


def database_url(engine: str, env):
    name = env["AHUB_DATABASE"]
    if engine == "pgsql":
        return f"postgresql://{env['POSTGRES_USER']}:{env['POSTGRES_PASSWORD']}@127.0.0.1:{env['AHUB_PG_PORT']}/{name}"
    if engine == "sqlserver":
        return (f"Server=127.0.0.1,{env['AHUB_SQLSERVER_PORT']};Database={name};User Id=sa;"
                f"Password={env['MSSQL_SA_PASSWORD']};Encrypt=true;TrustServerCertificate=true")
    if engine == "surql":
        return f"ws://{env['SURREAL_USER']}:{env['SURREAL_PASS']}@127.0.0.1:{env['AHUB_SURREAL_PORT']}"
    return f"{engine}://{env[f'AHUB_{engine.upper()}_DATA_DIR']}/{name}.db"


@contextmanager
def ready_server(command, env, work: Path, log: Path):
    with log.open("w") as stdout, log.with_suffix(".stderr").open("w") as stderr:
        process = subprocess.Popen(command, cwd=work, env=env, stdin=subprocess.PIPE,
                                   stdout=stdout, stderr=stderr, start_new_session=True)
        try:
            def ready():
                for line in log.read_text(errors="replace").splitlines():
                    if not line.startswith("{"):
                        continue
                    try:
                        event = json.loads(line)
                    except json.JSONDecodeError:
                        continue
                    if isinstance(event, dict) and event.get("url") and event.get("grpc_url"):
                        return event["url"], event["grpc_url"]
                if process.poll() is not None:
                    raise RuntimeError(f"Server exited before readiness (status {process.returncode}). See {log} and its stderr log.")
                return None

            yield poll(ready, f"Timed out waiting for HTTP and gRPC readiness. See {log}", timeout=40)
        finally:
            process.stdin.close()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait(timeout=5)
    if process.returncode:
        raise RuntimeError(f"Server shutdown exited with status {process.returncode}. See {log}")


def grpc_call(base: str, method: str, payload=b""):
    frame = b"\0" + len(payload).to_bytes(4, "big") + payload
    response = subprocess.run(
        ["curl", "--http2-prior-knowledge", "--noproxy", "*", "--silent", "--show-error", "--max-time", "10",
         "--dump-header", "-", "--header", "Content-Type: application/grpc", "--header", "TE: trailers",
         "--data-binary", "@-", base + method],
        input=frame, capture_output=True, check=True, timeout=15,
    ).stdout
    headers, _, body = response.partition(b"\r\n\r\n")
    size = int.from_bytes(body[1:5], "big") if len(body) >= 5 else 0
    trailers = body[5 + size:]
    statuses = re.findall(rb"(?:^|\r\n)grpc-status: (\d+)", headers + b"\r\n" + trailers, re.I)
    if not statuses:
        raise RuntimeError(f"{method} did not return a gRPC status")
    return int(statuses[-1]), body[5:5 + size]


def check_exposure(http: str, grpc: str):
    status, _, graph = get(http + "/dt/graph")
    if status != 200:
        raise RuntimeError(f"HTTP schema graph returned {status}")
    names = {row["id"]["name"] for row in graph["resources"]}
    grpc_status, grpc_graph = grpc_call(grpc, "/axion.v1.EngineService/GetGraph")
    if "academic__course" not in names or grpc_status != 0 or b"academic__course" not in grpc_graph:
        raise RuntimeError("SurrealDB public resources are missing from HTTP or gRPC discovery")
    for resource in EXCLUDED:
        namespace, name = resource.split(".", 1)
        route = f"/{namespace}/{name}"
        if name in names or name.encode() in grpc_graph or get(http + route)[0] != 404:
            raise RuntimeError(f"Excluded resource {resource} is exposed")
        ns, table = namespace.encode(), name.encode()
        payload = bytes([10, len(ns)]) + ns + bytes([18, len(table)]) + table
        if grpc_call(grpc, "/axion.v1.EngineService/List", payload)[0] != 5:
            raise RuntimeError(f"gRPC does not return NOT_FOUND for {resource}")


def write(http: str, method: str, data=None):
    request = Request(http, method=method, data=None if data is None else json.dumps(data).encode(),
                      headers={"Content-Type": "application/json"})
    try:
        with urlopen(request, timeout=10) as response:
            body = response.read()
            return response.status, json.loads(body) if body else None
    except HTTPError as error:
        return error.code, None


def check_scheduling(http: str, ahub: Path):
    scenario = json.loads((ahub / "tests/data/workflows.json").read_text())["schedule"]
    base = http + "/" + SURREAL["database"]["namespace"]
    course_query = urlencode({"code": scenario["course_code"]})
    course = get(f"{base}/academic__course?{course_query}")[2][0]
    offer_query = urlencode({"course_id": course["id"], "limit": 1})
    offer = get(f"{base}/course_offer__course_offer?{offer_query}")[2][0]
    room = get(f"{base}/infrastruct__room?limit=1")[2][0]
    schedules = base + "/course_offer__course_schedule"
    collection = schedules + "?" + urlencode({"course_offer_id": offer["id"], "limit": 200, "order_by": "id"})
    before = get(collection)[2]
    payload = {"course_offer_id": offer["id"], "location_id": room["id"], "day_of_week": scenario["weekday"],
               "start_time": scenario["start"], "end_time": scenario["end"]}
    status, row = write(schedules, "POST", payload)
    if status != 201:
        raise RuntimeError(f"Creating a SurrealDB schedule returned {status}")
    item = schedules + "/" + quote(row["id"], safe="")
    try:
        status, _ = write(item, "PATCH", {"end_time": "00:06:30"})
        persisted = get(item)[2]
        if status != 200 or persisted["end_time"] != "00:06:30":
            raise RuntimeError(f"Updating a SurrealDB schedule returned {status} or failed to persist")
        status, _ = write(schedules, "POST", payload)
        if status < 400:
            raise RuntimeError(f"Overlapping SurrealDB schedule was accepted with status {status}")
        if get(item)[2] != persisted:
            raise RuntimeError("Rejected schedule changed the persisted meeting")
    finally:
        status, _ = write(item, "DELETE")
        if status not in (200, 204):
            raise RuntimeError(f"Removing the test schedule returned {status}")
    if get(collection)[2] != before:
        raise RuntimeError("SurrealDB scheduling changed the fixture rows")


def verify_launch(engine, language, command, env, ahub, work, logs):
    name = f"{engine}-{language}"
    env = env | {"DATABASE_URL": database_url(engine, env), "AXION_TEST_DRIVER": DRIVERS[engine],
                 "AXION_TEST_EXCLUDE_RESOURCES": ",".join(EXCLUDED), "RUST_LOG": "warn"}
    if language == "Rust":
        config = SURREAL_CONFIG if engine == "surql" else work / f"{engine}.json"
        if engine != "surql":
            config.write_text(json.dumps({
                "server": {"bind": "127.0.0.1:0", "grpc_bind": "127.0.0.1:0"},
                "database": {"driver": DRIVERS[engine], "url_env": "DATABASE_URL"},
            }))
        command = [*command, "serve", "--config", config, "--ready-json", "--exit-on-stdin-close"]
    log = logs / f"{name}.stdout"
    with ready_server(command, env, work, log) as (http, grpc):
        if grpc_call(grpc, "/grpc.health.v1.Health/Check") != (0, b"\x08\x01"):
            raise RuntimeError("gRPC health did not report SERVING")
        if engine == "surql":
            check_exposure(http, grpc)
            if language == "Rust":
                check_scheduling(http, ahub)
        http_log = logs / f"{name}.hurl.log"
        run_logged(["just", "test-api", engine, http, "--max-time", "10"], http_log, cwd=ahub, env=env, timeout=120)
        output = http_log.read_text()
        if output.count("Topic snapshot restored") != 2:
            raise RuntimeError(f"Expected two restored topic snapshots. See {http_log}")
        requests = sum(map(int, re.findall(r"^Executed requests:\s+(\d+)", output, re.M)))
    if engine == "sqlserver":
        output = log.read_text() + log.with_suffix(".stderr").read_text()
        if re.search(r"code=3903\b|Operation rollback failed", output):
            raise RuntimeError(f"SQL Server reported a rollback error. See {log} and its stderr log")
    return requests


def verify_matrix(ahub, engines, commands, work, logs):
    env = fixture_env(work)
    results = []
    failed = False
    for engine in engines:
        try:
            run_logged(["just", "run", engine], logs / f"{engine}-setup.log", cwd=ahub, env=env, timeout=180)
            for language, command in commands.items():
                try:
                    requests = verify_launch(engine, language, command, env, ahub, work, logs)
                    results.append({"engine": engine, "language": language, "status": "PASS", "requests": requests})
                    print(f"PASS {engine} {language} ({requests} HTTP requests)", flush=True)
                except (OSError, LookupError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
                    results.append({"engine": engine, "language": language, "status": "FAIL", "error": str(error)})
                    print(f"FAIL {engine} {language}: {error}", flush=True)
                    failed = True
            run_logged(["just", "test-parity", engine], logs / f"{engine}-parity.log", cwd=ahub, env=env, timeout=120)
        except (OSError, RuntimeError, subprocess.SubprocessError) as error:
            print(f"FAIL {engine}: {error}", flush=True)
            failed = True
        finally:
            cleanup_log = logs / f"{engine}-cleanup.log"
            try:
                run_logged(["just", "prune", engine], cleanup_log, cwd=ahub, env=env, timeout=120)
            except (OSError, RuntimeError, subprocess.SubprocessError) as error:
                print(f"FAIL {engine} cleanup: {error}", flush=True)
                failed = True
    (logs / "matrix.json").write_text(json.dumps(results, indent=2) + "\n")
    passed = sum(row["status"] == "PASS" for row in results)
    requests = sum(row.get("requests", 0) for row in results)
    print(f"{passed}/{len(engines) * len(commands)} combinations passed. {requests} HTTP requests verified.")
    return not failed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("ahub", type=Path, help="path to the A-Hub test-server checkout")
    parser.add_argument("engines", metavar="engine", nargs="*", help=f"subset of {', '.join(DRIVERS)}")
    parser.add_argument("--bindings-dir", type=Path, help="reuse an Axion bindings directory with built packages")
    args = parser.parse_intermixed_args()
    engines = tuple(dict.fromkeys(args.engines)) or tuple(DRIVERS)
    if unknown := set(engines) - DRIVERS.keys():
        parser.error(f"unknown A-Hub engine: {', '.join(sorted(unknown))}")
    ahub = args.ahub.resolve()
    if not (ahub / "tests/http/run.nu").is_file():
        parser.error(f"A-Hub test runner not found in {ahub}")
    for tool in ("just", "nu", "podman", "hurl", "curl", "go", "npm", "node", "dotnet", "gradle", "java"):
        if shutil.which(tool) is None:
            parser.error(f"{tool} is required on PATH")

    logs = Path(mkdtemp(prefix="axion-ahub-logs-"))
    print(f"A-Hub verification logs: {logs}", flush=True)
    with TemporaryDirectory(prefix="axion-ahub-work-") as temp:
        work = Path(temp)
        bindings = args.bindings_dir.resolve() if args.bindings_dir else ROOT / "bindings"
        if args.bindings_dir is None:
            print("Building local binding packages", flush=True)
            run_logged(["just", "pkg-bindings"], logs / "packages.log", cwd=ROOT)
            run_logged(["just", "pkg", "all"], logs / "packages-dotnet.log", cwd=ROOT)
        commands = install_consumers(bindings, work, logs)
        print("Verifying A-Hub native fixtures", flush=True)
        native = run_logged(["just", "verify", "--report", logs / "native.md", *engines],
                            logs / "native.log", cwd=ahub, timeout=600, check=False)
        if native:
            print(f"FAIL A-Hub native verification. See {logs / 'native.log'}", flush=True)
        matrix_ok = verify_matrix(ahub, engines, commands, work, logs)
    return int(native != 0 or not matrix_ok)


if __name__ == "__main__":
    def interrupt(_signal, _frame):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, interrupt)
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        sys.exit(130)
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        sys.exit(str(error))
