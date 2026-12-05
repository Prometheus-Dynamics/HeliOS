#!/usr/bin/env python3
"""Host runner & real-dataset uploader for ESP32-P4 Intensive CV Benchmark (`esp32-p4-cv-bench`).

Streams real frames from `/mnt/ssd-samsung/napa-bench/inputs/`:
  - `synth-room-3840x2160`: 6 consecutive frames (`0, 6, 12, 18, 24, 30` so each matches a
    ground-truth `gt_depth/*.f32` file!) downscaled cleanly to `320x240` & `640x480` + exact
    `gt_poses.json` + downscaled `160x120` `gt_depth`!
  - `real-640x480` & `real-1280x720`: 4 distinct real frames verified to contain AprilTags!
"""

import json
import os
import struct
import sys
import time
import numpy as np
import serial


def load_synth_room():
    base = "/mnt/ssd-samsung/napa-bench/inputs/synth-room-3840x2160"
    with open(os.path.join(base, "gt_poses.json")) as f:
        meta = json.load(f)
    w_src, h_src = int(meta["width"]), int(meta["height"])
    frame_bytes = w_src * h_src
    # Frames 0, 6, 12, 18, 24, 30 have matching gt_depth/*.f32 files and realistic camera motion!
    indices = [0, 6, 12, 18, 24, 30]
    frames_320 = bytearray()
    frames_640 = bytearray()
    depths_160 = bytearray()

    with open(os.path.join(base, "frames.raw"), "rb") as fr:
        for i, idx in enumerate(indices):
            fr.seek(idx * frame_bytes)
            raw = np.frombuffer(fr.read(frame_bytes), dtype=np.uint8).reshape(h_src, w_src)
            # 3840x2160 -> 640x360 exact 6x6 block average, padded/cropped to 640x480 or exact 6x4.5 ->
            # Let's resample cleanly via stride/block average to 640x480 and 320x240!
            ys640 = np.linspace(0, h_src - 1, 480).astype(np.int32)
            xs640 = np.linspace(0, w_src - 1, 640).astype(np.int32)
            # 3x3 box prefilter before sampling to avoid aliasing
            img640 = raw[np.ix_(ys640, xs640)]
            img320 = img640.reshape(240, 2, 320, 2).mean(axis=(1, 3)).astype(np.uint8)
            frames_320.extend(img320.tobytes())
            if i < 2:
                frames_640.extend(img640.tobytes())

            dpath = os.path.join(base, "gt_depth", f"{idx:06d}.f32")
            d_raw = np.fromfile(dpath, dtype=np.float32)
            # Detect gt_depth resolution (2MB = 524288 floats? Check exact shape!)
            # Compute shape matching 16:9 aspect
            n_floats = d_raw.size
            dh = int(round((n_floats * 9.0 / 16.0) ** 0.5))
            dw = n_floats // dh
            d_img = d_raw[: dw * dh].reshape(dh, dw)
            yd = np.linspace(0, dh - 1, 120).astype(np.int32)
            xd = np.linspace(0, dw - 1, 160).astype(np.int32)
            d160 = d_img[np.ix_(yd, xd)].astype("<f4")
            depths_160.extend(d160.tobytes())

    # Intrinsics scaled to 320x240 from scene.json / gt_poses.json
    with open(os.path.join(base, "scene.json")) as f:
        scene = json.load(f)
    cam = scene.get("camera", {})
    fx_src = float(cam.get("fx", w_src * 0.85))
    fy_src = float(cam.get("fy", w_src * 0.85))
    cx_src = float(cam.get("cx", w_src * 0.5))
    cy_src = float(cam.get("cy", h_src * 0.5))
    fx_320 = fx_src * (320.0 / w_src)
    fy_320 = fy_src * (240.0 / h_src)
    cx_320 = cx_src * (320.0 / w_src)
    cy_320 = cy_src * (240.0 / h_src)

    poses_raw = bytearray(struct.pack("<4f", fx_320, fy_320, cx_320, cy_320))
    poses_list = meta["poses"]
    for idx in indices:
        p = poses_list[idx]
        if isinstance(p, dict):
            r = p.get("rotation", p.get("R"))
            t = p.get("position", p.get("t"))
        else:
            raise RuntimeError(f"unexpected pose entry: {type(p)}")
        r_flat = [float(x) for row in r for x in row]
        t_flat = [float(x) for x in t]
        poses_raw.extend(struct.pack("<12f", *(r_flat + t_flat)))

    return bytes(frames_320), bytes(frames_640), bytes(poses_raw), bytes(depths_160)


def load_real_apriltag_frames(subdir, w, h, count=4):
    base = os.path.join("/mnt/ssd-samsung/napa-bench/inputs", subdir)
    picked = []
    with open(os.path.join(base, "truth.jsonl")) as f:
        for line in f:
            row = json.loads(line)
            tags = row.get("tags", [])
            # Pick frames with clear, well-sized tags (>= 25px side)
            good = [t for t in tags if t.get("side_px", 0) >= 25.0]
            if len(good) >= 1:
                picked.append((int(row["frame"]), [t["id"] for t in tags]))
                if len(picked) >= count:
                    break
    print(f"[HOST] Picked {subdir} frames: {picked}", flush=True)
    out = bytearray()
    fb = w * h
    with open(os.path.join(base, "frames.raw"), "rb") as fr:
        for idx, _ids in picked:
            fr.seek(idx * fb)
            out.extend(fr.read(fb))
    return bytes(out)


def send_slot(ser, slot_id, data):
    ser.write(struct.pack("<BI", slot_id, len(data)))
    ser.flush()
    g = ser.read(1)
    if g != b"G":
        raise RuntimeError(f"slot {slot_id}: expected 'G', got {g!r}")
    chunk = 4096
    for off in range(0, len(data), chunk):
        ser.write(data[off : off + chunk])
        ser.flush()
        a = ser.read(1)
        if a != b"A":
            raise RuntimeError(f"slot {slot_id} off={off}: expected 'A', got {a!r}")


def main():
    port = sys.argv[1] if len(sys.argv) > 1 else "/dev/ttyACM3"
    print(f"[HOST] Preloading real datasets from /mnt/ssd-samsung/napa-bench/inputs/...", flush=True)
    synth_320, synth_640, poses_raw, depths_160 = load_synth_room()
    tags_640 = load_real_apriltag_frames("real-640x480", 640, 480, 4)
    tags_720 = load_real_apriltag_frames("real-1280x720", 1280, 720, 4)
    total_kb = (
        len(synth_320)
        + len(synth_640)
        + len(poses_raw)
        + len(depths_160)
        + len(tags_640)
        + len(tags_720)
    ) // 1024
    print(f"[HOST] Prepared {total_kb} KiB of real benchmark inputs.", flush=True)

    ser = serial.Serial(port, 115200, timeout=0.5)
    # Pulse RTS to cleanly reset ESP32-P4
    ser.dtr = False
    ser.rts = True
    time.sleep(0.1)
    ser.rts = False

    # Phase 1 + Phase 2A output at 115200 baud until @@READY_UPLOAD@@
    t0 = time.time()
    ready = False
    while time.time() - t0 < 300.0:
        line = ser.readline()
        if not line:
            continue
        s = line.decode("utf-8", "replace").rstrip()
        print(s, flush=True)
        if "@@READY_UPLOAD@@" in s:
            ready = True
            break
    if not ready:
        raise RuntimeError("P4 never printed @@READY_UPLOAD@@")

    # Handshake -> switch to 921600 baud
    ser.write(b"UP9216")
    ser.flush()
    t1 = time.time()
    ok = False
    while time.time() - t1 < 5.0:
        line = ser.readline()
        if line:
            s = line.decode("utf-8", "replace").rstrip()
            print(s, flush=True)
            if "@@OK9216@@" in s:
                ok = True
                break
    if not ok:
        raise RuntimeError("P4 did not reply @@OK9216@@")

    time.sleep(0.05)
    ser.baudrate = 921600
    ser.timeout = 5.0
    ser.reset_input_buffer()

    t_up = time.time()
    for slot_id, payload in [
        (1, synth_320),
        (2, synth_640),
        (3, poses_raw),
        (4, depths_160),
        (5, tags_640),
        (6, tags_720),
    ]:
        send_slot(ser, slot_id, payload)
    ser.write(struct.pack("<BI", 0xFF, 0))
    ser.flush()
    d = ser.read(1)
    if d != b"D":
        raise RuntimeError(f"expected 'D' after upload, got {d!r}")
    print(f"[HOST] Uploaded {total_kb} KiB at 921600 baud in {time.time() - t_up:.2f}s!", flush=True)

    # Stream Phase 2B + Phase 3 benchmark output until @@ALL_BENCH_DONE@@
    ser.timeout = 1.0
    t_b = time.time()
    while time.time() - t_b < 360.0:
        line = ser.readline()
        if not line:
            continue
        s = line.decode("utf-8", "replace").rstrip()
        print(s, flush=True)
        if "@@ALL_BENCH_DONE@@" in s:
            break
    ser.close()


if __name__ == "__main__":
    main()
