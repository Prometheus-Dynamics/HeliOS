#!/usr/bin/env bash
# The PhotonVision add-on's lane: `scripts/check.sh addon photonvision` runs this with run.sh's
# environment (CARGO_TARGET_DIR, CARGO_BUILD_JOBS, TMPDIR). Offline: Cargo runs --offline --locked.
#
# What it holds today:
#   1. the adapter's clippy (deny warnings) and unit tests, with the truth test: the AprilTag
#      stand-in on frames rendered by the AprilTag library at known poses ($PV_TRUTH_DIR);
#   2. the pinned release jars ($PV_UPSTREAM, fetched by hand and logged in the lab's downloads.md)
#      match upstream.toml's sizes and sha256;
#   3. adapter/natives.list is what the pinned jars declare, and the stub check: every adapted
#      native PhotonVision's bytecode reaches is implemented or listed as pending;
#   4. the payload, per jar: the stripped jar is the release's entries with their bytes, less
#      exactly the native libraries keep.list does not keep and the models (check b); and no file
#      of the payload is a native library other than keep.list's and the adapter (check a). The
#      x86-64 overlay is built from this lane's adapter; the arm64 overlay needs the adapter built
#      for the board, which packaging does;
#   5. the replay (tests/replay/run.sh): PhotonVision's own AprilTag pipeline from the release jar
#      and from the x86-64 payload on the truth frames and the 2024 field images ($PV_FIELD_DIR),
#      each against the truth and against each other (tests/replay/compare.py's gate);
#   5a. a wide lens (tests/lens/run.sh, LensTest.java): PhotonVision's own calls on the boards' 150-degree lens as a
#      rational calibration, from the release jar and from the payload: the model reproduces the lens, the AprilTag 3D
#      box is drawn on the tags out to the edges (OpenCV's Java drops a 1 x n distortion in projectPoints, which
#      PhotonVision's drawing relies on), and the adapter's pose is right;
#   5b. calibration (tests/calibration/run.sh): PhotonVision's own calibration pipeline, chessboard and ChArUco, from
#      the release jar and from the x86-64 payload, on boards rendered through a known camera; the adapter's solve
#      against that camera and against stock's (tests/calibration/compare.py's gate); and the page's own calibration
#      on the stand, snapshots to End Calibration (tests/calibration/stand.sh);
#   6. the adapter's resize against cv2.resize, every output byte (tests/resize/resize_oracle.py);
#      its drawing against cv2's, to within a pixel of an edge (tests/draw/draw_oracle.py);
#      its cvtColor is held to cv2's on all 2^24 colours by a unit test;
#   7. Styx on the wire (tests/styx-wire/run.sh): the adapter's Styx rev (Eidos's pin) and the
#      image's pin each read the other's camera service alike (frames byte for byte, control and
#      mode answers line for line), else "move Eidos's Styx pin". Without a real V4L2 node it says
#      what it did not check (a device camera's answers).
#   8. the start program (tests/start/run.sh): PhotonVision from the x86-64 payload, in a network
#      of its own: its page, requests and websocket on the assigned port, ready only once the page
#      answers, refused without a port or the preloaded library; and nobody looked for over
#      NetworkTables on a fresh install, after a factory reset or an import, but the server set.
#   9. a camera's exposure (tests/exposure/run.sh): the default and two other values of
#      PhotonVision's against the time Styx reports in force, on Styx's test camera.
#  10. the guard (tests/guard/run.sh): each type PhotonVision offers and the add-on lacks, Calibration and Focus Mode
#      are refused and the camera goes on finding tags; a camera saved on such types starts on AprilTag pipelines.
#      A function the adapter lacks throws nothing and is logged once (tests/start/run.sh, MissingTest.java).
# Set PV_ADDON_RUST_ONLY=1 to run part 1 alone when the jars are not fetched.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
product="$here/../../devices/addons/photonvision"
cd "$here/adapter"

echo "== adapter: clippy"
cargo clippy --offline --locked --all-targets -- -D warnings
PV_TRUTH_DIR="${PV_TRUTH_DIR:-/mnt/nvme-wd/agy/lab/reference/apriltag-truth}"
[ -f "$PV_TRUTH_DIR/truth.jsonl" ] || { echo "check.sh: no truth frames in $PV_TRUTH_DIR" >&2; exit 1; }
export PV_TRUTH_DIR
echo "== adapter: unit tests and the truth test ($PV_TRUTH_DIR)"
cargo test --offline --locked --lib
echo "== adapter: resize against OpenCV's (tests/resize/resize_oracle.py)"
python3 -I "$here/tests/resize/resize_oracle.py" "${CARGO_TARGET_DIR:?run through run.sh}/resize-oracle"
echo "== adapter: drawing against OpenCV's (tests/draw/draw_oracle.py)"
python3 -I -B "$here/tests/draw/draw_oracle.py" "$CARGO_TARGET_DIR/draw-oracle"
echo "== Styx on the wire: the adapter's rev against the image's pin (tests/styx-wire/run.sh)"
STYX_WIRE_NO_DEVICE="${STYX_WIRE_NO_DEVICE:-1}" "$here/tests/styx-wire/run.sh" "$CARGO_TARGET_DIR/styx-wire-run"

target="${CARGO_TARGET_DIR:?run through run.sh}"
# The pinned jars, fetched by hand: under this lane's target, else where run.sh's helios-addons target
# keeps them (scripts/check.sh addon gives each add-on its own target directory).
if [ -z "${PV_UPSTREAM:-}" ]; then
    PV_UPSTREAM="$target/upstream"
    [ -d "$PV_UPSTREAM" ] || PV_UPSTREAM=/mnt/nvme-wd/agy/target/helios-addons/upstream
fi
mapfile -t pins < <(python3 -I - "$here/packaging/upstream.toml" <<'EOF'
import sys, tomllib
pv = tomllib.load(open(sys.argv[1], "rb"))["photonvision"]
for kind in ("linuxx86-64", "linuxarm64"):
    print(kind, pv[kind]["file"], pv[kind]["size"], pv[kind]["sha256"])
EOF
)
for pin in "${pins[@]}"; do
    read -r kind file size sha <<<"$pin"
    jar="$PV_UPSTREAM/$file"
    if [ ! -f "$jar" ]; then
        if [ "${PV_ADDON_RUST_ONLY:-0}" = 1 ]; then
            echo "== pinned jars, stub check, payload: NOT RUN ($file not fetched; PV_ADDON_RUST_ONLY=1)"
            exit 0
        fi
        echo "check.sh: the pinned jar is not fetched ($jar)" >&2
        exit 1
    fi
    [ "$(stat -c %s "$jar")" = "$size" ] && [ "$(sha256sum "$jar" | cut -d' ' -f1)" = "$sha" ] \
        || { echo "check.sh: $jar does not match upstream.toml" >&2; exit 1; }
done
echo "== pinned jars match upstream.toml"
version=$(python3 -I -c 'import sys, tomllib; print(tomllib.load(open(sys.argv[1], "rb"))["photonvision"]["version"])' "$here/packaging/upstream.toml")
grep -q "^version = \"${version#v}\." "$product/components/photonvision/addon.toml" \
    || { echo "check.sh: the add-on manifest's version does not begin with the pinned one (${version#v})" >&2; exit 1; }

echo "== package: the product's version and prefetch are the manifest's and the pins'"
python3 -I -B "$here/packaging/check_product.py" "$here" "$product"

x86="$PV_UPSTREAM/$(sed -n 's/^linuxx86-64 \([^ ]*\) .*/\1/p' <<<"${pins[0]}")"
arm="$PV_UPSTREAM/$(sed -n 's/^linuxarm64 \([^ ]*\) .*/\1/p' <<<"${pins[1]}")"
echo "== adapter: natives.list is what the pinned jars declare"
for jar in "$x86" "$arm"; do
    python3 -I -B tools/natives.py declare "$jar" | cmp -s - natives.list \
        || { echo "check.sh: natives.list differs from what $jar declares; regenerate it" >&2; exit 1; }
done
echo "== adapter: stub check against the pinned jar"
python3 -I -B tools/natives.py check --classes "$x86" --libs "$x86" \
    --list natives.list --table natives.table --pending pending.list

echo "== payload: checks a and b fail on tampered payloads (packaging/test_payload.py)"
python3 -I -B "$here/packaging/test_payload.py" 2>&1 | tail -1
echo "== payload: strip, check b, check a"
payload="$target/payload"
mkdir -p "$payload"
cargo build --offline --locked --release --lib
pl="$here/packaging/payload.py"
for kind in linuxx86-64 linuxarm64; do
    jar="$x86"; [ "$kind" = linuxarm64 ] && jar="$arm"
    python3 -I -B "$pl" strip --kind "$kind" --pinned "$jar" --out "$payload/photonvision-$kind.jar"
    python3 -I -B "$pl" verify --kind "$kind" --pinned "$jar" --stripped "$payload/photonvision-$kind.jar"
done
python3 -I -B "$pl" overlay --kind linuxx86-64 --stripped "$payload/photonvision-linuxx86-64.jar" \
    --adapter "$target/release/libpvadapter.so" --out "$payload/overlay-linuxx86-64.jar"
python3 -I -B "$pl" scan --kind linuxx86-64 "$payload/overlay-linuxx86-64.jar" "$payload/photonvision-linuxx86-64.jar"
python3 -I -B "$pl" scan --kind linuxarm64 "$payload/photonvision-linuxarm64.jar"

echo "== start: clippy, unit tests, build"
(cd "$here/start" && cargo clippy --offline --locked --all-targets -- -D warnings && cargo test --offline --locked && cargo build --offline --locked --release)
echo "== start: PhotonVision started by it, in a network of its own (tests/start/run.sh)"
"$here/tests/start/run.sh" "$target/release/start" "$target/release/libpvport.so" \
    "$payload/photonvision-linuxx86-64.jar" "$payload/overlay-linuxx86-64.jar" "$target/start-test"

echo "== exposure: PhotonVision's against the camera's, on Styx's test camera (tests/exposure/run.sh)"
"$here/tests/exposure/run.sh" "$target/start-test/tree" "$CARGO_TARGET_DIR/styx-wire-run/png" "$target/exposure"
echo "== guard: what the add-on lacks is refused, and the camera goes on (tests/guard/run.sh)"
"$here/tests/guard/run.sh" "$target/start-test/tree" "$CARGO_TARGET_DIR/styx-wire-run/png" "$target/guard"
echo "== calibrating in PhotonVision's page, on the stand: snapshots of a rendered chessboard, then End Calibration (tests/calibration/stand.sh)"
"$here/tests/calibration/stand.sh" "$target/start-test/tree" "$target/calibration-stand"

echo "== replay through PhotonVision's own Java: stock and adapter"
"$here/tests/replay/run.sh" "$x86" "$payload/photonvision-linuxx86-64.jar" "$payload/overlay-linuxx86-64.jar" "$target/replay"
echo "== a wide lens through PhotonVision's own calls: its 3D box on the tags, its pose; stock and adapter (tests/lens/run.sh)"
"$here/tests/lens/run.sh" "$x86" "$payload/photonvision-linuxx86-64.jar" "$payload/overlay-linuxx86-64.jar" "$target/lens"
echo "== calibration in PhotonVision's page, on rendered boards: stock and adapter (tests/calibration/run.sh)"
"$here/tests/calibration/run.sh" "$x86" "$payload/photonvision-linuxx86-64.jar" "$payload/overlay-linuxx86-64.jar" "$target/calibration"
