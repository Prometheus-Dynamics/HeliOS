#!/usr/bin/env python3
"""guard_test.py <stand.py> <styx-service> <add-on tree> <png folder of tags> <state dir>: see run.sh.

What PhotonVision offers and the add-on lacks is refused, and the camera goes on finding tags (start/java/.../Guard.java):
each type the add-on lacks, as a change of type and as a new pipeline; Focus Mode. ArUco and Calibration are taken. Then a camera saved on
types it lacks, as one from before the guard or an imported stock export would be: it starts on AprilTag pipelines,
finds tags, and PhotonVision's log names what was changed."""
import asyncio
import json
import os
import sqlite3
import subprocess
import sys
import time

import msgpack
import websockets

stand, styx, tree, frames, base = sys.argv[1:]
PORT = 5824
failures = []
# PhotonVision's base indexes (PipelineType), as its websocket takes them.
REFLECTIVE, COLORED_SHAPE, APRILTAG, ARUCO, OBJECT_DETECTION = 0, 1, 2, 3, 4
CALIBRATION = {"count": 0, "minCount": 10, "hasEnough": False, "videoModeIndex": 0, "squareSizeIn": 1.0, "markerSizeIn": 0.75,
               "patternWidth": 8, "patternHeight": 8, "boardType": 1, "useOldPattern": False, "tagFamily": 0}


def check(ok, what):
    print(("ok    " if ok else "FAIL  ") + what, flush=True)
    if not ok:
        failures.append(what)


def log(state):
    try:
        return open(state + "/photonvision.log", errors="replace").read()
    except OSError:
        return ""


async def watch(seconds, send=()):
    """Sends `send` as the page does, then for `seconds`: (results with a tag, results, the camera as last told)."""
    async with websockets.connect("ws://127.0.0.1:%d/websocket_data" % PORT, max_size=None) as ws:
        camera = None
        while camera is None:
            camera = (msgpack.unpackb(await ws.recv(), strict_map_key=False).get("cameraSettings") or [None])[0]
        for key, value in send:
            await ws.send(msgpack.packb({key: value, "cameraUniqueName": camera["uniqueName"]}))
        tagged = results = 0
        end = time.time() + seconds
        while time.time() < end:
            try:
                m = msgpack.unpackb(await asyncio.wait_for(ws.recv(), 0.5), strict_map_key=False)
            except asyncio.TimeoutError:
                continue
            if m.get("cameraSettings"):
                camera = m["cameraSettings"][0]
            for r in (m.get("updatePipelineResult") or {}).values():
                results += 1
                tagged += bool(r.get("targets"))
        return tagged, results, camera


def kind(camera):
    """The camera's current pipeline type, by the page's numbering, and its pipelines' names."""
    return camera["currentPipelineSettings"]["pipelineType"], list(camera.get("pipelineNicknames") or [])


def up(state):
    p = subprocess.Popen([sys.executable, "-I", "-B", stand, frames, "--styx", styx, "--tree", tree, "--state", state, "--port", str(PORT), "--fps", "15"],
                         stdout=subprocess.PIPE, text=True)
    if not p.stdout.readline().startswith("stand: http"):
        p.terminate()
        p.wait(60)
        sys.exit("guard: the stand did not come up; see its logs in " + state)
    return p


def down(p):
    p.terminate()
    p.wait(60)


state = base + "/camera"
p = up(state)
try:
    tagged, results, camera = asyncio.run(watch(4))
    before = kind(camera)
    check(tagged >= 20, "the camera finds tags: %d of %d results" % (tagged, results))
    for what, send, says in (
        ("Reflective", [("pipelineType", REFLECTIVE)], "Reflective is not on HeliOS yet"),
        ("Colored Shape", [("pipelineType", COLORED_SHAPE)], "Colored Shape is not on HeliOS yet"),
        ("Object Detection", [("pipelineType", OBJECT_DETECTION)], "Object Detection is not on HeliOS yet"),
        # addNewPipeline counts from FocusCamera, three before Reflective, as PhotonVision's DataSocketHandler adds three.
        ("a new Reflective pipeline", [("addNewPipeline", ["shapes", REFLECTIVE])], "Reflective is not on HeliOS yet"),
        ("Focus Mode", [("currentPipeline", -3)], "Focus Mode is not on HeliOS yet"),
    ):
        said = log(state).count(says)
        tagged, results, camera = asyncio.run(watch(4, send))
        check(kind(camera) == before, "%s is refused: the camera is as it was %s" % (what, kind(camera)))
        check(tagged >= 20, "and it goes on finding tags: %d of %d results" % (tagged, results))
        check(log(state).count(says) > said, "and PhotonVision's log says \"%s\"" % says)
    # ArUco works: PhotonVision's ArUco pipeline (OpenCV's ArUco detector, here Eidos's) finds the 36h11 tags, 2D and
    # 3D, and nothing it reaches is missing. The page numbers it one after AprilTag.
    missing = log(state).count("is not provided")
    tagged, results, camera = asyncio.run(watch(4, [("pipelineType", ARUCO)]))
    check(kind(camera)[0] == before[0] + 1 and tagged >= 20, "ArUco is taken, and finds tags: %d of %d results %s" % (tagged, results, kind(camera)))
    tagged, results, camera = asyncio.run(watch(4, [("changePipelineSetting", {"solvePNPEnabled": True, "cameraUniqueName": camera["uniqueName"]})]))
    check(tagged >= 20, "and in 3D: %d of %d results" % (tagged, results))
    tagged, results, camera = asyncio.run(watch(4, [("pipelineType", APRILTAG)]))
    check(kind(camera) == before and tagged >= 20, "and back to AprilTag: %d of %d results" % (tagged, results))
    asyncio.run(watch(2, [("addNewPipeline", ["markers", ARUCO])]))
    tagged, results, camera = asyncio.run(watch(4, [("currentPipeline", 1)]))
    check(kind(camera) == (before[0] + 1, before[1] + ["markers"]) and tagged >= 20,
          "a new ArUco pipeline is taken, and finds tags: %d of %d results %s" % (tagged, results, kind(camera)))
    tagged, results, camera = asyncio.run(watch(4, [("deleteCurrentPipeline", {})]))
    check(kind(camera) == before, "and is deleted %s" % (kind(camera),))
    check(log(state).count("is not provided") == missing, "and nothing ArUco reaches is missing from the adapter")
    # Calibration is taken (tests/calibration has it calibrate): the camera goes into it, and back to its pipeline.
    tagged, results, camera = asyncio.run(watch(4, [("startPnpCalibration", CALIBRATION), ("takeCalibrationSnapshot", True)]))
    # As with Driver Mode below, the first result or two may be from before the switch.
    check(camera["currentPipelineIndex"] == -2 and results >= 20 and tagged <= 2,
          "Start Calibration is taken: pipeline %d, %d of %d results with a tag"
          % (camera["currentPipelineIndex"], tagged, results))
    tagged, results, camera = asyncio.run(watch(4, [("currentPipeline", 0)]))
    check(kind(camera) == before and tagged >= 20, "and back to its pipeline, tags: %d of %d results" % (tagged, results))
    check(log(state).count("is not provided") == missing, "and nothing Calibration reaches is missing from the adapter")
    tagged, results, camera = asyncio.run(watch(4, [("driverMode", True)]))
    # The first result or two may be from before the switch.
    check(results >= 20 and tagged <= 2, "Driver Mode is not refused: %d results, %d with a tag" % (results, tagged))
    tagged, results, camera = asyncio.run(watch(4, [("driverMode", False)]))
    check(tagged >= 20 and kind(camera) == before, "and off again, tags: %d of %d results" % (tagged, results))
finally:
    down(p)

# Saved on a type the add-on lacks, and in Focus Mode: the camera's first pipeline Reflective, and an ArUco one after
# it, which is kept.
db = sqlite3.connect(state + "/pv/photonvision_config/photon.sqlite")
unique, config = db.execute("select unique_name, config_json from cameras").fetchone()
config = json.loads(config)
first = config["pipelineSettings"][0]
config["pipelineSettings"] = [
    dict(first, type="ReflectivePipelineSettings", pipelineType="Reflective", pipelineNickname="Reef shapes"),
    dict(first, type="ArucoPipelineSettings", pipelineType="Aruco", pipelineIndex=1, pipelineNickname="Markers"),
]
# Left in Focus Mode: PhotonVision would start in it again.
config["currentPipelineIndex"] = -3
db.execute("update cameras set config_json = ? where unique_name = ?", (json.dumps(config), unique))
db.commit()
db.close()
p = up(state)
try:
    tagged, results, camera = asyncio.run(watch(4))
    check(tagged >= 20, "a camera saved in Focus Mode, on Reflective and ArUco, finds tags: %d of %d results" % (tagged, results))
    check(kind(camera) == (before[0], ["Reef shapes", "Markers"]), "on an AprilTag pipeline of the same name: %s" % (kind(camera),))
    said = [l for l in log(state).splitlines() if "changed at the start" in l]
    check(bool(said) and all(w in said[-1] for w in ("Reef shapes", "Reflective", "was in Focus Mode")) and "Markers" not in said[-1],
          "and PhotonVision's log names it, and not the ArUco one: %s" % (said[-1][-160:] if said else "nothing"))
    tagged, results, camera = asyncio.run(watch(4, [("currentPipeline", 1)]))
    check(kind(camera)[0] == before[0] + 1 and tagged >= 20, "the ArUco one finds tags too: %d of %d results" % (tagged, results))
finally:
    down(p)
print("guard: " + ("FAIL" if failures else "PASS"))
sys.exit(bool(failures))
