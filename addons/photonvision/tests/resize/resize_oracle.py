"""The adapter's resize against OpenCV's: makes cases, runs the adapter's oracle test on them,
compares every output byte with cv2.resize(INTER_LINEAR). Usage: resize_oracle.py <work dir>
(run from the adapter crate; cargo through the caller's environment)."""
import os, subprocess, sys
import cv2
import numpy as np

work = sys.argv[1]
os.makedirs(work, exist_ok=True)
for f in os.listdir(work):
    os.remove(os.path.join(work, f))
rng = np.random.default_rng(7)
cases = []
for (w, h) in [(1280, 720), (1920, 1080), (640, 480), (1281, 721), (37, 23), (8, 8), (17, 3)]:
    for cn in (1, 3, 4):
        for div in (2, 3, 4, 6):
            cases.append((w, h, cn, w // div, h // div))
        cases.append((w, h, cn, w * 2 - 1, h + 5))  # up, uneven
        cases.append((w, h, cn, (w * 2) // 3, (h * 3) // 4))
for i, (w, h, cn, dw, dh) in enumerate(cases):
    if dw < 1 or dh < 1:
        continue
    img = rng.integers(0, 256, (h, w, cn), dtype=np.uint8)
    name = os.path.join(work, "c%03d" % i)
    open(name + ".in", "wb").write(img.tobytes())
    open(name + ".case", "w").write("%d %d %d %d %d %r %r\n" % (w, h, cn, dw, dh, dw / w, dh / h))
env = dict(os.environ, RESIZE_ORACLE=os.path.abspath(work))
r = subprocess.run(["cargo", "test", "--offline", "--locked", "--release", "--lib", "resize::tests::oracle_cases"], env=env,
                   capture_output=True, text=True)
if r.returncode:
    sys.exit("resize oracle: cargo test failed\n" + r.stdout[-2000:] + r.stderr[-2000:])
bad = 0
for i, (w, h, cn, dw, dh) in enumerate(cases):
    name = os.path.join(work, "c%03d" % i)
    if not os.path.exists(name + ".case"):
        continue
    img = np.frombuffer(open(name + ".in", "rb").read(), np.uint8).reshape(h, w, cn)
    want = cv2.resize(img, (dw, dh), interpolation=cv2.INTER_LINEAR).reshape(-1)
    got = np.frombuffer(open(name + ".out", "rb").read(), np.uint8)
    diff = np.nonzero(want != got)[0]
    if len(diff):
        bad += 1
        x = diff[0]
        print("MISMATCH %dx%dx%d -> %dx%d: %d of %d bytes, first at row %d value %d (col*cn %d), want %d got %d"
              % (w, h, cn, dw, dh, len(diff), want.size, x // (dw * cn), x % (dw * cn), x % (dw * cn), want[x], got[x]))
print("resize oracle: %d cases, %d differ from cv2 %s" % (len(cases), bad, cv2.__version__))
sys.exit(1 if bad else 0)
