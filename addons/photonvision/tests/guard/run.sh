#!/usr/bin/env bash
# What PhotonVision offers and the add-on lacks is refused, and the camera goes on (guard_test.py), on the stand
# (stand/stand.py) in a network of its own, its camera Styx's test camera replaying tag pictures.
#
#   run.sh <add-on tree> <png folder of tags> <out dir>
#
# Styx's service as tests/exposure/run.sh builds it. Needs run.sh's CARGO_TARGET_DIR and unprivileged user namespaces.
set -euo pipefail
[ $# -eq 3 ] || { sed -n '2,7p' "$0" >&2; exit 2; }
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
rev=436be7aa5264e11b8adfec98db9606424cf52f81
styx="${CARGO_TARGET_DIR:?run through run.sh}/styx-wire/$rev"
[ -x "$styx/bin/styx-service" ] || CARGO_TARGET_DIR="$styx/service-build" cargo install --offline --locked --quiet \
    --features replay,replay-png --git https://github.com/Prometheus-Dynamics/Styx.git --rev "$rev" styx-service --root "$styx" --force
rm -rf "$3"
mkdir -p "$3"
# The camera's socket path must fit a Unix socket address, which a deep out dir does not.
state=$(mktemp -d /tmp/pv-guard.XXXXXX)
trap 'mkdir -p "$3/camera"; cp "$state/camera"/*.log "$3/camera"/ 2>/dev/null; rm -rf "$state"' EXIT
unshare --user --map-root-user --net --pid --mount-proc --fork --kill-child bash -euc 'ip link set lo up; exec python3 -I -B "$@"' \
    - "$here/guard_test.py" "$here/../../stand/stand.py" "$styx/bin/styx-service" "$1" "$2" "$state"
