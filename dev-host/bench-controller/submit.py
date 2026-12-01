#!/usr/bin/env python3

import argparse
import ctypes
import errno
import os
import sys
from pathlib import Path

SPOOL = Path("/var/spool/sixtyops-bench")
AT_FDCWD = -100
RENAME_NOREPLACE = 1


def publish(source):
    rename = ctypes.CDLL(None, use_errno=True).renameat2
    if rename(AT_FDCWD, os.fsencode(source), AT_FDCWD,
              os.fsencode(SPOOL / "request.json"), RENAME_NOREPLACE) == 0:
        return True
    error = ctypes.get_errno()
    if error == errno.EEXIST:
        return False
    raise OSError(error, os.strerror(error), source)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("file", type=Path)
    source = parser.parse_args().file
    if source.parent != SPOOL or source.name == "request.json":
        parser.error("use a staging file in the request spool")
    if publish(source):
        return 0
    print("bench request slot is busy", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main())
