"""Launch the Rust backup clock example with the shared acceptance clock file."""

import os
import shlex
import subprocess
from dataclasses import replace
from datetime import datetime, timezone
from functools import cache

from .firmware_support import FirmwareClock
from .target import REPO


@cache
def probe_command():
    if command := os.environ.get("ACCEPTANCE_BACKUP_CLOCK_COMMAND"):
        return shlex.split(command)
    subprocess.run(
        ["cargo", "build", "--locked", "--example", "backup_clock_probe"],
        cwd=REPO / "rust", check=True, timeout=300,
    )
    target = os.environ.get("CARGO_TARGET_DIR", "target")
    return [str(REPO / "rust" / target / "debug" / "examples" / "backup_clock_probe")]


def with_backup_clock(target):
    command = probe_command()
    clock = FirmwareClock(target, datetime.now(timezone.utc))
    return replace(target, start_command=["env", f"ACCEPTANCE_CLOCK_FILE={clock.path}", *command]), clock
