#!/usr/bin/env bash
# The local check of this repo, by lane. Run the lanes your change touches; a pass here is what a
# landing on `next` needs.
#
#   scripts/check.sh                 api and devices (the default)
#   scripts/check.sh api             crates/: format, clippy with warnings as errors, tests; and the board API's
#                                    generator (scripts/api-gen) linted, tested and its tables compared
#   scripts/check.sh devices         devices/ and scripts/: scripts/check-devices.sh (Gaia at devices/gaia.lock), the
#                                    rules on the descriptions (scripts/check-*.py, each with its self-test), the
#                                    boot scripts, the Orion settings test, then every board's kernel and U-Boot
#                                    configuration resolved and every product's config-only build. A cold cache
#                                    fetches the pinned kernel and U-Boot trees and the LLVM tools (network, once)
#   scripts/check.sh boards [CRATE]  boards/: `cargo check --release` of each firmware crate for its target
#                                    and the core's host tests (`helios-mcu`)
#                                    (or the one named), after the board API's tables are compared with
#                                    api/board.toml; needs the RISC-V
#                                    targets and, for the S3 boards, the `esp` toolchain
#
# Builds go to $CARGO_TARGET_DIR when set (a shared build runner sets it), else to target/ of this
# repository; never into boards/ or crates/, whose trees products lock. Everything runs at the lowest CPU and disk
# priority (nice 19, idle I/O class) with at most 6 jobs ($CARGO_BUILD_JOBS to change it).
set -euo pipefail

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$repo"
die() { echo "check: $*" >&2; exit 1; }

export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$repo/target}
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-6}
run() { echo "check: $*" >&2; nice -n 19 ionice -c 3 "$@"; }

# The workspace is crates/ (its Cargo.toml says why).
# The board API's generated tables (crates/helios-api/src/api.rs, boards/helios-mcu/src/api.rs) match
# api/board.toml. scripts/api-gen is its own workspace; `full` also formats, lints and tests the generator.
api_gen_check() {
  ( cd "$repo/scripts/api-gen" && export CARGO_TARGET_DIR=$CARGO_TARGET_DIR/api-gen \
    && if [[ ${1:-} == full ]]; then
      run cargo fmt --check \
        && run cargo clippy --locked --all-targets -- -D warnings \
        && run cargo test --locked -- --test-threads="$CARGO_BUILD_JOBS"
    fi \
    && run cargo run --locked --quiet -- --check )
}

lane_api() {
  api_gen_check full
  cd "$repo/crates"
  run cargo fmt --all --check
  run cargo clippy --workspace --all-targets --locked -- -D warnings
  run cargo test --workspace --locked -- --test-threads="$CARGO_BUILD_JOBS"
  cd "$repo"
}

# The rules on the descriptions that run on their own, off the board. The first list self-tests inside its one run;
# the second takes --self-test as a second run.
DEVICES_RULES=(check-board-ids check-lemnos-gadget check-usb-ifname check-orion-link check-lemnos0-address)
DEVICES_RULES_SELF_TEST=(check-health-sources check-runtime-hostname check-data-owners check-slots-files
  check-wired-ethernet check-console-gate check-script-commands check-journal-readers)

lane_devices() {
  local rule
  run "$repo/scripts/check-devices.sh"
  for rule in "${DEVICES_RULES[@]}"; do
    run python3 -I "$repo/scripts/$rule.py"
  done
  for rule in "${DEVICES_RULES_SELF_TEST[@]}"; do
    run python3 -I "$repo/scripts/$rule.py"
    run python3 -I "$repo/scripts/$rule.py" --self-test
  done
  run "$repo/scripts/check-boot-scripts.sh"
  # Every setting an image gives Orion is one its pinned Orion reads (crates/testing/orion-settings).
  (cd "$repo/crates" && run cargo test --locked -p helios-orion-settings -- --test-threads="$CARGO_BUILD_JOBS")
  # Each board's kernel and U-Boot configuration, resolved with the cross compiler; then Gaia's own resolve of every
  # product's Buildroot configuration, nothing compiled (it needs the Gaia check-devices.sh built above).
  run "$repo/scripts/check-kernel-fragments.sh" --self-test
  run "$repo/scripts/check-uboot-fragments.sh" --self-test
  run "$repo/scripts/check-config-only.sh"
  # The host tool build-product.sh reads every image back with (its own workspace, Atlas by git pin).
  ( cd "$repo/scripts/image-readback" && run cargo fmt --check \
    && CARGO_TARGET_DIR=$CARGO_TARGET_DIR/image-readback run cargo clippy --locked --all-targets -- -D warnings )
}

# crate, target, toolchain ("" = the pinned one, "esp" = the Xtensa toolchain)
BOARDS=(
  "esp32-c3-lcd-147 riscv32imc-unknown-none-elf -"
  "esp32-c5-lcd-147 riscv32imac-unknown-none-elf -"
  "esp32-p4-wifi6-poe-eth riscv32imafc-unknown-none-elf -"
  "esp32-p4-cv-bench riscv32imafc-unknown-none-elf -"
  "esp32-s3-lcd-147b xtensa-esp32s3-none-elf esp"
  "esp32-s3-lcd-316 xtensa-esp32s3-none-elf esp"
)

lane_boards() {
  local only=${1:-} found=0 crate target toolchain
  api_gen_check
  # The core's host tests (its main loop on a fake board, the pipeline protocol), a build for this machine: with
  # both optional modules (screen, vision), with each alone and with neither, since a board turns on any set.
  if [[ -z $only || $only == helios-mcu ]]; then
    found=1
    local modules
    for modules in screen,vision screen vision ""; do
      ( cd "$repo/boards" && run cargo test --locked -p helios-mcu --features "$modules" -- --test-threads="$CARGO_BUILD_JOBS" )
    done
    # And as a bench build, with `support.panic` (feature bench-panic), which shipping images never have.
    ( cd "$repo/boards" && run cargo test --locked -p helios-mcu --features screen,vision,bench-panic -- --test-threads="$CARGO_BUILD_JOBS" )
  fi
  for row in "${BOARDS[@]}"; do
    read -r crate target toolchain <<<"$row"
    [[ -z $only || $only == "$crate" ]] || continue
    found=1
    local cmd=(cargo)
    local extra=()
    if [[ $toolchain == esp ]]; then
      cmd+=(+esp)
      extra=(-Z build-std=core,alloc --ignore-rust-version)
    fi
    ( cd "$repo/boards" && run "${cmd[@]}" check --locked --release -p "$crate" --target "$target" "${extra[@]}" )
  done
  [[ $found == 1 ]] || die "no firmware crate named '$only' (see BOARDS in scripts/check.sh)"
}

lanes=("$@")
[[ ${#lanes[@]} -gt 0 ]] || lanes=(api devices)
i=0
while [[ $i -lt ${#lanes[@]} ]]; do
  case ${lanes[$i]} in
    api) lane_api ;;
    devices) lane_devices ;;
    boards)
      next=${lanes[$((i + 1))]:-}
      if [[ -n $next && $next != api && $next != devices && $next != boards ]]; then
        lane_boards "$next"; i=$((i + 1))
      else
        lane_boards
      fi ;;
    *) die "unknown lane '${lanes[$i]}' (api, devices, boards)" ;;
  esac
  i=$((i + 1))
done
echo "check: ok (${lanes[*]})" >&2
