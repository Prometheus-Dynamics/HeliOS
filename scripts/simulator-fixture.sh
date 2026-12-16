#!/bin/bash
# Run from the repository root through the coordinator run.sh with HELIOS_SIM_FIXTURE=<file>; nothing touches a board.
# Builds the plugins a helios-raze image loads at their pinned revs (for this PC) and writes the simulator fixture.
set -e
repo=$(pwd)
comp=$repo/devices/products/helios-raze/components
pin() { sed -n 's/^ref = "\([0-9a-f]\{40\}\)".*/\1/p' "$comp/$1/component.toml"; }
EIDOS=$(pin eidos-plugin); LEMNOS=$(pin lemnos-source-plugin); STYX=$(pin styx-source-plugin); DAEDALUS=$(pin daedalusd)
src=$CARGO_TARGET_DIR/eidos-src/$EIDOS
[[ -d $src/.git ]] || { git clone -q --no-checkout https://github.com/Prometheus-Dynamics/Eidos.git "$src" && git -C "$src" checkout -q "$EIDOS"; }
( cd "$src" && CARGO_TARGET_DIR=$CARGO_TARGET_DIR/eidos-plugin cargo build --release --locked -q -p eidos-daedalus-plugin )
lsrc=$CARGO_TARGET_DIR/lemnos-src/$LEMNOS
[[ -d $lsrc/.git ]] || { git clone -q --no-checkout https://github.com/Prometheus-Dynamics/Lemnos "$lsrc" && git -C "$lsrc" checkout -q "$LEMNOS"; }
( cd "$lsrc" && LEMNOS_SOURCE_REV=$LEMNOS CARGO_TARGET_DIR=$CARGO_TARGET_DIR/lemnos-plugin cargo build --release --locked -q -p lemnos-daedalus-source )
cd crates
cargo build --release --locked -q --manifest-path crates/helios-fusion-source/Cargo.toml -p helios-fusion-source
export HELIOS_SIM_PLUGINS=$CARGO_TARGET_DIR/eidos-plugin/release/libeidos_daedalus_plugin.so:$CARGO_TARGET_DIR/lemnos-plugin/release/liblemnos_daedalus_source.so:$CARGO_TARGET_DIR/release/libhelios_fusion_source.so
export HELIOS_SIM_FROM="{\"helios\":\"$(git -C "$repo" rev-parse HEAD)\",\"daedalus\":\"$DAEDALUS\",\"eidos\":\"$EIDOS\",\"styx\":\"$STYX\",\"lemnos\":\"$LEMNOS\",\"built_for\":\"x86_64 PC, not a board\"}"
export HELIOS_SIM_FIXTURE=${HELIOS_SIM_FIXTURE:?}
cargo test --locked -p helios-api simulator_fixture -- --ignored --nocapture
