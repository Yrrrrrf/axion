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
from typing import Literal
from urllib.error import HTTPError
from urllib.request import Request, urlopen

Driver = Literal["postgres", "mssql"]
__all__ = ["Axion", "AxionError", "AxionStartError", "Driver"]


class AxionStartError(RuntimeError):
    @property
    def address_in_use(self) -> bool:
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


class Axion:
    """An Axion child process. Use it as a context manager to close it."""

    def __init__(self, process: subprocess.Popen[str], readers: tuple[Thread, Thread], url: str):
        self._process = process
        self._readers = readers
        self.base_url = url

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
        listen: str = "127.0.0.1:0",
        settings: dict[str, object] | None = None,
        details: bool = False,
        summary: bool = False,
        log_filter: str = "warn",
        executable: str | Path | None = None,
    ) -> "Axion":
        executable = executable or os.environ.get("AXION_BIN") or Path(__file__).parent / "bin/axion"
        with TemporaryDirectory(prefix="axion-") as directory:
            config = Path(directory) / "server.json"
            config.write_text(json.dumps({
                "server": {"bind": listen},
                "database": {
                    "driver": driver, "url_env": "AXION_DATABASE_URL", "schemas": schemas or [],
                },
                "api": settings or {},
            }), encoding="utf-8")
            args = [
                str(executable), "serve", "--config", str(config), "--ready-json",
                "--exit-on-stdin-close", "--types", "python", "--log-level", log_filter,
            ]
            if details:
                args.append("--details")
            if summary:
                args.append("--summary")
            try:
                process = subprocess.Popen(
                    args, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                    text=True, encoding="utf-8", errors="replace",
                    env={**os.environ, "AXION_DATABASE_URL": database_url},
                )
            except OSError as error:
                raise AxionStartError(f"Could not run {executable}: {error}") from error

            ready: Queue[str | None] = Queue()
            diagnostics: deque[str] = deque(maxlen=25)
            assert process.stdout is not None and process.stderr is not None
            stdout, stderr = process.stdout, process.stderr

            def read_stdout():
                found = False
                try:
                    with stdout:
                        for line in stdout:
                            if not found and line.startswith("{"):
                                with suppress(json.JSONDecodeError):
                                    event = json.loads(line)
                                    if (isinstance(event, dict) and event.get("event") == "ready"
                                            and isinstance(event.get("url"), str) and event["url"]):
                                        found = True
                                        ready.put(event["url"])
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
                url = ready.get(timeout=60)
                if url is None:
                    server.close()
                    detail = "".join(diagnostics).strip()
                    raise AxionStartError(f"Axion exited before readiness (status {process.returncode})\n{detail}")
                server.base_url = url
                return server
            except BaseException as error:
                server.close()
                if isinstance(error, Empty):
                    raise AxionStartError("Axion did not report readiness within 60 seconds") from error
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
            self._process.wait(timeout=6)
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
