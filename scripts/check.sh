#!/usr/bin/env bash
# The local check of this repo, by lane. Run the lanes your change touches; a pass here is what a
# landing on `next` needs.
#
#   scripts/check.sh                 api and devices (the default)
#   scripts/check.sh api             crates/: format, clippy with warnings as errors, tests
#   scripts/check.sh devices         devices/ and scripts/: scripts/check-devices.sh (Gaia at devices/gaia.lock)
#   scripts/check.sh boards [CRATE]  boards/: `cargo check --release` of each firmware crate for its target
#                                    and of the host tool `m3-bridge` (or the one named); needs the RISC-V
#                                    targets and, for the S3 boards, the `esp` toolchain
#
# Builds go to $CARGO_TARGET_DIR when set, else to /mnt/nvme-wd/helios/target when that exists, else to
# cargo's default. Everything runs at the lowest CPU and disk priority (nice 19, idle I/O class) with at
# most 6 jobs ($CARGO_BUILD_JOBS to change it): the machine is shared.
set -euo pipefail

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$repo"
die() { echo "check: $*" >&2; exit 1; }

if [[ -z ${CARGO_TARGET_DIR:-} && -d /mnt/nvme-wd/helios/target ]]; then
  export CARGO_TARGET_DIR=/mnt/nvme-wd/helios/target
fi
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-6}
run() { echo "check: $*" >&2; nice -n 19 ionice -c 3 "$@"; }

lane_api() {
  run cargo fmt --all --check
  run cargo clippy --workspace --all-targets --locked -- -D warnings
  run cargo test --workspace --locked -- --test-threads="$CARGO_BUILD_JOBS"
}

lane_devices() {
  run "$repo/scripts/check-devices.sh"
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
  local target_dir=${CARGO_TARGET_DIR:+$CARGO_TARGET_DIR/boards}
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
    ( cd "$repo/boards" && CARGO_TARGET_DIR=${target_dir:-$repo/boards/target} \
        run "${cmd[@]}" check --locked --release -p "$crate" --target "$target" "${extra[@]}" )
  done
  # The host tool beside the firmware (its own workspace, a build for this machine).
  if [[ -z $only || $only == m3-bridge ]]; then
    found=1
    ( cd "$repo/boards/tools/m3-bridge" && CARGO_TARGET_DIR=${target_dir:-$repo/boards/target}/m3-bridge \
        run cargo check --locked )
  fi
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
