#!/usr/bin/env python3
"""The add-on's replay, compared: PhotonVision's own AprilTag pipeline (tests/java Replay.java) run
from the release jar with its own natives ("stock") and from the add-on's payload ("adapter"), on
the same frames, against each other and against the truth.

  compare.py <out dir> <truth dir> <release jar>

Truth: tags rendered by the AprilTag library at their 2024 field poses through the LifeCam
calibration (the lab's apriltag-truth set). Stock meeting the truth is what shows the rendering's
conventions are the AprilTag library's; the adapter must meet it too.

Gate:
  - the legs are what they say: the adapter leg's OpenCV is the adapter, the stock leg's is not;
  - truth: stock and adapter each find every rendered tag, corners within 0.5 px (apriltag's
    +0.5 px origin removed), best pose within 2 cm + 1 % of range and 2 degrees, multi-tag field
    pose within 3 cm and 1 degree;
  - adapter against stock, every frame: the same tag ids but for the gaps in known-gaps.txt (a
    gap not listed, a tag only the adapter finds, or a listed gap that is gone fails), and a
    multi-tag result on the same frames where the ids are the same;
  - multi-tag: the adapter's field pose against OpenCV's own SQPNP (cv2, a PC-only oracle) on the
    adapter's corners and the object points PhotonVision builds: within 1 cm and 0.1 degree, or a
    fit as good as OpenCV's to 0.01 px reprojection RMS (two close tags leave a shallow minimum
    where solvers stop centimetres apart);
  - the streamed picture, 2D and 3D, every frame: it draws what stock draws; on the truth frames,
    all but 1 % of the pixels either draws are within 3 px of the same colour of the other's.
  - the ArUco pipeline (OpenCV's ArUco detector, 36h11): the adapter meets the truth as above (corners
    without apriltag's half pixel), and finds the tags stock does, corners within 0.1 px of stock's;
Recorded, not gated: corner and pose differences between the adapter (Eidos) and stock (apriltag)
on every frame, the decision margins, and which multi-tag solution each publishes.
"""
import gzip
import json
import math
import os
import sys
import zipfile

TRUTH_CORNER_PX = 0.5
# Both legs refine ArUco corners with cornerSubPix from nearly the same start: they land on the same point.
ARUCO_CORNER_PX = 0.1
TRUTH_POSE_M = 0.02
TRUTH_POSE_REL = 0.01
TRUTH_POSE_DEG = 2.0
TRUTH_MULTI_M = 0.03
TRUTH_MULTI_DEG = 1.0
FIELD = "org/wpilib/vision/apriltag/2024-crescendo.json"
TAG_SIZE = 0.1651


def load(path):
    out = {}
    with open(path) as fh:
        for line in fh:
            if line.strip():
                rec = json.loads(line)
                out[rec["frame"]] = rec
    return out


def qmul(a, b):
    w1, x1, y1, z1 = a
    w2, x2, y2, z2 = b
    return (w1 * w2 - x1 * x2 - y1 * y2 - z1 * z2, w1 * x2 + x1 * w2 + y1 * z2 - z1 * y2,
            w1 * y2 - x1 * z2 + y1 * w2 + z1 * x2, w1 * z2 + x1 * y2 - y1 * x2 + z1 * w2)


def angle_deg(qa, qb):
    """Rotation angle between two orientations [w,x,y,z]."""
    d = qmul((qa[0], -qa[1], -qa[2], -qa[3]), qb)
    n = math.sqrt(sum(c * c for c in d)) or 1.0
    return math.degrees(2 * math.acos(min(1.0, abs(d[0]) / n)))


def pose_diff(a, b):
    """(translation m, rotation deg, range of b m) between two [x,y,z,w,qx,qy,qz] poses."""
    return math.dist(a[:3], b[:3]), angle_deg(a[3:], b[3:]), math.sqrt(sum(c * c for c in b[:3]))


def corner_diff(a, b):
    return max(math.dist(a[2 * k:2 * k + 2], b[2 * k:2 * k + 2]) for k in range(4))


def pct(values, p):
    if not values:
        return float("nan")
    v = sorted(values)
    return v[min(len(v) - 1, int(round(p / 100 * (len(v) - 1))))]


def against_truth(truth, sources, origin=0.5):
    """Rows (source, frame, tag, corner px, pose m, pose deg) and the failures. `origin`: where the source's pixel
    centres are (apriltag's corners are half a pixel from the truth's, OpenCV's ArUco's are not)."""
    rows, failures = [], []
    for name, recs in sources.items():
        for frame, t in sorted(truth.items()):
            got = {x["id"]: x for x in recs.get(frame, {}).get("targets", [])}
            for tag in t["tags"]:
                g = got.get(tag["id"])
                if g is None:
                    failures.append(f"{name} misses tag {tag['id']} on {frame}")
                    continue
                corner = corner_diff([v - origin for v in g["corners"]], tag["corners"])
                dt, ang, rng = pose_diff(tag["cameraToTarget"], g["best"])
                rows.append((name, frame, tag["id"], corner, dt, ang))
                if corner > TRUTH_CORNER_PX:
                    failures.append(f"{name} {frame} tag {tag['id']} corners {corner:.2f} px off")
                if dt > TRUTH_POSE_M + TRUTH_POSE_REL * rng or ang > TRUTH_POSE_DEG:
                    failures.append(f"{name} {frame} tag {tag['id']} pose {dt:.3f} m / {ang:.1f} deg off")
            if len(t["tags"]) > 1:
                m = recs.get(frame, {}).get("multi")
                if not m:
                    failures.append(f"{name} {frame}: no multi-tag pose")
                    continue
                dt, ang, _ = pose_diff(t["camera"], m["pose"])
                rows.append((name, frame, "multi", float("nan"), dt, ang))
                if dt > TRUTH_MULTI_M or ang > TRUTH_MULTI_DEG:
                    failures.append(f"{name} {frame} multi-tag {dt:.3f} m / {ang:.2f} deg off")
    return rows, failures


def aruco_view(recs):
    """The ArUco pipeline's results of each frame, as the AprilTag pipeline's are kept."""
    return {f: {"frame": f, "targets": r.get("aruco", []), "multi": r.get("arucoMulti")} for f, r in recs.items()}


def known_gaps(path):
    gaps = set()
    with open(path) as fh:
        for line in fh:
            if line.strip() and not line.startswith("#"):
                frame, tag = line.split()[:2]
                gaps.add((frame, int(tag)))
    return gaps


def against_stock(stock, adapter, gaps):
    """Per-frame differences of the adapter against stock, the recall gaps seen, and the failures."""
    out = dict(corner=[], dt=[], rel=[], dang=[], multi_dt=[], multi_ang=[])
    failures, seen = [], set()
    for frame in sorted(set(stock) | set(adapter)):
        s, a = stock.get(frame), adapter.get(frame)
        if s is None or a is None:
            failures.append(f"{frame} replayed by one leg only")
            continue
        ts = {t["id"]: t for t in s["targets"]}
        ta = {t["id"]: t for t in a["targets"]}
        for i in sorted(set(ts) - set(ta)):
            seen.add((frame, i))
            if (frame, i) not in gaps:
                failures.append(f"{frame}: tag {i} found by stock only (not in known-gaps.txt)")
        for i in sorted(set(ta) - set(ts)):
            failures.append(f"{frame}: tag {i} found by the adapter only")
        for i in set(ts) & set(ta):
            out["corner"].append(corner_diff(ts[i]["corners"], ta[i]["corners"]))
            dt, ang, rng = pose_diff(ts[i]["best"], ta[i]["best"])
            out["dt"].append(dt)
            out["rel"].append(100 * dt / rng if rng else 0.0)
            out["dang"].append(ang)
        ms, ma = s.get("multi"), a.get("multi")
        if set(ts) != set(ta):
            continue  # the gap is reported above; the multi-tag inputs differ
        if (ms is None) != (ma is None):
            failures.append(f"{frame}: multi-tag result from {'stock' if ms else 'the adapter'} only")
        elif ms and ma:
            dt, ang, _ = pose_diff(ms["pose"], ma["pose"])
            out["multi_dt"].append(dt)
            out["multi_ang"].append(ang)
    for frame, i in sorted(gaps - seen):
        failures.append(f"known gap {frame} tag {i} is gone: drop it from known-gaps.txt")
    return out, sorted(seen), failures


def cv2_multi(adapter, field, calibration):
    """Per frame with a multi-tag result: (translation m, rotation deg, adapter RMS px, OpenCV RMS
    px) between the adapter's field pose and OpenCV's SQPNP on the adapter's own corners. None
    without cv2."""
    try:
        import cv2
        import numpy as np
    except ImportError:
        return None
    tags = {t["ID"]: t["pose"] for t in field["tags"]}
    K = np.array(calibration["cameraIntrinsics"]["data"]).reshape(3, 3)
    D = np.array(calibration["distCoeffs"]["data"])
    h = TAG_SIZE / 2
    verts = [(0, -h, -h), (0, h, -h), (0, h, h), (0, -h, h)]  # TargetModel's AprilTag order

    def rot(q):
        w, x, y, z = q
        return np.array([[1 - 2 * (y * y + z * z), 2 * (x * y - z * w), 2 * (x * z + y * w)],
                         [2 * (x * y + z * w), 1 - 2 * (x * x + z * z), 2 * (y * z - x * w)],
                         [2 * (x * z - y * w), 2 * (y * z + x * w), 1 - 2 * (x * x + y * y)]])

    result = {}
    for frame, rec in adapter.items():
        m = rec.get("multi")
        if not m:
            continue
        corners = {t["id"]: t["corners"] for t in rec["targets"]}
        obj, img = [], []
        for i in m["ids"]:
            fp = tags[i]
            q = fp["rotation"]["quaternion"]
            r = rot((q["W"], q["X"], q["Y"], q["Z"]))
            t = np.array([fp["translation"][k] for k in "xyz"])
            for k, v in enumerate(verts):
                p = r @ np.array(v) + t
                obj.append((-p[1], -p[2], p[0]))  # NWU -> EDN, as OpenCVHelp.translationToTvec
                img.append(corners[i][2 * k:2 * k + 2])
        obj, img = np.array(obj, float), np.array(img, float)
        ok, rvecs, tvecs, _ = cv2.solvePnPGeneric(obj, img, K, D, flags=cv2.SOLVEPNP_SQPNP)
        if not ok:
            result[frame] = (float("inf"),) * 4
            continue
        R, _ = cv2.Rodrigues(rvecs[0])
        c = -R.T @ tvecs[0].reshape(3)
        centre = np.array([c[2], -c[0], -c[1]])
        fwd = R.T @ np.array([0, 0, 1.0])
        fwd = np.array([fwd[2], -fwd[0], -fwd[1]])
        down = R.T @ np.array([0, 1.0, 0])
        down = np.array([down[2], -down[0], -down[1]])
        ra = rot(m["pose"][3:])
        ang = max(math.degrees(math.acos(max(-1.0, min(1.0, float(a @ b)))))
                  for a, b in ((fwd, ra @ np.array([1.0, 0, 0])), (down, ra @ np.array([0, 0, -1.0]))))

        def reproj(rvec, tvec):
            proj, _ = cv2.projectPoints(obj, rvec, tvec, K, D)
            return math.sqrt(float(((proj.reshape(-1, 2) - img) ** 2).sum()) / (2 * len(img)))

        ta = np.array(m["pose"][:3])
        edn = np.array([[0, -1.0, 0], [0, 0, -1.0], [1.0, 0, 0]])
        r_cam = edn @ ra.T @ edn.T
        t_cam = -r_cam @ (edn @ ta)
        result[frame] = (float(np.linalg.norm(centre - ta)), ang,
                         reproj(cv2.Rodrigues(r_cam)[0], t_cam), reproj(rvecs[0], tvecs[0]))
    return result


def row(name, values, unit, fmt="%.4f"):
    if not values:
        return "| %s | - | - | - | %s |" % (name, unit)
    return "| %s | %s | %s | %s | %s |" % (name, fmt % pct(values, 50), fmt % pct(values, 95), fmt % max(values), unit)


def pictures(out, truth, adapter, stock):
    """What each leg drew on the streamed pictures: the report's lines, and what fails."""
    import cv2
    import numpy as np
    report, failures = [], []
    for kind in ("2d", "3d"):
        worst, frames = 0.0, 0
        for frame in sorted(adapter):
            a, s = (np.frombuffer(gzip.open(f"{out}/{leg}-{frame}.{kind}.gz").read(), np.uint8) for leg in ("adapter", "stock"))
            tagged = bool(adapter[frame]["targets"])
            if tagged != bool(a.any()):
                failures.append(f"{frame}: the {kind} picture has {'no' if tagged else 'a'} drawing on it")
            if tagged and bool(stock[frame]["targets"]) and not s.any():
                failures.append(f"{frame}: stock drew nothing in {kind}; this check is blind")
            if frame not in truth:
                continue
            frames += 1
            width = 1280
            a, s = a.reshape(-1, width), s.reshape(-1, width)
            near = np.ones((7, 7), np.uint8)
            for x, y in ((a, s), (s, a)):
                far = sum(int(((x == c) & (cv2.dilate((y == c).astype(np.uint8), near) == 0)).sum()) for c in np.unique(x[x > 0]))
                worst = max(worst, far / max(1, int((x > 0).sum())))
        report.append(f"The {kind} picture, {frames} truth frames: at most {100 * worst:.2f} % of what either drew is over 3 px from the other's.")
        if worst > 0.01 or not frames:
            failures.append(f"the {kind} picture's drawing differs from stock's")
    return report, failures


def main(out, truth_dir, release_jar):
    stock = load(f"{out}/stock.jsonl")
    adapter = load(f"{out}/adapter.jsonl")
    truth = load(f"{truth_dir}/truth.jsonl")
    calibration = json.load(open(f"{truth_dir}/lifecam_1280.json"))
    with zipfile.ZipFile(release_jar) as z:
        field = json.loads(z.read(FIELD))
    failures = []

    legs = {leg: open(f"{out}/{leg}.opencv.txt").read().strip() for leg in ("stock", "adapter")}
    if not legs["adapter"].startswith("HeliOS adapter"):
        failures.append("the adapter leg did not run on the adapter: " + legs["adapter"])
    if legs["stock"].startswith("HeliOS adapter"):
        failures.append("the stock leg ran on the adapter")

    n_targets = sum(len(r["targets"]) for r in adapter.values())
    n_multi = sum(1 for r in adapter.values() if r.get("multi"))
    report = [f"# Replay through PhotonVision's own Java: {len(adapter)} frames, {n_targets} tags, "
              f"{n_multi} multi-tag results (adapter)", ""]

    vs, seen, f = against_stock(stock, adapter, known_gaps(os.path.join(os.path.dirname(__file__), "known-gaps.txt")))
    failures += f
    report += ["### Adapter against stock (gate: tag ids and multi-tag presence; the rest recorded)", "",
               "| Quantity | Median | P95 | Max | Unit |", "|---|---|---|---|---|",
               row("corner offset (worst of 4)", vs["corner"], "px"),
               row("best pose translation", vs["dt"], "m"),
               row("best pose translation / range", vs["rel"], "%", "%.3f"),
               row("best pose rotation", vs["dang"], "deg"),
               row("multi-tag translation", vs["multi_dt"], "m"),
               row("multi-tag rotation", vs["multi_ang"], "deg"), ""]
    report += [f"- {x}" for x in f]
    report += [f"- recall gap (known-gaps.txt): {fr} tag {i}, found by stock only" for fr, i in seen]

    margins = []
    for frame, rec in adapter.items():
        sm = {d["id"]: d["margin"] for d in stock.get(frame, {}).get("detections", [])}
        margins += [(sm[d["id"]], d["margin"]) for d in rec.get("detections", []) if d["id"] in sm]
    if margins:
        diffs = [abs(s - a) for s, a in margins]
        report += ["", f"Decision margin, {len(margins)} detections: median |stock - adapter| {pct(diffs, 50):.2f}, "
                   f"P95 {pct(diffs, 95):.2f}; stock median {pct([s for s, _ in margins], 50):.1f}, "
                   f"adapter median {pct([a for _, a in margins], 50):.1f}."]

    lines, f = pictures(out, truth, adapter, stock)
    failures += f
    report += ["", "### The streamed picture (gate)", ""] + lines

    rows, f = against_truth(truth, {"stock": stock, "adapter": adapter})
    failures += f
    report += ["", "### Against the truth", "", "| Source | Frame | Tag | Corners (px) | Pose (m) | Pose (deg) |",
               "|---|---|---|---|---|---|"]
    report += ["| %s | %s | %s | %.3f | %.4f | %.3f |" % r for r in rows]
    if any(x.startswith("stock") for x in f):
        report += ["", "Stock PhotonVision does not meet the truth: the rendering, not the code under test, is wrong."]

    # PhotonVision's ArUco pipeline: OpenCV's ArUco detector (stock) against Eidos's (adapter).
    sa, aa = aruco_view(stock), aruco_view(adapter)
    rows, f = against_truth(truth, {"stock ArUco": sa, "adapter ArUco": aa}, origin=0.0)
    failures += [x for x in f if x.startswith("adapter")]
    report += ["", "### ArUco pipeline against the truth (gate: the adapter; stock recorded)", "",
               "| Source | Frame | Tag | Corners (px) | Pose (m) | Pose (deg) |", "|---|---|---|---|---|---|"]
    report += ["| %s | %s | %s | %.3f | %.4f | %.3f |" % r for r in rows]
    report += [f"- {x}" for x in f]
    vs, seen, f = against_stock(sa, aa, set())
    only_stock = [x for x in f if "stock only" in x]
    only_adapter = [x for x in f if "adapter only" in x]
    failures += ["ArUco " + x for x in only_stock + only_adapter]
    if max(vs["corner"], default=0.0) > ARUCO_CORNER_PX:
        failures.append(f"ArUco corners {max(vs['corner']):.3f} px from stock's")
    report += ["", f"### ArUco pipeline, adapter against stock (gate: the same tags, corners within {ARUCO_CORNER_PX} px)", "",
               f"Tags: stock {sum(len(r['targets']) for r in sa.values())}, adapter {sum(len(r['targets']) for r in aa.values())}; "
               f"{len(only_stock)} found by stock only, {len(only_adapter)} by the adapter only.", "",
               "| Quantity | Median | P95 | Max | Unit |", "|---|---|---|---|---|",
               row("corner offset (worst of 4)", vs["corner"], "px"),
               row("best pose translation", vs["dt"], "m"),
               row("best pose rotation", vs["dang"], "deg"),
               row("multi-tag translation", vs["multi_dt"], "m"),
               row("multi-tag rotation", vs["multi_ang"], "deg"), ""]
    report += [f"- {x}" for x in f]

    oracle = cv2_multi(adapter, field, calibration)
    if oracle is None:
        failures.append("multi-tag oracle (cv2) did not run")
    else:
        report += ["", "### Adapter multi-tag against OpenCV's SQPNP on the adapter's corners (gate)", "",
                   "| Frame | Translation (m) | Rotation (deg) | RMS adapter (px) | RMS OpenCV (px) |",
                   "|---|---|---|---|---|"]
        report += ["| %s | %.6f | %.4f | %.4f | %.4f |" % (fr, *oracle[fr]) for fr in sorted(oracle)]
        bad = [fr for fr, (d, a, ours, theirs) in oracle.items() if (d > 0.01 or a > 0.1) and ours > theirs + 0.01]
        if bad:
            failures.append("multi-tag differs from OpenCV's SQPNP on " + ", ".join(sorted(bad)))

    report += ["", "REPLAY " + ("PASS" if not failures else "FAIL: " + "; ".join(failures))]
    text = "\n".join(report)
    with open(f"{out}/report.md", "w") as fh:
        fh.write(text + "\n")
    print(text)
    return 1 if failures else 0


if __name__ == "__main__":
    if len(sys.argv) != 4 or not os.path.isdir(sys.argv[1]):
        sys.exit(__doc__)
    sys.exit(main(*sys.argv[1:]))
