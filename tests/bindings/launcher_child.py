"""Stand-in executable for the installed launcher conformance cases."""

import json
import os
from pathlib import Path
import sys


def main():
    args = sys.argv[1:]
    contract = json.loads(Path(os.environ["AXION_TEST_CONTRACT"]).read_text())
    cli = contract["executable"]
    config_path = Path(args[args.index(cli["config"]) + 1])
    raw = config_path.read_text()
    config = json.loads(raw)
    env_key = contract["database_url_env"]
    assert config["database"]["url_env"] == env_key
    assert "url" not in config["database"]
    assert os.environ[env_key] == "mock-database-credential"
    assert os.environ[env_key] not in raw and os.environ[env_key] not in args
    case = os.environ["AXION_TEST_CASE"]
    database = config["database"]
    if case == "surreal":
        assert database["driver"] == "surrealql"
        assert database["namespace"] == "test_ns" and database["database"] == "test_db"
    else:
        assert "namespace" not in database and "database" not in database
    if args[:2] == ["db", "check"]:
        return 0
    assert all(argument in args for argument in cli["args"])
    assert args[args.index(cli["language"]) + 1] == os.environ["AXION_TEST_LANGUAGE"]
    address = config["server"]["bind"]
    with Path(os.environ["AXION_TEST_RECORD"]).open("a") as record:
        record.write(json.dumps([address, str(config_path)]) + "\n")

    version = contract["protocol_version"]
    if case in ("occupied", "unavailable"):
        if case == "occupied":
            code, message = contract["address_in_use"], "fixture bind conflict"
        else:
            code, message = "bind_failed", "fixture address already in use text"
        print(json.dumps({
            "event": contract["events"]["startup_error"],
            "protocol_version": version,
            "code": code,
            "message": message,
        }), flush=True)
        return 1

    event = {
        "event": contract["events"]["ready"],
        "protocol_version": version,
        "version": os.environ["AXION_TEST_VERSION"],
        "driver": config["database"]["driver"],
        "url": "http://127.0.0.1:12345",
    }
    if case == "legacy":
        del event["protocol_version"]
    elif case == "version":
        event["protocol_version"] = version + 1
    elif case == "driver":
        event["driver"] = "unexpected"
    elif case == "url":
        event["url"] = "file:///private"
    elif case in ("grpc", "grpc-url"):
        assert args[args.index(cli["grpc_bind"]) + 1] == "127.0.0.1:0"
        event["url"] = "http://0.0.0.0:12345"
        event["grpc_url"] = "http://[::]:54321" if case == "grpc" else "file:///private"
    print('{"note":"ready"}', flush=True)
    print(json.dumps(event), flush=True)
    print("fixture ready event written", flush=True)
    sys.stdin.read()
    with Path(os.environ["AXION_TEST_RECORD"]).open("a") as record:
        record.write('"stdin closed"\n')
    return 0


if __name__ == "__main__":
    sys.exit(main())
