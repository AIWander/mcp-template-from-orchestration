#!/usr/bin/env bash
set -euo pipefail
cargo build --release
echo "Binary: $(pwd)/target/release/${ORCHESTRATION_NAME_DASH}"
