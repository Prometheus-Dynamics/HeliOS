#!/usr/bin/env bash
# The add-on's package for a bench board:
#
#   run.sh helios addons/limelight/packaging/pack.sh <out dir>
#
# The signing seed is the one ATLAS_BENCH_SEED_FILE names; helios-addon-pack reads it and nothing else does.
set -euo pipefail
[ $# -eq 1 ] || { sed -n '2,6p' "$0" >&2; exit 2; }
out="$1"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
target="${CARGO_TARGET_DIR:?run through run.sh}"
arch=aarch64-unknown-linux-musl
rm -rf "$out"
mkdir -p "$out/tree/bin" "$out/src"
# Static: it needs none of the image's libraries, and no cross compiler (nothing in it is C).
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
(cd "$here" && cargo build --locked --release --target $arch --target-dir "$target/addon-limelight")
install -m 0755 "$target/addon-limelight/$arch/release/limelight" "$out/tree/bin/limelight"
cp "$here"/packaging/{addon.toml,page.toml,icon.png} "$out/src/"
cargo run --quiet --locked --manifest-path "$here/../../crates/Cargo.toml" -p helios-addons --bin helios-addon-pack -- "$out/src" "$out/tree" "$out"
