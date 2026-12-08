#!/usr/bin/env python3
"""Check the bench Manager login without printing access values."""
import http.client
from http.cookies import CookieError, SimpleCookie
import os
from pathlib import Path
import ssl
import sys
from urllib.parse import urlencode, urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parent))
from readonly_stop import _manager_ssl_context


def main(mode="integration"):
    if mode not in ("integration", "firmware-stop", "lab-update"):
        return 1
    base = os.environ.get("SIXTYOPS_TEST_URL", "")
    ca = os.environ.get("SIXTYOPS_TEST_CA_FILE", "")
    username = os.environ.get("SIXTYOPS_TEST_USER", "")
    password = os.environ.get("SIXTYOPS_TEST_PASS", "")
    url = urlsplit(base)
    if url.scheme != "https" or not url.hostname or url.username or url.query or url.fragment:
        return 1
    connection = None
    try:
        if ca:
            context = _manager_ssl_context(Path(ca), Path.cwd())
        elif mode == "integration":
            context = ssl.create_default_context()
        else:
            return 1
        connection = http.client.HTTPSConnection(url.hostname, url.port, context=context, timeout=5)
        origin = f"{url.scheme}://{url.netloc}"
        connection.request(
            "POST", url.path.rstrip("/") + "/login",
            urlencode({"username": username, "password": password}),
            {"Content-Type": "application/x-www-form-urlencoded", "Origin": origin},
        )
        response = connection.getresponse()
        locations = response.headers.get_all("Location", [])
        if response.status != 303 or len(locations) != 1:
            return 1
        location = urlsplit(locations[0])
        if (location.scheme or location.netloc or location.path not in ("/", "/setup")
                or location.query or location.fragment):
            return 1
        sessions = []
        for raw_cookie in response.headers.get_all("Set-Cookie", []):
            cookie = SimpleCookie()
            cookie.load(raw_cookie)
            if cookie.get("session_id") and cookie["session_id"].value:
                sessions.append(cookie["session_id"].value)
        return 0 if len(sessions) == 1 else 1
    except (CookieError, OSError, http.client.HTTPException, ValueError):
        return 1
    finally:
        if connection is not None:
            connection.close()


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1] if len(sys.argv) == 2 else ""))
