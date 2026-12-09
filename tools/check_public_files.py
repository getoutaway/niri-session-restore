#!/usr/bin/env python3
"""Reject private runtime files from the next Git release."""

import subprocess
import sys
import re
from pathlib import Path, PurePosixPath


PRIVATE_NAMES = {"session.json", "hooks.log", ".sqlhistory", ".env", ".beads-credential-key"}
PRIVATE_BEADS_DIRS = {"dolt", "embeddeddolt", "proxieddb", "backup"}
CONTENT_PATTERNS = {
    "email": rb"[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}",
    "home-path": rb"/(?:home|Users)/[A-Za-z0-9._-]+",
    "private-ip": rb"(?<![0-9])(?:10|192\.168|172\.(?:1[6-9]|2[0-9]|3[01]))\.[0-9.]+",
    "mac": rb"(?:[0-9a-f]{2}:){5}[0-9a-f]{2}",
    "token": rb"(?:ghp_|glpat-|xox[baprs]-|sk-)[A-Za-z0-9_-]{18,}",
    "private-key": rb"BEGIN\s+(?:RSA\s+|OPENSSH\s+)?PRIVATE\s+KEY",
}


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
    names = [name.decode("utf-8", "surrogateescape") for name in tracked.split(b"\0") if name]
    private = sorted(name for name in names if is_private(name))
    if private:
        for name in private:
            print(f"private runtime file tracked by Git: {name}", file=sys.stderr)
        return 1
    findings = set()
    patterns = {label: re.compile(pattern, re.I) for label, pattern in CONTENT_PATTERNS.items()}
    for name in names:
        sources = [subprocess.check_output(["git", "show", f":{name}"])]
        path = Path(name)
        if path.is_file() and not path.is_symlink():
            sources.append(path.read_bytes())
        for data in sources:
            if b"\0" in data:
                continue
            for line_number, line in enumerate(data.splitlines(), 1):
                for label, pattern in patterns.items():
                    if pattern.search(line):
                        findings.add((name, line_number, label))
    for name, line_number, label in sorted(findings):
        print(f"private content in tracked file: {name}:{line_number} [{label}]", file=sys.stderr)
    if findings:
        return 1
    print("Git release files: no known private names or content patterns")
    return 0


if __name__ == "__main__":
    sys.exit(main())
