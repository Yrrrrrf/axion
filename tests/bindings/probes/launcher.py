import os
import sys

from axion import Axion, AxionStartError

try:
    with Axion.start(os.environ["DATABASE_URL"], driver="mssql") as server:
        print(server.base_url, flush=True)
except AxionStartError as error:
    print(error, file=sys.stderr)
    print(f"occupied={str(error.address_in_use).lower()}", file=sys.stderr)
    sys.exit(1)
