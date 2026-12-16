#!/usr/bin/env python3
"""The calibration replay, compared: what PhotonVision's own calibration found and solved on stock and on the adapter,
against the camera the boards were rendered through.

  compare.py <results dir> <truth.json>

Corners: each leg's corners, as PhotonVision's calibration used them, against where the true camera images the board's
corners (render.py): the distance to the nearest one, px.

The solve: the adapter's camera against cv2.calibrateCamera's on the very points PhotonVision gave it (OpenCV's default
model, started from the same guess, as PhotonVision asks): the two solve the same problem, so they should agree
("solver", px of map error over the boards' area).

A camera is judged by where it puts things, not by its coefficients (k2 and k3 trade off against each other): the
largest distance, over a grid on the part of the picture the boards covered, between where the true camera and the
solved one image the same ray ("map error", px). Over the whole picture, corners included, it is recorded only: there a
solve extrapolates, and k3 most. Against the true camera it is recorded, not gated: what 13 views pin down bounds
every solver alike. (cv2 on the true ChArUco corners plus 0.25 px of noise misses by 3 to 12 px over the boards' area,
by the noise's seed alone.) Against the truth the gate is each intrinsic within 3 of its own standard deviations, as
OpenCV's solve on the same points gives them.

Gate, each board (chessboard, ChArUco):
  - the adapter finds the board on every view stock finds it on, and on at least 10;
  - its corners: median within 0.15 px of the truth (or 1.1 times stock's, if more), none beyond 1 px;
  - its solve exists, and is within 0.25 px of cv2's on the same points (map error over the boards' area);
  - its views' RMS reprojection error, median, within 0.1 px of stock's (or 0.5 px, if more). It is PhotonVision's own
    (createObservations: projectPoints with the calibration's 1 x n row, which OpenCV's Java reads as no distortion),
    so it holds the lens's bend too, on stock as on the adapter (tests/lens);
  - its fx, fy, cx, cy each within 3 standard deviations of the true camera's.
Recorded: stock's own numbers, both solves' camera matrices and coefficients.
"""
import json
import sys

import cv2
import numpy as np

SOLVER_PX = 0.25
SIGMAS = 3.0
CORNER_MEDIAN_PX = 0.15
CORNER_MAX_PX = 1.0
VIEW_RMS_PX = 0.5
VIEW_RMS_OVER_STOCK_PX = 0.1


def load(path):
    return {r["board"]: r for r in map(json.loads, filter(str.strip, open(path)))}


def project(K, D, rays):
    """OpenCV's pinhole with up to 8 coefficients (k1 k2 p1 p2 k3 k4 k5 k6) of normalised points."""
    d = list(D) + [0.0] * (8 - len(D))
    k1, k2, p1, p2, k3, k4, k5, k6 = d[:8]
    x, y = rays[:, 0], rays[:, 1]
    r2 = x * x + y * y
    radial = (1 + k1 * r2 + k2 * r2 ** 2 + k3 * r2 ** 3) / (1 + k4 * r2 + k5 * r2 ** 2 + k6 * r2 ** 3)
    xd = x * radial + 2 * p1 * x * y + p2 * (r2 + 2 * x * x)
    yd = y * radial + p1 * (r2 + 2 * y * y) + 2 * p2 * x * y
    return np.column_stack([K[0][0] * xd + K[0][1] * yd + K[0][2], K[1][1] * yd + K[1][2]])


def hull(points):
    """The convex hull, counter-clockwise (Andrew's monotone chain)."""
    pts = sorted(map(tuple, points))
    cross = lambda o, a, b: (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0])
    lower, upper = [], []
    for p in pts:
        while len(lower) >= 2 and cross(lower[-2], lower[-1], p) <= 0:
            lower.pop()
        lower.append(p)
    for p in reversed(pts):
        while len(upper) >= 2 and cross(upper[-2], upper[-1], p) <= 0:
            upper.pop()
        upper.append(p)
    return np.array(lower[:-1] + upper[:-1])


def inside(poly, pts):
    """Which of `pts` lie in the convex, counter-clockwise polygon."""
    ok = np.ones(len(pts), bool)
    for a, b in zip(poly, np.roll(poly, -1, axis=0)):
        ok &= (b[0] - a[0]) * (pts[:, 1] - a[1]) - (b[1] - a[1]) * (pts[:, 0] - a[0]) >= 0
    return ok


def map_error(truth, K, D, seen=None):
    """Largest image distance between the true and solved cameras over rays the true one sees on a grid across the
    picture, or across the part of it inside the polygon `seen`."""
    tk = np.array(truth["K"])
    us, vs = np.meshgrid(np.linspace(0, truth["width"] - 1, 65), np.linspace(0, truth["height"] - 1, 41))
    # Rays of the true camera through that grid, by Newton on its own projection.
    target = np.column_stack([us.ravel(), vs.ravel()])
    if seen is not None:
        target = target[inside(seen, target)]
    rays = np.column_stack([(target[:, 0] - tk[0][2]) / tk[0][0], (target[:, 1] - tk[1][2]) / tk[1][1]])
    for _ in range(30):
        f = project(tk, truth["D"], rays) - target
        eps = 1e-6
        jx = (project(tk, truth["D"], rays + [eps, 0]) - project(tk, truth["D"], rays)) / eps
        jy = (project(tk, truth["D"], rays + [0, eps]) - project(tk, truth["D"], rays)) / eps
        det = jx[:, 0] * jy[:, 1] - jx[:, 1] * jy[:, 0]
        rays = rays - np.column_stack([(jy[:, 1] * f[:, 0] - jy[:, 0] * f[:, 1]) / det, (-jx[:, 1] * f[:, 0] + jx[:, 0] * f[:, 1]) / det])
    k = np.array(K).reshape(3, 3)
    return float(np.max(np.linalg.norm(project(k, D, rays) - target, axis=1)))


def corner_errors(truth, board, solved):
    """Each corner's distance to the nearest true corner of the view it best matches (PhotonVision numbers the views it
    kept, not the files)."""
    views = [np.array(v) for v in truth["corners"][board]]
    out = []
    for obs in solved["views"]:
        pts = np.array(obs["points"]).reshape(-1, 2)
        if not len(pts):
            continue
        near = [np.min(np.linalg.norm(pts[:, None, :] - v[None, :, :], axis=2), axis=1) for v in views]
        out.extend(min(near, key=np.median))
    return np.array(out)


def oracle(truth, solved):
    """cv2.calibrateCamera on the points PhotonVision used, as PhotonVision calls it: K, D, and the standard deviations
    of fx, fy, cx, cy."""
    objs, imgs = [], []
    for v in solved["views"]:
        used = np.array(v["used"], bool) if v.get("used") else np.ones(len(v["points"]), bool)
        objs.append(np.array(v["object"], np.float32).reshape(-1, 3)[used])
        imgs.append(np.array(v["points"], np.float32).reshape(-1, 1, 2)[used])
    w, h = truth["width"], truth["height"]
    # PhotonVision's guess: its focal lengths from the frame's FOV, the centre at (w/2 - 0.5, h/2 - 0.5); only the
    # centre matters to where an LU solve from it ends up, and the guess's focal lengths are the adapter leg's own.
    k = np.array(solved["K"], np.float64).reshape(3, 3).copy()
    k[0, 2], k[1, 2] = w / 2 - 0.5, h / 2 - 0.5
    _, k, d, _, _, sigma, _, _ = cv2.calibrateCameraExtended(objs, imgs, (w, h), k, np.zeros(5),
                                                             flags=cv2.CALIB_USE_LU | cv2.CALIB_USE_INTRINSIC_GUESS)
    return k.ravel().tolist(), d.ravel().tolist(), sigma.ravel()[:4]


def main(results, truth_path):
    truth = json.load(open(truth_path))
    stock, adapter = load(f"{results}/stock.jsonl"), load(f"{results}/adapter.jsonl")
    failures, notes, report = [], [], ["# Calibration in PhotonVision's page, on rendered boards (%d views each)" % truth["views"], ""]
    report += ["| Board | Leg | Views found | Corners: median / max (px) | Map error, boards' area / whole (px) | View RMS median (px) | fx | fy | cx | cy | D |",
               "|---|---|---|---|---|---|---|---|---|---|---|"]
    tk = truth["K"]
    report.append("| - | truth | - | - | 0 / 0 | - | %.1f | %.1f | %.1f | %.1f | %s |" % (tk[0][0], tk[1][1], tk[0][2], tk[1][2], truth["D"]))
    for board in ("chessboard", "charuco"):
        legs = {"stock": stock.get(board), "adapter": adapter.get(board)}
        errs, corners, rms = {}, {}, {}
        seen = hull(np.concatenate([np.array(v) for v in truth["corners"][board]]))
        for name, r in legs.items():
            if not r or not r["solved"]:
                report.append(f"| {board} | {name} | {len(r['found']) if r else 0} | | no solve | | | | | | |")
                continue
            K, D = r["solved"]["K"], r["solved"]["D"]
            errs[name] = map_error(truth, K, D, seen)
            if name == "adapter":
                ok_k, ok_d, sigma = oracle(truth, r["solved"])
                # The oracle's camera stands in for the truth: the adapter's against it, by the same measure.
                solver = map_error({**truth, "K": np.array(ok_k).reshape(3, 3).tolist(), "D": ok_d}, K, D, seen)
                report_solver = "%s: the adapter's solve is %.3f px from cv2's on the same points (cv2: fx %.1f fy %.1f cx %.1f cy %.1f, D %s)" % (
                    board, solver, ok_k[0], ok_k[4], ok_k[2], ok_k[5], [round(x, 4) for x in ok_d])
                notes.append(report_solver)
                if not solver <= SOLVER_PX:
                    failures.append(report_solver)
                tk = truth["K"]
                off = np.array([K[0] - tk[0][0], K[4] - tk[1][1], K[2] - tk[0][2], K[5] - tk[1][2]]) / sigma
                said = "%s: the adapter's fx, fy, cx, cy are %s standard deviations (%s px) from the truth's" % (
                    board, np.round(off, 1).tolist(), np.round(sigma, 2).tolist())
                notes.append(said)
                if not np.all(np.abs(off) <= SIGMAS):
                    failures.append(said)
            whole = map_error(truth, K, D)
            corners[name] = corner_errors(truth, board, r["solved"])
            med = float(np.median(r["solved"]["viewRms"])) if r["solved"]["viewRms"] else float("nan")
            report.append("| %s | %s | %d | %.3f / %.3f | %.3f / %.2f | %.3f | %.1f | %.1f | %.1f | %.1f | %s |" % (
                board, name, len(r["found"]), np.median(corners[name]), np.max(corners[name]), errs[name], whole, med,
                K[0], K[4], K[2], K[5], [round(x, 4) for x in D]))
            rms[name] = med
            bound = max(VIEW_RMS_PX, rms.get("stock", float("nan")) + VIEW_RMS_OVER_STOCK_PX) if "stock" in rms else VIEW_RMS_PX
            if name == "adapter" and not med <= bound:
                failures.append(f"{board}: the adapter's views reproject {med:.3f} px (RMS median; bound {bound:.3f})")
        if "adapter" in corners:
            c = corners["adapter"]
            bound = max(CORNER_MEDIAN_PX, 1.1 * np.median(corners["stock"])) if "stock" in corners else CORNER_MEDIAN_PX
            if not np.median(c) <= bound:
                failures.append(f"{board}: the adapter's corners are {np.median(c):.3f} px from the truth (median; bound {bound:.3f})")
            if not np.max(c) <= CORNER_MAX_PX:
                failures.append(f"{board}: an adapter corner is {np.max(c):.3f} px from the truth (bound {CORNER_MAX_PX})")
        a, s = legs["adapter"], legs["stock"]
        missed = sorted(set(s["found"]) - set(a["found"])) if a and s else ["all"]
        if missed:
            failures.append(f"{board}: the adapter does not find the board on {missed}")
        if not a or len(a["found"]) < 10:
            failures.append(f"{board}: the adapter finds the board on {len(a['found']) if a else 0} views, under 10")
        if "adapter" not in errs:
            failures.append(f"{board}: no solve on the adapter")
    report += [""] + notes + ["", "CALIBRATION " + ("PASS" if not failures else "FAIL: " + "; ".join(failures))]
    print("\n".join(report))
    with open(f"{results}/report.md", "w") as f:
        f.write("\n".join(report) + "\n")
    return 1 if failures else 0


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    sys.exit(main(*sys.argv[1:]))
