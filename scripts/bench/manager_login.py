#!/usr/bin/env python3
"""Check the bench Manager login without printing access values."""
from functools import partial
import http.client
from http.cookies import CookieError, SimpleCookie
import os
import re
from pathlib import Path
import ssl
import stat
import sys
from urllib.parse import urlencode, urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parent))
from trusted_api.client import ClientError, Session, _request


_WRITABLE_BITS = stat.S_IWGRP | stat.S_IWOTH
_STICKY_BIT = stat.S_ISVTX
_MAX_CA_BYTES = 16 * 1024 * 1024


def _check_ca_stat(info: os.stat_result, *, directory: bool) -> None:
    allowed_owners = {0, os.geteuid()}
    if info.st_uid not in allowed_owners:
        raise OSError("unsafe CA path owner")
    if directory:
        if not stat.S_ISDIR(info.st_mode):
            raise OSError("invalid CA path component")
        if info.st_mode & _WRITABLE_BITS and not (
            info.st_uid == 0 and info.st_mode & _STICKY_BIT
        ):
            raise OSError("unsafe CA path permissions")
    elif not stat.S_ISREG(info.st_mode) or info.st_mode & _WRITABLE_BITS:
        raise OSError("unsafe CA file permissions")


def _read_verified_ca(path: Path, checkout: Path) -> bytes:
    if not path.is_absolute() or not checkout.is_absolute():
        raise OSError("CA paths must be absolute")
    normalized = Path(os.path.normpath(path))
    repo_root = Path(os.path.realpath(checkout))
    if normalized == repo_root or repo_root in normalized.parents:
        raise OSError("CA file must be outside checkout")
    parts = normalized.parts[1:]
    if not parts or any(part in ("", ".", "..") for part in parts):
        raise OSError("invalid CA path")

    flags = os.O_RDONLY | os.O_CLOEXEC | os.O_NOFOLLOW
    dir_flags = flags | os.O_DIRECTORY
    descriptors = []
    try:
        current_fd = os.open("/", dir_flags)
        descriptors.append(current_fd)
        _check_ca_stat(os.fstat(current_fd), directory=True)
        for component in parts[:-1]:
            current_fd = os.open(component, dir_flags, dir_fd=current_fd)
            descriptors.append(current_fd)
            _check_ca_stat(os.fstat(current_fd), directory=True)

        ca_fd = os.open(parts[-1], flags, dir_fd=current_fd)
        descriptors.append(ca_fd)
        before = os.fstat(ca_fd)
        _check_ca_stat(before, directory=False)
        chunks = []
        total = 0
        while True:
            chunk = os.read(ca_fd, min(65536, _MAX_CA_BYTES + 1 - total))
            if not chunk:
                break
            chunks.append(chunk)
            total += len(chunk)
            if total > _MAX_CA_BYTES:
                raise OSError("CA file is too large")
        after = os.fstat(ca_fd)
        if (before.st_dev, before.st_ino, before.st_size, before.st_mtime_ns, before.st_ctime_ns) != (
            after.st_dev, after.st_ino, after.st_size, after.st_mtime_ns, after.st_ctime_ns
        ):
            raise OSError("CA file changed while reading")
        return b"".join(chunks)
    finally:
        for descriptor in reversed(descriptors):
            os.close(descriptor)


def _manager_ssl_context(ca_path: Path, checkout: Path) -> ssl.SSLContext:
    ca_bytes = _read_verified_ca(ca_path, checkout)
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    context.load_verify_locations(cadata=ca_bytes.decode("ascii"))
    context.verify_mode = ssl.CERT_REQUIRED
    context.check_hostname = True
    return context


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
