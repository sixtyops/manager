#!/usr/bin/env python3
"""Check the bench Manager login without printing access values."""
import http.client
import os
import ssl
import sys
from urllib.parse import urlencode, urlsplit


def main():
    base = os.environ.get("SIXTYOPS_TEST_URL", "")
    ca = os.environ.get("SIXTYOPS_TEST_CA_FILE", "")
    username = os.environ.get("SIXTYOPS_TEST_USER", "")
    password = os.environ.get("SIXTYOPS_TEST_PASS", "")
    url = urlsplit(base)
    if url.scheme != "https" or not url.hostname or url.username or url.query or url.fragment:
        return 1
    connection = http.client.HTTPSConnection(
        url.hostname, url.port, context=ssl.create_default_context(cafile=ca or None), timeout=5
    )
    try:
        connection.request(
            "POST", url.path.rstrip("/") + "/login",
            urlencode({"username": username, "password": password}),
            {"Content-Type": "application/x-www-form-urlencoded"},
        )
        response = connection.getresponse()
        return 0 if response.status == 303 else 1
    except (OSError, http.client.HTTPException):
        return 1
    finally:
        connection.close()


if __name__ == "__main__":
    raise SystemExit(main())
