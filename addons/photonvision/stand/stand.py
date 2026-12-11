#!/usr/bin/env python3
"""PhotonVision's page under the add-on on a PC, its camera a folder of PNG frames that Styx's test camera replays:
tags boxed in the stream, with their 3D poses. stand/README.md is the recipe.

  stand.py <png folder> --styx <styx-service> --tree <add-on tree> --state <dir> [--port 5801] [--fps 30] [--fov 54]

It stays until Ctrl-C or SIGTERM and then stops both. The first run in <dir> sets PhotonVision up as a person would:
the camera activated, its lens calibration imported (a plain lens, --fov degrees from top to bottom), 3D on."""
import argparse
import asyncio
import glob
import json
import math
import os
import signal
import struct
import subprocess
import sys
import time
import urllib.error
import urllib.request

import msgpack
import websockets

ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
ap.add_argument("frames")
for need in ("styx", "tree", "state"):
    ap.add_argument("--" + need, required=True)
ap.add_argument("--port", type=int, default=5801)
ap.add_argument("--fps", type=float, default=30)
ap.add_argument("--fov", type=float, default=54)
ap.add_argument("--camera", choices=("usb", "ribbon"), default="usb", help="whose exposure control the camera has")
a = ap.parse_args()
frames, state = os.path.abspath(a.frames), os.path.abspath(a.state)
pngs = sorted(glob.glob(frames + "/*.png"))
if not pngs:
    sys.exit("stand: no PNG in " + frames)
with open(pngs[0], "rb") as fh:
    W, H = struct.unpack(">II", fh.read(24)[16:])
os.makedirs(state + "/pv", exist_ok=True)
PAGE = "127.0.0.1:%d" % a.port
children = []


def child(name, argv, env=None):
    log = open("%s/%s.log" % (state, name), "wb")
    p = subprocess.Popen(argv, env=dict(os.environ, **(env or {})), stdout=log, stderr=log, stdin=subprocess.DEVNULL)
    children.append((name, p))


def stop(*_):
    for _, p in reversed(children):
        p.terminate()
    for _, p in children:
        try:
            p.wait(20)
        except subprocess.TimeoutExpired:
            p.kill()
    sys.exit(0 if _ else 1)


def until(what, why, wait):
    end = time.time() + wait
    while time.time() < end:
        if what():
            return
        for name, p in children:
            if p.poll() is not None:
                print("stand: %s ended (%s); see %s/%s.log" % (name, p.returncode, state, name), file=sys.stderr)
                stop()
        time.sleep(0.2)
    print("stand: " + why, file=sys.stderr)
    stop()


def page_up():
    try:
        return urllib.request.urlopen("http://%s/" % PAGE, timeout=5).status == 200
    except OSError:
        return False


def post(path, body):
    urllib.request.urlopen(urllib.request.Request("http://%s/api/%s" % (PAGE, path), json.dumps(body).encode(), {"Content-Type": "application/json"}), timeout=20)


async def set_up():
    seen = {}

    async def look(ws, done, why):
        end = time.time() + 60
        while time.time() < end:
            try:
                seen.update(msgpack.unpackb(await asyncio.wait_for(ws.recv(), 1), strict_map_key=False))
            except asyncio.TimeoutError:
                pass
            if done():
                return
        sys.exit("stand: " + why)

    async with websockets.connect("ws://%s/websocket_data" % PAGE, max_size=None) as ws:
        cameras = lambda: seen.get("cameraSettings") or []
        new = lambda: [c for c in (seen.get("visionSourceManager") or {}).get("allConnectedCameras", [])]
        await look(ws, lambda: [c for c in cameras() if c.get("isConnected", True)] or new(), "PhotonVision finds no camera")
        if not cameras():
            try:
                post("utils/assignUnmatchedCamera", {"cameraInfo": new()[0]})
            except urllib.error.HTTPError as e:
                # A saved camera's module came up between the look and the post: PhotonVision answers 404, the camera
                # being in use already.
                if e.code != 404:
                    raise
            await look(ws, cameras, "the camera was not activated")
        cam = cameras()[0]
        name = cam["uniqueName"]
        if not cam.get("calibrations"):
            f = H / 2 / math.tan(math.radians(a.fov) / 2)
            mat = lambda rows, cols, data: {"rows": rows, "cols": cols, "type": 6, "data": data}
            post("calibration/importFromData", {"cameraUniqueName": name, "calibration": {
                "resolution": {"width": W, "height": H}, "cameraIntrinsics": mat(3, 3, [f, 0, W / 2, 0, f, H / 2, 0, 0, 1]),
                "distCoeffs": mat(1, 5, [0] * 5), "calobjectWarp": [], "observations": [],
                "calobjectSize": {"width": 0, "height": 0}, "calobjectSpacing": 0, "lensmodel": "LENSMODEL_OPENCV"}})
            await look(ws, lambda: cameras() and cameras()[0].get("calibrations"), "the calibration was not taken")
        await ws.send(msgpack.packb({"changePipelineSetting": {"solvePNPEnabled": True, "cameraUniqueName": name}}))
        await asyncio.sleep(1)


signal.signal(signal.SIGTERM, stop)
signal.signal(signal.SIGINT, stop)
control = state + "/control.sock"
if os.path.exists(control):
    os.unlink(control)
with open(state + "/service.toml", "w") as fh:
    # No scan of this PC's own cameras: the one camera is the recording, with a camera's exposure control and gain.
    fh.write("""socket_dir = "%s"
backends = ["libcamera"]
cameras = ["field"]
[camera.field]
replay = "%s"
replay_repeat = true
fps_milli = %d
[[camera.field.replay_device.control]]
control = "exposure"
min = 100
max = 500000
step = 100
auto = true
""" % (state, frames, a.fps * 1000))
    if a.camera == "usb":
        fh.write("""[[camera.field.replay_device.device_control]]
id = 0x009a0902
name = "Exposure Time, Absolute"
kind = "integer"
min = 1
max = 5000
step = 1
default = 157
standard = "exposure"
[[camera.field.replay_device.device_control]]
id = 0x00980913
name = "Gain"
kind = "integer"
min = 0
max = 80
step = 1
default = 16
""")
    else:
        fh.write("""[[camera.field.replay_device.control]]
control = "gain"
min = 1000
max = 15938
step = 1
auto = true
""")
child("styx", [a.styx, state + "/service.toml"])
until(lambda: os.path.exists(control), "Styx's service gave no control socket", 20)
# Nothing PhotonVision runs reaches this PC's power, whatever is pressed on its page.
guarded = os.path.join(os.path.dirname(os.path.abspath(__file__)), "guarded.sh")
child("photonvision", [guarded, state + "/power.log", os.path.abspath(a.tree) + "/bin/start"],
      {"HELIOS_TREE": os.path.abspath(a.tree), "HELIOS_STATE": state + "/pv", "HELIOS_CLAIM_WEB": str(a.port), "PV_STYX_CONTROL": control})
until(page_up, "PhotonVision's page did not come up", 150)
try:
    asyncio.run(set_up())
except BaseException as e:
    print("stand: setting PhotonVision up: %s" % e, file=sys.stderr)
    stop()
print("stand: http://%s/#/dashboard" % PAGE, flush=True)
until(lambda: False, "", float("inf"))
