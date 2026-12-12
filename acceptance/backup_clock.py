"""Launch the Rust backup clock example with the shared acceptance clock file."""

from dataclasses import replace
from datetime import datetime, timezone
from functools import cache

from .cargo_target import example_command
from .firmware_support import FirmwareClock


@cache
def probe_command():
    return example_command("backup_clock_probe", "ACCEPTANCE_BACKUP_CLOCK_COMMAND")


def with_backup_clock(target):
    command = probe_command()
    clock = FirmwareClock(target, datetime.now(timezone.utc))
    return replace(target, start_command=["env", f"ACCEPTANCE_CLOCK_FILE={clock.path}", *command]), clock
