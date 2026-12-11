#!/usr/bin/env python3
"""Calibration boards rendered through a known camera, for the calibration replay.

  render.py <out dir>

Writes <out>/chessboard/NN.png and <out>/charuco/NN.png (1280 x 800, grey) and <out>/truth.json: the camera matrix
and distortion they were rendered through, each board's size in squares, and, per board, each view's inner corners
where that camera images them (pixel centres on integers, as OpenCV's), row-major from the board's top left: ChArUco's
ids in that order. The boards have 1 inch squares, and are not square, so that a board's width and height cannot be taken one for the
other: the chessboard 9 squares wide and 7 high, the ChArUco one 8 by 6 with 0.75 inch markers of DICT_4X4_1000 in
OpenCV's current (not legacy) pattern, as cv2 draws it.

Each pixel is traced back: undistorted through the camera (cv2.undistortPoints), onto the board's plane at the
view's pose, and sampled from the board's picture. PC only (cv2), like the replay's multi-tag oracle.
"""
import json
import math
import os
import sys

import cv2
import numpy as np

W, H = 1280, 800
K = np.array([[910.0, 0.0, 642.3], [0.0, 908.0, 401.7], [0.0, 0.0, 1.0]])
D = np.array([-0.08, 0.06, 0.0005, -0.0004, -0.02])
SQUARE = 0.0254
# Squares wide and high.
BOARDS = {"chessboard": (9, 7), "charuco": (8, 6)}
# Texture pixels a square.
PX = 120
MARGIN = PX // 2

# Views: rotation about x and y (degrees), the board's centre in the camera (metres).
POSES = [
    (0, 0, (0.0, 0.0, 0.42)), (25, 0, (0.0, 0.0, 0.45)), (-25, 0, (0.0, 0.0, 0.45)), (0, 25, (0.0, 0.0, 0.45)),
    (0, -25, (0.0, 0.0, 0.45)), (15, 15, (0.09, 0.05, 0.40)), (-15, 15, (-0.09, 0.05, 0.40)),
    (15, -15, (0.09, -0.05, 0.40)), (-15, -15, (-0.09, -0.05, 0.40)), (10, -20, (0.12, 0.0, 0.5)),
    (-20, 10, (-0.12, 0.0, 0.5)), (5, 30, (0.0, 0.07, 0.48)), (30, 5, (0.0, -0.07, 0.48)),
]


def chessboard(cols, rows):
    img = np.full((rows * PX + 2 * MARGIN, cols * PX + 2 * MARGIN), 255, np.uint8)
    for r in range(rows):
        for c in range(cols):
            if (r + c) % 2 == 0:
                img[MARGIN + r * PX:MARGIN + (r + 1) * PX, MARGIN + c * PX:MARGIN + (c + 1) * PX] = 0
    return img


def charuco(cols, rows):
    board = cv2.aruco.CharucoBoard((cols, rows), SQUARE, 0.75 * SQUARE, cv2.aruco.getPredefinedDictionary(cv2.aruco.DICT_4X4_1000))
    return board.generateImage((cols * PX + 2 * MARGIN, rows * PX + 2 * MARGIN), marginSize=MARGIN)


def rotation(ax, ay):
    ax, ay = math.radians(ax), math.radians(ay)
    rx = np.array([[1, 0, 0], [0, math.cos(ax), -math.sin(ax)], [0, math.sin(ax), math.cos(ax)]])
    ry = np.array([[math.cos(ay), 0, math.sin(ay)], [0, 1, 0], [-math.sin(ay), 0, math.cos(ay)]])
    return ry @ rx


def corners(size, ax, ay, centre):
    """The view's inner corners in the picture, by the true camera."""
    cols, rows = size
    hx, hy = cols * SQUARE / 2, rows * SQUARE / 2
    board = np.array([[-hx + c * SQUARE, -hy + r * SQUARE, 0.0] for r in range(1, rows) for c in range(1, cols)])
    rvec, _ = cv2.Rodrigues(rotation(ax, ay))
    pts, _ = cv2.projectPoints(board, rvec, np.array(centre, dtype=np.float64), K, D)
    return pts.reshape(-1, 2).tolist()


def render(texture, size, ax, ay, centre):
    # Board metres -> texture pixels; the board's centre at its origin.
    hx, hy = size[0] * SQUARE / 2, size[1] * SQUARE / 2
    scale = PX / SQUARE
    r = rotation(ax, ay)
    t = np.array(centre)
    # Board plane point (X, Y, 0), centred, in the camera: R @ (X, Y, 0) + t. Ideal normalised (x, y, 1) ~ M (X, Y, 1).
    m = np.column_stack([r[:, 0], r[:, 1], t])
    minv = np.linalg.inv(m)
    us, vs = np.meshgrid(np.arange(W, dtype=np.float64), np.arange(H, dtype=np.float64))
    pix = np.stack([us.ravel(), vs.ravel()], axis=1).reshape(-1, 1, 2)
    ideal = cv2.undistortPointsIter(pix, K, D, None, None, (cv2.TERM_CRITERIA_COUNT | cv2.TERM_CRITERIA_EPS, 40, 1e-10)).reshape(-1, 2)
    ray = np.column_stack([ideal, np.ones(len(ideal))])
    b = ray @ minv.T
    bx, by = b[:, 0] / b[:, 2], b[:, 1] / b[:, 2]
    tx = ((bx + hx) * scale + MARGIN - 0.5).reshape(H, W).astype(np.float32)
    ty = ((by + hy) * scale + MARGIN - 0.5).reshape(H, W).astype(np.float32)
    out = cv2.remap(texture, tx, ty, cv2.INTER_LINEAR,
                    borderMode=cv2.BORDER_CONSTANT, borderValue=180)
    out = cv2.GaussianBlur(out, (0, 0), 0.6)
    noise = np.random.default_rng(int(abs(ax) * 100 + abs(ay) * 10 + centre[2] * 1000)).normal(0, 2.0, out.shape)
    return np.clip(out.astype(np.float64) + noise, 0, 255).astype(np.uint8)


def main(out):
    for name, make in (("chessboard", chessboard), ("charuco", charuco)):
        size = BOARDS[name]
        texture = make(*size)
        os.makedirs(os.path.join(out, name), exist_ok=True)
        for i, (ax, ay, c) in enumerate(POSES):
            cv2.imwrite(os.path.join(out, name, "%02d.png" % i), render(texture, size, ax, ay, c))
    with open(os.path.join(out, "truth.json"), "w") as f:
        json.dump({"width": W, "height": H, "K": K.tolist(), "D": D.tolist(), "views": len(POSES), "boards": BOARDS,
                   "corners": {name: [corners(size, ax, ay, c) for ax, ay, c in POSES] for name, size in BOARDS.items()}}, f)
    print("render: %d views of each board in %s" % (len(POSES), out))


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    main(sys.argv[1])
