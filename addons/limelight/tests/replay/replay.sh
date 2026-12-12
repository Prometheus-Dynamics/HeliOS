#!/usr/bin/env bash
# The Limelight add-on against truth, on this PC: rendered views of the 2026 field through the board's own pipeline,
# the add-on, Orion's NetworkTables gateway and Limelight's own library. From the tree, through the coordinator's
# run.sh; build first, then run timed (RUN_TIMED=1: each frame is held a set time):
#
#   run.sh helios-addons addons/limelight/tests/replay/replay.sh build
#   RUN_TIMED=1 run.sh helios-addons addons/limelight/tests/replay/replay.sh run OUT [clean|hard|json]
#
# json: whether `json` follows who reads it (LLJson.java, checked by json_check.py), on a few clean views.
# clean: the gate (compare.py --gate). hard: more noise and blur, the board told a calibration 0.5% and 2 px off,
# the robot's heading off by a draw of N(0, 1 degree) at each view; recorded, not gated. Needs python3 with numpy and OpenCV; WPILib 2026's maven
# directory (WPILIB_MAVEN, default ~/wpilib/2026/maven); Limelight's LimelightHelpers.java v1.14, unchanged
# (LIMELIGHT_HELPERS; its hash is checked); the Eidos tree (EIDOS_TREE, default /mnt/nvme-wd/agy/wt/eidos) holding the
# image's Eidos pin. Needs HELIOS_STYX_DIR in helios-api.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/../../../.." && pwd)"
T="${CARGO_TARGET_DIR:?run through run.sh}"
J="$T/limelight-replay/java"
maven="${WPILIB_MAVEN:-$HOME/wpilib/2026/maven}"
helpers="${LIMELIGHT_HELPERS:-/mnt/nvme-wd/t/orion/ll-study/limelightlib-wpijava/LimelightHelpers.java}"
helpers_sha=2cc1ac958d1a2265949f2abaa3f7cad942603dc271f505df34399fb1f43446f4

build() {
  pin=$(sed -n 's/^ref = "\([0-9a-f]\{40\}\)".*/\1/p' "$repo/devices/products/helios-raze/components/eidos-plugin/component.toml")
  src="$T/eidos-src/$pin"
  [[ -d $src/.git ]] || { git clone -q --no-checkout "${EIDOS_TREE:-/mnt/nvme-wd/agy/wt/eidos}" "$src" && git -C "$src" checkout -q "$pin"; }
  (cd "$src" && CARGO_TARGET_DIR="$T/eidos-plugin" cargo build --release --locked -q -p eidos-daedalus-plugin)
  (cd "$repo/crates" && cargo build --release --locked -q -p helios-api)
  (cd "$repo/addons/limelight" && CARGO_TARGET_DIR="$T/addon-limelight-x86" cargo build --release --locked -q)
  (cd "$repo/addons/limelight/replay" && CARGO_TARGET_DIR="$T/limelight-replay" cargo build --release --locked -q)
  echo "$helpers_sha  $helpers" | sha256sum -c --quiet
  mkdir -p "$J/natives" "$J/classes"
  for z in ntcore/ntcore-cpp wpiutil/wpiutil-cpp wpinet/wpinet-cpp wpimath/wpimath-cpp; do
    unzip -o -q -j "$maven/edu/wpi/first/$z/2026.1.1/$(basename $z)-2026.1.1-linuxx86-64.zip" "linux/x86-64/shared/*.so" -d "$J/natives"
  done
  find "$maven" -name "*.jar" | grep -E "/(ntcore-java|wpimath-java|wpiutil-java|wpinet-java|wpiunits-java|jackson-(core|databind|annotations)|ejml-[a-z]+|quickbuf-runtime)-[0-9.]+\.jar$" | tr '\n' : > "$J/cp.txt"
  javac -nowarn -d "$J/classes" -cp "$(cat "$J/cp.txt")" "$helpers" "$here/LLReplay.java" "$here/LLJson.java" 2>&1 | grep -v '^Note' || true
  echo "built"
}

run() {
  out="${1:?replay.sh run OUT [clean|hard|json]}"; kind="${2:-clean}"
  frames="$out/frames"
  robot=LLReplay
  case "$kind" in
    json) python3 "$here/render_field.py" "$frames" --frames 4 2>/dev/null; heading=0; sigma=0; robot=LLJson ;;
    clean) python3 "$here/render_field.py" "$frames" --frames 240 2>/dev/null; heading=0; sigma=0 ;;
    hard) python3 "$here/render_field.py" "$frames" --frames 240 --noise 6 --blur 1.2 --lens-error 0.005,-0.004,2.0,-1.5 2>/dev/null; heading=0; sigma=1.0 ;;
    *) echo "clean, hard or json" >&2; exit 2 ;;
  esac
  export LD_LIBRARY_PATH="$J/natives"
  # A port of the run's own, so two runs or a robot program on 5810 do not meet.
  port=$((5900 + RANDOM % 90))
  "$T/limelight-replay/release/limelight-replay" --frames "$frames" --out "$out/run" --nt-port "$port" \
    --helios-api "$T/release/helios-api" --addon "$T/addon-limelight-x86/release/limelight" \
    --eidos "$T/eidos-plugin/release/libeidos_daedalus_plugin.so" -- \
    java --enable-native-access=ALL-UNNAMED -Dheading_error="$heading" -Dheading_sigma="$sigma" -Djava.library.path="$J/natives" \
    -cp "$J/classes:$(cat "$J/cp.txt")" "frc.robot.$robot" 2>&1 | grep -v -E '^(NT:|frame )'
  case "$kind" in
    clean) python3 "$here/compare.py" "$frames" "$out/run" --gate ;;
    hard) python3 "$here/compare.py" "$frames" "$out/run" ;;
    json) python3 "$here/json_check.py" "$out/run" ;;
  esac
}

case "${1:-}" in
  build) build ;;
  run) shift; run "$@" ;;
  *) sed -n '2,15p' "$0" >&2; exit 2 ;;
esac
