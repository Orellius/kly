#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
./tools/m1-gate.sh
./tools/m2-gate.sh
./tools/m3-gate.sh
./tools/m4-gate.sh
./tools/m5-gate.sh
echo "ALL GATES PASSED"
