import os
import sys

from axion import Axion, AxionStartError

try:
    url = os.environ["DATABASE_URL"]
    if os.environ.get("AXION_TEST_CASE") == "surreal":
        server = Axion.start(url, driver="surrealql", namespace="test_ns", database="test_db")
    else:
        server = Axion.start(url, driver="mssql")
    with server:
        print(server.base_url, flush=True)
except AxionStartError as error:
    print(error, file=sys.stderr)
    print(f"occupied={str(error.address_in_use).lower()}", file=sys.stderr)
    sys.exit(1)
