"""Run and call Axion's database API from Python."""

from collections import deque
from contextlib import suppress
import json
import os
from pathlib import Path
from queue import Empty, Queue
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Thread
from typing import Literal, NoReturn
from urllib.error import HTTPError
from urllib.parse import urlsplit
from urllib.request import Request, urlopen

from ._launcher_generated import LAUNCHER

Driver = Literal["postgres", "mssql", "sqlite", "turso", "surrealql"]
__all__ = ["Axion", "AxionError", "AxionStartError", "Driver", "docs_preset", "exec_full"]


class AxionStartError(RuntimeError):
    def __init__(self, message: str, code: str | None = None):
        super().__init__(message)
        self.code = code

    @property
    def address_in_use(self) -> bool:
        if self.code is not None:
            return self.code == LAUNCHER["AddressInUse"]
        message = str(self).lower()
        return "address already in use" in message or "eaddrinuse" in message


class AxionError(RuntimeError):
    """HTTP status and error envelope returned by Axion."""

    def __init__(self, status: int, body: object):
        self.status = status
        code = body.get("code") if isinstance(body, dict) else None
        self.code = code if isinstance(code, str) else None
        self.detail = body.get("detail", body) if isinstance(body, dict) else body
        super().__init__(f"Axion request failed with status {status}: {self.detail}")


def docs_preset(name: str) -> dict[str, bool]:
    """Return a copy of a docs preset defined by the Rust server."""
    return dict(LAUNCHER["DocsPresets"][name])


def _executable(override: str | Path | None = None) -> str:
    return str(override or os.environ.get("AXION_BIN") or Path(__file__).parent / "bin/axion")


def exec_full(args: list[str]) -> NoReturn:
    """Replace a foreground example process with the bundled Axion CLI."""
    executable = _executable()
    os.execvp(executable, [executable, LAUNCHER["FullCommand"], LAUNCHER["LanguageArg"], "python", *args])


def _parse_ready_url(value: object, label: str = "URL") -> str | AxionStartError:
    if not isinstance(value, str) or not value:
        return AxionStartError(f"Axion ready event is missing its {label}")
    try:
        url = urlsplit(value)
        port = url.port
        host = url.hostname
    except ValueError:
        return AxionStartError(f"Axion ready event has an invalid {label}")
    if url.scheme not in ("http", "https") or not host or url.username is not None:
        return AxionStartError(f"Axion ready event has an invalid HTTP {label}")
    if host in ("0.0.0.0", "::"):
        loopback = "127.0.0.1" if host == "0.0.0.0" else "[::1]"
        url = url._replace(netloc=f"{loopback}:{port}" if port is not None else loopback)
    return url.geturl()


def _startup_event(line: str, driver: Driver) -> tuple[str, str | None] | AxionStartError | None:
    if not line.startswith("{"):
        return None
    try:
        event = json.loads(line)
    except json.JSONDecodeError:
        return None
    if not isinstance(event, dict) or event.get("event") not in (LAUNCHER["Ready"], LAUNCHER["StartupError"]):
        return None
    legacy = event["event"] == LAUNCHER["Ready"] and "protocol_version" not in event
    protocol = event.get("protocol_version")
    if not legacy and (type(protocol) is not int or protocol != LAUNCHER["ProtocolVersion"]):
        return AxionStartError("Unsupported Axion launcher protocol version")
    if event["event"] == LAUNCHER["StartupError"]:
        code, message = event.get("code"), event.get("message")
        if not isinstance(code, str) or not code or not isinstance(message, str):
            return AxionStartError("Invalid Axion startup error event")
        return AxionStartError(message, code)
    version = event.get("version")
    if not legacy and (event.get("driver") != driver or not isinstance(version, str) or not version):
        return AxionStartError("Axion ready event has an unexpected driver or missing version")
    url = _parse_ready_url(event.get("url"))
    if isinstance(url, AxionStartError):
        return url
    grpc_url: str | None = None
    if event.get("grpc_url") is not None:
        parsed_grpc = _parse_ready_url(event.get("grpc_url"), "gRPC URL")
        if isinstance(parsed_grpc, AxionStartError):
            return parsed_grpc
        grpc_url = parsed_grpc
    return (url, grpc_url)


class Axion:
    """An Axion child process. Use it as a context manager to close it."""

    def __init__(
        self,
        process: subprocess.Popen[str],
        readers: tuple[Thread, Thread],
        url: str,
        grpc_url: str | None = None,
    ):
        self._process = process
        self._readers = readers
        self.base_url = url
        self.grpc_url = grpc_url

    @property
    def pid(self) -> int:
        return self._process.pid

    @classmethod
    def start(
        cls,
        database_url: str,
        *,
        driver: Driver,
        schemas: list[str] | None = None,
        namespace: str | None = None,
        database: str | None = None,
        listen: str = LAUNCHER["DefaultBind"],
        grpc_listen: str | None = None,
        settings: dict[str, object] | None = None,
        details: bool = False,
        summary: bool = False,
        log_filter: str = LAUNCHER["DefaultLogFilter"],
        executable: str | Path | None = None,
    ) -> "Axion":
        """Start Axion. SurrealDB requires both namespace and database."""
        executable = _executable(executable)
        database_settings: dict[str, object] = {
            "driver": driver, "url_env": LAUNCHER["DatabaseUrlEnv"], "schemas": schemas or [],
        }
        if namespace is not None:
            database_settings["namespace"] = namespace
        if database is not None:
            database_settings["database"] = database
        with TemporaryDirectory(prefix="axion-") as directory:
            config = Path(directory) / "server.json"
            config.write_text(json.dumps({
                "server": {"bind": listen},
                "database": database_settings,
                "api": settings or {},
            }), encoding="utf-8")
            args = [
                str(executable), *LAUNCHER["Args"], LAUNCHER["ConfigArg"], str(config),
                LAUNCHER["LanguageArg"], "python", LAUNCHER["LogFilterArg"], log_filter,
            ]
            if grpc_listen:
                args.extend([LAUNCHER["GrpcBindArg"], grpc_listen])
            if details:
                args.append(LAUNCHER["DetailsArg"])
            if summary:
                args.append(LAUNCHER["SummaryArg"])
            try:
                process = subprocess.Popen(
                    args, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                    text=True, encoding="utf-8", errors="replace",
                    env={**os.environ, LAUNCHER["DatabaseUrlEnv"]: database_url},
                )
            except OSError as error:
                raise AxionStartError(f"Could not run {executable}: {error}") from error

            ready: Queue[tuple[str, str | None] | AxionStartError | None] = Queue()
            diagnostics: deque[str] = deque(maxlen=25)
            assert process.stdout is not None and process.stderr is not None
            stdout, stderr = process.stdout, process.stderr

            def read_stdout():
                found = False
                try:
                    with stdout:
                        for line in stdout:
                            if not found and (event := _startup_event(line, driver)) is not None:
                                found = True
                                ready.put(event)
                                continue
                            print(line, end="", flush=True)
                finally:
                    if not found:
                        ready.put(None)

            def read_stderr():
                with stderr:
                    for line in stderr:
                        diagnostics.append(line[-2048:])
                        print(line, end="", file=sys.stderr, flush=True)

            readers = (Thread(target=read_stdout, daemon=True), Thread(target=read_stderr, daemon=True))
            server = cls(process, readers, "")
            try:
                for reader in readers:
                    reader.start()
                result = ready.get(timeout=LAUNCHER["StartupTimeoutMs"] / 1000)
                if isinstance(result, AxionStartError):
                    raise result
                if result is None:
                    server.close()
                    detail = "".join(diagnostics).strip()
                    raise AxionStartError(f"Axion exited before readiness (status {process.returncode})\n{detail}")
                server.base_url, server.grpc_url = result
                return server
            except BaseException as error:
                server.close()
                if isinstance(error, Empty):
                    timeout = LAUNCHER["StartupTimeoutMs"] / 1000
                    raise AxionStartError(f"Axion did not report readiness within {timeout:g} seconds") from error
                raise

    def request(
        self, method: str, path: str, *, body: object = None, headers: dict[str, str] | None = None,
        timeout: float = 30,
    ) -> object:
        """Send a request and decode the JSON response (or return text for other content)."""
        request_headers = dict(headers or {})
        data = None
        if body is not None:
            data = json.dumps(body).encode()
            request_headers["Content-Type"] = "application/json"
        request = Request(
            f"{self.base_url}/{path.lstrip('/')}", data=data, headers=request_headers, method=method,
        )
        try:
            with urlopen(request, timeout=timeout) as response:
                return _parse_body(response.read(), response.headers.get("Content-Type", ""))
        except HTTPError as error:
            with error:
                content = _parse_body(error.read(), error.headers.get("Content-Type", ""))
                raise AxionError(error.code, content) from error

    def wait(self) -> int:
        return self._process.wait()

    def close(self) -> None:
        assert self._process.stdin is not None
        with suppress(BrokenPipeError):
            self._process.stdin.close()
        try:
            self._process.wait(timeout=LAUNCHER["ShutdownTimeoutMs"] / 1000)
        except subprocess.TimeoutExpired:
            self._process.kill()
            self._process.wait()
        for reader in self._readers:
            if reader.ident is not None:
                reader.join()

    def __enter__(self) -> "Axion":
        return self

    def __exit__(self, *_: object) -> None:
        self.close()


def _parse_body(body: bytes, content_type: str) -> object:
    if not body:
        return None
    if "json" in content_type:
        return json.loads(body)
    return body.decode(errors="replace")
