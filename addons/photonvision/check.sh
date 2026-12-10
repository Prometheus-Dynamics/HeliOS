#!/usr/bin/env bash
# The PhotonVision add-on's lane: `scripts/check.sh addon photonvision` runs this with run.sh's
# environment (CARGO_TARGET_DIR, CARGO_BUILD_JOBS, TMPDIR). Offline: Cargo runs --offline --locked.
#
# What it holds today:
#   1. the adapter's clippy (deny warnings) and unit tests, with the truth test: the AprilTag
#      stand-in on frames rendered by the AprilTag library at known poses ($PV_TRUTH_DIR);
#   2. the stub check and the replay through PhotonVision's own Java, once the pinned upstream jar is fetched
#      (upstream.toml; fetched into $PV_UPSTREAM). Until then this lane says so and fails, so
#      nothing that needs them lands unchecked. Set PV_ADDON_RUST_ONLY=1 to run part 1 alone
#      while the jar is not yet fetched.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$here/adapter"

echo "== adapter: clippy"
cargo clippy --offline --locked --all-targets -- -D warnings
PV_TRUTH_DIR="${PV_TRUTH_DIR:-/mnt/nvme-wd/agy/lab/reference/apriltag-truth}"
[ -f "$PV_TRUTH_DIR/truth.jsonl" ] || { echo "check.sh: no truth frames in $PV_TRUTH_DIR" >&2; exit 1; }
export PV_TRUTH_DIR
echo "== adapter: unit tests and the truth test ($PV_TRUTH_DIR)"
cargo test --offline --locked --lib

PV_UPSTREAM="${PV_UPSTREAM:-${CARGO_TARGET_DIR:?run through run.sh}/upstream}"
jar="$PV_UPSTREAM/photonvision-v2027.0.0-alpha-2-linuxx86-64.jar"
if [ ! -f "$jar" ]; then
    if [ "${PV_ADDON_RUST_ONLY:-0}" = 1 ]; then
        echo "== stub check, replay through the jar: NOT RUN (pinned jar not fetched; PV_ADDON_RUST_ONLY=1)"
        exit 0
    fi
    echo "check.sh: the pinned jar is not fetched ($jar); the stub check and the replay need it" >&2
    exit 1
fi
echo "check.sh: the replay against the pinned jar is not wired yet" >&2
exit 1
