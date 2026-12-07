import json
import os
import sys

from axion import Axion

driver = os.environ["AXION_TEST_DRIVER"]
options = {}
if driver == "surrealql":
    options = {
        "namespace": os.environ["SURREAL_NAMESPACE"],
        "database": os.environ["AHUB_DATABASE"],
        "settings": {"exclude_resources": os.environ["AXION_TEST_EXCLUDE_RESOURCES"].split(",")},
    }
with Axion.start(os.environ["DATABASE_URL"], driver=driver, grpc_listen="127.0.0.1:0", log_filter="warn", **options) as server:
    print(json.dumps({"url": server.base_url, "grpc_url": server.grpc_url}), flush=True)
    sys.stdin.read()
