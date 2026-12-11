#!/usr/bin/env bash
# The add-on's start program on the real jar: start_test.py, in a network of its own (no route to
# this PC's, so a PhotonVision that looks for a robot finds none).
#
#   run.sh <start program> <libpvport.so> <stripped jar> <overlay jar> <out dir>
#
# It runs under stand/guarded.sh, since it presses Reboot Device: nothing it starts can reach this
# PC's power, and what tries is in <out dir>/power.log.
#
# <out dir> is emptied first. It needs unprivileged user namespaces, as Gaia's builds do.
set -euo pipefail
[ $# -eq 5 ] || { sed -n '2,12p' "$0" >&2; exit 2; }
start="$1" lib="$2" stripped="$3" overlay="$4" out="$5"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
jdk="$(dirname "$(dirname "$(readlink -f "$(command -v java)")")")"
rm -rf "$out"
mkdir -p "$out"/tree/{bin,shell,lib,jar} "$out/cls"
javac -Xlint:all -Werror --release 25 -cp "$stripped" -d "$out/cls" "$here/../../start/java/org/photonvision/addon/"*.java
jar --create --file "$out/tree/jar/start.jar" -C "$out/cls" .
# Which camera here an imported camera's settings are given to.
mkdir "$out/carry"
javac -Xlint:all -Werror --release 25 -cp "$out/cls:$stripped" -d "$out/carry" "$here/../java/org/photonvision/addon/CarryOverTest.java"
(cd "$out/carry" && timeout 60 java -cp "$out/carry:$out/cls:$stripped" org.photonvision.addon.CarryOverTest "$out/carry")
# A function the adapter lacks throws nothing, and is logged once.
mkdir "$out/missing"
javac -Xlint:all -Werror --release 25 -cp "$stripped" -d "$out/missing" "$here/../java/org/photonvision/addon/MissingTest.java"
(cd "$out/missing" && timeout 60 java --enable-native-access=ALL-UNNAMED -Duser.home="$out/missing" -cp "$out/missing:$overlay:$stripped" \
    org.photonvision.addon.MissingTest 2>"$out/missing/stderr.txt")
for f in Core.inRange Imgproc.HoughCircles Objdetect.getPredefinedDictionary Calib3d.findChessboardCorners; do
    n=$(grep -c "OpenCV $f(" "$out/missing/stderr.txt" || true)
    [ "$n" = 1 ] && echo "ok    $f is logged once, called three times" || { echo "FAIL  $f is logged $n times, called three times"; exit 1; }
done
cp "$start" "$out/tree/bin/start"
ln -s ../bin/start "$out/tree/shell/bash"
cp "$lib" "$out/tree/lib/libpvport.so"
cp "$overlay" "$out/tree/jar/overlay.jar"
cp "$stripped" "$out/tree/jar/photonvision.jar"
ln -s "$jdk" "$out/tree/jre"
# dummy0 takes every packet that would leave: the default route, and nobody behind it.
"$here/../../stand/guarded.sh" "$out/power.log" unshare --net --pid --mount-proc --fork --kill-child bash -euc '
    ip link set lo up
    ip link add dummy0 type dummy
    ip addr add 10.9.9.2/24 dev dummy0
    ip link set dummy0 up
    ip route add default via 10.9.9.1
    exec python3 -I "$@"' - "$here/start_test.py" "$out"
