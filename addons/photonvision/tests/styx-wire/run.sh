#!/usr/bin/env bash
# The adapter's Styx against the image's Styx, on the wire: the frame socket and the control socket.
#
# The adapter reads Styx's camera service through Styx's own crates at the rev Eidos pins (the one
# Styx rev in adapter/Cargo.lock); the image runs the service at its own pin
# (devices/products/helios-raze/components/styx-service/component.toml). This holds the two revs
# together where they meet, both ways round:
#   - styx-service is built at each rev (with PNG replay) and serves the truth frames as camera
#     `replay0`, and a V4L2 camera of this machine for real control and mode answers;
#   - a probe (probe/, the adapter's calls: control list, controls, modes; frames from a camera
#     socket) is built at each rev and reads each service;
#   - each probe must parse every control, device and mode line, and read the replayed frames
#     byte for byte as the truth frames; and on each service the adapter rev's reading must be the
#     service rev's own reading, line for line.
# Any difference fails the lane with "move Eidos's Styx pin": the adapter follows Eidos's pin, so
# the image's Styx moving on the wire is met by moving that pin.
#
# Usage: run.sh <out dir>. Needs PV_TRUTH_DIR and run.sh's CARGO_TARGET_DIR. A machine with no real
# (non-loopback) readable /dev/video* fails unless STYX_WIRE_NO_DEVICE=1 says to check without a
# device camera's answers; the replay camera's control and mode answers are still read.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
addon="$(cd "$here/../.." && pwd)"
repo="$(cd "$addon/../.." && pwd)"
out="${1:?usage: run.sh <out dir>}"
truth="${PV_TRUTH_DIR:?}"
target="${CARGO_TARGET_DIR:?run through run.sh}/styx-wire"
url=https://github.com/Prometheus-Dynamics/Styx.git

fail() {
    echo "styx-wire: $* — move Eidos's Styx pin" >&2
    exit 1
}

component="$repo/devices/products/helios-raze/components/styx-service/component.toml"
image=$(python3 -I -c 'import sys, tomllib
s = tomllib.load(open(sys.argv[1], "rb"))["sources"]["src"]
assert s["git"].rstrip("/").removesuffix(".git").endswith("Prometheus-Dynamics/Styx"), s["git"]
print(s["ref"])' "$component")
mapfile -t revs < <(sed -n 's|.*Styx\.git?rev=\([0-9a-f]*\)#.*|\1|p' "$addon/adapter/Cargo.lock" | sort -u)
[ "${#revs[@]}" = 1 ] || fail "adapter/Cargo.lock holds ${#revs[@]} Styx revs (${revs[*]:-none}), not one"
adapter="${revs[0]}"
echo "styx-wire: adapter (Eidos's pin) $adapter, image $image"

rm -rf "$out"
mkdir -p "$out/png"
python3 -I - "$truth" "$out/png" <<'EOF'
import os, struct, sys, zlib
src, dst = sys.argv[1], sys.argv[2]
def chunk(t, d):
    return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xFFFFFFFF)
for i, name in enumerate(sorted(f for f in os.listdir(src) if f.endswith(".pgm"))):
    b = open(os.path.join(src, name), "rb").read()
    fields, pos = [], 0
    while len(fields) < 4:
        while b[pos:pos + 1].isspace():
            pos += 1
        start = pos
        while not b[pos:pos + 1].isspace():
            pos += 1
        fields.append(b[start:pos])
    w, h = int(fields[1]), int(fields[2])
    pix = b[pos + 1:pos + 1 + w * h]
    raw = b"".join(b"\0" + pix[y * w:(y + 1) * w] for y in range(h))
    png = b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 0, 0, 0, 0)) \
        + chunk(b"IDAT", zlib.compress(raw, 6)) + chunk(b"IEND", b"")
    open(os.path.join(dst, "%02d-%s.png" % (i, name[:-4])), "wb").write(png)
EOF

# A real capture node (not a virtual one: v4l2loopback, OBS), readable and writable.
device=""
for d in /dev/video*; do
    [ -r "$d" ] && [ -w "$d" ] || continue
    case "$(readlink -f "/sys/class/video4linux/$(basename "$d")")" in */virtual/*) continue ;; esac
    device="$d"
    # Styx's scan names a V4L2 camera by its sysfs device (naming the node itself does not open it).
    device_id="sysfs:$(readlink -f "/sys/class/video4linux/$(basename "$d")/device")"
    break
done
if [ -z "$device" ]; then
    [ "${STYX_WIRE_NO_DEVICE:-}" = 1 ] || { echo "styx-wire: no real /dev/video* for device answers (STYX_WIRE_NO_DEVICE=1 checks without)" >&2; exit 1; }
    echo "styx-wire: NOT CHECKED: a device camera's control ranges, device controls and modes (no real V4L2 node; STYX_WIRE_NO_DEVICE=1)"
fi

# Builds: the service at each rev (once per rev: its sources are the rev's), and the probe at
# each rev (every run: its source is here; Cargo rebuilds only what changed).
# When both roles pin one commit they share a build, but each still needs its own
# service run and probe output. A table keyed by commit would lose the adapter role.
declare -A revision=([adapter]="$adapter" [image]="$image")
revs=("$adapter")
if [ "$image" != "$adapter" ]; then
    revs+=("$image")
fi
for rev in "${revs[@]}"; do
    if [ ! -x "$target/$rev/bin/styx-service" ]; then
        CARGO_TARGET_DIR="$target/$rev/service-build" cargo install --offline --locked --quiet \
            --features replay-png --git "$url" --rev "$rev" styx-service --root "$target/$rev" --force
    fi
    mkdir -p "$target/$rev/probe-src/src"
    sed "s/@REV@/$rev/" "$here/probe/Cargo.toml.in" > "$target/$rev/probe-src/Cargo.toml"
    cp "$here/probe/src/main.rs" "$target/$rev/probe-src/src/main.rs"
    CARGO_TARGET_DIR="$target/$rev/probe" cargo build --offline --quiet --release \
        --manifest-path "$target/$rev/probe-src/Cargo.toml"
done

# The services' sockets in a short directory: a camera socket's path (<dir>/cameras/<id>-<hash>.sock)
# must fit a Unix socket address (108 bytes), which a deep out dir does not.
# Whether a probe's reading has the device camera's ranged controls, device controls and modes.
device_answered() {
    local section
    section=$(sed -n "\|^camera $device_id |,/^camera /p" "$1")
    grep -q '^  control .* range=Some' <<<"$section" && grep -q '^  device ' <<<"$section" && grep -q '^  mode ' <<<"$section"
}

sockets=$(mktemp -d "${TMPDIR:-/tmp}/styx-wire.XXXXXX")
[ $((${#sockets} + 60)) -le 107 ] || fail "socket directory $sockets is too long for a camera socket's path"
pid=""
trap '[ -n "$pid" ] && kill "$pid" 2>/dev/null; rm -rf "$sockets"' EXIT
if [ -n "$device" ]; then
    # One streamer at a time: the lock Styx's own V4L2 tests take. Not handed to the service, so a
    # stray one could not keep it.
    exec 9>> "${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/styx-v4l2-devices.lock"
    flock 9
fi
for service_role in adapter image; do
    svc=${revision[$service_role]}
    run="$out/$service_role-service"
    mkdir -p "$run" "$sockets/$service_role"
    ln -sfn "$sockets/$service_role" "$run/sockets"
    {
        echo "socket_dir = \"$sockets/$service_role\""
        if [ -n "$device" ]; then
            # The scan finds the device; replay0 comes from its own section.
            echo 'backends = ["v4l2"]'
        else
            echo 'backends = ["libcamera"]'
            echo 'cameras = ["replay0"]'
        fi
        echo '[camera.replay0]'
        echo "replay = \"$out/png\""
        echo 'replay_repeat = true'
        echo 'fps_milli = 10000'
    } > "$run/service.toml"
    "$target/$svc/bin/styx-service" "$run/service.toml" > "$run/service.log" 2>&1 9>&- &
    pid=$!
    for _ in $(seq 50); do
        [ -S "$run/sockets/control.sock" ] && break
        sleep 0.1
    done
    [ -S "$run/sockets/control.sock" ] || { tail -5 "$run/service.log" >&2; fail "styx-service $service_role ($svc) made no control socket"; }
    # A V4L2 camera answers its ranges, device controls and modes once it has opened.
    for _ in $(seq 20); do
        [ -z "$device" ] && break
        "$target/$adapter/probe/release/styx-wire-probe" "$run/sockets/control.sock" "$truth" > "$run/wait.txt" 2>&1 || true
        device_answered "$run/wait.txt" && break
        sleep 1
    done
    for probe_role in adapter image; do
        probe=${revision[$probe_role]}
        if ! "$target/$probe/probe/release/styx-wire-probe" "$run/sockets/control.sock" "$truth" > "$run/$probe_role-probe.txt"; then
            grep '^FAIL' "$run/$probe_role-probe.txt" >&2 || true
            fail "the $probe_role rev ($probe) misreads the $service_role rev's service ($svc)"
        fi
    done
    kill "$pid"
    wait "$pid" 2>/dev/null || true
    pid=""
    grep -q '^camera replay0 ' "$run/adapter-probe.txt" || fail "no replay0 in the $service_role service's list"
    if [ -n "$device" ] && ! device_answered "$run/adapter-probe.txt"; then
        fail "the $service_role service's device camera $device ($device_id) did not answer ranged controls, device controls and modes"
    fi
    if ! diff -u "$run/adapter-probe.txt" "$run/image-probe.txt" > "$run/diff.txt"; then
        head -20 "$run/diff.txt" >&2
        fail "the adapter and image revs read the $service_role service differently"
    fi
    echo "styx-wire: $service_role service ($svc): both revs read it alike ($(grep -c '^  control ' "$run/adapter-probe.txt") controls, $(grep -c '^  mode ' "$run/adapter-probe.txt") modes, $(grep -o 'matched=[0-9/]*' "$run/adapter-probe.txt"))"
done
echo "styx-wire: PASS"
