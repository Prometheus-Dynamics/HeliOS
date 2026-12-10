#!/usr/bin/env bash
# The replay through PhotonVision's own Java (Replay.java), from the release jar with its own
# natives ("stock") and from the add-on's payload, overlay first ("adapter"), on the lab's truth
# frames and 2024 field images; then compare.py against each other and the truth.
#
#   run.sh <release jar> <stripped jar> <overlay jar> <out dir>
#
# PV_TRUTH_DIR: the truth frames (apriltag-truth); PV_FIELD_DIR: the field images (pv-2024-field).
# Both are checked against their SHA256SUMS. <out dir> is emptied first; PhotonVision's settings
# and native cache go there (each leg runs in its own directory, with user.home inside it).
set -euo pipefail
[ $# -eq 4 ] || { sed -n '2,10p' "$0" >&2; exit 2; }
release="$1" stripped="$2" overlay="$3" out="$4"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
truth="${PV_TRUTH_DIR:?}"
field="${PV_FIELD_DIR:-/mnt/nvme-wd/agy/lab/recall/pv-2024-field}"
for d in "$truth" "$field"; do
    (cd "$d" && sha256sum --quiet -c SHA256SUMS) || { echo "run.sh: $d does not match its SHA256SUMS" >&2; exit 1; }
done
rm -rf "$out"
mkdir -p "$out/cls" "$out/results"
javac -Xlint:all -Werror --release 25 -cp "$stripped" -d "$out/cls" "$here/../java/org/photonvision/addon/Replay.java"
for leg in stock adapter; do
    if [ "$leg" = stock ]; then cp="$out/cls:$release"; else cp="$out/cls:$overlay:$stripped"; fi
    mkdir -p "$out/$leg/home"
    (cd "$out/$leg" && java --enable-native-access=ALL-UNNAMED -Duser.home="$out/$leg/home" -cp "$cp" \
        org.photonvision.addon.Replay "$leg" "$out/results" "$truth" "$field" >"$out/$leg.log" 2>&1) \
        || { echo "run.sh: the $leg leg failed; its log:" >&2; tail -40 "$out/$leg.log" >&2; exit 1; }
    grep '^replay ' "$out/$leg.log"
done
python3 -I "$here/compare.py" "$out/results" "$truth" "$release"
