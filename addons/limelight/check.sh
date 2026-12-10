#!/usr/bin/env bash
# The Limelight add-on's lane: `scripts/check.sh addon limelight` runs this.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"
echo "== limelight: format, clippy, tests (one against a whole board's Orion)"
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
