#!/bin/sh
set -eu

cd "$(dirname "$0")/.."
git rev-parse --show-toplevel >/dev/null
git diff --check
git diff --cached --check
python3 tools/check_public_files.py
cargo test --locked
python3 -m unittest discover -s tests -p 'test_*.py'
cargo build --release --locked
