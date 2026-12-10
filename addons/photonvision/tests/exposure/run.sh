#!/usr/bin/env bash
# A camera's exposure as PhotonVision shows it, against what the camera has: exposure_test.py, on
# the stand (stand/stand.py) in a network of its own. The camera is Styx's test camera, with a USB
# camera's exposure control and then a ribbon camera's.
#
#   run.sh <add-on tree> <png folder> <out dir>
#
# Styx's service is built once, at the rev that has the test camera. Needs run.sh's
# CARGO_TARGET_DIR and unprivileged user namespaces, as Gaia's builds do.
set -euo pipefail
[ $# -eq 3 ] || { sed -n '2,9p' "$0" >&2; exit 2; }
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
rev=436be7aa5264e11b8adfec98db9606424cf52f81
styx="${CARGO_TARGET_DIR:?run through run.sh}/styx-wire/$rev"
[ -x "$styx/bin/styx-service" ] || CARGO_TARGET_DIR="$styx/service-build" cargo install --offline --locked --quiet \
    --features replay,replay-png --git https://github.com/Prometheus-Dynamics/Styx.git --rev "$rev" styx-service --root "$styx" --force
rm -rf "$3"
mkdir -p "$3"
# The camera's socket path must fit a Unix socket address, which a deep out dir does not.
state=$(mktemp -d /tmp/pv-exposure.XXXXXX)
trap 'for k in usb ribbon; do mkdir -p "$3/$k"; cp "$state/$k"/*.log "$3/$k"/ 2>/dev/null; done; rm -rf "$state"' EXIT
unshare --user --map-root-user --net --pid --mount-proc --fork --kill-child bash -euc 'ip link set lo up; exec python3 -I -B "$@"' \
    - "$here/exposure_test.py" "$here/../../stand/stand.py" "$styx/bin/styx-service" "$1" "$2" "$state"
