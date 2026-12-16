#!/usr/bin/env python3
"""Views of the 2026 field from a robot's camera, with the truth of each: the frames the replay test feeds the board.

    render_field.py OUT [--frames N] [--seed S] [--noise SIGMA] [--blur SIGMA] [--lens-error DFX,DFY,DCX,DCY]

Writes OUT/frames.gray (N frames of 8-bit grey, WIDTH x HEIGHT, one after another) and OUT/truth.json: the lens, the
camera's place on the robot (as Limelight's library takes it), and for each frame the robot's pose on the field and the
distance from the camera to each tag wholly in the picture.

The field is the board's own: the 2026 REBUILT welded layout, tag36h11 at 0.1651 m (helios-api pipeline_bridge.rs
DEFAULT_FIELD_TAGS, from WPILib v2026.2.1's 2026-rebuilt-welded.json). Each tag is the AprilTag library's image of
its code (v3.4.5 tag36h11.c, as apriltag_to_image draws it), seen from the front upright: the image's left is the
tag's -y and its top +z, the tag's x out of its face. Pixel centres are on whole coordinates. A pinhole lens with
no distortion; each frame is drawn at twice the size and averaged down, then blurred a little and given noise.
`--lens-error` writes `lens_given` beside `lens`: the calibration the board is told, off from the true one by those
fractions of the focal lengths and pixels of the principal point, as a real calibration is off.
"""
import argparse, json, math, os, sys
import numpy as np
import cv2

WIDTH, HEIGHT = 1280, 800
FX = FY = 910.0
CX, CY = 640.0, 400.0
SIDE = 0.1651
FIELD = (16.541, 8.069)
# Where the camera sits on the robot, as LimelightHelpers.setCameraPose_RobotSpace takes it: forward, right, up (m);
# roll, pitch (up is more), yaw (left is more), degrees.
MOUNT = [0.25, 0.0, 0.45, 0.0, 12.0, 0.0]

# (id, x, y, z, roll, pitch, yaw): helios-api's DEFAULT_FIELD_TAGS.
TAGS = [
    (1, 11.877980, 7.424776, 0.889000, 0, 0, 180), (2, 11.915419, 4.638040, 1.123950, 0, 0, 90),
    (3, 11.311865, 4.390238, 1.123950, 0, 0, 180), (4, 11.311865, 4.034638, 1.123950, 0, 0, 180),
    (5, 11.915419, 3.431235, 1.123950, 0, 0, -90), (6, 11.877980, 0.644500, 0.889000, 0, 0, 180),
    (7, 11.952884, 0.644500, 0.889000, 0, 0, 0), (8, 12.271019, 3.431235, 1.123950, 0, 0, -90),
    (9, 12.519177, 3.679038, 1.123950, 0, 0, 0), (10, 12.519177, 4.034638, 1.123950, 0, 0, 0),
    (11, 12.271019, 4.638040, 1.123950, 0, 0, 90), (12, 11.952884, 7.424776, 0.889000, 0, 0, 0),
    (13, 16.533317, 7.403313, 0.552450, 0, 0, 180), (14, 16.533317, 6.971513, 0.552450, 0, 0, 180),
    (15, 16.532962, 4.323563, 0.552450, 0, 0, 180), (16, 16.532962, 3.891763, 0.552450, 0, 0, 180),
    (17, 4.663084, 0.644500, 0.889000, 0, 0, 0), (18, 4.625619, 3.431235, 1.123950, 0, 0, -90),
    (19, 5.229174, 3.679038, 1.123950, 0, 0, 0), (20, 5.229174, 4.034638, 1.123950, 0, 0, 0),
    (21, 4.625619, 4.638040, 1.123950, 0, 0, 90), (22, 4.663084, 7.424776, 0.889000, 0, 0, 0),
    (23, 4.588180, 7.424776, 0.889000, 0, 0, 180), (24, 4.270019, 4.638040, 1.123950, 0, 0, 90),
    (25, 4.021861, 4.390238, 1.123950, 0, 0, 180), (26, 4.021861, 4.034638, 1.123950, 0, 0, 180),
    (27, 4.270019, 3.431235, 1.123950, 0, 0, -90), (28, 4.588180, 0.644500, 0.889000, 0, 0, 180),
    (29, 0.007747, 0.665963, 0.552450, 0, 0, 0), (30, 0.007747, 1.097763, 0.552450, 0, 0, 0),
    (31, 0.008077, 3.745713, 0.552450, 0, 0, 0), (32, 0.008077, 4.177513, 0.552450, 0, 0, 0),
]
# tag36h11 codes of ids 0 to 32 (AprilTag v3.4.5 tag36h11.c), and where each bit sits (bit 0 is the highest).
CODES = [0xd7e00984b, 0xdda664ca7, 0xdc4a1c821, 0xe17b470e9, 0xef91d01b1, 0xf429cdd73, 0x5da29225, 0x1106cba43,
         0x223bed79d, 0x21f51213c, 0x33eb19ca6, 0x3f76eb0f8, 0x469a97414, 0x45dcfe0b0, 0x4a6465f72, 0x51801db96,
         0x5eb946b4e, 0x68a7cc2ec, 0x6f0ba2652, 0x78765559d, 0x87b83d129, 0x86cc4a5c5, 0x8b64df90f, 0x9c577b611,
         0xa3810f2f5, 0xaf4d75b83, 0xb59a03fef, 0xbb1096f85, 0xd1b92fc76, 0xd0dd509d2, 0xe2cfda160, 0x2ff497c63,
         0x47240671b]
BIT_X = [1, 2, 3, 4, 5, 2, 3, 4, 3, 6, 6, 6, 6, 6, 5, 5, 5, 4, 6, 5, 4, 3, 2, 5, 4, 3, 4, 1, 1, 1, 1, 1, 2, 2, 2, 3]
BIT_Y = [1, 1, 1, 1, 1, 2, 2, 2, 3, 1, 2, 3, 4, 5, 2, 3, 4, 3, 6, 6, 6, 6, 6, 5, 5, 5, 4, 6, 5, 4, 3, 2, 5, 4, 3, 4]


def rpy(roll, pitch, yaw):
    """WPILib's rotation: Rz(yaw) Ry(pitch) Rx(roll), degrees."""
    r, p, y = map(math.radians, (roll, pitch, yaw))
    rx = np.array([[1, 0, 0], [0, math.cos(r), -math.sin(r)], [0, math.sin(r), math.cos(r)]])
    ry = np.array([[math.cos(p), 0, math.sin(p)], [0, 1, 0], [-math.sin(p), 0, math.cos(p)]])
    rz = np.array([[math.cos(y), -math.sin(y), 0], [math.sin(y), math.cos(y), 0], [0, 0, 1]])
    return rz @ ry @ rx


# The camera's optical frame (x right, y down, z forward) in a forward-left-up frame.
FLU_FROM_OPTICAL = np.array([[0, 0, 1], [-1, 0, 0], [0, -1, 0]], float)


def mount_pose():
    """robot_from_camera_optical: rotation and translation, from MOUNT."""
    fwd, right, up, roll, pitch, yaw = MOUNT
    # Limelight's pitch is up-positive; WPILib's pitch about y (left) is down-positive.
    rot = rpy(roll, -pitch, yaw) @ FLU_FROM_OPTICAL
    return rot, np.array([fwd, -right, up])


def tag_image(code, cell_px):
    """The tag's 10 x 10 cells (white ring, black border, data), as an image of cell_px a cell."""
    white = np.zeros((10, 10), bool)
    white[0, :] = white[9, :] = white[:, 0] = white[:, 9] = True
    for i in range(36):
        if code & (1 << (35 - i)):
            white[BIT_Y[i] + 1, BIT_X[i] + 1] = True
    img = np.where(white, 235, 20).astype(np.uint8)
    return cv2.resize(img, (10 * cell_px, 10 * cell_px), interpolation=cv2.INTER_NEAREST)


def background(rng, w, h):
    """A dim floor-and-wall: smooth shading with some low texture, so the detector sees more than tags."""
    base = rng.normal(0, 1, (h // 40 + 2, w // 40 + 2))
    base = cv2.resize(base, (w, h), interpolation=cv2.INTER_CUBIC)
    rows = np.linspace(0, 1, h)[:, None]
    return np.clip(95 + 25 * rows + 12 * base, 0, 255)


def render(camera_rot, camera_t, rng, noise=2.0, blur=0.6, scale=2, cell_px=48):
    """One view: camera_rot, camera_t are field_from_camera_optical."""
    w, h = WIDTH * scale, HEIGHT * scale
    K = np.array([[FX * scale, 0, CX * scale + (scale - 1) / 2], [0, FY * scale, CY * scale + (scale - 1) / 2], [0, 0, 1]])
    img = background(rng, w, h)
    seen = []
    cam_from_field = camera_rot.T
    for (tid, x, y, z, roll, pitch, yaw) in TAGS:
        field_from_tag = rpy(roll, pitch, yaw)
        centre = np.array([x, y, z])
        normal = field_from_tag[:, 0]
        to_cam = camera_t - centre
        if normal @ to_cam <= 0:
            continue  # seen from behind
        cell = SIDE / 8
        # The tag image's corners (its outer white ring), seen from the front: left is -y, top is +z.
        plane = [(-5 * cell, 5 * cell), (5 * cell, 5 * cell), (5 * cell, -5 * cell), (-5 * cell, -5 * cell)]
        pts = []
        ok = True
        for (ly, lz) in plane:
            p = centre + field_from_tag @ np.array([0, ly, lz])
            c = cam_from_field @ (p - camera_t)
            if c[2] <= 0.05:
                ok = False
                break
            q = K @ c
            pts.append(q[:2] / q[2])
        if not ok:
            continue
        pts = np.array(pts, np.float32)
        if pts[:, 0].max() < 0 or pts[:, 0].min() > w or pts[:, 1].max() < 0 or pts[:, 1].min() > h:
            continue
        src = tag_image(CODES[tid], cell_px).astype(np.float32)
        n = 10 * cell_px
        # Source pixel centres sit at whole coordinates: the image's edges are at -0.5 and n - 0.5.
        sq = np.array([[-0.5, -0.5], [n - 0.5, -0.5], [n - 0.5, n - 0.5], [-0.5, n - 0.5]], np.float32)
        H = cv2.getPerspectiveTransform(sq, pts)
        warped = cv2.warpPerspective(src, H, (w, h), flags=cv2.INTER_LINEAR,
                                     borderMode=cv2.BORDER_CONSTANT, borderValue=-1)
        mask = cv2.warpPerspective(np.ones_like(src), H, (w, h), flags=cv2.INTER_LINEAR, borderValue=0)
        img = img * (1 - mask) + np.where(warped < 0, 0, warped) * mask
        # The tag counts as in view when its black square is wholly in the picture, at final size.
        inner = (pts - pts.mean(0)) * 0.8 + pts.mean(0)
        inside = bool((inner[:, 0] >= 2).all() and (inner[:, 0] <= w - 3).all() and (inner[:, 1] >= 2).all() and (inner[:, 1] <= h - 3).all())
        if inside:
            seen.append((tid, float(np.linalg.norm(to_cam))))
    small = cv2.resize(img.astype(np.float32), (WIDTH, HEIGHT), interpolation=cv2.INTER_AREA)
    small = cv2.GaussianBlur(small, (0, 0), blur)
    small += rng.normal(0, noise, small.shape)
    return np.clip(np.round(small), 0, 255).astype(np.uint8), seen


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("out")
    ap.add_argument("--frames", type=int, default=240)
    ap.add_argument("--seed", type=int, default=2026)
    ap.add_argument("--noise", type=float, default=2.0)
    ap.add_argument("--blur", type=float, default=0.6)
    ap.add_argument("--lens-error", default="")
    a = ap.parse_args()
    rng = np.random.default_rng(a.seed)
    os.makedirs(a.out, exist_ok=True)
    mrot, mt = mount_pose()
    frames, views = [], []
    # Distances spread evenly from 1 to 7 m from the tag aimed at, from up to 50 degrees off its face.
    tries = 0
    while len(views) < a.frames:
        tries += 1
        if tries > a.frames * 200:
            sys.exit("could not place the robot")
        aim = TAGS[rng.integers(len(TAGS))]
        tid, x, y, z, roll, pitch, yaw = aim
        dist = 1.0 + 6.0 * (len(views) + rng.random()) / a.frames
        off = rng.uniform(-50, 50)
        bearing = math.radians(yaw + off)
        rx, ry = x + dist * math.cos(bearing), y + dist * math.sin(bearing)
        if not (0.6 < rx < FIELD[0] - 0.6 and 0.6 < ry < FIELD[1] - 0.6):
            continue
        # The robot faces the tag, give or take.
        heading = math.degrees(math.atan2(y - ry, x - rx)) + rng.uniform(-12, 12)
        robot_rot = rpy(0, 0, heading)
        robot_t = np.array([rx, ry, 0.0])
        cam_rot = robot_rot @ mrot
        cam_t = robot_t + robot_rot @ mt
        img, seen = render(cam_rot, cam_t, rng, a.noise, a.blur)
        if not seen:
            continue
        frames.append(img)
        views.append({
            "robot": [rx, ry, 0.0, 0.0, 0.0, (heading + 180) % 360 - 180],
            "camera_position": cam_t.tolist(),
            "aimed_at": tid,
            "tag_m": {str(t): d for t, d in seen},
        })
        print(f"\r{len(views)}/{a.frames}", end="", file=sys.stderr)
    print(file=sys.stderr)
    with open(os.path.join(a.out, "frames.gray"), "wb") as f:
        for img in frames:
            f.write(img.tobytes())
    truth = {
        "width": WIDTH, "height": HEIGHT,
        "lens": {"fx": FX, "fy": FY, "cx": CX, "cy": CY, "distortion": [0, 0, 0, 0, 0], "pixel_centres": "whole"},
        "render": {"noise": a.noise, "blur": a.blur, "seed": a.seed},
        "mount": MOUNT,
        "mount_is": "LimelightHelpers.setCameraPose_RobotSpace: forward, right, up (m), roll, pitch up, yaw left (deg)",
        "robot_is": "botpose_wpiblue's six: x, y, z (m), roll, pitch, yaw (deg), blue origin",
        "field": "2026 REBUILT welded, tag36h11 0.1651 m (helios-api DEFAULT_FIELD_TAGS)",
        "views": views,
    }
    # How well the board is told its calibration is known, 1 sigma in pixels: a good solve's half pixel, or the
    # error put in, so the deviations said can be scored against the errors made.
    truth["lens_sigma"] = {"fx": 0.5, "fy": 0.5, "cx": 0.5, "cy": 0.5}
    if a.lens_error:
        dfx, dfy, dcx, dcy = map(float, a.lens_error.split(","))
        truth["lens_given"] = dict(truth["lens"], fx=FX * (1 + dfx), fy=FY * (1 + dfy), cx=CX + dcx, cy=CY + dcy)
        truth["lens_sigma"] = {"fx": max(0.5, abs(FX * dfx)), "fy": max(0.5, abs(FY * dfy)),
                               "cx": max(0.5, abs(dcx)), "cy": max(0.5, abs(dcy))}
    with open(os.path.join(a.out, "truth.json"), "w") as f:
        json.dump(truth, f, indent=1)


if __name__ == "__main__":
    main()
