"""Keep the load tests out of ordinary acceptance collection."""

import os
import sys

if sys.platform != "linux" or os.environ.get("ACCEPTANCE_LOAD") != "1":
    collect_ignore_glob = ["test_*.py"]
