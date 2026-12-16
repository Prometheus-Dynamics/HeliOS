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
#                                    and the core's host tests (`helios-mcu`, each set of its modules)
#                                    (or the one named), after the board API's tables are compared with
#                                    api/board.toml; needs the RISC-V
#                                    targets and, for the S3 boards, the `esp` toolchain. Then the release builds'
#                                    size and budget check: Gaia's build of helios-mcu (or the named board's image),
#                                    its size, pack and fleet steps with product.toml's budgets (needs the Gaia the
#                                    devices lane builds)
#   scripts/check.sh addon NAME      one add-on (docs/addons.md section 15): its own addons/NAME/check.sh, then its
#                                    Gaia product under devices/addons/NAME/, the committed gaia.lock remade offline
#                                    and compared byte for byte (needs the Gaia the devices lane builds). No other
#                                    lane reads those two directories, and this lane reads nothing else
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
# CHECK_VERSION, helios_cache_root, slot_settings_args; the pinned Gaia (the boards lane's budget check).
source "$repo/scripts/version-rule.sh"
source "$repo/scripts/gaia-pin.sh"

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

# The Eidos plugin the Raze image builds (components/eidos-plugin's git and ref), built for this host into
# $CARGO_TARGET_DIR/eidos-plugin from a checkout under $CARGO_TARGET_DIR/eidos-src/<rev> ($HELIOS_EIDOS_GIT to clone
# from another place, a local Eidos tree for one). Eidos stays out of crates/Cargo.lock (a private repository), so the
# tests that need it (the tag truth test) are given it here. Sets $eidos_path; on failure leaves it empty and the
# reason in $eidos_why.
eidos_why=""
eidos_path=""
eidos_plugin() {
  local comp=$repo/devices/products/helios-raze/components/eidos-plugin/component.toml url rev src
  url=${HELIOS_EIDOS_GIT:-$(sed -n 's/^git = "\(.*\)"$/\1/p' "$comp")}
  rev=$(sed -n 's/^ref = "\([0-9a-f]\{40\}\)".*/\1/p' "$comp")
  [[ -n $url && -n $rev ]] || { eidos_why="no git and ref in $comp"; return 1; }
  src=$CARGO_TARGET_DIR/eidos-src/$rev
  if [[ ! -d $src/.git ]]; then
    rm -rf "$src"
    git clone -q --no-checkout "$url" "$src" 2>/dev/null && git -C "$src" checkout -q "$rev" 2>/dev/null \
      || { rm -rf "$src"; eidos_why="Eidos $rev could not be fetched from $url"; return 1; }
  fi
  ( cd "$src" && CARGO_TARGET_DIR=$CARGO_TARGET_DIR/eidos-plugin run cargo build --release --locked -q -p eidos-daedalus-plugin ) \
    || { eidos_why="Eidos $rev's plugin did not build (above)"; return 1; }
  eidos_path=$CARGO_TARGET_DIR/eidos-plugin/release/libeidos_daedalus_plugin.so
  [[ -f $eidos_path ]] || { eidos_path=""; eidos_why="the build left no $CARGO_TARGET_DIR/eidos-plugin/release/libeidos_daedalus_plugin.so"; return 1; }
}

skipped=()
lane_api() {
  api_gen_check full
  if eidos_plugin; then
    export HELIOS_EIDOS_PLUGIN=$eidos_path
  else
    unset HELIOS_EIDOS_PLUGIN
    skipped+=("tag_poses_match_truth and the Eidos parts of the conformance test, no Eidos plugin: ${eidos_why:-not built}")
  fi
  cd "$repo/crates"
  run cargo fmt --all --check
  run cargo clippy --workspace --all-targets --locked -- -D warnings
  # Atlas builds helios-addons' package check (verify, manifest, page) into its Windows release: it stays portable.
  run cargo clippy --locked -p helios-addons --lib --target x86_64-pc-windows-gnu -- -D warnings
  # And helios-diagnostics, which its simulated board links for board.diagnostics.capture and .fetch.
  run cargo clippy --locked -p helios-diagnostics --lib --target x86_64-pc-windows-gnu -- -D warnings
  run cargo test --workspace --locked -- --test-threads="$CARGO_BUILD_JOBS"
  cd "$repo"
}

# The rules on the descriptions that run on their own, off the board. The first list self-tests inside its one run;
# the second takes --self-test as a second run.
DEVICES_RULES=(check-board-ids check-lemnos-gadget check-usb-ifname check-orion-link check-lemnos0-address
  check-hog-names)
DEVICES_RULES_SELF_TEST=(check-health-sources check-runtime-hostname check-data-owners check-slots-files
  check-wired-ethernet check-console-gate check-script-commands check-journal-readers check-lemnos-source-rev
  check-vendorable-locks check-lemnos-wire check-plugin-revs)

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
  # every optional module (screen, vision, camera), with the camera and no screen, with screen and vision, with
  # each alone and with none, since a board turns on any set (camera needs vision).
  if [[ -z $only || $only == helios-mcu ]]; then
    found=1
    local modules
    for modules in screen,vision,camera vision,camera screen,vision screen vision ""; do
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
  mcu_budgets "$only"
}

# The release builds' size and budget check, before anyone builds an image: Gaia's own build of helios-mcu at the pin,
# so it is the same rule (Gaia's size, pack and fleet steps) with the same numbers (the product's product.toml), on the
# same release builds a real build makes. Gaia reads boards/ as it is, so an uncommitted change is what it measures;
# a firmware already built from these bytes is taken from the store. The whole product (every image's ELF and image
# budgets, then the fleet's totals), or with a crate named only that board's image, up to its manifest (its size and
# pack steps). The version is the checks' test value. GAIA_GIT_LOCAL ("URL=PATH ...") gives Gaia's --git-local, for a
# pinned source fetched from a clone on this machine.
mcu_budgets() {
  local only=${1:-} product=$repo/devices/products/helios-mcu/product.toml recipes setting token
  local args=() local_src
  if [[ -n $only && $only != helios-mcu ]] && ! grep -q "^name = \"helios-$only\"$" "$product"; then
    echo "check: $only is in no image of helios-mcu: no budgets to check" >&2
    return 0
  fi
  gaia_pinned "$repo" || die "the boards lane's budget check needs Gaia at the pin: run the devices lane first (above)"
  recipes=$(gaia_recipes "$product") || die "no recipes for helios-mcu (above)"
  setting=$(slot_settings_args "$product" "$CHECK_VERSION") || die "helios-mcu's version settings could not be read (above)"
  while IFS= read -r token; do
    [[ -n $token ]] && args+=("$token")
  done <<<"$setting"
  for local_src in ${GAIA_GIT_LOCAL:-}; do
    args+=(--git-local "$local_src")
  done
  [[ -z $only || $only == helios-mcu ]] || args+=(--until "helios-$only::manifest")
  export GAIA_STORE=${GAIA_STORE:-$(helios_cache_root)/gaia-store}
  mkdir -p "$GAIA_STORE"
  local t0_ns rec
  t0_ns=$(date +%s%N)
  run "$GAIA" build "$product" --recipes "$recipes" --tool "python=$(command -v python3)" --jobs "$CARGO_BUILD_JOBS" \
    "${args[@]}" || die "helios-mcu's release builds are over a budget of devices/products/helios-mcu/product.toml, or did not build (Gaia's words are above)"
  # Each image boots (scripts/check-boot-qemu.sh): dev.1158 passed this lane and panicked at every boot on the boards.
  # A run up to one board's manifest holds no image output; the whole product's run boots all five.
  if [[ -n $only && $only != helios-mcu ]]; then
    echo "check: helios-$only's image is booted by the whole lane (scripts/check.sh boards), not by a one-board run"
    return 0
  fi
  rec=$(gaia_run_record "$product" "$(dirname "$GAIA_STORE")/runs" "$t0_ns") || die "helios-mcu's run record was not found (above)"
  # Each image's room before its code moves a whole 64 KiB flash page, and under its budget (the script says why).
  run python3 -I "$repo/scripts/check-mcu-headroom.py" "$rec" "$GAIA_STORE" "$product" "${MCU_PAGE_FLOOR:-4096}" \
    || die "a helios-mcu image is within ${MCU_PAGE_FLOOR:-4096} bytes of a flash page step (above)"
  run "$repo/scripts/check-boot-qemu.sh" "$rec" "$GAIA_STORE" || die "a helios-mcu image does not boot in QEMU (above)"
}

# One add-on's lane: its own check, with this script's environment (its target under $CARGO_TARGET_DIR, the job
# count, the lowest priority), then its Gaia product's lock, as the devices lane checks a product's: gaia lock on a
# copy of the committed lock with git and curl set to /bin/false must leave it byte for byte the same.
lane_addon() {  # <name>
  local name=$1 dir product lock tmp offline
  [[ $name =~ ^[a-z][a-z0-9-]*$ ]] || die "addon: '$name' is not an add-on name"
  dir=$repo/addons/$name
  [[ -x $dir/check.sh ]] || die "addon: $dir/check.sh is missing or not executable"
  ( cd "$dir" && CARGO_TARGET_DIR=$CARGO_TARGET_DIR/addon-$name run ./check.sh ) || die "addon: $name's own check failed (above)"
  product=$repo/devices/addons/$name/product.toml
  if [[ ! -f $product ]]; then
    echo "check: devices/addons/$name has no product.toml yet: only $name's own check ran" >&2
    return 0
  fi
  gaia_pinned "$repo" || die "addon: the product check needs Gaia at the pin: run the devices lane first (above)"
  lock=$(dirname "$product")/gaia.lock
  [[ -f $lock ]] || die "addon: $lock is missing: write it with $GAIA lock $product --lock $lock"
  tmp=$(mktemp -d)
  offline=$(command -v false)
  cp "$lock" "$tmp/gaia.lock"
  if ! run "$GAIA" lock "$product" --lock "$tmp/gaia.lock" --tool "git=$offline" --tool "curl=$offline"; then
    rm -rf "$tmp"
    die "addon: gaia lock needs the network for $name's product (a source not locked for its description); regenerate with: $GAIA lock $product --lock $lock"
  fi
  if ! cmp -s "$lock" "$tmp/gaia.lock"; then
    diff -u "$lock" "$tmp/gaia.lock" >&2 || true
    rm -rf "$tmp"
    die "addon: $lock differs from what gaia lock writes; regenerate with: $GAIA lock $product --lock $lock"
  fi
  rm -rf "$tmp"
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
      if [[ -n $next && $next != api && $next != devices && $next != boards && $next != addon ]]; then
        lane_boards "$next"; i=$((i + 1))
      else
        lane_boards
      fi ;;
    addon)
      [[ -n ${lanes[$((i + 1))]:-} ]] || die "addon needs the add-on's name (scripts/check.sh addon NAME)"
      lane_addon "${lanes[$((i + 1))]}"; i=$((i + 1)) ;;
    *) die "unknown lane '${lanes[$i]}' (api, devices, boards, addon NAME)" ;;
  esac
  i=$((i + 1))
done
if [[ ${#skipped[@]} -gt 0 ]]; then
  echo "check: ok (${lanes[*]}; SKIPPED: ${skipped[*]})" >&2
else
  echo "check: ok (${lanes[*]})" >&2
fi
