"""The adapter's drawing against OpenCV's: the calls PhotonVision makes, drawn by the adapter's oracle test and by
cv2, must differ only within a pixel of an edge (but for two pixels: cv2's corners). Usage: draw_oracle.py <work dir>
(run from the adapter crate; cargo through the caller's environment)."""
import os, subprocess, sys
import cv2
import numpy as np

work = sys.argv[1]
os.makedirs(work, exist_ok=True)
rng = np.random.default_rng(7)
COLOR = (10, 200, 90)
W, H = 320, 200
cases = []
for thickness in (1, 2, 3, 4, 7):
    for _ in range(12):
        cases.append(("line", thickness, tuple((10 + rng.random(4) * [W - 20, H - 20, W - 20, H - 20]).round(2).tolist())))
    cases += [("line", thickness, p) for p in ((10, 50, 300, 50), (60, 10, 60, 190), (10, 10, 190, 190), (33, 33, 33, 33))]
    cases += [("rectangle", thickness, (20, 30, 200, 150)), ("circle", thickness, (160, 100, 40)),
              ("contour", thickness, (40, 40, 200, 60, 180, 170, 30, 150))]
    for scale in (0.5, 1.0, 2.1):
        cases += [("text", thickness, (10, 120, scale, t)) for t in ("0123456789", "Lost Camera?", "x9!~")]
OFF = len(cases)  # what reaches off the picture: cv2 rounds where it cuts a line there, so two pixels
for thickness in (1, 2, 3, 4, 7):
    for _ in range(12):
        cases.append(("line", thickness, tuple(int(x) for x in rng.uniform(-40, 1, 4) + [W, H, W, H] * rng.random(4))))
    cases += [("circle", thickness, (300, 190, 60)), ("contour", thickness, (-20, 40, 350, 20, 100, 300))]
ON = len(cases)
cases += [("rectangle", -1, (20, 30, 200, 150)), ("circle", -1, (160, 100, 40)), ("circle", 2, (160, 100, 2))]


def want(kind, thickness, p, cn):
    img = np.zeros((H, W, cn), np.uint8)
    color = COLOR if cn == 3 else COLOR[:1]
    if kind == "line":
        cv2.line(img, (int(p[0]), int(p[1])), (int(p[2]), int(p[3])), color, thickness)
    elif kind == "rectangle":
        cv2.rectangle(img, p[:2], p[2:], color, thickness)
    elif kind == "circle":
        cv2.circle(img, p[:2], p[2], color, thickness)
    elif kind == "contour":
        cv2.drawContours(img, [np.array(p, np.int32).reshape(-1, 1, 2)], -1, color, thickness)
    else:
        cv2.putText(img, p[3], p[:2], 0, p[2], color, thickness)
    return img


CN = [3 if i % 4 else 1 for i in range(len(cases))]
with open(os.path.join(work, "cases"), "w") as fh:
    for (kind, thickness, p), cn in zip(cases, CN):
        fh.write("%s %d %d %d %d %s\n" % (kind, W, H, cn, thickness, " ".join(str(x) for x in p)))
r = subprocess.run(["cargo", "test", "--offline", "--locked", "--lib", "draw::tests::oracle_cases"],
                   env=dict(os.environ, DRAW_ORACLE=os.path.abspath(work)), capture_output=True, text=True)
if r.returncode:
    sys.exit("draw oracle: cargo test failed\n" + r.stdout[-2000:] + r.stderr[-2000:])
bad, off, drawn = 0, 0, 0
for i, ((kind, thickness, p), cn) in enumerate(zip(cases, CN)):
    cv = want(kind, thickness, p, cn)
    ours = np.fromfile(os.path.join(work, "%d.out" % i), np.uint8).reshape(H, W, cn)
    a, b = (x.any(axis=2).astype(np.uint8) for x in (cv, ours))
    colour = ours[b > 0]
    around = np.ones((5, 5) if OFF <= i < ON else (3, 3), np.uint8)
    wrong = [] if not len(colour) or (colour == COLOR[:cn]).all() else ["another colour"]
    if (b & ~cv2.dilate(a, around) & 1).sum() > 2:
        wrong.append("more than a pixel outside cv2's")
    if (a & ~cv2.dilate(b, around) & 1).sum() > 2:
        wrong.append("more than a pixel of cv2's missing")
    off += int((a != b).sum())
    drawn += int(a.sum())
    if wrong:
        bad += 1
        print("MISMATCH %s thickness %d %s: %s" % (kind, thickness, p, ", ".join(wrong)))
print("draw oracle: %d cases, %d differ from cv2 %s by more than a pixel; %.1f%% as many pixels differ as it draws"
      % (len(cases), bad, cv2.__version__, 100.0 * off / drawn))
sys.exit(1 if bad else 0)
