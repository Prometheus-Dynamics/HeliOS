#!/usr/bin/env bash
# Each MCU firmware image a build made, booted in Espressif's QEMU from the merged image (bootloader, partition
# table, app at its slot). dev.1158 passed every lane and panicked at every boot on the board (the slot's trial step
# allocated before the heap was set up): no lane had booted an image.
#
#   scripts/check-boot-qemu.sh <run record> <store>   every `<name>.image` output of a Gaia run record, with the ELF its
#                                                    `<name>.size_report` measured (the run's Rust build trees)
#
# Green: the firmware's slot trial step runs (`EspSlots::layout`, the step's first call), and the chip then runs the
# whole window (BOOT_SECONDS, default 30) without a panic and booted once; or it reaches the link's loop
# (`helios_mcu::orion::OrionLink::service`) on the way, with neither. Where QEMU has no model of a board's peripheral
# (I2C, RMT), the firmware waits on it there for good: the window passes, and the line says the function the chip sat
# in at the end. The images boot side by side.
#
# What a boot is read by: the firmware logs over USB-Serial-JTAG, which this QEMU does not give out, so the code run is
# watched instead (`-d exec -dfilter`) at three addresses from the image's ELF: the trial step, the link's loop and the
# panic handler (`rust_begin_unwind`); the bootloader's `Loaded app` lines on UART0 count the boots. The chip and the
# flash size come from the image itself (the app's header, the bootloader's header); an ESP32-S3 is given 8 MiB of
# PSRAM, as the boards that use it have.
#
# QEMU is Espressif's release, pinned by tag and SHA-256 below, fetched once into the cache
# ($(helios_cache_root)/esp-qemu/<tag>). Needs llvm-nm, llvm-addr2line, curl and python3.
set -uo pipefail

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
# shellcheck source=version-rule.sh
. "$repo/scripts/version-rule.sh"

QEMU_TAG=esp-develop-9.2.2-20261109
QEMU_URL=https://github.com/espressif/qemu/releases/download/$QEMU_TAG
QEMU_FILE_VERSION=9.2.2_20261109
declare -A QEMU_SHA256=(
  [riscv32]=afa59465495295b8aa4f804768983fa30b0bbf33d0f68a047f9caa436b9164c0
  [xtensa]=fbc3bffa9fa71192847969a627a584aabe2e86d85bed4902a096ff06c2b8a815
)
BOOT_SECONDS=${BOOT_SECONDS:-30}

die() { echo "check-boot-qemu: $*" >&2; exit 1; }

# The pinned QEMU for an architecture (riscv32 or xtensa), fetched and checked once; its qemu-system binary on stdout.
qemu_for() {  # <arch>
  local arch=$1 dir file bin
  dir=$(helios_cache_root)/esp-qemu/$QEMU_TAG
  bin=$dir/$arch/qemu/bin/qemu-system-$arch
  if [[ ! -x $bin ]]; then
    file=qemu-$arch-softmmu-esp_develop_$QEMU_FILE_VERSION-x86_64-linux-gnu.tar.xz
    mkdir -p "$dir" || return 1
    curl -sSfL -o "$dir/$file.part" "$QEMU_URL/$file" || { echo "check-boot-qemu: could not fetch $QEMU_URL/$file" >&2; return 1; }
    echo "${QEMU_SHA256[$arch]}  $dir/$file.part" | sha256sum -c --quiet - \
      || { rm -f "$dir/$file.part"; echo "check-boot-qemu: $file is not the pinned one (SHA-256)" >&2; return 1; }
    rm -rf "${dir:?}/$arch" && mkdir -p "$dir/$arch" && tar -xJf "$dir/$file.part" -C "$dir/$arch" && rm -f "$dir/$file.part" \
      || { echo "check-boot-qemu: could not unpack $file" >&2; return 1; }
    echo "check-boot-qemu: QEMU $QEMU_TAG ($arch) from $QEMU_URL/$file, SHA-256 ${QEMU_SHA256[$arch]}" >&2
  fi
  echo "$bin"
}

# One line per image: <name> <image> <elf> <arch> <machine> <flash MiB>.
images() {  # <run record> <store>
  python3 -I - "$1" "$2" <<'PY'
import hashlib, json, os, sys
rec, store = sys.argv[1:]
run = json.load(open(rec))
def path(ref):
    kind, _, digest = ref.partition(":sha256:")
    return os.path.join(store, "objects", kind, digest[:2], digest)
trees = [path(ref) for s in run["steps"] if s["step"] == "gaia.build.rust" for ref in s.get("outputs", {}).values()]
# The app header's chip id (esp-idf's esp_chip_id_t): the QEMU that runs it.
chips = {5: ("riscv32", "esp32c3"), 9: ("xtensa", "esp32s3"), 23: ("riscv32", "esp32c5"), 18: ("riscv32", "esp32p4")}
bad = []
for name, out in sorted(run.get("outputs", {}).items()):
    if not name.endswith(".image"):
        continue
    base = name[: -len(".image")]
    image = path(out["object"])
    report = run["outputs"].get(base + ".size_report")
    if report is None:
        bad.append(f"{name}: no {base}.size_report in the run: no ELF to watch the boot by"); continue
    r = json.load(open(path(report["object"])))
    rel, want = r.get("elf", ""), r.get("elf_sha256", "")
    elf = next((os.path.join(t, rel) for t in trees if os.path.isfile(os.path.join(t, rel))
                and hashlib.sha256(open(os.path.join(t, rel), "rb").read()).hexdigest() == want), None)
    if elf is None:
        bad.append(f"{name}: no Rust build tree of the run holds {rel} with SHA-256 {want}"); continue
    data = open(image, "rb").read()
    boot = next((o for o in (0x0, 0x1000, 0x2000) if len(data) > o + 4 and data[o] == 0xE9), None)
    if boot is None:
        bad.append(f"{name}: no bootloader header at 0x0, 0x1000 or 0x2000: not a merged image"); continue
    mib = 1 << (data[boot + 3] >> 4)
    app = None
    for at in range(0x8000, 0x8000 + 0xC00, 32):
        entry = data[at : at + 32]
        if entry[:2] != b"\xaa\x50":
            break
        if entry[2] == 0x00:  # an app partition
            app = int.from_bytes(entry[4:8], "little"); break
    if app is None or len(data) < app + 14 or data[app] != 0xE9:
        bad.append(f"{name}: no app image in the partition table at 0x8000"); continue
    chip = int.from_bytes(data[app + 12 : app + 14], "little")
    if chip not in chips:
        bad.append(f"{name}: chip id {chip} has no QEMU machine here"); continue
    # This QEMU's flash is at most 16 MiB; an image that fits in it boots the same.
    if mib > 16 and len(data) <= 16 << 20:
        mib = 16
    print(base, image, elf, *chips[chip], mib)
for b in bad:
    print(f"FAIL: {b}", file=sys.stderr)
sys.exit(1 if bad else 0)
PY
}

# The addresses a boot is watched by, from the ELF, one line each: `trial <hex>...`, `link <hex>...`, `panic <hex>...`.
markers() {  # <elf>
  local nm
  nm=$(llvm-nm -C --defined-only "$1") || return 1
  echo "trial $(awk '/ <helios_mcu::esp::flash_impl::EspSlots as helios_mcu::slots::SlotStore>::layout$/ {print $1}' <<<"$nm" | tr '\n' ' ')"
  echo "link $(awk '/ <helios_mcu::orion::OrionLink>::service::</ {print $1}' <<<"$nm" | tr '\n' ' ')"
  echo "panic $(awk '/ (__rustc::)?rust_begin_unwind$/ {print $1}' <<<"$nm" | tr '\n' ' ')"
}

hit() {  # <exec log> <hex>...: whether a block at any of the addresses ran
  local log=$1 a
  shift
  for a in "$@"; do grep -qi "/0*$a/" "$log" 2>/dev/null && return 0; done
  return 1
}

# The function the chip runs now, through QEMU's monitor (its PC, through the ELF's lines).
where() {  # <monitor socket> <elf>
  local pc
  pc=$(python3 -I - "$1" <<'PY'
import re, socket, sys, time
s = socket.socket(socket.AF_UNIX)
s.settimeout(2)
try:
    s.connect(sys.argv[1]); s.sendall(b"info registers\n"); time.sleep(0.5)
    out = b""
    while True:
        try:
            chunk = s.recv(65536)
        except socket.timeout:
            break
        if not chunk: break
        out += chunk
except OSError:
    sys.exit(0)
m = re.search(rb"\b(?:pc|PC)[ =]+([0-9a-fA-F]{8})", out)
print(m.group(1).decode() if m else "")
PY
  )
  [[ -n $pc ]] || { echo "?"; return; }
  echo "$(llvm-addr2line -f -C -e "$2" "0x$pc" | head -n 1 | cut -c1-120) (pc 0x$pc)"
}

boot_one() {  # <name> <image> <elf> <arch> <machine> <flash MiB>
  local name=$1 image=$2 elf=$3 arch=$4 machine=$5 mib=$6 qemu tmp trial link panic filter a pid t mem=()
  local at_trial="" at_link="" at_panic="" boots end=""
  qemu=$(qemu_for "$arch") || return 1
  { read -r _ trial; read -r _ link; read -r _ panic; } < <(markers "$elf")
  [[ -n ${trial// } ]] || { echo "check-boot-qemu: $name: the ELF has no EspSlots::layout (the slot trial step)" >&2; return 1; }
  [[ -n ${link// } ]] || { echo "check-boot-qemu: $name: the ELF has no helios_mcu::orion::OrionLink::service" >&2; return 1; }
  [[ -n ${panic// } ]] || { echo "check-boot-qemu: $name: the ELF has no panic handler (rust_begin_unwind)" >&2; return 1; }
  filter=""
  for a in $trial $link $panic; do filter+="${filter:+,}0x$a+2"; done
  [[ $machine == esp32s3 ]] && mem=(-m 8M)
  tmp=$(mktemp -d)
  cp -- "$image" "$tmp/flash.bin" && truncate -s "${mib}M" "$tmp/flash.bin" || { rm -rf "${tmp:?}"; return 1; }
  "$qemu" -nographic -machine "$machine" "${mem[@]}" -drive "file=$tmp/flash.bin,if=mtd,format=raw" \
    -monitor "unix:$tmp/monitor,server,nowait" -serial "file:$tmp/uart0" -d exec,nochain -dfilter "$filter" \
    -D "$tmp/exec" >"$tmp/qemu.out" 2>&1 &
  pid=$!
  for ((t = 0; t < BOOT_SECONDS * 4; t++)); do
    sleep 0.25
    kill -0 "$pid" 2>/dev/null || break
    if hit "$tmp/exec" $panic; then at_panic=1; break; fi
    [[ -z $at_trial ]] && hit "$tmp/exec" $trial && at_trial=$t
    [[ -z $at_link ]] && hit "$tmp/exec" $link && at_link=$t
    # Two seconds past the link loop's first run, for a panic right after it.
    [[ -n $at_link ]] && ((t >= at_link + 8)) && break
  done
  kill -0 "$pid" 2>/dev/null && [[ -z $at_link && -z $at_panic ]] && end=$(where "$tmp/monitor" "$elf")
  kill "$pid" 2>/dev/null
  wait "$pid" 2>/dev/null
  boots=$(grep -ac 'Loaded app' "$tmp/uart0" 2>/dev/null)
  local rc=0
  if [[ -n $at_panic ]]; then
    echo "check-boot-qemu: $name ($machine): panicked at boot (the panic handler ran); UART0's last lines:" >&2; rc=1
  elif [[ -z $at_trial ]]; then
    echo "check-boot-qemu: $name ($machine): never ran the slot trial step in ${BOOT_SECONDS} s; UART0's last lines:" >&2; rc=1
  elif [[ ${boots:-0} -ne 1 ]]; then
    echo "check-boot-qemu: $name ($machine): booted ${boots:-0} times, not once; UART0's last lines:" >&2; rc=1
  fi
  if [[ $rc -ne 0 ]]; then
    tail -n 12 "$tmp/uart0" 2>/dev/null | tr -cd '\11\12\15\40-\176' | sed 's/^/  /' >&2
    grep -v 'Adding SPI flash device\|terminating on signal' "$tmp/qemu.out" | head -5 | sed 's/^/  qemu: /' >&2
  elif [[ -n $at_link ]]; then
    echo "check-boot-qemu: $name ($machine): booted once to the link's loop, no panic"
  else
    echo "check-boot-qemu: $name ($machine): booted once, ran the slot trial step and ${BOOT_SECONDS} s with no panic; at the end in ${end:-?}"
  fi
  rm -rf "${tmp:?}"
  return $rc
}

[[ $# -eq 2 ]] || { sed -n '2,23p' "$0" | sed 's/^# \{0,1\}//'; exit 2; }
for tool in llvm-nm llvm-addr2line curl python3; do
  command -v "$tool" >/dev/null || die "$tool is needed (see the head of this script)"
done
list=$(images "$1" "$2") || die "the run's images could not all be read (above)"
[[ -n $list ]] || die "$1 holds no firmware image (.image) to boot"
# Each architecture's QEMU fetched once, before the boots start side by side.
for arch in $(awk '{print $4}' <<<"$list" | sort -u); do qemu_for "$arch" >/dev/null || die "no QEMU for $arch (above)"; done
pids=()
while read -r line; do
  # shellcheck disable=SC2086
  boot_one $line &
  pids+=($!)
done <<<"$list"
rc=0
for pid in "${pids[@]}"; do wait "$pid" || rc=1; done
exit $rc
