#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
echo "=== M3 Gate: kly-distill (smart_digest, UTF-8, SSRF, fetch) ==="
cargo test -p kly-distill -- --nocapture
echo "M3 GATE PASSED"
