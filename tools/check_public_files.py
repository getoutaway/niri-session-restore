#!/usr/bin/env python3
"""Reject private runtime files from the next Git release."""

import subprocess
import sys
from pathlib import PurePosixPath


PRIVATE_NAMES = {"session.json", "hooks.log", ".sqlhistory", ".env", ".beads-credential-key"}
PRIVATE_BEADS_DIRS = {"dolt", "embeddeddolt", "proxieddb", "backup"}


def is_private(name):
    path = PurePosixPath(name)
    parts = path.parts
    return (
        path.name in PRIVATE_NAMES
        or path.suffix in {".db", ".sqlite"}
        or (len(parts) > 1 and parts[0] == ".beads" and parts[1] in PRIVATE_BEADS_DIRS)
        or (len(parts) > 1 and parts[0] == ".beads" and path.name.startswith("dolt-backup"))
    )


def main():
    tracked = subprocess.check_output(["git", "ls-files", "--cached", "-z"])
    names = (name.decode("utf-8", "surrogateescape") for name in tracked.split(b"\0") if name)
    private = sorted(name for name in names if is_private(name))
    if private:
        for name in private:
            print(f"private runtime file tracked by Git: {name}", file=sys.stderr)
        return 1
    print("Git release file list: no known private runtime files")
    return 0


if __name__ == "__main__":
    sys.exit(main())
