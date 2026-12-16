#!/usr/bin/env python3
"""stand_test.py <stand.py> <styx-service> <add-on tree> <rendered boards> <state dir>: see stand.sh.

Calibrating in PhotonVision's page, as a person does, on the add-on: the camera shows render.py's chessboard views
(9 squares by 7, of 1 inch) in turn; Start Calibration, a snapshot at a time until 20 are taken, then End Calibration
(POST /api/calibration/end). The calibration is saved for the camera's mode, from every snapshot, each view's mean
error within 0.5 px of what leaving the lens out explains (below), fx and fy within 1% of the true camera's; and
nothing it reached is missing from the adapter.

A view's mean error is PhotonVision's own (createObservations): its corners reprojected by projectPoints with the
calibration's distortion as a 1 x n row, which OpenCV's Java reads as no distortion at all (see tests/lens). So on stock
as on the adapter it holds the lens's own bend as well as the fit: at most as far as the solved lens moves a point
over the boards' area. The replay (run.sh) holds the adapter's to stock's on the same boards.

This is the page's path. How close a solve comes to the true camera is the replay's gate (run.sh, compare.py): the
views the snapshots happen to catch bound it, so here it is recorded, with the Java's memory over the snapshots."""
import asyncio
import json
import os
import subprocess
import sys
import time
import urllib.request

import msgpack
import numpy as np
import websockets

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import compare  # noqa: E402

stand, styx, tree, boards, state = sys.argv[1:]
PORT = 5825
SNAPSHOTS = 20
MEAN_ERROR_PX = 0.5
FOCAL = 0.01
truth = json.load(open(boards + "/truth.json"))
failures = []


def check(ok, what):
    print(("ok    " if ok else "FAIL  ") + what, flush=True)
    if not ok:
        failures.append(what)


def log():
    try:
        return open(state + "/photonvision.log", errors="replace").read()
    except OSError:
        return ""


def rss_mib():
    """The PhotonVision Java's resident memory (this test runs in a PID namespace of its own)."""
    for pid in filter(str.isdigit, os.listdir("/proc")):
        try:
            cmd = open("/proc/%s/cmdline" % pid, "rb").read()
            if b"java" in cmd and b"photonvision" in cmd.lower():
                for line in open("/proc/%s/status" % pid):
                    if line.startswith("VmRSS:"):
                        return int(line.split()[1]) / 1024
        except OSError:
            continue
    return float("nan")


async def calibrate():
    async with websockets.connect("ws://127.0.0.1:%d/websocket_data" % PORT, max_size=None) as ws:
        camera, count = None, 0

        async def read(seconds):
            nonlocal camera, count
            end = time.time() + seconds
            while time.time() < end:
                try:
                    m = msgpack.unpackb(await asyncio.wait_for(ws.recv(), 0.2), strict_map_key=False)
                except asyncio.TimeoutError:
                    continue
                if m.get("cameraSettings"):
                    camera = m["cameraSettings"][0]
                if isinstance(m.get("calibrationData"), dict):
                    count = m["calibrationData"].get("count", count)

        while camera is None:
            await read(0.5)
        name = camera["uniqueName"]
        modes = camera.get("videoFormatList") or []
        mode = next((i for i, f in enumerate(modes) if (f.get("width"), f.get("height")) == (truth["width"], truth["height"])), 0)
        send = lambda key, value: ws.send(msgpack.packb({key: value, "cameraUniqueName": name}))
        await send("startPnpCalibration", {"count": 0, "minCount": 12, "hasEnough": False, "videoModeIndex": mode,
                                           "squareSizeIn": 1.0, "markerSizeIn": 0.75, "patternWidth": truth["boards"]["chessboard"][0],
                                           "patternHeight": truth["boards"]["chessboard"][1],
                                           "boardType": 0, "useOldPattern": False, "tagFamily": 0})
        await read(2)
        check(camera["currentPipelineIndex"] == -2, "Start Calibration is taken: pipeline %d" % camera["currentPipelineIndex"])
        start, rss = time.time(), [rss_mib()]
        while count < SNAPSHOTS and time.time() - start < 120:
            await send("takeCalibrationSnapshot", True)
            # A different view, at 15 frames a second through 13 pictures.
            await read(0.37)
            rss.append(rss_mib())
        check(count >= SNAPSHOTS, "and its snapshots find the board: %d taken in %.0f s" % (count, time.time() - start))
        print("record: the Java's memory over the snapshots, MiB: first %.0f, most %.0f, last %.0f" % (rss[0], max(rss), rss[-1]))
        req = urllib.request.Request("http://127.0.0.1:%d/api/calibration/end" % PORT, json.dumps({"cameraUniqueName": name}).encode(),
                                     {"Content-Type": "application/json"})
        try:
            with urllib.request.urlopen(req, timeout=300) as r:
                status, body = r.status, r.read().decode()
        except urllib.error.HTTPError as e:
            status, body = e.code, e.read().decode()
        check(status == 200, "End Calibration answers %d: %s" % (status, body[:120]))
        await read(3)
        return camera


p = subprocess.Popen([sys.executable, "-I", "-B", stand, boards + "/chessboard", "--styx", styx, "--tree", tree, "--state", state,
                      "--port", str(PORT), "--fps", "15"], stdout=subprocess.PIPE, text=True)
try:
    if not p.stdout.readline().startswith("stand: http"):
        sys.exit("calibration stand: the stand did not come up; see its logs in " + state)
    missing = log().count("is not provided")
    camera = asyncio.run(calibrate())
    cals = [c for c in camera.get("calibrations") or []
            if (c["resolution"]["width"], c["resolution"]["height"]) == (truth["width"], truth["height"]) and c.get("numSnapshots")]
    check(bool(cals), "and the camera has the page's calibration for %dx%d" % (truth["width"], truth["height"]))
    if cals:
        c = cals[-1]
        K, D = c["cameraIntrinsics"]["data"], c["distCoeffs"]["data"]
        seen = compare.hull(np.concatenate([np.array(v) for v in truth["corners"]["chessboard"]]))
        err = compare.map_error(truth, K, D, seen)
        errors = c.get("meanErrors") or []
        tk = truth["K"]
        # How far the solved lens moves a point over the boards' area: what leaving it out can add to a view's error.
        bend = compare.map_error({**truth, "K": [K[0:3], K[3:6], K[6:9]], "D": D}, K, [0.0] * len(D), seen)
        check(c["numSnapshots"] == SNAPSHOTS and len(errors) == SNAPSHOTS and max(errors) <= bend + MEAN_ERROR_PX,
              "from %d snapshots, each view's mean error at most %.3f px (the lens left out moves points up to %.3f px)"
              % (c["numSnapshots"], max(errors, default=float("nan")), bend))
        check(abs(K[0] / tk[0][0] - 1) <= FOCAL and abs(K[4] / tk[1][1] - 1) <= FOCAL,
              "fx %.1f and fy %.1f, the truth's %.1f and %.1f" % (K[0], K[4], tk[0][0], tk[1][1]))
        print("record: cx %.1f cy %.1f (the truth's %.1f %.1f); %.2f px from the true camera over the boards' area"
              % (K[2], K[5], tk[0][2], tk[1][2], err))
    check(log().count("is not provided") == missing, "and nothing calibrating reaches is missing from the adapter")
finally:
    p.terminate()
    p.wait(60)
print("calibration stand: " + ("FAIL" if failures else "PASS"))
sys.exit(bool(failures))
