#!/usr/bin/env bash
# The add-on's package for a bench board, after the lane has passed on this tree (it makes the
# board's jar):
#
#   run.sh helios-addons addons/photonvision/packaging/bench.sh <aarch64 linker> <out dir>
#
# <aarch64 linker>: a cc for the board's glibc (the devices/ components' zigcc-aarch64-gnu). The
# signing seed is the one ATLAS_BENCH_SEED_FILE names; helios-addon-pack reads it and nothing else does.
# PV_UPSTREAM holds the pinned Java runtime's archive in jre/.
set -euo pipefail
[ $# -eq 2 ] || { sed -n '2,10p' "$0" >&2; exit 2; }
linker="$1" out="$2"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
target="${CARGO_TARGET_DIR:?run through run.sh}"
upstream="${PV_UPSTREAM:-$target/upstream}"
jar="$target/addon-photonvision/payload/photonvision-linuxarm64.jar"
[ -f "$jar" ] || { echo "bench.sh: $jar is missing: run the lane first" >&2; exit 1; }
tree="$out/tree" src="$out/src"
rm -rf "$out"
mkdir -p "$tree"/{bin,shell,lib,jar,jre} "$src" "$out/cls"

read -r jre jre_sha < <(python3 -I -c '
import sys, tomllib
j = tomllib.load(open(sys.argv[1], "rb"))["jre"]
print(j["file"], j["sha256"])' "$here/upstream.toml")
echo "$jre_sha  $upstream/jre/$jre" | sha256sum --quiet -c
tar -xzf "$upstream/jre/$jre" -C "$tree/jre" --strip-components=1 --no-same-owner
# The shared class archives of the modes this Java is not run in (the board's is classes.jsa): 46 MB.
rm "$tree"/jre/lib/server/classes_{nocoops,coh,nocoops_coh}.jsa

arch=aarch64-unknown-linux-gnu
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER="$linker"
built="$target/addon-photonvision-arm/$arch/release"
(cd "$here/adapter" && cargo build --offline --locked --release --lib --target $arch --target-dir "$target/addon-photonvision-arm")
(cd "$here/start" && cargo build --offline --locked --release --target $arch --target-dir "$target/addon-photonvision-arm")
install -m 0755 "$built/start" "$tree/bin/start"
install -m 0644 "$built/libpvport.so" "$tree/lib/libpvport.so"
ln -s ../bin/start "$tree/shell/bash"
javac -Xlint:all -Werror --release 25 -cp "$jar" -d "$out/cls" "$here/start/java/org/photonvision/addon/Start.java"
jar --create --date=1980-02-01T00:00:00Z --file "$tree/jar/start.jar" -C "$out/cls" .
install -m 0644 "$jar" "$tree/jar/photonvision.jar"
python3 -I "$here/packaging/payload.py" overlay --kind linuxarm64 --stripped "$jar" --adapter "$built/libpvadapter.so" --out "$tree/jar/overlay.jar"
python3 -I "$here/packaging/payload.py" scan --kind linuxarm64 "$tree/jar/overlay.jar" "$tree/jar/photonvision.jar"

cp "$here/packaging/addon.toml" "$here/packaging/icon.png" "$src/"
cargo run --quiet --offline --locked --manifest-path "$here/../../crates/Cargo.toml" -p helios-addons --bin helios-addon-pack -- "$src" "$tree" "$out"
du -sh "$tree" | cut -f1
