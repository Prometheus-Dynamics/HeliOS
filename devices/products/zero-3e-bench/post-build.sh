#!/bin/sh
# Buildroot post-build script for zero-3e-bench: create the empty /data mount point that lemnos-slot-init
# moves the data partition onto before switch_root (mirroring products/raze-base/os/post-build.sh).
# Removes nothing (makedevs runs after this step).
set -eu

[ $# -eq 1 ] || { echo "zero-3e-bench post-build: usage: post-build.sh TARGET_DIR" >&2; exit 1; }
T=$1
[ -d "$T" ] || { echo "zero-3e-bench post-build: no target directory: $T" >&2; exit 1; }
mkdir -p "$T/data"
echo "zero-3e-bench post-build: /data made in $T"
