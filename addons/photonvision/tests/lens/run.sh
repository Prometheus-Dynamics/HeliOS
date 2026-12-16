#!/usr/bin/env bash
# A wide lens through PhotonVision's own calls (LensTest.java), from the release jar with its own
# natives ("stock") and from the add-on's payload, overlay first ("adapter"): the calibration
# reproduces the lens, the 3D box is drawn on the tags out to the picture's edges, and the AprilTag
# pose is right. Both legs must pass.
#
#   run.sh <release jar> <stripped jar> <overlay jar> <out dir>
#
# <out dir> is emptied first; each leg runs in its own directory, with user.home inside it.
set -euo pipefail
[ $# -eq 4 ] || { sed -n '2,9p' "$0" >&2; exit 2; }
release="$1" stripped="$2" overlay="$3" out="$4"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
rm -rf "$out"
mkdir -p "$out/cls"
javac -Xlint:all -Werror --release 25 -cp "$stripped" -d "$out/cls" "$here/../java/org/photonvision/addon/LensTest.java"
status=0
for leg in stock adapter; do
    if [ "$leg" = stock ]; then cp="$out/cls:$release"; else cp="$out/cls:$overlay:$stripped"; fi
    mkdir -p "$out/$leg/home"
    (cd "$out/$leg" && java --enable-native-access=ALL-UNNAMED -Duser.home="$out/$leg/home" -cp "$cp" \
        org.photonvision.addon.LensTest "$leg" >"$out/$leg.log" 2>&1) || status=1
    grep '^lens ' "$out/$leg.log" || { echo "run.sh: the $leg leg printed nothing; its log:" >&2; tail -30 "$out/$leg.log" >&2; }
done
exit $status
