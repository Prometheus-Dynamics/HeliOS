#!/usr/bin/env bash
# Calibrating in PhotonVision's page on the add-on (stand_test.py), on the stand (stand/stand.py) in a network of its
# own, its camera Styx's test camera replaying the rendered chessboard (render.py).
#
#   stand.sh <add-on tree> <out dir>
#
# Styx's service as tests/guard/run.sh builds it. Needs run.sh's CARGO_TARGET_DIR and unprivileged user namespaces.
set -euo pipefail
[ $# -eq 2 ] || { sed -n '2,7p' "$0" >&2; exit 2; }
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
rev=436be7aa5264e11b8adfec98db9606424cf52f81
styx="${CARGO_TARGET_DIR:?run through run.sh}/styx-wire/$rev"
[ -x "$styx/bin/styx-service" ] || CARGO_TARGET_DIR="$styx/service-build" cargo install --offline --locked --quiet \
    --features replay,replay-png --git https://github.com/Prometheus-Dynamics/Styx.git --rev "$rev" styx-service --root "$styx" --force
rm -rf "$2"
mkdir -p "$2"
python3 -I "$here/render.py" "$2/boards"
# The camera's socket path must fit a Unix socket address, which a deep out dir does not.
state=$(mktemp -d /tmp/pv-cal.XXXXXX)
trap 'mkdir -p "$2/state"; cp "$state"/*.log "$2/state"/ 2>/dev/null; rm -rf "$state"' EXIT
unshare --user --map-root-user --net --pid --mount-proc --fork --kill-child bash -euc 'ip link set lo up; exec python3 -I -B "$@"' \
    - "$here/stand_test.py" "$here/../../stand/stand.py" "$styx/bin/styx-service" "$1" "$2/boards" "$state"
