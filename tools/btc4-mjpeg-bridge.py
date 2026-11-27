#!/usr/bin/env python3
"""General BTC4 wire-stream to HTTP MJPEG bridge for HeliOS Styx netcam cameras.

Connects to a local Unix socket (or TCP address) emitting Styx BTC4 wire frames:
  magic[4] = b"BTC4", width: u16le, height: u16le, seq: u32le, crc32c: u32le, payload[...]
Decodes 4x4 BTC blocks to 8-bit grayscale and serves a standard multipart/x-mixed-replace
MJPEG HTTP stream at `/mjpeg` (and JSON stats at `/health`) so `helios-engine` (`netcam`
feature + `HELIOS_CAMERA_NETCAMS`) can ingest any BTC4 camera stream as a first-class camera.
"""

from __future__ import annotations

import argparse
import http.server
import io
import json
import socket
import socketserver
import struct
import threading
import time
from typing import Optional

import numpy as np

try:
    import cv2  # type: ignore
except Exception:  # pragma: no cover
    cv2 = None
    from PIL import Image  # type: ignore

MAGIC = b"BTC4"
HDR_LEN = 16
BIT_SHIFTS = np.arange(16, dtype=np.uint16)


def decode_btc4_gray(payload: bytes, width: int, height: int) -> np.ndarray:
    bx = (width + 3) // 4
    by = (height + 3) // 4
    blocks = np.frombuffer(payload, dtype=np.uint8, count=bx * by * 4).reshape(by, bx, 4)
    lo = blocks[:, :, 0:1]
    hi = blocks[:, :, 1:2]
    mask = blocks[:, :, 2].astype(np.uint16) | (blocks[:, :, 3].astype(np.uint16) << 8)
    bits = ((mask[:, :, None] >> BIT_SHIFTS) & 1).astype(bool)
    img = (
        np.where(bits, hi, lo)
        .astype(np.uint8)
        .reshape(by, bx, 4, 4)
        .transpose(0, 2, 1, 3)
        .reshape(by * 4, bx * 4)
    )
    return img[:height, :width]


def encode_jpeg(gray: np.ndarray, quality: int = 85) -> bytes:
    if cv2 is not None:
        ok, buf = cv2.imencode(".jpg", gray, [int(cv2.IMWRITE_JPEG_QUALITY), int(quality)])
        if not ok:
            raise RuntimeError("cv2.imencode failed")
        return buf.tobytes()
    out = io.BytesIO()
    Image.fromarray(gray, mode="L").save(out, format="JPEG", quality=int(quality))
    return out.getvalue()


class FrameHub:
    def __init__(self) -> None:
        self._cond = threading.Condition()
        self.jpeg: Optional[bytes] = None
        self.seq: int = 0
        self.width: int = 0
        self.height: int = 0
        self.frames: int = 0
        self.last_rx: float = 0.0
        self._ema_dt: float = 0.0

    def publish(self, jpeg: bytes, seq: int, width: int, height: int) -> None:
        now = time.monotonic()
        with self._cond:
            if self.last_rx > 0:
                dt = max(1e-4, now - self.last_rx)
                self._ema_dt = dt if self._ema_dt == 0.0 else (0.8 * self._ema_dt + 0.2 * dt)
            self.last_rx = now
            self.jpeg = jpeg
            self.seq = seq
            self.width = width
            self.height = height
            self.frames += 1
            self._cond.notify_all()

    def wait_next(self, last_frames: int, timeout: float = 1.0) -> tuple[Optional[bytes], int]:
        with self._cond:
            if self.frames == last_frames:
                self._cond.wait(timeout=timeout)
            return self.jpeg, self.frames

    def stats(self) -> dict[str, object]:
        with self._cond:
            fps = (1.0 / self._ema_dt) if self._ema_dt > 0 else 0.0
            age_ms = ((time.monotonic() - self.last_rx) * 1000.0) if self.last_rx > 0 else -1.0
            return {
                "frames": self.frames,
                "seq": self.seq,
                "width": self.width,
                "height": self.height,
                "fps": round(fps, 2),
                "age_ms": round(age_ms, 1),
            }


def recv_exact(sock: socket.socket, n: int) -> Optional[bytes]:
    buf = bytearray()
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            return None
        buf.extend(chunk)
    return bytes(buf)


def reader_loop(unix_path: Optional[str], tcp_addr: Optional[str], hub: FrameHub, quality: int, stop: threading.Event) -> None:
    while not stop.is_set():
        sock: Optional[socket.socket] = None
        try:
            if unix_path:
                sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                sock.settimeout(5.0)
                sock.connect(unix_path)
            else:
                assert tcp_addr is not None
                host, port_s = tcp_addr.rsplit(":", 1)
                sock = socket.create_connection((host, int(port_s)), timeout=5.0)
            sock.settimeout(10.0)
            print(f"[btc4-mjpeg] connected to {unix_path or tcp_addr}", flush=True)
            while not stop.is_set():
                # Resync onto BTC4 magic
                matched = 0
                while matched < 4:
                    b = sock.recv(1)
                    if not b:
                        raise EOFError("stream closed")
                    if b[0] == MAGIC[matched]:
                        matched += 1
                    else:
                        matched = 1 if b[0] == MAGIC[0] else 0
                hdr = recv_exact(sock, HDR_LEN - 4)
                if hdr is None:
                    raise EOFError("EOF reading header")
                w, h, seq, _crc = struct.unpack("<HHII", hdr)
                if w == 0 or h == 0 or w > 1920 or h > 1080:
                    continue
                payload_len = ((w + 3) // 4) * ((h + 3) // 4) * 4
                payload = recv_exact(sock, payload_len)
                if payload is None:
                    raise EOFError("EOF reading payload")
                gray = decode_btc4_gray(payload, w, h)
                jpeg = encode_jpeg(gray, quality=quality)
                hub.publish(jpeg, seq, w, h)
        except Exception as exc:
            if not stop.is_set():
                print(f"[btc4-mjpeg] source reconnect ({exc}); retrying in 0.5s", flush=True)
                stop.wait(0.5)
        finally:
            if sock is not None:
                try:
                    sock.close()
                except Exception:
                    pass


class ThreadingHTTPServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True


def make_handler(hub: FrameHub):
    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt: str, *args: object) -> None:
            return

        def do_GET(self) -> None:
            if self.path == "/health":
                body = json.dumps(hub.stats()).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return

            if self.path not in ("/mjpeg", "/"):
                self.send_error(404)
                return

            self.send_response(200)
            self.send_header("Cache-Control", "no-store")
            self.send_header("Connection", "close")
            self.send_header("Content-Type", "multipart/x-mixed-replace; boundary=frame")
            self.end_headers()

            last_frames = -1
            try:
                while True:
                    jpeg, cur_frames = hub.wait_next(last_frames, timeout=0.5)
                    if jpeg is None:
                        continue
                    last_frames = cur_frames
                    part = (
                        b"--frame\r\n"
                        b"Content-Type: image/jpeg\r\n"
                        + f"Content-Length: {len(jpeg)}\r\n\r\n".encode("ascii")
                        + jpeg
                        + b"\r\n"
                    )
                    self.wfile.write(part)
                    self.wfile.flush()
            except (BrokenPipeError, ConnectionResetError, OSError):
                return

    return Handler


def main() -> int:
    ap = argparse.ArgumentParser(description="BTC4 wire stream -> HTTP MJPEG bridge for HeliOS netcam")
    ap.add_argument("--unix", default="/tmp/p4-live-btc4.sock", help="Unix socket path emitting BTC4 frames")
    ap.add_argument("--tcp", default=None, help="Optional host:port TCP source instead of --unix")
    ap.add_argument("--bind", default="127.0.0.1:17401", help="HTTP listen host:port (default 127.0.0.1:17401)")
    ap.add_argument("--quality", type=int, default=85, help="JPEG quality 1..100")
    args = ap.parse_args()

    host, port_s = args.bind.rsplit(":", 1)
    hub = FrameHub()
    stop = threading.Event()
    t = threading.Thread(
        target=reader_loop,
        args=(None if args.tcp else args.unix, args.tcp, hub, args.quality, stop),
        daemon=True,
    )
    t.start()

    srv = ThreadingHTTPServer((host, int(port_s)), make_handler(hub))
    print(f"[btc4-mjpeg] listening on http://{host}:{port_s}/mjpeg (source={args.tcp or args.unix})", flush=True)
    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        stop.set()
        srv.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
