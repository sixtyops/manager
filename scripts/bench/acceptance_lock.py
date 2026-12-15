"""Keep the dev hardware reservation and recovery journal on the lock host."""

import json
import os
from pathlib import Path
import re
import secrets
import select
import signal
import sys
import time


class LockSessionLost(RuntimeError):
    """The remote hardware lock holder did not confirm the challenge."""


def require_lock_session(read_fd: int, write_fd: int, timeout: float = 10) -> None:
    challenge = secrets.token_hex(16).encode("ascii") + b"\n"
    deadline = time.monotonic() + timeout
    message = "SSH lock session unavailable"
    try:
        if os.write(write_fd, challenge) != len(challenge):
            raise LockSessionLost(message)
        response = b""
        while len(response) < len(challenge):
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([read_fd], [], [], remaining)[0]:
                raise LockSessionLost(message)
            data = os.read(read_fd, len(challenge) - len(response))
            response += data
            if not data or not challenge.startswith(response):
                raise LockSessionLost(message)
    except (OSError, ValueError) as exc:
        raise LockSessionLost(message) from exc


def exchange(read_fd, write_fd, command, data=None):
    nonce = secrets.token_hex(16)
    packet = json.dumps([nonce, command, data], separators=(",", ":")).encode() + b"\n"
    if len(packet) > 4096 or os.write(write_fd, packet) != len(packet):
        return False
    expected = (nonce + "\n").encode()
    reply = b""
    until = time.monotonic() + 5
    while reply != expected:
        if not select.select([read_fd], [], [], max(0, until - time.monotonic()))[0]:
            return False
        fragment = os.read(read_fd, len(expected) - len(reply))
        reply += fragment
        if not fragment or not expected.startswith(reply):
            return False
    return True


def serve(path):
    signal.signal(signal.SIGHUP, signal.SIG_IGN)
    try:
        path.lstat()
    except FileNotFoundError:
        pass
    else:
        print("Bench recovery is pending. Resolve the recovery record before starting a write.", file=sys.stderr)
        return 1
    pending = False
    print("ACQUIRED", flush=True)
    for line in iter(lambda: sys.stdin.buffer.readline(4097), b""):
        try:
            if re.fullmatch(rb"[0-9a-f]{32}\n", line):
                print(line.decode().strip(), flush=True)
                continue
            nonce, command, data = json.loads(line)
            if not re.fullmatch(r"[0-9a-f]{32}", nonce):
                break
            if command == "ready" and not pending:
                pass
            elif command == "reserve" and not pending:
                with path.open("x") as journal:
                    pending = True
                    append(journal, data)
                sync_directory(path.parent)
            elif command == "audit" and pending:
                with path.open("a") as journal:
                    append(journal, data)
            elif command == "verified" and pending:
                with path.open("a") as journal:
                    append(journal, data)
                path.rename(path.with_name("verified-" + nonce))
                sync_directory(path.parent)
                pending = False
            else:
                break
            print(nonce, flush=True)
        except (OSError, ValueError, TypeError):
            break
    if pending:
        while True:
            signal.pause()


def append(journal, data):
    journal.write(json.dumps(data, separators=(",", ":")) + "\n")
    journal.flush()
    os.fsync(journal.fileno())


def sync_directory(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


if __name__ == "__main__":
    os.umask(0o077)
    directory = Path.home() / ".local/state/sixtyops-bench"
    directory.mkdir(parents=True, exist_ok=True)
    if directory.is_symlink() or directory.stat().st_mode & 0o077 or directory.stat().st_uid != os.getuid():
        sys.exit(1)
    sys.exit(serve(directory / "dev-hardware-recovery.jsonl"))
