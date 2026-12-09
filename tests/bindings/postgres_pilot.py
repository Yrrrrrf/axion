"""Rehearse a PostgreSQL pilot with the Axion.All executable from a local package."""

import argparse
import hashlib
import json
import math
import os
import re
import secrets
import shutil
import signal
import socket
import ssl
import subprocess
import sys
import tarfile
import time
import tomllib
from collections import Counter, defaultdict
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from pathlib import Path
from tempfile import TemporaryDirectory, mkdtemp
from threading import Event, Lock
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode, urlsplit
from urllib.request import HTTPSHandler, ProxyHandler, Request, build_opener
from uuid import uuid4
from zipfile import ZipFile

from parity import ROOT, poll

FIXTURES = ROOT / "tests/fixtures"
GRPC = "/axion.v1.EngineService/"
NOTES = {"a": "00000000-0000-4000-8000-000000000001", "b": "00000000-0000-4000-8000-000000000002"}


def command(*args, env=None, input=None, check=True):
    return subprocess.run(args, env=env, input=input, text=True, capture_output=True, check=check, timeout=90)


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def make_certificates(work):
    ca = work / "pilot-ca.crt"
    ca_key = work / "pilot-ca.key"
    command("openssl", "req", "-x509", "-newkey", "rsa:2048", "-noenc", "-days", "1",
            "-subj", "/CN=Axion disposable pilot CA", "-addext", "basicConstraints=critical,CA:TRUE",
            "-addext", "keyUsage=critical,keyCertSign,cRLSign", "-out", ca, "-keyout", ca_key)
    for name, host in (("edge", "localhost"), ("postgres", "pilot-db")):
        csr = work / f"{name}.csr"
        key = work / f"{name}.key"
        extensions = work / f"{name}.ext"
        extensions.write_text(f"subjectAltName=DNS:{host}\nextendedKeyUsage=serverAuth\n")
        command("openssl", "req", "-new", "-newkey", "rsa:2048", "-noenc", "-subj", f"/CN={host}",
                "-out", csr, "-keyout", key)
        command("openssl", "x509", "-req", "-in", csr, "-CA", ca, "-CAkey", ca_key, "-CAcreateserial",
                "-days", "1", "-extfile", extensions, "-out", work / f"{name}.crt")
    ca_key.unlink()
    return ca


class Pilot:
    def __init__(self, work: Path, logs: Path, postgres_image: str, caddy_image: str):
        self.work, self.logs = work, logs
        self.postgres_image, self.caddy_image = postgres_image, caddy_image
        self.network = "axion-pilot-" + secrets.token_hex(6)
        self.db = self.network + "-db"
        self.edge = self.network + "-edge"
        self.axion = {tenant: f"{self.network}-{tenant}" for tenant in NOTES}
        self.tokens = {tenant: secrets.token_hex(24) for tenant in NOTES}
        self.admin_password = secrets.token_hex(24)
        self.role_passwords = {role: secrets.token_hex(24) for role in ("pilot_a_read", "pilot_a", "pilot_b")}
        self.base = ""
        self.ca = make_certificates(work)
        self.client_tls = ssl.create_default_context(cafile=str(self.ca))
        self.client = build_opener(ProxyHandler({}), HTTPSHandler(context=self.client_tls))

    def cleanup(self, name):
        if command("podman", "container", "exists", name, check=False).returncode == 0:
            diagnostics = command("podman", "logs", name, check=False)
            with (self.logs / f"{name}.log").open("a") as log:
                log.write(diagnostics.stdout + diagnostics.stderr)
            command("podman", "rm", "--force", name)

    def db_ready(self):
        return command("podman", "exec", self.db, "pg_isready", "-U", "postgres", "-d", "pilot",
                       "-h", "127.0.0.1", check=False).returncode == 0

    def sql(self, query):
        return command("podman", "exec", "-i", self.db, "psql", "-XAt", "-v", "ON_ERROR_STOP=1",
                       "-U", "postgres", "-d", "pilot", input=query).stdout.strip()

    def start_db(self, stack):
        stack.callback(self.cleanup, self.db)
        command("podman", "run", "--detach", "--name", self.db, "--network", self.network,
                "--network-alias", "pilot-db", "--network-alias", "pilot-db-wrong-name",
                "--env", "POSTGRES_PASSWORD", "--env", "POSTGRES_DB=pilot", "--entrypoint", "/bin/sh",
                "--volume", f"{self.work / 'postgres.crt'}:/pilot-tls/postgres.crt:ro",
                "--volume", f"{self.work / 'postgres.key'}:/pilot-tls/postgres.key:ro",
                "--volume", f"{self.ca}:/pilot-tls/ca.crt:ro",
                "--volume", f"{FIXTURES / 'postgres-pilot.pg_hba.conf'}:/pilot-tls/pg_hba.conf:ro",
                self.postgres_image, "-ec", """
install -o postgres -g postgres -m 0600 /pilot-tls/postgres.key /var/lib/postgresql/pilot.key
exec docker-entrypoint.sh postgres -c ssl=on -c ssl_min_protocol_version=TLSv1.2 \
    -c ssl_cert_file=/pilot-tls/postgres.crt -c ssl_key_file=/var/lib/postgresql/pilot.key \
    -c hba_file=/pilot-tls/pg_hba.conf
""", env=os.environ | {"POSTGRES_PASSWORD": self.admin_password})
        poll(self.db_ready, "PostgreSQL did not become ready")
        secrets_env = {"PILOT_READ_PASSWORD": self.role_passwords["pilot_a_read"],
                       "PILOT_A_PASSWORD": self.role_passwords["pilot_a"], "PILOT_B_PASSWORD": self.role_passwords["pilot_b"]}
        command("podman", "exec", "-i", *(f"--env={key}" for key in secrets_env), self.db,
                "psql", "-Xq", "-U", "postgres", "-d", "pilot", env=os.environ | secrets_env,
                input=(FIXTURES / "postgres-pilot.sql").read_text())

    def start_axion(self, tenant, read_only=False):
        role = f"pilot_{tenant}" + ("_read" if read_only else "")
        config = self.work / f"{tenant}.toml"
        config.write_text(f'''[server]
bind = "0.0.0.0:8080"
grpc_bind = "0.0.0.0:50051"
[database]
driver = "postgres"
url_env = "AXION_DATABASE_URL"
schemas = ["app"]
min_connections = 1
max_connections = 4
acquire_timeout_secs = 3
[api]
read_only = {str(read_only).lower()}
ready_cache_ms = 0
''')
        command("podman", "run", "--detach", "--name", self.axion[tenant], "--network", self.network,
                "--network-alias", f"pilot-{tenant}", "--env", "AXION_DATABASE_URL",
                "--volume", f"{self.work / 'axion'}:/usr/local/bin/axion:ro",
                "--volume", f"{self.ca}:/pilot-tls/ca.crt:ro",
                "--volume", f"{config}:/axion.toml:ro", "docker.io/library/debian:bookworm-slim",
                "axion", "serve", "--config", "/axion.toml", "--ready-json",
                env=os.environ | {"AXION_DATABASE_URL": self.database_url(role)})

    def database_url(self, role, host="pilot-db", *, trust_ca=True):
        options = {"sslmode": "verify-full"}
        if trust_ca:
            options["sslrootcert"] = "/pilot-tls/ca.crt"
        tls = urlencode(options)
        return f"postgres://{role}:{self.role_passwords[role]}@{host}/pilot?{tls}"

    def start_edge(self, stack):
        stack.callback(self.cleanup, self.edge)
        command("podman", "run", "--detach", "--name", self.edge, "--network", self.network,
                "--publish", "127.0.0.1::8443", "--env", "PILOT_TOKEN_A", "--env", "PILOT_TOKEN_B",
                "--volume", f"{self.work / 'edge.crt'}:/pilot-tls/edge.crt:ro",
                "--volume", f"{self.work / 'edge.key'}:/pilot-tls/edge.key:ro",
                "--volume", f"{FIXTURES / 'postgres-pilot.Caddyfile'}:/etc/caddy/Caddyfile:ro", self.caddy_image,
                env=os.environ | {f"PILOT_TOKEN_{tenant.upper()}": value for tenant, value in self.tokens.items()})
        port = command("podman", "port", self.edge, "8443/tcp").stdout.strip().rsplit(":", 1)[1]
        self.base = f"https://localhost:{port}"
        for tenant, token in self.tokens.items():
            (self.work / f"{tenant}.header").write_text(f"Authorization: Bearer {token}\n")

    def rest(self, tenant, path, method="GET", data=None, headers=None, timeout=2):
        headers = {"Content-Type": "application/json", **(headers or {})}
        if tenant:
            headers["Authorization"] = "Bearer " + self.tokens[tenant]
        request = Request(self.base + path, method=method, headers=headers,
                          data=None if data is None else json.dumps(data).encode())
        try:
            with self.client.open(request, timeout=timeout) as response:
                body = response.read()
                return response.status, json.loads(body) if body else None
        except HTTPError as error:
            error.close()
            return error.code, None

    def grpc(self, tenant, method, *fields, invalid_token=False):
        data = b"".join(proto_field(index, value) for index, value in enumerate(fields, start=1) if value is not None)
        headers = ["--header", f"@{self.work / (tenant + '.header')}"] if tenant else []
        if invalid_token:
            headers = ["--header", "Authorization: Bearer invalid"]
        result = subprocess.run(
            ["curl", "-sS", "--http2", "--cacert", self.ca, "--noproxy", "*", "--max-time", "8", "--dump-header", "-",
             "--header", "Content-Type: application/grpc", "--header", "TE: trailers", *headers,
             "--data-binary", "@-", self.base + GRPC + method],
            input=b"\0" + len(data).to_bytes(4, "big") + data,
            capture_output=True, check=True, timeout=10,
        ).stdout
        head, _, body = result.partition(b"\r\n\r\n")
        require(head.startswith(b"HTTP/2 "), "Gateway did not negotiate HTTP/2 for gRPC")
        http_status = int(head.split()[1])
        if http_status != 200:
            return http_status, None
        length = int.from_bytes(body[1:5], "big") if len(body) >= 5 else 0
        trailers = head + b"\r\n" + body[5 + length:]
        status = re.findall(rb"(?:^|\r\n)grpc-status: (\d+)", trailers, re.IGNORECASE)
        require(status, f"{method} returned no gRPC status")
        field = 2 if method == "GetGraph" else 1
        return int(status[-1]), proto_json(body[5:5 + length], field) if length and method != "Delete" else None

    def ready(self, tenant="a"):
        def probe():
            try:
                status, body = self.rest(tenant, "/health/ready")
                return status == 200 and body["db_status"] == "ok"
            except (OSError, TimeoutError, ValueError):
                return False
        poll(probe, f"Tenant {tenant} API did not become ready", timeout=45)


def database_tls(pilot):
    result = pilot.sql("""
        SELECT count(DISTINCT a.usename) = 2 AND bool_and(s.ssl AND s.version IN ('TLSv1.2', 'TLSv1.3'))
        FROM pg_stat_activity a JOIN pg_stat_ssl s USING (pid)
        WHERE a.usename IN ('pilot_a_read', 'pilot_a', 'pilot_b');
    """)
    require(result == "t", "Both Axion roles must connect to PostgreSQL using TLS")


def tls_checks(pilot):
    url = pilot.base + "/app/notes"
    for wrong_url, trust in ((url, None), (url.replace("localhost", "127.0.0.1"), pilot.client_tls)):
        client = build_opener(ProxyHandler({}), HTTPSHandler(context=trust))
        try:
            with client.open(wrong_url, timeout=5):
                pass
        except URLError as error:
            require(isinstance(error.reason, ssl.SSLError), f"Expected a TLS failure: {error.reason}")
        else:
            raise RuntimeError("Gateway accepted an untrusted or wrong-host certificate")

    port = urlsplit(pilot.base).port
    probe_tls = ssl.create_default_context(cafile=str(pilot.ca))
    probe_tls.set_alpn_protocols(["h2"])
    with (socket.create_connection(("localhost", port), timeout=5) as tcp,
          probe_tls.wrap_socket(tcp, server_hostname="localhost") as secure):
        edge_version = secure.version()
        require(edge_version in ("TLSv1.2", "TLSv1.3") and secure.selected_alpn_protocol() == "h2",
                "Gateway did not negotiate TLS and HTTP/2")

    plaintext = f"http://localhost:{port}/app/notes"
    try:
        request = Request(plaintext, headers={"Authorization": "Bearer " + pilot.tokens["a"]})
        with pilot.client.open(request, timeout=5):
            pass
    except HTTPError as error:
        require(error.code >= 400, "Plaintext request was redirected to an accessible route")
        error.close()
    except (OSError, URLError):
        pass
    else:
        raise RuntimeError("Gateway accepted a plaintext request")

    plaintext_db = command("podman", "exec", "--env", "PGPASSWORD", pilot.db, "psql", "-XAt",
                           "host=pilot-db dbname=pilot user=pilot_a_read sslmode=disable gssencmode=disable",
                           "-c", "SELECT 1", env=os.environ | {"PGPASSWORD": pilot.role_passwords["pilot_a_read"]},
                           check=False)
    require(plaintext_db.returncode != 0 and "no encryption" in plaintext_db.stderr.lower(),
            "PostgreSQL did not explicitly reject a plaintext connection")

    for host, trust_ca, problem in (("pilot-db-wrong-name", True, "hostname"), ("pilot-db", False, "issuer")):
        invalid_db = command(
            "podman", "run", "--rm", "--network", pilot.network, "--env", "AXION_DATABASE_URL",
            "--volume", f"{pilot.work / 'axion'}:/usr/local/bin/axion:ro",
            "--volume", f"{pilot.ca}:/pilot-tls/ca.crt:ro",
            "--volume", f"{pilot.work / 'a.toml'}:/axion.toml:ro", "docker.io/library/debian:bookworm-slim",
            "axion", "db", "check", "--config", "/axion.toml", check=False,
            env=os.environ | {"AXION_DATABASE_URL": pilot.database_url("pilot_a_read", host, trust_ca=trust_ca)},
        )
        require(invalid_db.returncode != 0 and "certificate" in invalid_db.stderr.lower(),
                f"Axion did not reject the database certificate {problem}: {invalid_db.stderr.strip()}")
    database_tls(pilot)
    return {"gateway_tls": edge_version, "grpc_alpn": "h2", "database_tls": "verify-full",
            "untrusted_gateway_ca": "rejected", "untrusted_database_ca": "rejected",
            "wrong_gateway_hostname": "rejected", "wrong_database_hostname": "rejected",
            "plaintext_gateway": "rejected", "plaintext_database": "rejected"}


def varint(value):
    encoded = bytearray()
    while value >= 128:
        encoded.append((value & 127) | 128)
        value >>= 7
    return bytes(encoded + bytes([value]))


def proto_field(index, value):
    if isinstance(value, int):
        return varint(index * 8) + varint(value)
    data = (value if isinstance(value, str) else json.dumps(value)).encode()
    return varint(index * 8 + 2) + varint(len(data)) + data


def proto_json(data, field):
    def integer(index):
        number = shift = 0
        while True:
            byte = data[index]
            index += 1
            number |= (byte & 127) << shift
            if byte < 128:
                return number, index
            shift += 7

    cursor = 0
    while cursor < len(data):
        tag, cursor = integer(cursor)
        require(tag % 8 == 2, "Unexpected wire type in pilot gRPC response")
        size, cursor = integer(cursor)
        if tag // 8 == field:
            return json.loads(data[cursor:cursor + size])
        cursor += size
    raise RuntimeError(f"Missing JSON field {field} in gRPC response")


def payload(tenant, body="pilot workload", key=None):
    return {"id": key or str(uuid4()), "tenant": tenant, "account_id": 1, "body": body}


def read_only_checks(pilot):
    require(pilot.rest(None, "/app/notes")[0] == 401, "Anonymous REST was accepted")
    require(pilot.rest(None, "/app/notes", headers={"Authorization": "Bearer invalid"})[0] == 401,
            "Invalid REST token was accepted")
    require(pilot.grpc(None, "List", "app", "notes")[0] == 401, "Anonymous gRPC was accepted")
    require(pilot.grpc(None, "List", "app", "notes", invalid_token=True)[0] == 401, "Invalid gRPC token was accepted")
    for status, rows in (pilot.rest("a", "/app/notes"), pilot.grpc("a", "List", "app", "notes")):
        require(status in (0, 200) and [row["id"] for row in rows] == [NOTES["a"]],
                "Read-only client did not see exactly its own row")
    require(pilot.rest("a", "/app/notes", "POST", payload("a"))[0] >= 400, "Read-only REST accepted a write")
    require(pilot.grpc("a", "Create", "app", "notes", payload("a"))[0] != 0, "Read-only gRPC accepted a write")
    require(pilot.sql("SELECT has_table_privilege('pilot_a_read','app.notes','INSERT');") == "f",
            "Read-only database role has INSERT privilege")


def access_checks(pilot):
    for tenant, other in (("a", "b"), ("b", "a")):
        own, foreign = NOTES[tenant], NOTES[other]
        notes, foreign_note = "/app/notes", "/app/notes/" + foreign
        require(pilot.rest(tenant, notes, headers={"X-Tenant-ID": other})[1][0]["id"] == own,
                "REST accepted a caller-supplied tenant override")
        for method, data in (("GET", None), ("PATCH", {"body": "forbidden"}), ("DELETE", None)):
            require(pilot.rest(tenant, foreign_note, method, data)[0] == 404, f"REST {method} exposed a foreign row")
        require(pilot.grpc(tenant, "List", "app", "notes") == (0, [pilot.rest(tenant, notes + "/" + own)[1]]),
                "gRPC list escaped row scope")
        for method, fields in (("Get", ()), ("Update", ({"body": "forbidden"},)), ("Delete", ())):
            require(pilot.grpc(tenant, method, "app", "notes", {"id": foreign}, *fields)[0] == 5,
                    f"gRPC {method} exposed a foreign row")

        http_graph = pilot.rest(tenant, "/dt/graph")[1]
        grpc_status, grpc_graph = pilot.grpc(tenant, "GetGraph")
        for graph in (http_graph, grpc_graph):
            names = {resource["id"]["name"] for resource in graph["resources"]}
            require(names == {"accounts", "notes"}, f"Unexpected metadata exposure: {names}")
        require(grpc_status == 0 and pilot.grpc(None, "GetGraph")[0] == 401, "gRPC metadata authorization failed")
        require(pilot.rest(None, "/dt/graph")[0] == 401, "REST metadata allowed anonymous access")
        require(pilot.rest(tenant, "/health/cache")[0] == 403, "REST cache details reached from gateway")
        require(pilot.rest(tenant, "/health/clear-cache", "POST")[0] == 403, "REST admin reached from gateway")
        require(pilot.grpc(tenant, "ReloadCache")[0] == 403, "gRPC admin reached from gateway")
        relationship = next(item["id"] for item in http_graph["relationships"]
                            if item["source"]["name"] == "notes" and item["target"]["name"] == "accounts")
        query = {"expand": [{"alias": "notes", "relationship": relationship, "direction": "in"}]}
        for status, rows in (pilot.rest(tenant, "/app/accounts/$query", "POST", query),
                             pilot.grpc(tenant, "Query", "app", "accounts", query)):
            require(status in (0, 200) and [note["id"] for note in rows[0]["notes"]] == [own],
                    "Relationship expansion exposed a foreign row")
        for status, count in (pilot.rest(tenant, "/app/fn/visible_note_count", "POST", {}),
                              pilot.grpc(tenant, "Invoke", "app", "visible_note_count", "function", None, {})):
            require(status in (0, 200) and int(count) == 1, "Routine escaped row scope")

        own_write = payload(tenant)
        status, _ = pilot.grpc(tenant, "Create", "app", "notes", own_write)
        require(status == 0, f"gRPC own-tenant write failed for {tenant}: {status}")
        require(pilot.rest(tenant, notes + "/" + own_write["id"], "DELETE")[0] in (200, 204),
                "REST own-tenant delete failed")
        require(pilot.rest(tenant, notes, "POST", payload(other))[0] >= 400, "REST accepted foreign tenant insert")
        require(pilot.grpc(tenant, "Create", "app", "notes", payload(other))[0] != 0,
                "gRPC accepted foreign tenant insert")


def audit_pair(pilot, key):
    return pilot.sql(f"SELECT (SELECT count(*) FROM app.notes WHERE id = '{key}'), "
                     f"(SELECT count(*) FROM private.audit WHERE note_id = '{key}');")


def pool_connections(pilot):
    return int(pilot.sql("SELECT count(*) FROM pg_stat_activity WHERE usename = 'pilot_a' "
                         "AND backend_type = 'client backend';"))


def recovery_checks(pilot, workload):
    stopped = Event()
    lock = Lock()
    phase = "steady"
    phase_started = time.monotonic()
    durations = defaultdict(float)
    samples = defaultdict(list)
    accepted = set()
    budget_errors = []

    def switch_phase(next_phase):
        nonlocal phase, phase_started
        with lock:
            now = time.monotonic()
            durations[phase] += now - phase_started
            phase, phase_started = next_phase, now

    def worker(index):
        method = "GET" if index % 2 == 0 else "POST"
        use_grpc = index < workload.grpc_workers
        label = ("gRPC List" if method == "GET" else "gRPC Create") if use_grpc else method
        interval = workload.workers / workload.target_rps
        deadline = time.monotonic() + index / workload.target_rps
        while not stopped.is_set():
            if stopped.wait(max(0, deadline - time.monotonic())):
                break
            with lock:
                stage = phase
            row = payload("a") if method == "POST" else None
            started = time.monotonic()
            try:
                if use_grpc:
                    rpc = "List" if row is None else "Create"
                    status, _ = pilot.grpc("a", rpc, "app", "notes", 5 if row is None else row)
                else:
                    status, _ = pilot.rest("a", "/app/notes?limit=5" if row is None else "/app/notes", method, row)
            except (OSError, TimeoutError, ValueError, subprocess.SubprocessError):
                status = -1 if use_grpc else 0
            with lock:
                measured_stage = phase if stage == "steady" and phase in {"axion", "database"} else stage
                samples[(measured_stage, label)].append((status, time.monotonic() - started))
                if status == (0 if use_grpc else 201) and row is not None:
                    accepted.add(row["id"])
            deadline = max(deadline + interval, time.monotonic())

    recovery = {}
    with ThreadPoolExecutor(max_workers=workload.workers + 1) as pool:
        workers = [pool.submit(worker, index) for index in range(workload.workers)]
        try:
            time.sleep(workload.steady_seconds)
            for target, container in (("database", pilot.db), ("axion", pilot.axion["a"])):
                key = str(uuid4())
                interrupted = pool.submit(pilot.rest, "a", "/app/notes", "POST", payload("a", "pilot-interrupt", key),
                                          timeout=20)
                poll(lambda: pilot.sql("SELECT count(*) FROM pg_stat_activity WHERE "
                                       "usename = 'pilot_a' AND wait_event = 'PgSleep';") == "1",
                     "The fault probe did not reach its in-flight write", timeout=12)
                before_fault = pool_connections(pilot)
                switch_phase(target)
                started = time.monotonic()
                command("podman", "kill", "--signal", "KILL", container)
                time.sleep(1)
                grpc_outage_status = None
                if target == "database":
                    grpc_outage_status, _ = pilot.grpc("b", "List", "app", "notes")
                    require(grpc_outage_status == 14, f"PostgreSQL outage returned gRPC status {grpc_outage_status}")
                restarting = time.monotonic()
                command("podman", "start", container)
                pilot.ready()
                pilot.ready("b")
                require(pilot.grpc("a", "List", "app", "notes")[0] == 0, f"gRPC did not recover after {target} restart")
                database_tls(pilot)
                ready = time.monotonic()
                after_fault = pool_connections(pilot)
                require(1 <= before_fault <= 4 and after_fault >= 1,
                        f"Unexpected connections around {target} restart: {before_fault}, {after_fault}")
                if workload.max_recovery_seconds is not None and ready - restarting > workload.max_recovery_seconds:
                    budget_errors.append(f"{target} exceeded the recovery budget")
                switch_phase("steady")
                try:
                    interrupted_status = interrupted.result(timeout=25)[0]
                except (OSError, TimeoutError):
                    interrupted_status = 0
                poll(lambda: pilot.sql("SELECT count(*) FROM pg_stat_activity WHERE "
                                       "usename = 'pilot_a' AND wait_event = 'PgSleep';") == "0",
                     "Interrupted database transaction did not settle", timeout=15)
                after_settle = pool_connections(pilot)
                require(1 <= after_settle <= 4, f"Pool exceeded its configured bounds after {target} restart")
                before_retry = audit_pair(pilot, key)
                require(before_retry in ("0|0", "1|1"), f"Partial transaction after {target} restart: {before_retry}")
                if target == "database":
                    require(before_retry == "0|0", "Database restart retained an uncommitted transaction")
                    require(interrupted_status == 503,
                            f"Interrupted PostgreSQL write returned {interrupted_status}, expected HTTP 503")
                retry = payload("a", "pilot-interrupt", key)
                retry_status, _ = pilot.rest("a", "/app/notes", "POST", retry, timeout=20)
                require(retry_status in (201, 409), f"Retry failed after {target} restart: {retry_status}")
                duplicate_status, _ = pilot.rest("a", "/app/notes", "POST", retry)
                require(duplicate_status == 409, f"Repeating the same ID returned {duplicate_status}")
                require(audit_pair(pilot, key) == "1|1", f"Retry duplicated or lost a row after {target} restart")
                require(pilot.rest("a", f"/app/notes/{key}")[1]["body"] == retry["body"], "Retry changed its payload")
                recovery[target] = {"seconds_to_ready": round(ready - started, 3),
                                    "seconds_from_restart_to_ready": round(ready - restarting, 3),
                                    "interrupted_status": interrupted_status, "grpc_outage_status": grpc_outage_status,
                                    "pool_before": before_fault, "pool_after_ready": after_fault, "pool_after_settle": after_settle,
                                    "rows_before_retry": before_retry, "retry_status": retry_status,
                                    "duplicate_retry_status": duplicate_status}
                time.sleep(workload.steady_seconds)
        finally:
            switch_phase("shutdown")
            stopped.set()
        for future in workers:
            future.result()

    require(accepted, "Mixed load did not produce any acknowledged writes")
    for index in range(0, len(accepted), 200):
        keys = ",".join(f"'{row}'" for row in sorted(accepted)[index:index + 200])
        count = pilot.sql(f"SELECT count(*) FROM app.notes n JOIN private.audit a ON a.note_id=n.id WHERE n.id IN ({keys});")
        require(int(count) == min(len(accepted) - index, 200), "An acknowledged note or audit record was lost")
    require(pilot.sql(f"SELECT count(*) FROM app.notes n LEFT JOIN private.audit a ON a.note_id=n.id "
                      f"WHERE a.note_id IS NULL AND n.id NOT IN ('{NOTES['a']}','{NOTES['b']}');") == "0",
            "Load left a note without its transactional audit record")
    traffic = {}
    steady_requests = 0
    for (stage, method), rows in sorted(samples.items()):
        if stage == "shutdown":
            continue
        timings = sorted(elapsed for _, elapsed in rows)
        statuses = Counter(status for status, _ in rows)
        if stage == "steady":
            steady_requests += len(rows)
            expected_status = 0 if method.startswith("gRPC ") else (200 if method == "GET" else 201)
            if set(statuses) != {expected_status}:
                budget_errors.append(f"Errors in steady {method} traffic: {statuses}")
        if stage == "database":
            internal = 13 if method.startswith("gRPC ") else 500
            require(internal not in statuses, f"PostgreSQL outage returned an internal error for {method}: {statuses}")
        traffic[f"{stage}:{method}"] = {"requests": len(rows), "statuses": dict(statuses)} | {
            f"p{quantile}_ms": round(timings[math.ceil(len(timings) * quantile / 100) - 1] * 1000, 2)
            for quantile in (50, 95, 99)
        }
        p99 = traffic[f"{stage}:{method}"]["p99_ms"]
        if stage == "steady" and workload.max_p99_ms is not None and p99 > workload.max_p99_ms:
            budget_errors.append(f"Steady {method} exceeded the p99 budget: {p99} ms")
    steady_rps = steady_requests / durations["steady"]
    if workload.min_steady_rps is not None and steady_rps < workload.min_steady_rps:
        budget_errors.append(f"Steady throughput was only {steady_rps:.1f} req/s")
    return {"restarts": recovery, "traffic": traffic, "acknowledged_writes": len(accepted),
            "budget_errors": budget_errors,
            "workload": {"workers": workload.workers, "grpc_workers": workload.grpc_workers, "target_rps": workload.target_rps,
                         "steady_seconds": round(durations["steady"], 3), "steady_rps": round(steady_rps, 2),
                         "min_steady_rps": workload.min_steady_rps, "max_p99_ms": workload.max_p99_ms,
                         "max_recovery_seconds": workload.max_recovery_seconds}}


def package_fingerprints(bindings: Path, package: Path, server: str):
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    native = bindings / "dist"
    bundled = {
        native / f"axion-go-{version}.tar.gz": f"axion-go-{version}/axion-linux-amd64",
        native / f"yrrrrrf-axion-{version}.tgz": "package/bin/axion",
        native / f"axion_db-{version}-py3-none-linux_x86_64.whl": f"axion_db-{version}.data/purelib/axion/bin/axion",
        native / "maven/io/github/yrrrrrf/axion-kotlin" / version / f"axion-kotlin-{version}.jar":
            "io/github/yrrrrrf/axion/linux-x64/axion",
    }
    for file, entry in bundled.items():
        if file.suffix in (".whl", ".jar"):
            with ZipFile(file) as archive, archive.open(entry) as stream:
                digest = hashlib.file_digest(stream, "sha256").hexdigest()
        else:
            with tarfile.open(file) as archive, archive.extractfile(entry) as stream:
                digest = hashlib.file_digest(stream, "sha256").hexdigest()
        require(digest == server, f"{file.name} and {package.name} bundle different Axion executables")
    core = package.with_name(package.name.replace("Axion.All.", "Axion.Core.", 1))
    fingerprints = {}
    for file in (*bundled, package, core):
        with file.open("rb") as stream:
            fingerprints[file.name] = hashlib.file_digest(stream, "sha256").hexdigest()
    return fingerprints


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bindings-dir", type=Path, default=ROOT / "bindings")
    parser.add_argument("--ahub", type=Path, help="also install and verify these packages against an A-Hub checkout")
    parser.add_argument("--postgres-image", default="docker.io/library/postgres:16")
    parser.add_argument("--caddy-image", default="docker.io/library/caddy:2-alpine")
    parser.add_argument("--workers", type=int, default=6, help="concurrent workers, split between reads and writes")
    parser.add_argument("--grpc-workers", type=int, default=0, help="workers using gRPC List and Create instead of REST")
    parser.add_argument("--target-rps", type=float, default=60, help="requested aggregate requests per second")
    parser.add_argument("--steady-seconds", type=float, default=2, help="duration of each steady load window")
    parser.add_argument("--min-steady-rps", type=float, help="fail below this observed steady request rate")
    parser.add_argument("--max-p99-ms", type=float, help="fail above this steady p99 latency for any operation")
    parser.add_argument("--max-recovery-seconds", type=float, help="fail above this time from restart to HTTP and gRPC readiness")
    args = parser.parse_args()
    if args.workers < 2 or args.target_rps <= 0 or args.steady_seconds <= 0:
        parser.error("use at least two workers, a positive request rate, and a positive steady duration")
    if not 0 <= args.grpc_workers <= args.workers:
        parser.error("gRPC worker count must be between zero and the total worker count")
    if args.min_steady_rps is not None and not (0 < args.min_steady_rps <= args.target_rps):
        parser.error("the minimum steady request rate must be positive and no higher than the target")
    for budget in (args.max_p99_ms, args.max_recovery_seconds):
        if budget is not None and (not math.isfinite(budget) or budget <= 0):
            parser.error("latency and recovery budgets must be finite and positive")
    if not math.isfinite(args.target_rps) or not math.isfinite(args.steady_seconds):
        parser.error("request rate and steady duration must be finite")
    bindings = args.bindings_dir.resolve()
    dist = bindings / "dotnet/dist"
    version = (dist / "version").read_text().strip()
    package = dist / f"nuget/Axion.All.{version}.nupkg"
    logs = Path(mkdtemp(prefix="axion-postgres-pilot-"))
    print(f"PostgreSQL pilot logs: {logs}", flush=True)
    with TemporaryDirectory(prefix="axion-pilot-work-") as temp, ExitStack() as stack:
        work = Path(temp)
        pilot = Pilot(work, logs, args.postgres_image, args.caddy_image)
        with (ZipFile(package) as archive, archive.open("runtimes/linux-x64/native/axion-all") as source,
              (work / "axion").open("wb") as output):
            shutil.copyfileobj(source, output)
        (work / "axion").chmod(0o755)
        with (work / "axion").open("rb") as stream:
            binary_digest = hashlib.file_digest(stream, "sha256").hexdigest()
        if args.ahub:
            fingerprints = package_fingerprints(bindings, package, binary_digest)
            print("Verifying the exact pilot artifacts in clean A-Hub consumers.", flush=True)
            subprocess.run(["just", "verify-ahub", args.ahub.resolve(), "pgsql", "--bindings-dir", bindings],
                           cwd=ROOT, check=True)
        else:
            with package.open("rb") as stream:
                fingerprints = {package.name: hashlib.file_digest(stream, "sha256").hexdigest()}
        command("podman", "network", "create", pilot.network)
        stack.callback(command, "podman", "network", "rm", pilot.network)
        pilot.start_db(stack)
        for tenant in NOTES:
            stack.callback(pilot.cleanup, pilot.axion[tenant])
            pilot.start_axion(tenant, read_only=tenant == "a")
        pilot.start_edge(stack)
        pilot.ready("a")
        pilot.ready("b")
        tls = tls_checks(pilot)
        print("REST and gRPC TLS checks passed, including invalid trust and hostname checks.", flush=True)
        read_only_checks(pilot)
        print("Read-only pilot role passed REST and gRPC checks.", flush=True)
        pilot.cleanup(pilot.axion["a"])
        pilot.start_axion("a")
        pilot.ready("a")
        access_checks(pilot)
        print("Both roles passed the REST and gRPC access checks.", flush=True)
        result = recovery_checks(pilot, args)
        result["tls"] = tls
        result["images"] = {name: command("podman", "inspect", "--format", "{{.ImageName}} {{.Image}}", container).stdout.strip()
                            for name, container in (("postgres", pilot.db), ("gateway", pilot.edge), ("axion", pilot.axion["a"]))}
        result["artifacts_sha256"] = fingerprints
        result["server_sha256"] = binary_digest
        (logs / "report.json").write_text(json.dumps(result, indent=2) + "\n")
        print(json.dumps(result, indent=2))
        require(not result["budget_errors"], f"Pilot workload failed its budgets. See {logs / 'report.json'}")


if __name__ == "__main__":
    def interrupt(_signal, _frame):
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, interrupt)
    try:
        main()
    except KeyboardInterrupt:
        sys.exit(130)
    except subprocess.CalledProcessError as error:
        sys.exit((error.stderr or "").strip() or f"{error.cmd[0]} exited with status {error.returncode}")
    except (OSError, RuntimeError, subprocess.TimeoutExpired) as error:
        sys.exit(str(error))
