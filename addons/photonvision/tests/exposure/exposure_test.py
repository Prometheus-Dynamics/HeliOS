#!/usr/bin/env python3
"""exposure_test.py <stand.py> <styx-service> <add-on tree> <png folder> <state dir>: see run.sh.

PhotonVision counts a camera's exposure in 100 us, Styx in us: each value set on PhotonVision's page
must be in force on the camera as that time, by Styx's own account, on a USB camera (which has the
control of its own too, in 100 us) and on a ribbon one."""
import asyncio
import glob
import json
import os
import re
import socket
import struct
import subprocess
import sys
import time
import urllib.error
import urllib.request

import msgpack
import websockets

stand, styx, tree, frames, base = sys.argv[1:]
PORT = 5823
VALUES = (20, 50, 156)  # PhotonVision's default first
failures = []


def controls(state):
    """What Styx says of the camera's controls."""
    with socket.socket(socket.AF_UNIX) as s:
        s.connect(state + "/control.sock")
        s.settimeout(5)
        s.sendall(b"controls field\n")
        text = b""
        while not re.search(rb"^(ok|err)", text, re.M):
            text += s.recv(65536)
    return text.decode()


def in_force(state):
    """(Styx's us, a USB camera's own value)."""
    text = controls(state)
    found = [re.search(pattern, text, re.M) for pattern in (r"^control exposure .* value=(\S+)", r"^device 0x009a0902 .* value=(\S+)")]
    return tuple(m and m.group(1) for m in found)


def check(camera, state, value):
    want = (str(value * 100), str(value) if camera == "usb" else None)
    end = time.time() + 15
    while in_force(state) != want and time.time() < end:
        time.sleep(0.2)
    got = in_force(state)
    ok = got == want
    print("%sa %s camera, PhotonVision's exposure %d: %s us in force" % ("ok    " if ok else "FAIL  ", camera, value, got[0])
          + (", the camera's own %s" % got[1] if got[1] else ""), flush=True)
    if not ok:
        failures.append((camera, value))


def given(camera, state):
    """What PhotonVision sets while another has the camera reaches it once that one gives it back."""
    before = in_force(state)
    with socket.socket(socket.AF_UNIX) as s:
        s.connect(state + "/control.sock")
        s.settimeout(5)
        s.sendall(b"claim field 4242 another\n")
        answer = s.recv(4096).decode().strip()
        asyncio.run(put(77))
        time.sleep(3)
        ok = answer == "ok" and in_force(state) == before
        print("%swhile another has the camera (%s), PhotonVision's 77 does not reach it: %s" % ("ok    " if ok else "FAIL  ", answer, in_force(state)[0]), flush=True)
        if not ok:
            failures.append("claim")
    check(camera, state, 77)


def rebooting(state):
    """Reboot Device, on the stand: the PC's own commands are not reached (stand/guarded.sh writes it down if they are)."""
    try:
        status = urllib.request.urlopen(urllib.request.Request("http://127.0.0.1:%d/api/utils/restartDevice" % PORT, method="POST"), timeout=20).status
    except urllib.error.HTTPError as e:
        status = e.code
    ok = status == 500 and not os.path.exists(state + "/power.log")
    print("%sReboot Device on the stand is refused (HTTP %d), and no reboot or systemctl was run" % ("ok    " if ok else "FAIL  ", status), flush=True)
    if not ok:
        failures.append("reboot")


def gain(camera, state, value, why):
    """PhotonVision's gain, 0 to 100, is a ribbon camera's 1 to 10 times, and a USB camera's own number up to its most."""
    want = str(min(value, 80) if camera == "usb" else 1000 + 90 * value)
    pattern = r"^device 0x00980913 .* value=(\S+)" if camera == "usb" else r"^control gain .* value=(\S+)"
    end = time.time() + 15
    while True:
        line = re.search(pattern, controls(state), re.M)
        got = line and line.group(1)
        shown = asyncio.run(page())
        ok = got == want and shown["currentPipelineSettings"]["cameraGain"] == value
        if ok or time.time() > end:
            break
        time.sleep(0.3)
    print("%sa %s camera's gain, %s: PhotonVision shows %s, the camera has %s" % ("ok    " if ok else "FAIL  ", camera, why, shown["currentPipelineSettings"]["cameraGain"], got), flush=True)
    if not ok:
        failures.append(("gain", camera, value))


def gains(camera, state):
    gain(camera, state, 16 if camera == "usb" else 75, "as PhotonVision finds it")
    asyncio.run(put(40, "cameraGain"))
    gain(camera, state, 40, "the slider moved")
    # A change of pipeline, where PhotonVision forgets the gain of a camera it does not take to have one.
    asyncio.run(send({"addNewPipeline": ["Second", 2]}))
    asyncio.run(send({"currentPipeline": 1}))
    asyncio.run(put(100, "cameraGain"))
    gain(camera, state, 100, "another pipeline's")
    asyncio.run(send({"currentPipeline": 0}))
    gain(camera, state, 40, "the first pipeline's again")


def snapshots(state):
    """The page's two buttons save the picture before and after the pipeline, and its list shows both."""
    found = []
    for button in ("saveInputSnapshot", "saveOutputSnapshot"):
        asyncio.run(send({button: True}))
        end = time.time() + 15
        while time.time() < end:
            found = glob.glob(state + "/pv/**/imgSaves/*/*.jpg", recursive=True)
            if len([f for f in found if button[4:-8].lower() in os.path.basename(f)]) == 1:
                break
            time.sleep(0.3)
    sizes = []
    for f in sorted(found):
        with open(f, "rb") as fh:
            sizes.append(jpeg_size(fh.read()))
    with urllib.request.urlopen("http://127.0.0.1:%d/api/utils/getImageSnapshots" % PORT, timeout=20) as r:
        listed = sorted(s["snapshotName"] for s in json.load(r))
    with open(sorted(glob.glob(frames + "/*.png"))[0], "rb") as fh:
        size = struct.unpack(">II", fh.read(24)[16:])
    ok = sizes == [size] * 2 and listed == sorted(map(os.path.basename, found))
    print("%sthe snapshots saved: %s, %s; the page lists %s" % ("ok    " if ok else "FAIL  ", ", ".join(map(os.path.basename, sorted(found))), sizes, listed), flush=True)
    if not ok:
        failures.append("snapshots")


def jpeg_size(data):
    """A whole JPEG's width and height."""
    if not (data.startswith(b"\xff\xd8") and data.endswith(b"\xff\xd9")):
        return None
    at = 2
    while True:
        kind, length = struct.unpack(">xBH", data[at:at + 4])
        if 0xC0 <= kind <= 0xC2:
            return struct.unpack(">HH", data[at + 5:at + 9])[::-1]
        at += 2 + length


async def first(ws):
    while True:
        cameras = msgpack.unpackb(await ws.recv(), strict_map_key=False).get("cameraSettings")
        if cameras:
            return cameras[0]


def connect():
    return websockets.connect("ws://127.0.0.1:%d/websocket_data" % PORT, max_size=None)


async def page():
    """The camera as a page just opened shows it."""
    async with connect() as ws:
        return await first(ws)


async def send(what):
    """As the page does: what about the one camera."""
    async with connect() as ws:
        unique = (await first(ws))["uniqueName"]
        for key, value in what.items():
            message = {key: dict(value, cameraUniqueName=unique)} if isinstance(value, dict) else {key: value, "cameraUniqueName": unique}
            await ws.send(msgpack.packb(message))
        await asyncio.sleep(1)


async def put(value, setting="cameraExposureRaw"):
    # A whole number of PhotonVision's double, as its page sends it.
    await send({"changePipelineSetting": {setting: value}})


for camera in ("usb", "ribbon"):
    state = base + "/" + camera
    p = subprocess.Popen([sys.executable, "-I", "-B", stand, frames, "--styx", styx, "--tree", tree, "--state", state, "--port", str(PORT), "--camera", camera],
                         stdout=subprocess.PIPE, text=True)
    try:
        up = p.stdout.readline()
        if not up.startswith("stand: http"):
            sys.exit("exposure: the stand did not come up; see its logs")
        for i, value in enumerate(VALUES):
            if i:
                asyncio.run(put(value))
            check(camera, state, value)
        gains(camera, state)
        snapshots(state)
        given(camera, state)
        rebooting(state)
    finally:
        p.terminate()
        p.wait(60)
print("exposure: " + ("FAIL" if failures else "PASS"))
sys.exit(bool(failures))
