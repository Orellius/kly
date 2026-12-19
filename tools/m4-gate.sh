#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
echo "=== M4 Gate: kly-mcp (3-tool zero-anyOf schema, sessions, metrics) ==="
cargo test -p kly-mcp -- --nocapture
echo "M4 GATE PASSED"
