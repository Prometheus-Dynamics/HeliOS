#!/usr/bin/env python3
"""Captures live OV5647 high-res probe logs and CRC-32C-verified real wall-tag BTC4 clips
from the ESP32-P4 UART0 stream (/dev/ttyACM6) into `fixtures/clips/<clip_name>/frames.bin`.
"""

import base64
import json
import os
import re
import sys
import time
import serial


def crc32c(data: bytes) -> int:
    crc = 0xFFFFFFFF
    for b in data:
        crc ^= b
        for _ in range(8):
            if crc & 1:
                crc = (crc >> 1) ^ 0x82F63B78
            else:
                crc >>= 1
    return crc ^ 0xFFFFFFFF


def main() -> int:
    port = sys.argv[1] if len(sys.argv) > 1 else "/dev/ttyACM6"
    out_root = sys.argv[2] if len(sys.argv) > 2 else "fixtures/clips"
    timeout_s = float(sys.argv[3]) if len(sys.argv) > 3 else 120.0

    os.makedirs(out_root, exist_ok=True)
    ser = serial.Serial(port, 115200, timeout=0.5)
    ser.dtr = False
    ser.rts = True
    time.sleep(0.08)
    ser.rts = False

    t0 = time.monotonic()
    buf = b""
    cur_set = None
    cur_frames = []
    cur_frame_meta = None
    cur_b64 = []
    completed_sets = []

    while time.monotonic() - t0 < timeout_s:
        chunk = ser.read(8192)
        if not chunk:
            continue
        buf += chunk
        while b"\n" in buf:
            line, buf = buf.split(b"\n", 1)
            s = line.decode("utf-8", errors="replace").rstrip("\r")
            if s.startswith("D:"):
                if cur_frame_meta is not None:
                    cur_b64.append(s[2:])
                continue

            if s.startswith("CLIP_SET_BEGIN "):
                kv = dict(re.findall(r"(\w+)=([^\s]+)", s))
                cur_set = {
                    "name": kv["name"],
                    "width": int(kv["width"]),
                    "height": int(kv["height"]),
                    "fourcc": kv["fourcc"],
                    "frames": int(kv["frames"]),
                    "fps_x10": int(kv["fps_x10"]),
                    "frame_bytes": int(kv["frame_bytes"]),
                }
                cur_frames = []
                print(f"[{time.monotonic()-t0:5.1f}s] {s}", flush=True)
                continue

            if s.startswith("CLIP_FRAME_BEGIN "):
                kv = dict(re.findall(r"(\w+)=([^\s]+)", s))
                cur_frame_meta = {
                    "tag": kv["tag"],
                    "idx": int(kv["idx"]),
                    "bytes": int(kv["bytes"]),
                    "crc32c": kv["crc32c"],
                    "line": s,
                }
                cur_b64 = []
                continue

            if s.startswith("CLIP_FRAME_END "):
                if cur_frame_meta is None:
                    continue
                raw = base64.b64decode("".join(cur_b64))
                got_crc = f"{crc32c(raw):08x}"
                exp_crc = cur_frame_meta["crc32c"]
                exp_len = cur_frame_meta["bytes"]
                if len(raw) != exp_len or got_crc != exp_crc:
                    print(
                        f"ERROR frame {cur_frame_meta['idx']}: len={len(raw)}/{exp_len} crc={got_crc}/{exp_crc}",
                        flush=True,
                    )
                    ser.close()
                    return 1
                cur_frames.append(raw)
                print(
                    f"[{time.monotonic()-t0:5.1f}s] OK {cur_frame_meta['line']} (verified {len(raw)} B, crc32c={got_crc})",
                    flush=True,
                )
                cur_frame_meta = None
                cur_b64 = []
                continue

            if s.startswith("CLIP_SET_END "):
                if cur_set is not None:
                    assert len(cur_frames) == cur_set["frames"], (
                        f"expected {cur_set['frames']} frames, got {len(cur_frames)}"
                    )
                    clip_dir = os.path.join(out_root, cur_set["name"])
                    os.makedirs(clip_dir, exist_ok=True)
                    data = b"".join(cur_frames)
                    out_bin = os.path.join(clip_dir, "frames.bin")
                    with open(out_bin, "wb") as f:
                        f.write(data)
                    meta_path = os.path.join(clip_dir, "capture-meta.json")
                    with open(meta_path, "w") as f:
                        json.dump(
                            {**cur_set, "total_bytes": len(data), "crc32c": f"{crc32c(data):08x}"},
                            f,
                            indent=2,
                        )
                    completed_sets.append(cur_set["name"])
                    print(
                        f"[{time.monotonic()-t0:5.1f}s] SAVED {out_bin} ({len(data)} B, {len(cur_frames)} frames, crc32c={crc32c(data):08x})",
                        flush=True,
                    )
                    cur_set = None
                continue

            print(f"[{time.monotonic()-t0:5.1f}s] {s}", flush=True)
            if "=== OV5647 CLIP CAPTURE COMPLETE ===" in s:
                ser.close()
                print(f"CAPTURE DONE: {completed_sets}", flush=True)
                return 0

    ser.close()
    print(f"TIMEOUT after {timeout_s}s; completed_sets={completed_sets}", flush=True)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
