#!/usr/bin/env python3
"""The drive agent's rendered drives (a README beside them says it all) as the replay takes them:
drive2_truth.py DRIVE FRAMES CAMERA OUT [--every N] [--first K] [--last K]

DRIVE is the drive's folder (cams/, boards.json: e.g. drive2/p1); FRAMES the folder of its pictures for CAMERA
(fNNNNN.png, e.g. drive2/p1/frames/front or drive2/test2s/frames/front). Writes OUT/frames.gray and OUT/truth.json as
render_field.py does: the lens (equal-angle fisheye, fisheye in the board's calibration), the camera's mount in
LimelightHelpers' terms, and per frame the robot's true pose, the camera's place, the tags in view with their true
distance, and what the robot was doing (its speed, its heading rate, whether it was in a tag-free stretch), so
compare.py can split the errors by it.

The frames are still pictures of a moving robot (3 ms of motion blur): the replay holds each one, so a moving robot's
latency is not part of what this measures.
"""
import argparse, csv, json, math, os, sys
import numpy as np
import cv2

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from render_field import TAGS

# The drive's tag-free stretches (the drive2 README: no tag of 20 px or more facing any camera), true time in s.
TAG_FREE = {"p1": [(3.17, 5.97), (6.80, 9.18), (10.58, 12.70)]}
# A heading rate past this is a fast turn, deg/s.
FAST_TURN = 180.0
# WPILib's camera axes from OpenCV's: its x, y, z are OpenCV's z, -x, -y.
M = np.array([[0, -1, 0], [0, 0, -1], [1, 0, 0]], float)


def rpy_of(r):
    """WPILib's roll, pitch, yaw (about x, then y, then z; R = Rz Ry Rx), degrees."""
    pitch = math.asin(max(-1.0, min(1.0, -r[2][0])))
    roll = math.atan2(r[2][1], r[2][2])
    yaw = math.atan2(r[1][0], r[0][0])
    return [math.degrees(v) for v in (roll, pitch, yaw)]


def main():
    p = argparse.ArgumentParser()
    p.add_argument("drive")
    p.add_argument("frames")
    p.add_argument("camera")
    p.add_argument("out")
    p.add_argument("--fps", type=int, default=60)
    p.add_argument("--every", type=int, default=1)
    p.add_argument("--first", type=int, default=0)
    p.add_argument("--last", type=int, default=10**9)
    p.add_argument("--min-side", type=float, default=10.0, help="a tag counts as in view from this mean side, px")
    a = p.parse_args()
    os.makedirs(a.out, exist_ok=True)

    boards = json.load(open(os.path.join(a.drive, "boards.json")))
    board = next(b for b in boards["boards"] if b["name"] == a.camera)
    rc = np.array(board["robot_from_camera"]["R"], float)
    tc = board["robot_from_camera"]["t"]
    roll, pitch, yaw = rpy_of(rc @ M)
    # LimelightHelpers: forward, right, up (m); roll, pitch up, yaw left (deg). WPILib's pitch is down.
    mount = [tc[0], -tc[1], tc[2], roll, -pitch, yaw]

    rows = list(csv.DictReader(open(os.path.join(a.drive, "cams", f"{a.camera}_{a.fps}fps.csv"))))
    where = {t[0]: np.array(t[1:4]) for t in TAGS}
    name = os.path.basename(os.path.normpath(a.drive))
    free = TAG_FREE.get(name, [])

    corners = {}
    tc_dir = os.path.join(os.path.dirname(os.path.normpath(a.frames)), "..", "tag_corners")
    for f in sorted(os.listdir(tc_dir)) if os.path.isdir(tc_dir) else []:
        if f.endswith(f"_{a.camera}.csv") and "late" not in f:
            for r in csv.DictReader(open(os.path.join(tc_dir, f))):
                if all(r[f"flag{i}"] == "0" for i in range(4)):
                    pts = np.array([[float(r[f"u{i}"]), float(r[f"v{i}"])] for i in range(4)])
                    side = np.mean([np.linalg.norm(pts[i] - pts[(i + 1) % 4]) for i in range(4)])
                    corners.setdefault(int(r["frame"]), {})[int(r["tag_id"])] = side

    views, n = [], 0
    with open(os.path.join(a.out, "frames.gray"), "wb") as out:
        for i, r in enumerate(rows):
            k = int(r["frame"])
            if k < a.first or k > a.last or (k - a.first) % a.every:
                continue
            png = os.path.join(a.frames, f"f{k:05d}.png")
            if not os.path.exists(png):
                continue
            img = cv2.imread(png, cv2.IMREAD_GRAYSCALE)
            assert img.shape == (800, 1280), img.shape
            out.write(img.tobytes())
            t = float(r["t_mid_true_s"])
            cam = [float(r["tx"]), float(r["ty"]), float(r["tz"])]
            yaw_r = float(r["robot_yaw_rad"])
            prev, nxt = rows[max(0, i - 1)], rows[min(len(rows) - 1, i + 1)]
            dt = float(nxt["t_mid_true_s"]) - float(prev["t_mid_true_s"]) or 1.0
            dyaw = (float(nxt["robot_yaw_rad"]) - float(prev["robot_yaw_rad"]) + math.pi) % (2 * math.pi) - math.pi
            speed = math.hypot(float(nxt["robot_x"]) - float(prev["robot_x"]), float(nxt["robot_y"]) - float(prev["robot_y"])) / dt
            seen = {tid: s for tid, s in corners.get(k, {}).items() if s >= a.min_side}
            views.append({
                "frame_in_drive": k,
                "t": t,
                "t_board": float(r["t_mid_board_s"]),
                "robot": [float(r["robot_x"]), float(r["robot_y"]), 0.0, 0.0, 0.0,
                          (math.degrees(yaw_r) + 180) % 360 - 180],
                "camera_position": cam,
                "tag_m": {str(tid): float(np.linalg.norm(np.array(cam) - where[tid])) for tid in seen if tid in where},
                "tag_side_px": {str(tid): s for tid, s in seen.items()},
                "speed_m_s": speed,
                "yaw_rate_deg_s": math.degrees(dyaw / dt),
                "stretch": ("tag-free" if any(lo <= t <= hi for lo, hi in free)
                            else "fast turn" if abs(math.degrees(dyaw / dt)) > FAST_TURN else "other"),
            })
            n += 1
    lens = boards["lens"]
    truth = {
        "width": 1280, "height": 800,
        "lens": {"model": "fisheye", "fx": 576.6, "fy": 576.6, "cx": 639.5, "cy": 399.5,
                 "distortion": [0, 0, 0, 0], "pixel_centres": "whole", "as_given": lens},
        "render": {"source": os.path.abspath(a.frames), "drive": os.path.abspath(a.drive), "camera": a.camera},
        "lens_sigma": {"fx": 0.5, "fy": 0.5, "cx": 0.5, "cy": 0.5},
        "mount": mount,
        "mount_is": "LimelightHelpers.setCameraPose_RobotSpace: forward, right, up (m), roll, pitch up, yaw left (deg)",
        "robot_is": "botpose_wpiblue's six: x, y, z (m), roll, pitch, yaw (deg), blue origin; the body frame on the floor",
        "field": "2026 REBUILT welded, tag36h11 0.1651 m",
        "views": views,
    }
    json.dump(truth, open(os.path.join(a.out, "truth.json"), "w"), indent=1)
    print(f"{n} frames, mount {[round(v, 4) for v in mount]}", file=sys.stderr)


if __name__ == "__main__":
    main()
