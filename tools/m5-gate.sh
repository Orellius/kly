#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
echo "=== M5 Gate: Clippy, Release Build, Install, Doctor & Live MCP Check ==="
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --locked
./target/release/kly install --plugin-src ./plugin
./target/release/kly doctor
./target/release/kly stats
echo "M5 GATE PASSED"
