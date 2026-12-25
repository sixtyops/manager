#!/usr/bin/env python3
"""Run the Manager 2.0 rollback drill on the dev host: A -> B -> A.

B is A's source plus one throwaway migration, so every run crosses a
migration. One SSH session holds the shared bench lock; acceptance_lock.py and
every write step run inside it (rollback_drill_mux.sh). The recovery record
stays until the restore of A is verified.

Usage: rollback_drill.py [--dry-run] [--host manager-dev01] [--notify CMD] [--page CMD]

A real run refuses to start unless both alert commands are executable and
ROLLBACK_DRILL_PUSH_URL (env or ~/.config/agent-loop/tokens.env) holds the
Uptime Kuma push URL. Each PASS pushes to it; a missed day alerts from Kuma.

Exit 0 PASS, 1 FAIL with A verified, 2 FAIL with A not verified (the
recovery record stays and blocks later bench writes), 75 lock busy.
Each run writes a summary to ~/.local/state/sixtyops-bench/.
"""

import argparse
import base64
import json
import os
import secrets
import select
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path

HERE = Path(__file__).resolve().parent
REMOTE = (HERE / "rollback_drill_remote.sh").read_bytes()
LOCK_FILE = "/var/lock/sixtyops-dev-hardware.lock"
BACKUPS = "/opt/docker/compose/sixtyops-manager-v2/backups"
STATE = Path.home() / ".local/state/sixtyops-bench"
BUSY_WAITS = (15, 30, 60)  # minutes between lock attempts
FAIL_WAIT = 15  # minutes before the one retry after a verified restore
MIN_FREE_GB = 6
EPIC = "https://github.com/sixtyops/manager/issues/1515"
HUB = Path.home() / "repos/agentic-processes/scripts"
TOKENS = Path.home() / ".config/agent-loop/tokens.env"
PUSH_VAR = "ROLLBACK_DRILL_PUSH_URL"  # Uptime Kuma push monitor, daily deadline


class Fail(Exception):
    pass


def parse(text, out):
    for token in text.split():
        key, sep, value = token.partition("=")
        if sep:
            out[key] = value
    return out


def remote(host, *args):
    """Read-only preflight outside the lock. Writes go through Holder.run."""
    proc = subprocess.run(
        ["ssh", "-T", host, "bash", "-s", "--", *args],
        input=REMOTE, capture_output=True, timeout=3600,
    )
    out = parse(proc.stdout.decode(errors="replace"), {})
    if proc.returncode:
        raise Fail(f"step {args[0]} exit {proc.returncode}")
    return out


class Holder:
    """One SSH session under the bench lock: acceptance_lock.py plus the steps."""

    def __init__(self, host):
        b64 = lambda data: base64.b64encode(data).decode()  # noqa: E731
        mux = ((HERE / "rollback_drill_mux.sh").read_text()
               .replace("@STEPS@", b64(REMOTE))
               .replace("@LOCK@", b64((HERE / "acceptance_lock.py").read_bytes())))
        # bufsize=0: select() must see every byte that readline has not consumed.
        self.proc = subprocess.Popen(
            ["ssh", "-T", host,
             f"flock -n -E 75 {LOCK_FILE} bash -c \"$(echo {b64(mux.encode())} | base64 -d)\""],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, bufsize=0,
        )
        self.acquired = self._readline(15) == "ACQUIRED"
        # flock exits 75 when busy; any other early exit means a pending
        # recovery record (or a broken holder), which must not be retried.
        self.pending = not self.acquired and self.proc.wait(timeout=30) != 75

    def _readline(self, timeout):
        if not select.select([self.proc.stdout], [], [], timeout)[0]:
            return ""
        return self.proc.stdout.readline().decode().strip()

    def send(self, command, data):
        nonce = secrets.token_hex(16)
        self.proc.stdin.write(b"H " + json.dumps([nonce, command, data]).encode() + b"\n")
        if self._readline(10) != nonce:
            raise Fail(f"lock holder refused {command}")

    def run(self, *args):
        """Run one remote step inside the locked session."""
        self.proc.stdin.write(("S " + " ".join(args) + "\n").encode())
        out = {}
        while True:
            line = self._readline(3600)
            if not line:
                raise Fail(f"step {args[0]}: lock session lost")
            if line.startswith("END "):
                if line != "END 0":
                    raise Fail(f"step {args[0]} exit {line[4:]}")
                return out
            parse(line, out)

    def close(self, keep=False):
        # keep=True leaves the holder (and lock) up because recovery is pending.
        if not keep:
            self.proc.stdin.close()
            self.proc.wait(timeout=30)


def verify(a, r):
    """True when r shows A as it was before the drill: image, health, data, keys."""
    got = (r.get("image"), r.get("health"), '"db":"ok"' in r.get("healthz", ""),
           r.get("level"), r.get("devices"), r.get("keys"))
    return got == (a["image"], "healthy", True, a["level"], a["devices"], a["keys"])


def drill(host, dry_run, log):
    a = remote(host, "check")
    log("check", a)
    if a["health"] != "healthy" or '"db":"ok"' not in a["healthz"]:
        raise Fail("A is not healthy before the drill")
    if a["src_level"] != a["level"]:
        raise Fail(f"src migration {a['src_level']} != db migration {a['level']}")
    if not a.get("keys"):
        raise Fail("cannot read the key checksum")
    if int(a["free_gb"]) < MIN_FREE_GB:
        raise Fail(f"only {a['free_gb']}G free")
    if dry_run:
        return "dry-run"
    holder = Holder(host)
    if holder.pending:
        raise SystemExit(2)
    if not holder.acquired:
        holder.close()
        return "busy"
    bk = f"{BACKUPS}/rollback-drill-{datetime.now(timezone.utc):%Y%m%dT%H%M%SZ}.tgz"
    reserved = backed_up = False
    safe = True  # A untouched, or restored and verified

    def step(name, *args):
        # Each write runs in the locked session under the recovery record.
        # A failed audit stops the next write.
        nonlocal safe
        holder.send("audit", {"step": name})
        if name in ("backup", "upgrade", "restore", "start"):
            safe = False
        out = holder.run(name, *args)
        log(name, out)
        return out

    try:
        holder.send("reserve", {"job": "rollback-drill", "a": a["image"], "backup": bk})
        reserved = True
        b = step("build")
        if holder.run("check")["image"] != a["image"]:
            raise Fail("A changed while B was building")
        k = step("backup", bk)
        if (k["level"], k["backup_level"], k["keys"], k["backup_keys"]) != (a["level"],) * 2 + (a["keys"],) * 2:
            raise Fail("backup check failed")
        backed_up = True
        u = step("upgrade")
        t0 = time.monotonic()
        r = step("restore", bk)
        seconds = round(time.monotonic() - t0)
        log("restore-time", {"seconds": seconds})
        safe = verify(a, r)
        if not safe:
            raise Fail("restore of A not verified")
        if (u["image"], u["health"], int(u["level"])) != (b["b_image"], "healthy", int(a["level"]) + 1):
            raise Fail("B did not reach healthy at migration N+1")
        step("cleanup", bk)
        holder.send("verified", {"step": "restore", "seconds": seconds})
        reserved = False
        return f"PASS rollback {seconds}s"
    except Exception:
        if not safe:
            try:
                r = step("restore", bk) if backed_up else step("start")
                safe = verify(a, r)
            except Exception as exc:  # keep the record pending
                log("recover-error", {"error": str(exc)})
        if safe and reserved:
            try:
                holder.send("verified", {"step": "recover"})
                reserved = False
            except Exception as exc:
                log("verified-error", {"error": str(exc)})
        if not safe or reserved:
            raise SystemExit(2)
        raise
    finally:
        holder.close(keep=reserved)


def push_url():
    """Kuma push URL from the environment or tokens.env. Never logged."""
    url = os.environ.get(PUSH_VAR, "")
    if not url and TOKENS.is_file():
        for line in TOKENS.read_text().splitlines():
            key, sep, value = line.strip().removeprefix("export ").partition("=")
            if sep and key == PUSH_VAR:
                url = value.strip().strip("'\"")
    return url if url.startswith("https://") and not any(c.isspace() or c == '"' for c in url) else ""


def push(url):
    # The URL goes on stdin, not the command line.
    return subprocess.run(
        ["curl", "-q", "-fsS", "--max-time", "10", "--retry", "3", "--proto", "=https", "-o", "/dev/null", "-K", "-"],
        input=f'url = "{url}"\n'.encode(), capture_output=True, check=False,
    ).returncode == 0


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--host", default="manager-dev01")
    p.add_argument("--dry-run", action="store_true")
    p.add_argument("--notify", default=str(HUB / "notify.sh"), help="alert command; gets level and text")
    p.add_argument("--page", default=str(HUB / "page-operator.sh"),
                   help="page command for an unverified A; gets text and URL")
    args = p.parse_args()
    if not args.dry_run:
        for cmd in (args.notify, args.page):
            if not os.access(cmd, os.X_OK):
                p.error(f"alert command not executable: {cmd}")
        url = push_url()
        if not url:
            p.error(f"{PUSH_VAR} is not set to an https URL (env or {TOKENS})")
    STATE.mkdir(parents=True, exist_ok=True, mode=0o700)
    summary = STATE / f"rollback-drill-{datetime.now(timezone.utc):%Y%m%dT%H%M%SZ}.log"

    def log(step, data):
        with summary.open("a") as f:
            f.write(f"{datetime.now(timezone.utc):%H:%M:%S} {step} {json.dumps(data, sort_keys=True)}\n")

    def alert(level, text):
        log("alert", {"level": level, "text": text})
        subprocess.run([args.notify, level, f"#1515 dev rollback drill: {text}"], check=False)

    waits = list(BUSY_WAITS)
    retried = False
    while True:
        try:
            result = drill(args.host, args.dry_run, log)
        except SystemExit:
            text = f"FAIL, A not verified or recovery record pending; no new drills; see {summary}"
            alert("urgent", text)
            subprocess.run([args.page, f"#1515 dev rollback drill: {text}", EPIC], check=False)
            log("result", {"result": "FAIL-UNVERIFIED"})
            return 2
        except Exception as exc:
            if retried:
                alert("urgent", f"FAIL twice, A verified: {exc}")
                log("result", {"result": "FAIL"})
                return 1
            alert("normal", f"FAIL, A verified, retry in {FAIL_WAIT} min: {exc}")
            retried = True
            time.sleep(FAIL_WAIT * 60)
            continue
        if result == "busy":
            if not waits:
                alert("normal", "lock busy after 4 tries; skipped")
                log("result", {"result": "BUSY"})
                return 75
            time.sleep(waits.pop(0) * 60)
            continue
        log("result", {"result": result})
        if not args.dry_run and not push(url):
            alert("normal", "PASS, but the Kuma push failed")
        print(summary)
        return 0


if __name__ == "__main__":
    sys.exit(main())
