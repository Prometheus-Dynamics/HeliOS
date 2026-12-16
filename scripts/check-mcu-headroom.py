#!/usr/bin/env python3
"""Each MCU firmware image's headroom: to the next flash page step and to its budget.

    scripts/check-mcu-headroom.py <run record> <store> <product.toml> [floor bytes]

An ESP app image maps its code into flash in 64 KiB pages, so a code segment's place in the file is fixed modulo
64 KiB. Where the data and RAM-loaded segments before it leave a gap, the packer fills it with a padding segment
(load address 0). That padding is the room left: a build that grows past it moves the code a whole page, 65,536 bytes
at once (dev, 2026-12-10: the C3's 368 bytes of padding, then 368 bytes more rodata, and the image went over its
budget by 41,872). Where the linker places the code right after the data (no padding segment), there is no such step.

For each `<name>.image` of the run this prints the padding before each code segment and the bytes under the image's
`max_bytes` (the product's). It fails, with a plain message, when the page headroom is under the floor (default
4096): the build before the one that would step says so.
"""

import json
import os
import sys
import tomllib


def path(store, ref):
    kind, _, digest = ref.partition(":sha256:")
    return os.path.join(store, "objects", kind, digest[:2], digest)


def app_offset(data):
    for at in range(0x8000, 0x8000 + 0xC00, 32):
        entry = data[at : at + 32]
        if entry[:2] != b"\xaa\x50":
            break
        if entry[2] == 0x00:  # an app partition
            return int.from_bytes(entry[4:8], "little")
    return None


def segments(data, app):
    """(file offset from the app's start, load address, length) for each segment of the app image."""
    n, at, out = data[app + 1], app + 24, []
    for _ in range(n):
        addr = int.from_bytes(data[at : at + 4], "little")
        size = int.from_bytes(data[at + 4 : at + 8], "little")
        out.append((at - app, addr, size))
        at += 8 + size
    return out


def main():
    rec, store, product = sys.argv[1:4]
    floor = int(sys.argv[4]) if len(sys.argv) > 4 else 4096
    run = json.load(open(rec))
    budgets = {}
    for image in tomllib.load(open(product, "rb")).get("images", []):
        if "max_bytes" in image.get("settings", {}):
            budgets[image.get("name", "")] = image["settings"]["max_bytes"]
    bad = []
    for name, out in sorted(run.get("outputs", {}).items()):
        if not name.endswith(".image"):
            continue
        base = name[: -len(".image")]
        data = open(path(store, out["object"]), "rb").read()
        app = app_offset(data)
        if app is None or data[app] != 0xE9:
            bad.append(f"{base}: no app image in the partition table at 0x8000")
            continue
        segs = segments(data, app)
        pads = [segs[i][2] for i in range(len(segs) - 1) if segs[i][1] == 0]
        budget = budgets.get(base)
        under = f"{budget - len(data):,} bytes under its budget ({len(data):,} of {budget:,})" if budget else "no budget"
        if pads:
            room = min(pads)
            print(f"check: {base}: {room:,} bytes before the next 64 KiB page step; {under}")
            if room < floor:
                bad.append(
                    f"{base}: only {room:,} bytes before the next 64 KiB page step (the floor is {floor:,}): "
                    f"{room + 1:,} more bytes of data or RAM-loaded code move the firmware's code a whole page, "
                    "+65,536 bytes; make room first (drop what the firmware does not use)"
                )
        else:
            print(f"check: {base}: no page step (the code follows its data); {under}")
    for b in bad:
        print(f"check: FAIL {b}", file=sys.stderr)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
