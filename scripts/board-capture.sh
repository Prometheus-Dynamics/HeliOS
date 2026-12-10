#!/usr/bin/env bash
# A board's diagnostics capture, onto this computer (docs/diagnostics.md): board.diagnostics.capture over the board's
# HTTP API, then board.diagnostics.fetch a piece at a time, the pieces joined and the whole checked against the
# board's SHA-256. Capture first, restart after: the capture is what a freeze leaves to read.
#
#   scripts/board-capture.sh <board>[:port] [journal seconds (600)] [folder (.)]
#
# <board> is the board's address (its USB address, say); the port is helios-api's, 5800. It prints the archive's path
# and each part's outcome. With the board's security switch on, HTTP is refused: capture through Orion as an
# operator (Atlas does), or switch it off for the capture.
set -euo pipefail
[[ $# -ge 1 ]] || { sed -n '2,10p' "$0" >&2; exit 2; }
board=$1
[[ $board == *:* ]] || board=$board:5800
python3 -I - "http://$board" "${2:-600}" "${3:-.}" <<'PY'
import base64, hashlib, json, os, sys, urllib.request

url, seconds, folder = sys.argv[1], int(sys.argv[2]), sys.argv[3]

def call(name, args, timeout):
    body = json.dumps({"name": name, "args": args}).encode()
    req = urllib.request.Request(url + "/call", body, {"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=timeout) as reply:
        answer = json.load(reply)
    if "error" in answer:
        sys.exit(f"board-capture: {name}: {answer['error']}")
    return answer["ok"]

capture = call("board.diagnostics.capture", {"journal_seconds": seconds}, 60)
for part in capture["parts"]:
    state = "ok" if part["ok"] else "FAILED"
    extra = part.get("error") or part.get("note") or ""
    cut = ", cut to its cap" if part.get("truncated") else ""
    print(f"  {part['name']:<13} {state:<6} {part['bytes']:>8} bytes in {part['seconds']} s{cut}  {extra}".rstrip())
data, offset = bytearray(), 0
while offset < capture["bytes"]:
    piece = call("board.diagnostics.fetch", {"name": capture["name"], "offset": offset}, 30)
    chunk = base64.b64decode(piece["data_base64"])
    if not chunk:
        sys.exit("board-capture: the board gave an empty piece")
    data += chunk
    offset += len(chunk)
got = hashlib.sha256(data).hexdigest()
if got != capture["sha256"]:
    sys.exit(f"board-capture: {capture['name']} is not the board's: SHA-256 {got}, the board says {capture['sha256']}")
os.makedirs(folder, exist_ok=True)
path = os.path.join(folder, capture["name"])
with open(path, "wb") as f:
    f.write(data)
print(f"board-capture: {path} ({len(data)} bytes, SHA-256 {got})")
PY
