#!/usr/bin/env python3
"""exposure_test.py <stand.py> <styx-service> <add-on tree> <png folder> <state dir>: see run.sh.

PhotonVision counts a camera's exposure in 100 us, Styx in us: each value set on PhotonVision's page
must be in force on the camera as that time, by Styx's own account, on a USB camera (which has the
control of its own too, in 100 us) and on a ribbon one."""
import asyncio
import os
import re
import socket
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


def in_force(state):
    """(Styx's us, a USB camera's own value)."""
    with socket.socket(socket.AF_UNIX) as s:
        s.connect(state + "/control.sock")
        s.settimeout(5)
        s.sendall(b"controls field\n")
        text = b""
        while not re.search(rb"^(ok|err)", text, re.M):
            text += s.recv(65536)
    text = text.decode()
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


async def put(value):
    async with websockets.connect("ws://127.0.0.1:%d/websocket_data" % PORT, max_size=None) as ws:
        while True:
            cameras = msgpack.unpackb(await ws.recv(), strict_map_key=False).get("cameraSettings")
            if cameras:
                break
        # A whole number of PhotonVision's double, as its page sends it.
        await ws.send(msgpack.packb({"changePipelineSetting": {"cameraExposureRaw": value, "cameraUniqueName": cameras[0]["uniqueName"]}}))
        await asyncio.sleep(1)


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
        given(camera, state)
        rebooting(state)
    finally:
        p.terminate()
        p.wait(60)
print("exposure: " + ("FAIL" if failures else "PASS"))
sys.exit(bool(failures))
