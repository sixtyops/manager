#!/usr/bin/env python3
"""Check the bench Manager login without printing access values."""
from functools import partial
import http.client
from http.cookies import CookieError, SimpleCookie
import os
import re
from pathlib import Path
import ssl
import sys
from urllib.parse import urlencode, urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parent))
from readonly_stop import _manager_ssl_context
from trusted_api.client import ClientError, Session, _request


def checked_session(mode):
    base = os.environ.get("SIXTYOPS_TEST_URL", "").rstrip("/")
    ca = os.environ.get("SIXTYOPS_TEST_CA_FILE", "")
    url = urlsplit(base)
    if mode not in ("integration", "firmware-stop", "lab-update"):
        raise ClientError("Invalid bench login mode")
    if url.scheme != "https" or not url.hostname or url.username or url.query or url.fragment:
        raise ClientError("Invalid Manager HTTPS origin")
    if ca:
        context = _manager_ssl_context(Path(ca), Path.cwd())
    elif mode == "integration":
        context = ssl.create_default_context()
    else:
        raise ClientError("Manager bench CA required")
    return Session(base, None, request=partial(_request, context=context))


def login(session, username, password):
    headers = session.send(
        "POST", "/login", status=303,
        body=urlencode({"username": username, "password": password}),
        headers={"Content-Type": "application/x-www-form-urlencoded"},
    )
    cookies = [SimpleCookie(value).get("session_id") for value in headers.get_all("Set-Cookie", [])]
    tokens = [cookie.value for cookie in cookies if cookie is not None]
    if len(tokens) != 1 or not re.fullmatch(r"[A-Za-z0-9_-]{16,128}", tokens[0]):
        raise ClientError("Missing or invalid Manager session cookie")
    session.cookie = "session_id=" + tokens[0]
    locations = headers.get_all("Location", [])
    if len(locations) != 1 or locations[0] not in ("/", "/setup"):
        raise ClientError("Invalid Manager login redirect")


def main(mode="integration"):
    try:
        session = checked_session(mode)
        login(session, os.environ.get("SIXTYOPS_TEST_USER", ""), os.environ.get("SIXTYOPS_TEST_PASS", ""))
        return 0
    except (ClientError, CookieError, OSError, http.client.HTTPException, ValueError):
        return 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1] if len(sys.argv) == 2 else ""))
