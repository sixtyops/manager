#!/usr/bin/env python3
"""Run the Manager 2.0 rollback drill on the dev host: A -> B -> A.

B is A's source plus one throwaway migration, so every run crosses a
migration. The run holds the shared bench lock through acceptance_lock.py and
keeps a recovery record until the restore of A is verified.

Usage: rollback_drill.py [--dry-run] [--host manager-dev01] [--notify CMD] [--page CMD]

A real run refuses to start unless both alert commands are executable.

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


class Fail(Exception):
    pass


def remote(host, *args):
    proc = subprocess.run(
        ["ssh", "-T", host, "bash", "-s", "--", *args],
        input=REMOTE, capture_output=True, timeout=3600,
    )
    out = {}
    for line in proc.stdout.decode(errors="replace").split():
        key, sep, value = line.partition("=")
        if sep:
            out[key] = value
    if proc.returncode:
        raise Fail(f"step {args[0]} exit {proc.returncode}")
    return out


class Holder:
    """Client side of acceptance_lock.py over one SSH session."""

    def __init__(self, host):
        code = base64.b64encode((HERE / "acceptance_lock.py").read_bytes()).decode()
        self.proc = subprocess.Popen(
            ["ssh", "-T", host,
             f"flock -n -E 75 {LOCK_FILE} python3 -c 'import base64;exec(base64.b64decode(\"{code}\"))'"],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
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
        self.proc.stdin.write(json.dumps([nonce, command, data]).encode() + b"\n")
        self.proc.stdin.flush()
        if self._readline(5) != nonce:
            raise Fail(f"lock holder refused {command}")

    def close(self, keep=False):
        # keep=True leaves the holder (and lock) up because recovery is pending.
        if not keep:
            self.proc.stdin.close()
            self.proc.wait(timeout=30)


def drill(host, dry_run, log):
    a = remote(host, "check")
    log("check", a)
    if a["health"] != "healthy" or '"db":"ok"' not in a["healthz"]:
        raise Fail("A is not healthy before the drill")
    if a["src_level"] != a["level"]:
        raise Fail(f"src migration {a['src_level']} != db migration {a['level']}")
    if int(a["free_gb"]) < MIN_FREE_GB:
        raise Fail(f"only {a['free_gb']}G free")
    if dry_run:
        return "dry-run"
    b = remote(host, "build")
    log("build", b)
    holder = Holder(host)
    if holder.pending:
        raise SystemExit(2)
    if not holder.acquired:
        holder.close()
        return "busy"
    bk = f"{BACKUPS}/rollback-drill-{datetime.now(timezone.utc):%Y%m%dT%H%M%SZ}.tgz"
    restored = backed_up = False
    try:
        if remote(host, "check")["image"] != a["image"]:
            raise Fail("A changed while B was building")
        holder.send("reserve", {"job": "rollback-drill", "a": a["image"], "b": b["b_image"], "backup": bk})
        k = remote(host, "backup", bk)
        log("backup", k)
        if (k["level"], k["backup_level"], k["keys"]) != (a["level"], a["level"], k["backup_keys"]):
            raise Fail("backup check failed")
        backed_up = True
        u = remote(host, "upgrade")
        log("upgrade", u)
        holder.send("audit", {"step": "upgrade", "image": u["image"], "level": u["level"]})
        t0 = time.monotonic()
        r = remote(host, "restore", bk)
        seconds = round(time.monotonic() - t0)
        log("restore", {**r, "seconds": seconds})
        restored = (r["image"], r["health"], r["level"], r["devices"], r["keys"]) == (
            a["image"], "healthy", a["level"], a["devices"], k["keys"])
        if not restored:
            raise Fail("restore of A not verified")
        holder.send("verified", {"step": "restore", "seconds": seconds})
        if (u["image"], u["health"], int(u["level"])) != (b["b_image"], "healthy", int(a["level"]) + 1):
            raise Fail("B did not reach healthy at migration N+1")
        remote(host, "cleanup", bk)
        return f"PASS rollback {seconds}s"
    except Exception:
        if not restored:
            try:
                r = remote(host, "restore", bk) if backed_up else remote(host, "start")
                log("recover", r)
                restored = (r["image"], r["health"]) == (a["image"], "healthy") and (
                    not backed_up or r["level"] == a["level"])
                if restored:
                    holder.send("verified", {"step": "recover"})
            except Exception as exc:  # keep the record pending
                log("recover-error", {"error": str(exc)})
        if not restored:
            raise SystemExit(2)
        raise
    finally:
        holder.close(keep=not restored)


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
        print(summary)
        return 0


if __name__ == "__main__":
    sys.exit(main())
