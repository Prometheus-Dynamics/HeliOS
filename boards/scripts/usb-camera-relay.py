#!/usr/bin/env python3
"""Proof 3 continuous high-FPS live multi-board USB camera relay & local BTC4 tee.

Source:
  - ESP32-P4-WIFI6-POE-ETH-D (`1a86:55d3`, serial `5CF7193675`)
    Dynamic baud upgrade: handshakes `HI2M` -> `OK2M` at 115200 baud, switches P4 `UART0`
    (CH343P) to `2,000,000` baud for continuous back-to-back `320x240 BTC4` streaming
    (~8–10 FPS), refreshes with `K` keepalive, and cleanly reverts P4 back to `115200` baud
    on exit (`Q`) or 5 s watchdog.

Sinks (each runs in its own independent 1-slot latest-frame worker thread — zero head-of-line
blocking across boards):
  - `s3-316`:  ESP32-S3-LCD-3.16  (`303a:1001`, serial `B8:1F:3F:CA:F0:54`)
  - `s3-147b`: ESP32-S3-LCD-1.47B (`303a:1001`, serial `7C:0C:5F:49:90:08`)
  - `c5`:      ESP32-C5-LCD-1.47  (`303a:1001`, serial `CC:68:C7:15:57:30`)
  - `c3`:      ESP32-C3-LCD-1.47  (`303a:1001`, serial `9C:CC:01:D7:D8:B4`)

Local Tee (optional, non-blocking, frame-aligned raw `BTC4` broadcast):
  - `--tee-unix /tmp/p4-live-btc4.sock`
  - `--tee-tcp 127.0.0.1:17400`

Strictly allowlisted port discovery via `./scripts/esp-ports.sh`; explicitly refuses
`1a86:55d2` dual-serial bench consoles.

Wire frame format (`lab_demo_common::vision::UsbBtc4Receiver`):
  `b"BTC4" | width:u16 LE | height:u16 LE | seq:u32 LE | crc32c:u32 LE | payload[..]`
"""

from __future__ import annotations

import argparse
import os
import re
import select
import signal
import socket
import struct
import subprocess
import sys
import threading
import time
from pathlib import Path

import serial

P4_ALLOW = ("1a86:55d3", "5CF7193675")
SINK_ALLOW = {
    "s3-316": ("303a:1001", "B8:1F:3F:CA:F0:54"),
    "s3-147b": ("303a:1001", "7C:0C:5F:49:90:08"),
    "c5": ("303a:1001", "CC:68:C7:15:57:30"),
    "c3": ("303a:1001", "9C:CC:01:D7:D8:B4"),
}
FORBIDDEN_VIDPIDS = {"1a86:55d2"}
MAGIC = b"BTC4"
HDR_LEN = 16
HMCU_MAGIC = b"HMCU"
HMCU_HDR_LEN = 10
HMCU_TRAILER_LEN = 2
HMCU_MAX_PAYLOAD = 1024
FAST_CMDS = {
    2000000: (b"HI2M", b"OK2M"),
    3000000: (b"HI3M", b"OK3M"),
}

_TAGS_RE = re.compile(r"tags=(\d+)\s+\[([^\]]*)\]")


def _build_crc16_ccitt_table() -> list[int]:
    table: list[int] = []
    for i in range(256):
        crc = i << 8
        for _ in range(8):
            crc = ((crc << 1) ^ 0x1021) & 0xFFFF if (crc & 0x8000) else ((crc << 1) & 0xFFFF)
        table.append(crc)
    return table


_CRC16_TABLE = _build_crc16_ccitt_table()


def crc16_ccitt(data: bytes | bytearray | memoryview) -> int:
    crc = 0xFFFF
    table = _CRC16_TABLE
    for b in data:
        crc = ((crc << 8) & 0xFFFF) ^ table[((crc >> 8) ^ b) & 0xFF]
    return crc


def _build_crc32c_table() -> list[int]:
    table: list[int] = []
    for i in range(256):
        crc = i
        for _ in range(8):
            crc = (crc >> 1) ^ 0x82F63B78 if (crc & 1) else (crc >> 1)
        table.append(crc)
    return table


_CRC32C_TABLE = _build_crc32c_table()


def crc32c(data: bytes | bytearray | memoryview) -> int:
    crc = 0xFFFFFFFF
    table = _CRC32C_TABLE
    for b in data:
        crc = (crc >> 8) ^ table[(crc ^ b) & 0xFF]
    return (~crc) & 0xFFFFFFFF


def parse_tags(line: str | None) -> tuple[int, list[int]]:
    if not line:
        return 0, []
    m = _TAGS_RE.search(line)
    if not m:
        return 0, []
    cnt = int(m.group(1))
    raw_ids = m.group(2).strip()
    ids = [int(x.strip()) for x in raw_ids.split(",") if x.strip().isdigit()] if raw_ids else []
    return cnt, ids


def discover_allowlisted_ports(repo_root: Path) -> dict[str, str]:
    esp_ports = repo_root / "scripts" / "esp-ports.sh"
    out = subprocess.check_output([str(esp_ports)], text=True, stderr=subprocess.DEVNULL)
    found: dict[tuple[str, str], str] = {}
    for raw_line in out.splitlines():
        line = raw_line.strip()
        if not line or not line.startswith("/dev/"):
            continue
        parts = line.split("\t")
        if len(parts) < 3:
            continue
        dev, vidpid, serial_num = parts[0].strip(), parts[1].strip().lower(), parts[2].strip()
        if vidpid in FORBIDDEN_VIDPIDS:
            raise RuntimeError(f"Refusing forbidden port {dev} ({vidpid})")
        found[(vidpid, serial_num)] = dev

    result: dict[str, str] = {}
    if P4_ALLOW in found:
        result["p4"] = found[P4_ALLOW]
    for name, key in SINK_ALLOW.items():
        if key in found:
            result[name] = found[key]
    return result


def open_serial_no_reset(dev: str, baud: int = 115200, timeout: float = 0.05) -> serial.Serial:
    ser = serial.Serial()
    ser.port = dev
    ser.baudrate = baud
    ser.timeout = timeout
    ser.write_timeout = 1.0
    ser.dtr = False
    ser.rts = False
    ser.open()
    ser.dtr = False
    ser.rts = False
    return ser


def read_btc4_from_stream(
    p4: serial.Serial,
    rx_buf: bytearray,
    timeout_s: float,
    keepalive_fn=None,
    hmcu_bridge: "HmcuBridge | None" = None,
) -> tuple[bytes, int, int, int, int]:
    """Reads the next CRC-32C-verified `BTC4` frame from a continuous (or triggered) byte stream.

    When `hmcu_bridge` is provided, multiplexed `HMCU` v1 frames (`b"HMCU"`) on the same UART0
    wire are CRC-16/CCITT-FALSE validated and forwarded immediately to connected `--hmcu-unix`
    clients without delaying or breaking `BTC4` frame boundaries.
    """
    deadline = time.monotonic() + timeout_s
    while time.monotonic() < deadline:
        if keepalive_fn is not None:
            keepalive_fn()

        idx_btc4 = rx_buf.find(MAGIC)
        idx_hmcu = rx_buf.find(HMCU_MAGIC) if hmcu_bridge is not None else -1

        if idx_btc4 < 0 and idx_hmcu < 0:
            if len(rx_buf) > 3:
                del rx_buf[:-3]
            chunk = p4.read(max(1, min(16384, p4.in_waiting or 256)))
            if chunk:
                rx_buf.extend(chunk)
            continue

        # Process whichever frame magic starts earliest in the stream.
        if idx_hmcu >= 0 and (idx_btc4 < 0 or idx_hmcu < idx_btc4):
            if idx_hmcu > 0:
                del rx_buf[:idx_hmcu]

            if len(rx_buf) < HMCU_HDR_LEN:
                chunk = p4.read(max(1, min(16384, p4.in_waiting or (HMCU_HDR_LEN - len(rx_buf)))))
                if chunk:
                    rx_buf.extend(chunk)
                continue

            kind, _flags, _stream_id, plen = struct.unpack_from("<BBHH", rx_buf, 4)
            if not (1 <= kind <= 5 and plen <= HMCU_MAX_PAYLOAD):
                del rx_buf[:4]
                continue

            total_hmcu = HMCU_HDR_LEN + plen + HMCU_TRAILER_LEN
            while len(rx_buf) < total_hmcu:
                if time.monotonic() >= deadline:
                    raise TimeoutError(
                        f"Timed out reading HMCU payload ({len(rx_buf)}/{total_hmcu} B)"
                    )
                if keepalive_fn is not None:
                    keepalive_fn()
                need = total_hmcu - len(rx_buf)
                avail = p4.in_waiting
                chunk = p4.read(min(16384, avail if avail > 0 else need))
                if chunk:
                    rx_buf.extend(chunk)

            expected_crc16 = struct.unpack_from("<H", rx_buf, HMCU_HDR_LEN + plen)[0]
            body_mv = memoryview(rx_buf)[4 : HMCU_HDR_LEN + plen]
            actual_crc16 = crc16_ccitt(body_mv)
            body_mv.release()
            if actual_crc16 != expected_crc16:
                hmcu_bridge.crc_errors += 1
                del rx_buf[:4]
                continue

            hmcu_frame = bytes(rx_buf[:total_hmcu])
            del rx_buf[:total_hmcu]
            hmcu_bridge.forward_from_device(hmcu_frame)
            # Active HMCU traffic (e.g. serving bundled Web UI JS) keeps the link alive.
            deadline = time.monotonic() + timeout_s
            continue

        # Otherwise handle BTC4 frame starting at idx_btc4.
        if idx_btc4 > 0:
            del rx_buf[:idx_btc4]

        # We have MAGIC at offset 0. Need full 16-byte header.
        if len(rx_buf) < HDR_LEN:
            chunk = p4.read(max(1, min(16384, p4.in_waiting or (HDR_LEN - len(rx_buf)))))
            if chunk:
                rx_buf.extend(chunk)
            continue

        w, h, seq, expected_crc = struct.unpack_from("<HHII", rx_buf, 4)
        # Sanity-check dimensions so random ASCII noise matching "BTC4" cannot allocate huge buffers.
        if not (32 <= w <= 1280 and 32 <= h <= 960 and (w % 4) == 0 and (h % 4) == 0):
            del rx_buf[:4]
            continue

        payload_len = ((w + 3) // 4) * ((h + 3) // 4) * 4
        total_len = HDR_LEN + payload_len
        while len(rx_buf) < total_len:
            if time.monotonic() >= deadline:
                raise TimeoutError(
                    f"Timed out reading BTC4 payload ({len(rx_buf)}/{total_len} B, seq={seq})"
                )
            if keepalive_fn is not None:
                keepalive_fn()
            need = total_len - len(rx_buf)
            avail = p4.in_waiting
            chunk = p4.read(min(16384, avail if avail > 0 else need))
            if chunk:
                rx_buf.extend(chunk)

        payload_mv = memoryview(rx_buf)[HDR_LEN:total_len]
        actual_crc = crc32c(payload_mv)
        payload_mv.release()
        if actual_crc != expected_crc:
            # Drop magic and resync cleanly on next frame.
            del rx_buf[:4]
            raise ValueError(
                f"P4 CRC-32C mismatch on seq={seq}: expected 0x{expected_crc:08x}, got 0x{actual_crc:08x}"
            )

        wire_frame = bytes(rx_buf[:total_len])
        del rx_buf[:total_len]
        return wire_frame, w, h, seq, actual_crc

    raise TimeoutError("Timed out waiting for BTC4 frame from P4")


def handshake_p4_fast(p4: serial.Serial, target_baud: int, rx_buf: bytearray) -> bool:
    """Switches P4 into continuous 2/4 Mbps mode (`HI2M`/`HI4M`), handling already-fast recovery."""
    if target_baud not in FAST_CMDS:
        p4.baudrate = 115200
        p4.reset_input_buffer()
        rx_buf.clear()
        return False

    fast_cmd, fast_ack = FAST_CMDS[target_baud]

    # 1. Try clean 115200 -> HIxM -> OKxM handshake (two quick attempts so we catch P4 between frames).
    p4.baudrate = 115200
    p4.reset_input_buffer()
    rx_buf.clear()
    for _ in range(2):
        p4.write(fast_cmd)
        p4.flush()
        acc = bytearray()
        t0 = time.monotonic()
        while time.monotonic() - t0 < 0.35:
            chunk = p4.read(256)
            if chunk:
                acc.extend(chunk)
                if fast_ack in acc:
                    time.sleep(0.008)
                    p4.baudrate = target_baud
                    p4.reset_input_buffer()
                    rx_buf.clear()
                    p4.write(b"K")
                    p4.flush()
                    return True

    # 2. P4 may ALREADY be streaming at `target_baud` from a recent session (<5s watchdog).
    p4.baudrate = target_baud
    p4.reset_input_buffer()
    rx_buf.clear()
    p4.write(b"K")
    p4.flush()
    t1 = time.monotonic()
    probe = bytearray()
    while time.monotonic() - t1 < 0.35:
        chunk = p4.read(max(1, min(4096, p4.in_waiting or 256)))
        if chunk:
            probe.extend(chunk)
            if MAGIC in probe:
                rx_buf.extend(probe)
                return True

    # 3. Ask P4 to quit fast mode at 2M/3M (`BYE!`), pulse CH343 RTS once if needed, wait for live, then HIxM.
    for qbaud in (target_baud, 2000000, 3000000):
        try:
            p4.baudrate = qbaud
            p4.write(b"BYE!")
            p4.flush()
            time.sleep(0.05)
        except Exception:
            pass
    p4.baudrate = 115200
    p4.reset_input_buffer()

    t2 = time.monotonic()
    saw_live = False
    while time.monotonic() - t2 < 2.0:
        line = p4.readline().decode("utf-8", errors="replace").strip()
        if "dash:" in line or "fast-stream stopped" in line:
            saw_live = True
            break

    if not saw_live:
        p4.dtr = False
        p4.rts = True
        time.sleep(0.08)
        p4.rts = False
        t3 = time.monotonic()
        while time.monotonic() - t3 < 10.0:
            line = p4.readline().decode("utf-8", errors="replace").strip()
            if "dash:" in line or "UART0 BTC4" in line or "LOOP_SPIKE" in line:
                saw_live = True
                break

    if not saw_live:
        raise TimeoutError("P4 did not emit live `dash:` line during fast-stream handshake")

    p4.reset_input_buffer()
    p4.write(fast_cmd)
    p4.flush()
    acc = bytearray()
    t4 = time.monotonic()
    while time.monotonic() - t4 < 1.0:
        chunk = p4.read(256)
        if chunk:
            acc.extend(chunk)
            if fast_ack in acc:
                time.sleep(0.008)
                p4.baudrate = target_baud
                p4.reset_input_buffer()
                rx_buf.clear()
                p4.write(b"K")
                p4.flush()
                return True

    raise TimeoutError(f"P4 did not reply {fast_ack!r} to {fast_cmd!r} (got={bytes(acc[-80:])!r})")


class FrameTee:
    """Non-blocking local Unix/TCP frame broadcaster for raw CRC-verified `BTC4` wire frames.

    Never stalls P4 capture or board fan-out: if a client socket is not immediately writable,
    that frame is skipped cleanly on frame boundaries; broken/wedged clients are dropped.
    """

    def __init__(self, unix_path: str | None = None, tcp_bind: str | None = None) -> None:
        self._listeners: list[socket.socket] = []
        self._unix_path = unix_path
        self._clients: list[socket.socket] = []
        self._lock = threading.Lock()
        self.frames_sent = 0
        self.frames_skipped = 0

        if unix_path:
            try:
                if os.path.exists(unix_path):
                    os.unlink(unix_path)
            except OSError:
                pass
            srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            srv.bind(unix_path)
            os.chmod(unix_path, 0o666)
            srv.listen(8)
            srv.setblocking(False)
            self._listeners.append(srv)

        if tcp_bind:
            host, port_s = tcp_bind.rsplit(":", 1)
            srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            srv.bind((host, int(port_s)))
            srv.listen(8)
            srv.setblocking(False)
            self._listeners.append(srv)

    @property
    def client_count(self) -> int:
        with self._lock:
            return len(self._clients)

    def _accept_pending(self) -> None:
        for srv in self._listeners:
            while True:
                try:
                    conn, _ = srv.accept()
                except BlockingIOError:
                    break
                except OSError:
                    break
                try:
                    conn.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 262144)
                except OSError:
                    pass
                conn.setblocking(False)
                with self._lock:
                    self._clients.append(conn)

    def broadcast(self, wire_frame: bytes) -> None:
        if not self._listeners:
            return
        self._accept_pending()
        with self._lock:
            clients = list(self._clients)
        if not clients:
            return

        dead: list[socket.socket] = []
        for conn in clients:
            try:
                _, wlist, _ = select.select([], [conn], [], 0.0)
            except (OSError, ValueError):
                dead.append(conn)
                continue
            if not wlist:
                self.frames_skipped += 1
                continue
            # Write whole frame with tiny bounded timeout (5 ms) to preserve exact BTC4 framing.
            try:
                conn.settimeout(0.005)
                conn.sendall(wire_frame)
                conn.setblocking(False)
                self.frames_sent += 1
            except (TimeoutError, BlockingIOError, BrokenPipeError, ConnectionResetError, OSError):
                dead.append(conn)

        if dead:
            with self._lock:
                for conn in dead:
                    if conn in self._clients:
                        self._clients.remove(conn)
                    try:
                        conn.close()
                    except OSError:
                        pass

    def close(self) -> None:
        with self._lock:
            for conn in self._clients:
                try:
                    conn.close()
                except OSError:
                    pass
            self._clients.clear()
        for srv in self._listeners:
            try:
                srv.close()
            except OSError:
                pass
        self._listeners.clear()
        if self._unix_path:
            try:
                if os.path.exists(self._unix_path):
                    os.unlink(self._unix_path)
            except OSError:
                pass


class HmcuBridge(threading.Thread):
    """Bidirectional Unix stream socket bridge for `HMCU` v1 HTTP/WebSocket-over-USB-UART frames.

    Compatible with `atlas-next esp ui-proxy --unix <path> --bind 127.0.0.1:5810`.
    Client -> P4 writes are frame-aligned and serialized under `p4_write_lock` so keepalive
    bytes (`b"K"`) are NEVER injected inside an `HMCU` frame.
    """

    def __init__(
        self,
        unix_path: str,
        p4: serial.Serial,
        p4_write_lock: threading.Lock,
        name: str = "hmcu-bridge",
    ) -> None:
        super().__init__(name=name, daemon=True)
        self._unix_path = unix_path
        self._p4 = p4
        self._p4_write_lock = p4_write_lock
        self._clients_lock = threading.Lock()
        self._clients: list[socket.socket] = []
        self._client_rx: dict[socket.socket, bytearray] = {}
        self._stop = False
        self.rx_frames = 0
        self.tx_frames = 0
        self.crc_errors = 0
        self.last_rx_monotonic = 0.0

        try:
            if os.path.exists(unix_path):
                os.unlink(unix_path)
        except OSError:
            pass
        self._srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._srv.bind(unix_path)
        os.chmod(unix_path, 0o666)
        self._srv.listen(4)
        self._srv.setblocking(False)

    @property
    def client_count(self) -> int:
        with self._clients_lock:
            return len(self._clients)

    def forward_from_device(self, frame: bytes) -> None:
        self.rx_frames += 1
        self.last_rx_monotonic = time.monotonic()
        with self._clients_lock:
            clients = list(self._clients)
        if not clients:
            return
        dead: list[socket.socket] = []
        for conn in clients:
            try:
                conn.settimeout(0.25)
                conn.sendall(frame)
                conn.setblocking(False)
            except (TimeoutError, BlockingIOError, BrokenPipeError, ConnectionResetError, OSError):
                dead.append(conn)
        if dead:
            self._drop_clients(dead)

    def _drop_clients(self, dead: list[socket.socket]) -> None:
        with self._clients_lock:
            for conn in dead:
                if conn in self._clients:
                    self._clients.remove(conn)
                self._client_rx.pop(conn, None)
                try:
                    conn.close()
                except OSError:
                    pass

    def _drain_client_frames(self, buf: bytearray) -> None:
        while True:
            idx = buf.find(HMCU_MAGIC)
            if idx < 0:
                if len(buf) > 3:
                    del buf[:-3]
                return
            if idx > 0:
                del buf[:idx]
            if len(buf) < HMCU_HDR_LEN:
                return
            kind, _flags, _sid, plen = struct.unpack_from("<BBHH", buf, 4)
            if not (1 <= kind <= 5 and plen <= HMCU_MAX_PAYLOAD):
                del buf[:4]
                continue
            total = HMCU_HDR_LEN + plen + HMCU_TRAILER_LEN
            if len(buf) < total:
                return
            frame = bytes(buf[:total])
            del buf[:total]
            with self._p4_write_lock:
                try:
                    self._p4.write(frame)
                    self.tx_frames += 1
                except Exception:
                    return

    def run(self) -> None:
        while not self._stop:
            with self._clients_lock:
                rlist: list[socket.socket] = [self._srv, *self._clients]
            try:
                ready, _, _ = select.select(rlist, [], [], 0.05)
            except (OSError, ValueError):
                if self._stop:
                    return
                continue

            dead: list[socket.socket] = []
            for sock in ready:
                if sock is self._srv:
                    while True:
                        try:
                            conn, _ = self._srv.accept()
                        except (BlockingIOError, OSError):
                            break
                        try:
                            conn.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 262144)
                        except OSError:
                            pass
                        conn.setblocking(False)
                        with self._clients_lock:
                            self._clients.append(conn)
                            self._client_rx[conn] = bytearray()
                else:
                    try:
                        data = sock.recv(8192)
                    except BlockingIOError:
                        continue
                    except OSError:
                        dead.append(sock)
                        continue
                    if not data:
                        dead.append(sock)
                        continue
                    with self._clients_lock:
                        buf = self._client_rx.get(sock)
                    if buf is not None:
                        buf.extend(data)
                        self._drain_client_frames(buf)

            if dead:
                self._drop_clients(dead)

    def stop_and_close(self) -> None:
        self._stop = True
        with self._clients_lock:
            clients = list(self._clients)
            self._clients.clear()
            self._client_rx.clear()
        for conn in clients:
            try:
                conn.close()
            except OSError:
                pass
        try:
            self._srv.close()
        except OSError:
            pass
        if self._unix_path:
            try:
                if os.path.exists(self._unix_path):
                    os.unlink(self._unix_path)
            except OSError:
                pass


class SinkWorker(threading.Thread):
    """Persistent per-board USB BTC4 sender + continuous RX demuxer (text logs + optional HMCU v1)."""

    def __init__(
        self,
        name: str,
        dev: str,
        ack_timeout_s: float = 0.25,
        hmcu_unix: str | None = None,
    ) -> None:
        super().__init__(name=f"sink-{name}", daemon=True)
        self.sink_name = name
        self.dev = dev
        self.ack_timeout_s = ack_timeout_s
        self._ser = open_serial_no_reset(dev, baud=115200, timeout=0.01)
        self._ser.reset_input_buffer()
        self._write_lock = threading.Lock()
        self._cond = threading.Condition()
        self._ack_cond = threading.Condition()
        self._ack_seq = -1
        self._latest: tuple[int, bytes] | None = None
        self._stop = False
        self.hmcu_bridge: HmcuBridge | None = (
            HmcuBridge(hmcu_unix, self._ser, self._write_lock, name=f"hmcu-{name}")
            if hmcu_unix
            else None
        )
        self._rx_thread = threading.Thread(
            target=self._rx_loop, name=f"sink-rx-{name}", daemon=True
        )

        # Stats (protected by _cond or GIL-atomic counters)
        self.sent_count = 0
        self.rx_count = 0
        self.tag_hits = 0
        self.tag_union: set[int] = set()
        self.last_line = ""
        self.last_seq = 0
        self.errors = 0

    def start(self) -> None:
        if self.hmcu_bridge is not None:
            self.hmcu_bridge.start()
        self._rx_thread.start()
        super().start()

    def publish(self, seq: int, wire_frame: bytes) -> None:
        with self._cond:
            self._latest = (seq, wire_frame)
            self._cond.notify()

    def stop(self) -> None:
        with self._cond:
            self._stop = True
            self._cond.notify()
        with self._ack_cond:
            self._ack_cond.notify_all()
        if self.hmcu_bridge is not None:
            self.hmcu_bridge.stop_and_close()

    def close(self) -> None:
        if self.hmcu_bridge is not None:
            self.hmcu_bridge.join(timeout=0.5)
        self._rx_thread.join(timeout=0.5)
        try:
            self._ser.cancel_write()
        except Exception:
            pass
        try:
            self._ser.reset_output_buffer()
        except Exception:
            pass
        try:
            self._ser.close()
        except Exception:
            pass

    def _handle_text_line(self, raw: bytes) -> None:
        line = raw.decode("utf-8", errors="replace").strip()
        if not line:
            return
        if "[LIVE-RX]" in line:
            self.rx_count += 1
            self.last_line = line
            cnt, ids = parse_tags(line)
            if cnt > 0:
                self.tag_hits += 1
                self.tag_union.update(ids)
            m = re.search(r"seq=(\d+)\b", line)
            if m:
                acked = int(m.group(1))
                self.last_seq = acked
                with self._ack_cond:
                    self._ack_seq = acked
                    self._ack_cond.notify_all()
        elif "panic" in line.lower() or "oom" in line.lower() or "alloc" in line.lower():
            print(f"[sink:{self.sink_name}] {line}", file=sys.stderr, flush=True)

    def _rx_loop(self) -> None:
        rx_buf = bytearray()
        while not self._stop:
            try:
                avail = self._ser.in_waiting
                chunk = self._ser.read(max(1, min(4096, avail or 256)))
            except Exception:
                if self._stop:
                    return
                self.errors += 1
                time.sleep(0.02)
                continue
            if chunk:
                rx_buf.extend(chunk)
            while rx_buf:
                idx_hmcu = rx_buf.find(HMCU_MAGIC) if self.hmcu_bridge is not None else -1
                idx_nl = rx_buf.find(b"\n")
                if idx_nl >= 0 and (idx_hmcu < 0 or idx_nl < idx_hmcu):
                    raw = bytes(rx_buf[:idx_nl])
                    del rx_buf[: idx_nl + 1]
                    self._handle_text_line(raw)
                    continue
                if idx_hmcu >= 0:
                    if idx_hmcu > 0:
                        del rx_buf[:idx_hmcu]
                    if len(rx_buf) < HMCU_HDR_LEN:
                        break
                    kind, _flags, _sid, plen = struct.unpack_from("<BBHH", rx_buf, 4)
                    if not (1 <= kind <= 5 and plen <= HMCU_MAX_PAYLOAD):
                        del rx_buf[:4]
                        continue
                    total = HMCU_HDR_LEN + plen + HMCU_TRAILER_LEN
                    if len(rx_buf) < total:
                        break
                    expected_crc = struct.unpack_from("<H", rx_buf, HMCU_HDR_LEN + plen)[0]
                    body_mv = memoryview(rx_buf)[4 : HMCU_HDR_LEN + plen]
                    actual_crc = crc16_ccitt(body_mv)
                    body_mv.release()
                    if actual_crc != expected_crc:
                        assert self.hmcu_bridge is not None
                        self.hmcu_bridge.crc_errors += 1
                        del rx_buf[:4]
                        continue
                    frame = bytes(rx_buf[:total])
                    del rx_buf[:total]
                    assert self.hmcu_bridge is not None
                    self.hmcu_bridge.forward_from_device(frame)
                    continue
                if len(rx_buf) > 4096:
                    del rx_buf[:-3]
                break

    def run(self) -> None:
        while True:
            with self._cond:
                while self._latest is None and not self._stop:
                    self._cond.wait(timeout=0.1)
                if self._stop and self._latest is None:
                    return
                item = self._latest
                self._latest = None
            if item is None:
                continue

            seq, wire_frame = item
            try:
                with self._write_lock:
                    self._ser.write(wire_frame)
                    self._ser.flush()
                self.sent_count += 1
            except Exception:
                self.errors += 1
                time.sleep(0.05)
                continue

            # Wait for `[LIVE-RX]` ack from `_rx_loop` (bounded; shorter pacing while HMCU
            # tunnel is active and silences `[LIVE-RX]` text prints).
            hmcu_active = self.hmcu_bridge is not None and (
                self.hmcu_bridge.client_count > 0
                or (time.monotonic() - self.hmcu_bridge.last_rx_monotonic) < 4.0
            )
            wait_s = min(self.ack_timeout_s, 0.12) if hmcu_active else self.ack_timeout_s
            deadline = time.monotonic() + wait_s
            with self._ack_cond:
                while not self._stop and self._ack_seq != seq:
                    rem = deadline - time.monotonic()
                    if rem <= 0:
                        break
                    self._ack_cond.wait(timeout=rem)


def main() -> int:
    ap = argparse.ArgumentParser(
        description="Continuous high-FPS P4 OV5647 -> USB -> S3-3.16 / S3-1.47B / C5 / C3 BTC4 relay & local tee"
    )
    ap.add_argument(
        "--frames",
        type=int,
        default=0,
        help="Number of live P4 frames to relay (0 = infinite continuous live mode)",
    )
    ap.add_argument(
        "--baud",
        type=int,
        default=2000000,
        choices=[115200, 2000000, 3000000],
        help="P4 UART0 streaming baud rate (default 2000000 zero-loss HI2M/OK2M switch)",
    )
    ap.add_argument(
        "--sinks",
        default="s3-316,s3-147b,c5,c3",
        help="Comma-separated allowlisted sink names (s3-316,s3-147b,c5,c3) or 'none'",
    )
    ap.add_argument(
        "--tee-unix",
        default="",
        help="Optional local Unix stream socket path broadcasting raw CRC-verified BTC4 frames",
    )
    ap.add_argument(
        "--tee-tcp",
        default="",
        help="Optional local TCP bind HOST:PORT (e.g. 127.0.0.1:17400) broadcasting raw BTC4 frames",
    )
    ap.add_argument(
        "--hmcu-unix",
        default="",
        help="Optional bidirectional Unix stream socket path for P4 HMCU v1 HTTP/WS tunnel (e.g. /tmp/p4-hmcu.sock)",
    )
    ap.add_argument(
        "--sink-hmcu-unix",
        default="",
        help="Optional comma-separated SINK:PATH pairs for per-sink HMCU v1 Unix sockets (e.g. s3-316:/tmp/s3-316-hmcu.sock,c5:/tmp/c5-hmcu.sock,c3:/tmp/c3-hmcu.sock)",
    )
    ap.add_argument("--p4-timeout", type=float, default=5.0, help="Seconds to wait per P4 frame")
    ap.add_argument("--sink-timeout", type=float, default=0.35, help="Seconds per sink [LIVE-RX] ack wait")
    ap.add_argument("--stats-interval", type=float, default=2.0, help="Seconds between live status lines")
    args = ap.parse_args()

    repo_root = Path(__file__).resolve().parent.parent
    ports = discover_allowlisted_ports(repo_root)
    if "p4" not in ports:
        print("ERROR: ESP32-P4 (1a86:55d3 / 5CF7193675) not found in ./scripts/esp-ports.sh", file=sys.stderr)
        return 2

    want_sinks = (
        []
        if args.sinks.strip().lower() in ("", "none")
        else [s.strip() for s in args.sinks.split(",") if s.strip()]
    )
    active_sinks: dict[str, str] = {}
    for s in want_sinks:
        if s not in SINK_ALLOW:
            print(f"ERROR: unknown sink '{s}' (allowed: {sorted(SINK_ALLOW)})", file=sys.stderr)
            return 2
        if s not in ports:
            print(f"ERROR: sink '{s}' not found in ./scripts/esp-ports.sh", file=sys.stderr)
            return 2
        active_sinks[s] = ports[s]

    sink_hmcu_map: dict[str, str] = {}
    if args.sink_hmcu_unix.strip():
        for entry in args.sink_hmcu_unix.split(","):
            entry = entry.strip()
            if not entry:
                continue
            if ":" not in entry:
                print(
                    f"ERROR: invalid --sink-hmcu-unix entry '{entry}' (expected SINK:PATH)",
                    file=sys.stderr,
                )
                return 2
            sname, spath = entry.split(":", 1)
            sname, spath = sname.strip(), spath.strip()
            if sname not in active_sinks:
                print(
                    f"ERROR: --sink-hmcu-unix sink '{sname}' is not in active --sinks {sorted(active_sinks)}",
                    file=sys.stderr,
                )
                return 2
            sink_hmcu_map[sname] = spath

    stop_event = threading.Event()

    def _handle_sig(_signum, _frame):
        stop_event.set()

    signal.signal(signal.SIGINT, _handle_sig)
    signal.signal(signal.SIGTERM, _handle_sig)

    tee = FrameTee(
        unix_path=args.tee_unix or None,
        tcp_bind=args.tee_tcp or None,
    )
    workers = {
        name: SinkWorker(
            name,
            dev,
            ack_timeout_s=args.sink_timeout,
            hmcu_unix=sink_hmcu_map.get(name),
        )
        for name, dev in active_sinks.items()
    }
    for w in workers.values():
        w.start()

    tee_desc = []
    if args.tee_unix:
        tee_desc.append(f"unix:{args.tee_unix}")
    if args.tee_tcp:
        tee_desc.append(f"tcp:{args.tee_tcp}")
    if args.hmcu_unix:
        tee_desc.append(f"hmcu-p4:{args.hmcu_unix}")
    for sname, spath in sink_hmcu_map.items():
        tee_desc.append(f"hmcu-{sname}:{spath}")
    print(
        f"Proof 3 High-FPS USB Camera Relay | P4={ports['p4']}@{args.baud} -> "
        + (", ".join(f"{k}={v}" for k, v in active_sinks.items()) or "no-sinks")
        + (f" | tee={','.join(tee_desc)}" if tee_desc else ""),
        flush=True,
    )

    p4 = open_serial_no_reset(ports["p4"], baud=115200, timeout=0.005)
    p4_write_lock = threading.Lock()
    hmcu_bridge: HmcuBridge | None = (
        HmcuBridge(args.hmcu_unix, p4, p4_write_lock, name="hmcu-p4") if args.hmcu_unix else None
    )
    rx_buf = bytearray()
    fast_active = False

    relayed = 0
    crc_errs = 0
    recoveries = 0
    total_bytes = 0
    last_keepalive = 0.0

    def maybe_keepalive() -> None:
        nonlocal last_keepalive
        if not fast_active:
            return
        now = time.monotonic()
        if now - last_keepalive >= 0.8:
            with p4_write_lock:
                try:
                    p4.write(b"K")
                    p4.flush()
                except Exception:
                    pass
            last_keepalive = now

    t_session0 = time.monotonic()
    t_window0 = t_session0
    window_frames = 0
    prev_sink_rx = {k: 0 for k in workers}

    try:
        with p4_write_lock:
            fast_active = handshake_p4_fast(p4, args.baud, rx_buf)
        if hmcu_bridge is not None:
            hmcu_bridge.start()
        last_keepalive = time.monotonic()
        print(
            f"P4 stream ONLINE ({f'{args.baud // 1000000}Mbps continuous HI{args.baud // 1000000}M/OK{args.baud // 1000000}M' if fast_active else '115200 legacy F-trigger'})"
            + (f" + HMCU tunnel @ {args.hmcu_unix}" if hmcu_bridge is not None else ""),
            flush=True,
        )

        while not stop_event.is_set():
            if args.frames > 0 and relayed >= args.frames:
                break

            if not fast_active:
                with p4_write_lock:
                    p4.write(b"F")
                    p4.flush()

            try:
                wire_frame, w, h, seq, crc = read_btc4_from_stream(
                    p4,
                    rx_buf,
                    timeout_s=args.p4_timeout,
                    keepalive_fn=maybe_keepalive,
                    hmcu_bridge=hmcu_bridge,
                )
            except ValueError as err:
                crc_errs += 1
                print(f"[warn] {err}", file=sys.stderr, flush=True)
                continue
            except TimeoutError as err:
                if args.frames > 0 and relayed == 0:
                    raise
                recoveries += 1
                print(f"[warn] {err} — recovering P4 stream (#{recoveries})...", file=sys.stderr, flush=True)
                with p4_write_lock:
                    fast_active = handshake_p4_fast(p4, args.baud, rx_buf)
                last_keepalive = time.monotonic()
                continue

            relayed += 1
            if relayed == 1:
                # Start steady-state clock on frame 1 so CH343 open-reset boot time doesn't skew FPS.
                t_session0 = time.monotonic()
                t_window0 = t_session0
                window_frames = 0
                total_bytes = len(wire_frame)
            else:
                window_frames += 1
                total_bytes += len(wire_frame)

            # Fan out non-blockingly to local tee + all sink worker mailboxes!
            tee.broadcast(wire_frame)
            for worker in workers.values():
                worker.publish(seq, wire_frame)

            now = time.monotonic()
            if (args.frames > 0 and relayed <= 5) or (now - t_window0 >= args.stats_interval):
                dt = max(1e-3, now - t_window0)
                p4_fps = window_frames / dt
                sink_parts = []
                for name, worker in workers.items():
                    drx = worker.rx_count - prev_sink_rx[name]
                    prev_sink_rx[name] = worker.rx_count
                    sh = (
                        f",hmcu={worker.hmcu_bridge.rx_frames}/{worker.hmcu_bridge.tx_frames}"
                        if worker.hmcu_bridge is not None
                        else ""
                    )
                    sink_parts.append(
                        f"{name}:{drx/dt:.1f}fps(rx={worker.rx_count},tags={sorted(worker.tag_union)}{sh})"
                    )
                hmcu_part = (
                    f" hmcu(cli={hmcu_bridge.client_count},rx={hmcu_bridge.rx_frames},tx={hmcu_bridge.tx_frames},crc={hmcu_bridge.crc_errors})"
                    if hmcu_bridge is not None
                    else ""
                )
                print(
                    f"[live] f={relayed} seq={seq} p4={p4_fps:.2f}fps crc_err={crc_errs} "
                    f"tee_cli={tee.client_count}{hmcu_part} | " + " | ".join(sink_parts),
                    flush=True,
                )
                t_window0 = now
                window_frames = 0

        # For finite benchmark runs, give sink workers a brief moment to print final `[LIVE-RX]`.
        if args.frames > 0:
            time.sleep(0.35)

        elapsed_s = max(1e-3, time.monotonic() - t_session0)
        print("\n=== Proof 3 High-FPS USB Camera Relay Summary ===")
        print(
            f"P4 frames: {relayed} @ {relayed / elapsed_s:.2f} FPS "
            f"({total_bytes / 1024.0:.1f} KiB in {elapsed_s:.2f}s, {(total_bytes / elapsed_s) / 1024.0:.1f} KiB/s, "
            f"crc_err={crc_errs}, recoveries={recoveries})"
        )
        print(f"Tee: frames_sent={tee.frames_sent} frames_skipped={tee.frames_skipped} active_clients={tee.client_count}")
        if hmcu_bridge is not None:
            print(
                f"HMCU: rx_frames={hmcu_bridge.rx_frames} tx_frames={hmcu_bridge.tx_frames} "
                f"crc_errors={hmcu_bridge.crc_errors} active_clients={hmcu_bridge.client_count}"
            )
        for name, worker in workers.items():
            print(
                f"Sink {name}: sent={worker.sent_count} rx_ok={worker.rx_count} "
                f"({worker.rx_count / elapsed_s:.2f} FPS) tag_hits={worker.tag_hits} "
                f"tags={sorted(worker.tag_union)} errs={worker.errors} last={worker.last_line}"
            )
    finally:
        if hmcu_bridge is not None:
            hmcu_bridge.stop_and_close()
            hmcu_bridge.join(timeout=0.5)
        # Cleanly revert P4 UART0 back to 115200 baud so espflash/monitors work immediately!
        if fast_active:
            with p4_write_lock:
                try:
                    p4.write(b"BYE!")
                    p4.flush()
                    time.sleep(0.06)
                except Exception:
                    pass
        for w in workers.values():
            w.stop()
        for w in workers.values():
            w.join(timeout=0.8)
            w.close()
        tee.close()
        try:
            p4.close()
        except Exception:
            pass

    if args.frames > 0:
        if relayed < args.frames or crc_errs > 0:
            return 1
        for worker in workers.values():
            if worker.rx_count == 0:
                return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
