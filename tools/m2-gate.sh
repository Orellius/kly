#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
echo "=== M2 Gate: kly-core (builtins, root fence, FSEvents cache, DAG batch) ==="
cargo test -p kly-core -- --nocapture
echo "M2 GATE PASSED"
