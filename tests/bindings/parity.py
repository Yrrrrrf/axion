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
import subprocess
import tarfile
from tempfile import TemporaryDirectory
import time
from urllib.error import HTTPError, URLError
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
    env.update(DATABASE_URL="replaced by env file", NO_COLOR="1", RUST_LOG="info")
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
    assert process.returncode in ((0, -signal.SIGTERM) if language in ("Rust", "C#") else (0,))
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
    parser.add_argument("--npm", type=Path)
    parser.add_argument("--wheel", type=Path)
    parser.add_argument("--go-package", type=Path)
    args = parser.parse_args()
    if not (args.npm or args.wheel or args.go_package):
        parser.error("provide at least one of --npm, --wheel, or --go-package")
    with TemporaryDirectory(prefix="axion-parity-") as directory:
        work = Path(directory)
        languages = []
        if args.npm:
            subprocess.run(["npm", "install", "--prefix", directory, str(args.npm.resolve())], check=True)
            shutil.copy(ROOT / "bindings/typescript/examples/full.ts", work)
            languages.append(("TypeScript", ["node", "full.ts"]))
        if args.wheel:
            python = work / ".venv/bin/python"
            subprocess.run(["uv", "venv", str(work / ".venv")], check=True)
            subprocess.run(["uv", "pip", "install", "--python", str(python), str(args.wheel.resolve())], check=True)
            shutil.copy(ROOT / "bindings/python/examples/full.py", work)
            languages.append(("Python", [str(python), "full.py"]))
        if args.go_package:
            languages.append(("Go", [str(build_go_example(args.go_package, work))]))
        for driver, reference, baseline in [("postgres", "Rust", args.rust), ("mssql", "C#", args.csharp)]:
            with fixture(driver) as (url, schema):
                envfile = work / "database.env"
                envfile.write_text(f'DATABASE_URL="{url}"\n')
                envfile.chmod(0o600)
                for mode, docs in MODES:
                    expected = observe([str(baseline.resolve())], mode, docs, envfile, schema, work, reference)
                    for language, command in languages:
                        actual = observe(
                            [*command, "--driver", driver], mode, docs, envfile, schema, work, language,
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


def build_go_example(archive_path: Path, work: Path) -> Path:
    dependency = work / "go-dependency"
    with tarfile.open(archive_path) as archive:
        archive.extractall(dependency, filter="data")
    module_file, = dependency.glob("*/go.mod")
    module_dir = module_file.parent
    module = "github.com/Yrrrrrf/axion/bindings/go"
    consumer = work / "go-consumer"
    consumer.mkdir()
    shutil.copy(module_dir / "examples/full.go", consumer)
    binary = work / "full-go"
    for command in [
        ["mod", "init", "axion-parity"],
        ["mod", "edit", f"-require={module}@v0.0.0", f"-replace={module}={module_dir}"],
        ["build", "-o", str(binary), "."],
    ]:
        subprocess.run(["go", *command], cwd=consumer, env={**os.environ, "GOWORK": "off"}, check=True)
    return binary


if __name__ == "__main__":
    main()
