#!/usr/bin/env bash
# Calibration in PhotonVision's page, replayed: its own Calibrate3dPipeline (tests/java CalReplay.java), from the
# release jar with its own natives ("stock") and from the add-on's payload ("adapter"), on boards rendered through a
# known camera (render.py); then compare.py against the camera and against each other.
#
#   run.sh <release jar> <stripped jar> <overlay jar> <out dir>
set -euo pipefail
[ $# -eq 4 ] || { sed -n '2,6p' "$0" >&2; exit 2; }
release="$1" stripped="$2" overlay="$3" out="$4"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
rm -rf "$out"
mkdir -p "$out/cls" "$out/results"
python3 -I "$here/render.py" "$out/boards"
javac -Xlint:all -Werror --release 25 -cp "$stripped" -d "$out/cls" "$here/../java/org/photonvision/addon/CalReplay.java"
for leg in stock adapter; do
    if [ "$leg" = stock ]; then cp="$out/cls:$release"; else cp="$out/cls:$overlay:$stripped"; fi
    mkdir -p "$out/$leg/home"
    (cd "$out/$leg" && java --enable-native-access=ALL-UNNAMED -Duser.home="$out/$leg/home" -cp "$cp" \
        org.photonvision.addon.CalReplay "$leg" "$out/results" "$out/boards" >"$out/$leg.log" 2>&1) \
        || { echo "run.sh: the $leg leg failed; its log:" >&2; tail -40 "$out/$leg.log" >&2; exit 1; }
done
python3 -I "$here/compare.py" "$out/results" "$out/boards/truth.json"
