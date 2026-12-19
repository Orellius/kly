#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
echo "=== M1 Gate: kly-sys Darwin Runner & PTY ==="
cargo test -p kly-sys -- --nocapture
echo "M1 GATE PASSED"
