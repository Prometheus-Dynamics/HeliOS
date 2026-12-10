#!/usr/bin/env python3
"""exposure_test.py <stand.py> <styx-service> <add-on tree> <png folder> <state dir>: see run.sh.

PhotonVision counts a USB camera's exposure in 100 us, Styx in us: each value set on PhotonVision's
page must be in force on the camera as that time, by Styx's own account."""
import asyncio
import re
import socket
import subprocess
import sys
import time

import msgpack
import websockets

stand, styx, tree, frames, state = sys.argv[1:]
PORT = 5823
VALUES = (20, 50, 156)  # PhotonVision's default first
failures = []


def in_force():
    """(Styx's us, the device's own value)."""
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


def check(value):
    want = (str(value * 100), str(value))
    end = time.time() + 15
    while in_force() != want and time.time() < end:
        time.sleep(0.2)
    got = in_force()
    ok = got == want
    print("%sPhotonVision's exposure %d: %s us in force, the camera's own %s" % ("ok    " if ok else "FAIL  ", value, *got), flush=True)
    if not ok:
        failures.append(value)


async def put(value):
    async with websockets.connect("ws://127.0.0.1:%d/websocket_data" % PORT, max_size=None) as ws:
        while True:
            cameras = msgpack.unpackb(await ws.recv(), strict_map_key=False).get("cameraSettings")
            if cameras:
                break
        # A whole number of PhotonVision's double, as its page sends it.
        await ws.send(msgpack.packb({"changePipelineSetting": {"cameraExposureRaw": value, "cameraUniqueName": cameras[0]["uniqueName"]}}))
        await asyncio.sleep(1)


p = subprocess.Popen([sys.executable, "-I", "-B", stand, frames, "--styx", styx, "--tree", tree, "--state", state, "--port", str(PORT)],
                     stdout=subprocess.PIPE, text=True)
try:
    up = p.stdout.readline()
    if not up.startswith("stand: http"):
        sys.exit("exposure: the stand did not come up; see its logs")
    for i, value in enumerate(VALUES):
        if i:
            asyncio.run(put(value))
        check(value)
finally:
    p.terminate()
    p.wait(60)
print("exposure: " + ("FAIL" if failures else "PASS"))
sys.exit(bool(failures))
