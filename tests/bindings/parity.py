"""Install the packages and compare the full examples on disposable databases."""

import argparse
from contextlib import contextmanager
from difflib import unified_diff
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import signal
import sqlite3
import subprocess
import sys
import tarfile
import tomllib
from tempfile import TemporaryDirectory
import time
from urllib.error import HTTPError, URLError
from urllib.parse import urlsplit
from urllib.request import Request, urlopen

ROOT = Path(__file__).resolve().parents[2]
STARTUP = re.compile(r" at (http://127\.0\.0\.1:\d+) \((\d+) routes mounted\)")
DOCS = ("/openapi.json", "/scalar", "/docs", "/redoc", "/studio")
MODES = [
    (["--full"], (200,) * 5),
    (["--scalar-only", "--summary-only"], (200, 200, 404, 404, 404)),
    (["--no-docs", "-q"], (404,) * 5),
]


def podman(*args, **kwargs) -> str:
    return subprocess.check_output(["podman", *args], text=True, **kwargs).strip()


def poll(check, description: str, timeout: float = 60):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if result := check():
            return result
        time.sleep(0.2)
    raise TimeoutError(description)


@contextmanager
def fixture(driver: str):
    password = f"AxionPa55!{secrets.token_hex(8)}"
    if driver == "postgres":
        image = "docker.io/library/postgres:16"
        port = 5432
        environment = {"POSTGRES_USER": "axion", "POSTGRES_PASSWORD": password, "POSTGRES_DB": "axion"}
    else:
        image = podman("build", "-q", str(ROOT / "tests/fixtures/mssql")).splitlines()[-1]
        port = 1433
        environment = {"MSSQL_SA_PASSWORD": password}
    env_flags = [arg for key in environment for arg in ("-e", key)]
    container = podman(
        "run", "-d", "-p", f"127.0.0.1::{port}", *env_flags, image,
        env={**os.environ, **environment},
    )
    try:
        host_port = podman("port", container, f"{port}/tcp").rsplit(":", 1)[1]
        if driver == "postgres":
            psql = ["podman", "exec", container, "psql", "-U", "axion", "-d", "axion", "-v", "ON_ERROR_STOP=1"]
            poll(lambda: subprocess.run(
                [*psql, "-h", "127.0.0.1", "-c", "SELECT 1"],
                capture_output=True, timeout=5,
            ).returncode == 0, "PostgreSQL failed to initialize")
            subprocess.run([*psql, "-c", """
                CREATE TABLE items (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name text NOT NULL);
                INSERT INTO items(name) VALUES ('Sample item');
            """], check=True, stdout=subprocess.DEVNULL)
            yield f"postgresql://axion:{password}@127.0.0.1:{host_port}/axion", "public"
        else:
            poll(
                lambda: "Axion SQL Server fixture initialized." in podman(
                    "logs", container, stderr=subprocess.STDOUT,
                ),
                "SQL Server failed to initialize",
                timeout=100,
            )
            yield (
                f"Server=127.0.0.1,{host_port};Database=axion_dev;User Id=sa;Password={password};"
                "Encrypt=true;TrustServerCertificate=true",
                "dbo",
            )
    finally:
        podman("rm", "-fv", container)


def get(url: str):
    request = Request(url, headers={"Origin": "https://example.test"})
    try:
        with urlopen(request, timeout=5) as response:
            data = response.read()
            return response.status, response.headers.get("Access-Control-Allow-Origin"), (
                json.loads(data) if "json" in response.headers.get("Content-Type", "") else None
            )
    except HTTPError as error:
        with error:
            return error.code, None, None


def observe(command, mode, docs, envfile, schema, work, language):
    stdout = work / "stdout.log"
    stderr = work / "stderr.log"
    env = {key: val for key, val in os.environ.items() if key != "AXION_BIN"}
    env.update(DATABASE_URL="replaced by env file", AXION_DRIVER="", NO_COLOR="1", RUST_LOG="info")
    with stdout.open("w") as output, stderr.open("w") as errors:
        process = subprocess.Popen(
            [*command, str(envfile), "--schemas", schema, "--listen", "127.0.0.1:0", *mode],
            cwd=work, env=env, stdout=output, stderr=errors, start_new_session=True,
        )
        try:
            def startup():
                if process.poll() is not None:
                    raise RuntimeError(f"{language} exited before readiness (status {process.returncode})")
                return STARTUP.search(stdout.read_text())

            match = poll(startup, f"Timed out waiting for {language}")
            base_url, count = match.groups()
            readiness = get(base_url + "/health/ready")
            assert readiness[0] == 200 and readiness[2]["db_status"] == "ok", readiness
            status, cors, rows = get(f"{base_url}/{schema}/items?sort=id")
            assert status == 200 and cors == "*" and rows and rows[0]["id"] == 1, (status, cors, rows)
            graph = get(base_url + "/dt/graph")[2]
            doc_statuses = tuple(get(base_url + path)[0] for path in DOCS)
            assert doc_statuses == docs, doc_statuses
            report = stdout.read_text()
            assert f"Discovering schemas: {schema}" in report
            details = "--full" in mode
            assert ("Tables & Views" in report) == details and ("Routes  " in report) == details
            if details:
                assert f"Tables & Views  SQL → {language}" in report
            routes = re.findall(r"(?:├|└)──\s+(GET|POST|PUT|PATCH|DELETE)\s+(/\S+)", report)
            assert (("GET", f"/{schema}/items") in routes) == details, routes
            report_summary = re.search(r"^Schema  .*?^  Health:[^\n]*", report, re.MULTILINE | re.DOTALL)
            assert report_summary is not None, report
            summary = report_summary[0].replace(base_url, "<url>").splitlines()
            assert any("Functions" in line and "Tables" in line for line in summary), summary
        except Exception:
            print(stdout.read_text(), stderr.read_text(), sep="\n", flush=True)
            raise
        finally:
            process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()
                raise
    exit_codes = {
        "Rust": (0, -signal.SIGTERM),
        "C#": (0, -signal.SIGTERM),
        "Kotlin": (0, 128 + signal.SIGTERM),
    }
    assert process.returncode in exit_codes.get(language, (0,))
    try:
        get(base_url + "/health/live")
    except URLError:
        pass
    else:
        raise AssertionError(f"{language} still serves requests after shutdown")
    return {
        "route count": count, "rows": rows, "schema graph": graph, "report summary": summary,
        "report routes": routes,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rust", type=Path, default=ROOT / "target/debug/examples/full")
    parser.add_argument("--csharp", type=Path, default=ROOT / "bindings/dotnet/dist/parity-csharp/full")
    parser.add_argument("--csharp-probe", type=Path, help="published tests/bindings/probes/launcher.cs")
    parser.add_argument("--npm", type=Path)
    parser.add_argument("--wheel", type=Path)
    parser.add_argument("--go-package", type=Path)
    parser.add_argument("--kotlin-repo", type=Path, help="local Maven repository containing axion-kotlin")
    parser.add_argument("--launcher-only", action="store_true", help="skip the live database fixtures")
    args = parser.parse_args()
    if not (args.npm or args.wheel or args.go_package or args.kotlin_repo):
        parser.error("provide at least one of --npm, --wheel, --go-package, or --kotlin-repo")
    with TemporaryDirectory(prefix="axion-parity-") as directory:
        work = Path(directory)
        languages = []
        probes = []
        probe_dir = ROOT / "tests/bindings/probes"
        if args.csharp_probe:
            probes.append(("C#", [str(args.csharp_probe.resolve())]))
        if args.npm:
            subprocess.run(["npm", "install", "--prefix", directory, str(args.npm.resolve())], check=True)
            shutil.copy(ROOT / "bindings/typescript/examples/full.ts", work)
            shutil.copy(probe_dir / "launcher.ts", work)
            languages.append(("TypeScript", ["node", "full.ts"]))
            probes.append(("TypeScript", ["node", "launcher.ts"]))
        if args.wheel:
            python = work / ".venv/bin/python"
            subprocess.run(["uv", "venv", str(work / ".venv")], check=True)
            subprocess.run(["uv", "pip", "install", "--python", str(python), str(args.wheel.resolve())], check=True)
            shutil.copy(ROOT / "bindings/python/examples/full.py", work)
            shutil.copy(probe_dir / "launcher.py", work)
            languages.append(("Python", [str(python), "full.py"]))
            probes.append(("Python", [str(python), "launcher.py"]))
        if args.go_package:
            example, probe = build_go_examples(args.go_package, work, probe_dir / "launcher.go")
            languages.append(("Go", [str(example)]))
            probes.append(("Go", [str(probe)]))
        if args.kotlin_repo:
            java = prepare_kotlin_consumer(
                args.kotlin_repo, work, ROOT / "bindings/kotlin/examples/full.kt",
                probe_dir / "kotlin/Launcher.kt", probe_dir / "kotlin/JavaSmoke.java",
            )
            languages.append(("Kotlin", [*java, "io.github.yrrrrrf.axion.examples.FullKt"]))
            probes.append(("Kotlin", [*java, "axion.probe.LauncherKt"]))
        check_launchers(probes, work)
        if args.kotlin_repo:
            db = work / "jvm-smoke.db"
            with sqlite3.connect(db) as connection:
                connection.executescript("""
                    CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
                    INSERT INTO items VALUES (1, 'Sample item');
                """)
            subprocess.run(
                [*java, "axion.probe.JavaSmoke", f"sqlite:{db}"],
                check=True, timeout=30,
                env={key: value for key, value in os.environ.items() if key != "AXION_BIN"},
            )
        if args.launcher_only:
            return
        for driver, reference, baseline in [("postgres", "Rust", args.rust), ("mssql", "C#", args.csharp)]:
            with fixture(driver) as (url, schema):
                envfile = work / "database.env"
                envfile.write_text(f'DATABASE_URL="{url}"\n')
                envfile.chmod(0o600)
                alias_file = work / "database-aliases.env"
                alias_file.write_text(database_aliases(driver, url))
                alias_file.chmod(0o600)
                for mode, docs in MODES:
                    expected = observe([str(baseline.resolve())], mode, docs, envfile, schema, work, reference)
                    for language, command in languages:
                        actual = observe(
                            [*command, "--driver", driver], mode, docs,
                            alias_file if "--full" in mode else envfile, schema, work, language,
                        )
                        for key, value in expected.items():
                            if value != actual[key]:
                                diff = "".join(unified_diff(
                                    json.dumps(value, indent=2, ensure_ascii=False).splitlines(keepends=True),
                                    json.dumps(actual[key], indent=2, ensure_ascii=False).splitlines(keepends=True),
                                    fromfile=reference, tofile=language,
                                ))
                                raise AssertionError(f"{key} differs ({driver}, {mode})\n{diff}")
                        print(f"{language} matches {reference} on {driver}: {' '.join(mode)}", flush=True)


def database_aliases(driver: str, url: str) -> str:
    if driver == "postgres":
        pg = urlsplit(url)
        values = dict(
            DATABASE_URL="", DB_OWNER_ADMIN=pg.username, DB_OWNER_PWORD=pg.password,
            DB_HOST=pg.hostname, DB_PORT=pg.port, DB_NAME=pg.path.removeprefix("/"),
        )
    else:
        parts = dict(part.split("=", 1) for part in url.split(";"))
        values = dict(
            DATABASE_URL="", MSSQL_URL="", DB_SERVER=parts["Server"],
            DB_USER=parts["User Id"], DB_PASSWORD=parts["Password"], DB_NAME=parts["Database"],
            DB_ENCRYPT=parts["Encrypt"], DB_TRUST_CERTIFICATE=parts["TrustServerCertificate"],
        )
    return "".join(f'{key}="{value}"\n' for key, value in values.items())


def check_launchers(languages, work: Path):
    contract = ROOT / "bindings/_shared/launcher.json"
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    executable = work / "axion-mssql"
    executable.write_text(f"#!{sys.executable}\n" + (ROOT / "tests/bindings/launcher_child.py").read_text())
    executable.chmod(0o755)
    record = work / "launcher-record.jsonl"
    language_ids = {"TypeScript": "typescript", "Python": "python", "Go": "go", "C#": "csharp", "Kotlin": "kotlin"}
    failures = {
        "version": "Unsupported Axion launcher protocol version",
        "driver": "unexpected driver",
        "url": "invalid HTTP URL",
        "occupied": "fixture bind conflict",
        "unavailable": "fixture address already in use text",
    }
    for language, command in languages:
        env = {
            **os.environ, "AXION_BIN": str(executable), "AXION_BIN_DIR": str(work),
            "DATABASE_URL": "mock-database-credential", "AXION_TEST_CONTRACT": str(contract),
            "AXION_TEST_RECORD": str(record), "AXION_TEST_VERSION": version,
            "AXION_TEST_LANGUAGE": language_ids[language],
        }
        failed_cases = failures | ({"grpc-url": "invalid HTTP gRPC URL"} if language == "Kotlin" else {})
        successes = ("ready", "legacy", "surreal", "grpc") if language == "Kotlin" else ("ready", "legacy", "surreal")
        for case in (*failed_cases, *successes):
            record.write_text("")
            result = subprocess.run(
                command, cwd=work, env={**env, "AXION_TEST_CASE": case},
                capture_output=True, text=True, timeout=15,
            )
            output = result.stdout + result.stderr
            recorded = record.read_text().splitlines()
            assert recorded, (language, case, output)
            attempt, *events = map(json.loads, recorded)
            assert attempt[0] == "127.0.0.1:0" and not Path(attempt[1]).exists()
            if case in failed_cases:
                assert result.returncode == 1 and failed_cases[case] in output, (language, case, output)
                flag = "true" if case == "occupied" else "false"
                assert f"occupied={flag}" in output, (language, case, output)
            else:
                assert result.returncode == 0 and '{"note":"ready"}' in output, (language, case, output)
                assert "http://127.0.0.1:12345" in output and events == ["stdin closed"], (language, case, output)
        print(f"{language} launcher contract passed", flush=True)


def prepare_go_consumer(archive_path: Path, work: Path) -> tuple[Path, Path]:
    dependency = work / "go-dependency"
    with tarfile.open(archive_path) as archive:
        archive.extractall(dependency, filter="data")
    module_file, = dependency.glob("*/go.mod")
    module_dir = module_file.parent
    module = "github.com/Yrrrrrf/axion/bindings/go"
    consumer = work / "go-consumer"
    consumer.mkdir()
    for command in [
        ["mod", "init", "axion-parity"],
        ["mod", "edit", f"-require={module}@v0.0.0", f"-replace={module}={module_dir}"],
    ]:
        subprocess.run(["go", *command], cwd=consumer, env={**os.environ, "GOWORK": "off"}, check=True)
    return consumer, module_dir


def build_go_examples(archive_path: Path, work: Path, probe_source: Path) -> tuple[Path, Path]:
    consumer, module_dir = prepare_go_consumer(archive_path, work)
    shutil.copy(module_dir / "examples/full.go", consumer)
    shutil.copy(probe_source, consumer)
    example, probe = work / "full-go", work / "launcher-go"
    for command in [
        ["build", "-o", str(example), "full.go"],
        ["build", "-o", str(probe), "launcher.go"],
    ]:
        subprocess.run(["go", *command], cwd=consumer, env={**os.environ, "GOWORK": "off"}, check=True)
    return example, probe


def prepare_kotlin_consumer(repository: Path, work: Path, *sources: Path, output=None):
    consumer = work / "kotlin-consumer"
    consumer.mkdir()
    shutil.copy(ROOT / "tests/bindings/probes/kotlin/build.gradle.kts", consumer)
    for source in sources:
        language = "java" if source.suffix == ".java" else "kotlin"
        directory = consumer / "src/main" / language
        directory.mkdir(parents=True, exist_ok=True)
        shutil.copy(source, directory)
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    subprocess.run([
        "gradle", "--no-daemon", "--refresh-dependencies", "-p", str(consumer), "runtime",
        f"-PaxionVersion={version}", f"-PaxionRepository={repository.resolve()}",
    ], check=True, stdout=output, stderr=subprocess.STDOUT if output else None, timeout=180)
    return ["java", "-cp", str(consumer / "build/runtime/*")]


if __name__ == "__main__":
    main()
