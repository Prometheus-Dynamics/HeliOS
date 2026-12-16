#!/usr/bin/env python3
"""start_test.py <out dir>: see run.sh. Every packet of this network is read off its interfaces;
whoever is looked for at 5810 (NetworkTables) shows as a TCP connection begun to that port."""
import base64
import http.client
import json
import os
import re
import signal
import socket
import sqlite3
import struct
import subprocess
import sys
import threading
import time

OUT = sys.argv[1]
TREE = OUT + "/tree"
PORT = 5823  # the port "HeliOS" assigns
NT = 5810
HELIOS = b"HeliOS's own page"
QUIET = 20  # seconds a running PhotonVision is watched; the control looks within a few
failures = []


def check(ok, what):
    print(("ok    " if ok else "FAIL  ") + what, flush=True)
    if not ok:
        failures.append(what)


class Wire(threading.Thread):
    """The connections begun in this network: (time, address, port) of each TCP SYN, and the same
    of each UDP datagram to the NetworkTables port."""

    def __init__(self):
        super().__init__(daemon=True)
        self.sock = socket.socket(socket.AF_PACKET, socket.SOCK_DGRAM, socket.htons(3))
        self.syn, self.udp, self.none = [], [], []

    def run(self):
        while True:
            data, (dev, _, kind, *_) = self.sock.recvfrom(65535)
            if dev == "lo" and kind == 4:  # its outgoing copy
                continue
            if len(data) >= 20 and data[0] >> 4 == 4:
                proto, at, addr = data[9], (data[0] & 15) * 4, socket.inet_ntoa(data[16:20])
            elif len(data) >= 40 and data[0] >> 4 == 6:
                proto, at, addr = data[6], 40, socket.inet_ntop(socket.AF_INET6, data[24:40])
            else:
                continue
            if addr == "255.255.255.255":
                self.none.append((time.time(), addr, proto))
            if proto == 6 and len(data) >= at + 14 and data[at + 13] & 0x12 == 0x02:
                self.syn.append((time.time(), addr, struct.unpack("!H", data[at + 2:at + 4])[0]))
            elif proto == 17 and len(data) >= at + 4 and struct.unpack("!H", data[at + 2:at + 4])[0] == NT:
                self.udp.append((time.time(), addr, NT))

    def asked(self, since):
        """Who was looked for since: NetworkTables' port anywhere, and any port off this host."""
        return sorted({"%s:%d" % (a, p) for t, a, p in self.syn
                       if t >= since and (p == NT or not (a.startswith("127.") or a == "::1" or a.endswith(":127.0.0.1")))})


def listener(port):
    s = socket.socket()
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("0.0.0.0", port))
    s.listen(16)

    def serve():
        while True:
            try:
                c, _ = s.accept()
            except OSError:
                return
            with c:
                c.settimeout(2)
                try:
                    c.recv(4096)
                    c.sendall(b"HTTP/1.0 200 OK\r\n\r\n" + HELIOS)
                except OSError:
                    pass
    threading.Thread(target=serve, daemon=True).start()
    return s


class Run:
    """One run of the start program, as its unit would run it."""

    def __init__(self, state, args=(), env=None, port=PORT):
        self.state = "%s/%s" % (OUT, state)
        os.makedirs(self.state, exist_ok=True)
        self.note = self.state + "/notify"
        if os.path.exists(self.note):
            os.unlink(self.note)
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
        self.sock.bind(self.note)
        self.sock.settimeout(0.1)
        e = {"PATH": "/usr/bin:/bin", "HELIOS_TREE": TREE, "HELIOS_STATE": self.state, "NOTIFY_SOCKET": self.note}
        if port:
            e["HELIOS_CLAIM_WEB"] = str(port)
        e.update(env or {})
        self.log = open(self.state + ".log", "ab")
        self.begun = time.time()
        self.page_before_ready = False
        self.p = subprocess.Popen([TREE + "/bin/start", *args], env=e, cwd=self.state, stdout=self.log, stderr=self.log)

    def ready(self, wait=150):
        end = time.time() + wait
        while time.time() < end and self.p.poll() is None:
            # Asked before the notice is read: at the notice the page must already answer.
            try:
                if b"READY=1" in self.sock.recv(4096):
                    self.page_before_ready = get("/")[0] == 200
                    return True
            except TimeoutError:
                pass
        return False

    def notified(self):
        try:
            return self.sock.recv(4096)
        except TimeoutError:
            return None

    def ends(self, wait=60):
        try:
            return self.p.wait(wait)
        except subprocess.TimeoutExpired:
            return None

    def stop(self):
        if self.p.poll() is None:
            self.p.send_signal(signal.SIGTERM)
            if self.ends(20) is None:
                self.p.kill()
                self.p.wait()
        # Java ends with the start program.
        end = time.time() + 20
        while time.time() < end and java():
            time.sleep(0.2)
        self.sock.close()
        self.log.close()

    def text(self):
        self.log.flush()
        return open(self.state + ".log", errors="replace").read()


def java():
    out = []
    for pid in filter(str.isdigit, os.listdir("/proc")):
        try:
            if open("/proc/%s/comm" % pid).read().strip() == "java" and os.readlink("/proc/%s/ns/net" % pid) == os.readlink("/proc/self/ns/net"):
                out.append(int(pid))
        except OSError:
            pass
    return out


def get(path, port=PORT, method="GET", body=None, headers=None, wait=30):
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=wait)
    try:
        c.request(method, path, body, headers or {})
        r = c.getresponse()
        return r.status, r.read()
    except (OSError, http.client.HTTPException) as e:
        return 0, str(e).encode()
    finally:
        c.close()


def websocket(path, port=PORT):
    """The server's answer to a websocket's handshake and the kind of its first frame."""
    with socket.create_connection(("127.0.0.1", port), timeout=10) as s:
        key = base64.b64encode(os.urandom(16)).decode()
        s.sendall(("GET %s HTTP/1.1\r\nHost: localhost:%d\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                   "Sec-WebSocket-Key: %s\r\nSec-WebSocket-Version: 13\r\n\r\n" % (path, port, key)).encode())
        data = b""
        while b"\r\n\r\n" not in data or len(data.split(b"\r\n\r\n", 1)[1]) < 2:
            more = s.recv(4096)
            if not more:
                break
            data += more
        head, _, frame = data.partition(b"\r\n\r\n")
        return head.split(b"\r\n")[0].decode(), frame[0] & 15 if frame else None


def listening():
    ports = set()
    for f in ("/proc/net/tcp", "/proc/net/tcp6"):
        for line in open(f).read().splitlines()[1:]:
            cols = line.split()
            if cols[3] == "0A":
                ports.add(int(cols[1].rsplit(":", 1)[1], 16))
    return ports


def network(state):
    """What PhotonVision keeps of its network settings. It saves them from another thread, and on a busy machine can
    hold its database past sqlite's own wait: read again until it lets go."""
    end = time.time() + 30
    while True:
        db = sqlite3.connect("file:%s/%s/photonvision_config/photon.sqlite?mode=ro" % (OUT, state), uri=True, timeout=10)
        try:
            row = db.execute("select contents from global where filename='networkConfig'").fetchone()
            return json.loads(row[0]) if row else None
        except sqlite3.OperationalError as why:
            if "locked" not in str(why) or time.time() > end:
                raise
        finally:
            db.close()
        time.sleep(0.2)


def save(server, run_server=False, port=PORT):
    """The settings page's Save. PhotonVision restarts its web server on it, often before it has
    answered, so whether it took is read from what it keeps."""
    net = {"ntServerAddress": server, "connectionType": 0, "staticIp": "", "hostname": "photonvision", "runNTServer": run_server,
           "shouldManage": False, "shouldPublishProto": False, "networkManagerIface": "", "setStaticCommand": "", "setDHCPcommand": ""}
    get("/api/settings/general", port, method="POST", body=json.dumps(net), headers={"Content-Type": "application/json"})


def until(what, wait):
    end = time.time() + wait
    while time.time() < end:
        if what():
            return True
        time.sleep(0.2)
    return bool(what())


def main():
    wire = Wire()
    wire.start()

    # The control: PhotonVision as it ships does look for a robot, and this test sees it.
    os.makedirs(OUT + "/control", exist_ok=True)
    began = time.time()
    with open(OUT + "/control.log", "wb") as log:
        p = subprocess.Popen([TREE + "/jre/bin/java", "--enable-native-access=ALL-UNNAMED", "-Duser.home=" + OUT + "/control", "-cp",
                              "%s/jar/overlay.jar:%s/jar/photonvision.jar" % (TREE, TREE), "org.photonvision.Main", "-n"],
                             cwd=OUT + "/control", stdout=log, stderr=log, env={"PATH": TREE + "/shell"})
        found = until(lambda: any(a.endswith(":%d" % NT) for a in wire.asked(began)), 60)
        check(found, "control: a fresh PhotonVision without the add-on's start looks for a robot: %s" % wire.asked(began))
        check(until(lambda: get("/", 5800)[0] == 200, 60), "control: its page is on 5800")
        save("127.0.0.1", True, port=5800)
        check(until(lambda: NT in listening(), 20), "control: Run NetworkTables Server takes 5810")
        p.terminate()
        p.wait()

    helios = listener(5800)   # HeliOS's page
    board = listener(NT)      # the board's own NetworkTables server

    # Refused starts: each ends at once, says why, and runs no Java.
    def refused(state, why, **kw):
        r = Run(state, **kw)
        code = r.ends(20)
        check(code == 1 and why in r.text() and r.notified() is None and not java(), "refused: %s (exit %s)" % (why, code))
        r.stop()
    refused("no-port", "no port for the page", port=None)
    refused("port-taken", "in use by another program", port=5800)
    os.rename(TREE + "/lib/libpvport.so", TREE + "/lib/away")
    refused("no-library", "libpvport.so is missing")
    open(TREE + "/lib/libpvport.so", "w").close()
    r = Run("bad-library", args=["--page-wait", "40"])
    code = r.ends(90)
    check(code == 1 and r.notified() is None, "a library that does not load: never ready, and ends (exit %s): %s" % (code, r.text().strip().splitlines()[-1]))
    r.stop()
    os.rename(TREE + "/lib/away", TREE + "/lib/libpvport.so")

    # A fresh install.
    r = Run("fresh")
    check(r.ready(), "a fresh install is ready")
    check(r.page_before_ready, "its page answered by the time it said so")
    status, index = get("/")
    check(status == 200 and b"Photon Client" in index, "the page is on the assigned port")
    parts = sorted(set(re.findall(r'(?:src|href)="(/?[^":]+)"', index.decode())))
    bad = [p for p in parts if get("/" + p.removeprefix("./").lstrip("/"))[0] != 200]
    check(parts and not bad, "the %d files it asks for too%s" % (len(parts), " (not: %s)" % bad if bad else ""))
    check(get("/api/status")[0] == 200, "and its requests")
    answer, kind = websocket("/websocket_data")
    check(" 101 " in answer and kind == 2, "and its websocket (%s, first frame's kind %s)" % (answer, kind))
    check(get("/", 5800)[1] == HELIOS, "5800 is HeliOS's still")
    print("      listening: %s" % sorted(listening() - {5800, NT}))
    began = r.begun
    time.sleep(QUIET)
    check(not wire.asked(began), "in %d s it looks for nobody %s" % (time.time() - began, wire.asked(began)))
    print("      its clock-sync datagrams: %s" % (sorted({"%s:%d" % (a, p) for t, a, p in wire.udp if t >= began}) or "none"))
    check(not wire.none, "and not a packet goes to 255.255.255.255, its server")
    check(network("fresh")["ntServerAddress"] == "255.255.255.255 ", "the settings hold the server nobody can be, as the page calls not set")

    # The log download.
    status, body = get("/api/utils/photonvision-journalctl.txt")
    logs = ""
    if body[:2] == b"PK":
        import io
        import zipfile
        z = zipfile.ZipFile(io.BytesIO(body))
        logs = "".join(z.read(n).decode(errors="replace") for n in z.namelist())
    check(status == 200 and "Starting PhotonVision version" in logs and "HeliOS's diagnostics" in logs, "Download Logs: HTTP %d, %d bytes" % (status, len(body)))

    # A server somebody set is kept, and looked for.
    began = time.time()
    save("10.9.9.50")
    check(until(lambda: wire.asked(began), 20) and wire.asked(began) == ["10.9.9.50:5810"], "a server somebody set is looked for, and it alone: %s" % wire.asked(began))
    check(until(lambda: network("fresh")["ntServerAddress"] == "10.9.9.50", 15), "and saved")

    # "Run NetworkTables Server" beside the board's own.
    save("10.9.9.50", True)
    check(until(lambda: network("fresh")["runNTServer"], 15), "Run NetworkTables Server, with the board's own on 5810: saved")
    check(get("/", NT)[1] == HELIOS, "the board's own still answers")
    check("NT4 server socket error: address already in use" in r.text() and get("/")[0] == 200, "PhotonVision's does not start, and it carries on")

    # Reboot Device. Nothing here reaches this PC (stand/guarded.sh), which is seen first: a reboot asked for outright is
    # only written down. PhotonVision's is not even that.
    power = OUT + "/power.log"
    subprocess.run(["reboot", "now"], check=False)
    check(open(power).read() == "reboot now\n", "a reboot here only writes its name")
    os.unlink(power)
    status, _ = get("/api/utils/restartDevice", method="POST")
    check(status == 500, "Reboot Device is refused (HTTP %d)" % status)
    check(until(lambda: "Restart it from Atlas" in r.text(), 10), "and PhotonVision's log says where the board is restarted")
    check(not os.path.exists(power), "no reboot or systemctl was run")
    check(r.p.poll() is None and get("/")[0] == 200, "and PhotonVision carries on")

    # Restart Software: it, and nothing else.
    other = subprocess.Popen(["sleep", "600"])
    began = time.time()
    get("/api/utils/restartProgram", method="POST")
    check(r.ends(60) == 0 and not java(), "Restart Software ends it, for its unit to start again")
    check(not os.path.exists(power) and other.poll() is None, "with no systemctl run, and nothing else ended")
    other.kill()
    other.wait()
    r.stop()
    r = Run("fresh")
    check(r.ready(), "it is ready again")
    time.sleep(5)
    net = network("fresh")
    check(net["ntServerAddress"] == "10.9.9.50" and not net["runNTServer"], "its server kept, its NetworkTables server off")
    check(set(wire.asked(r.begun)) == {"10.9.9.50:5810"}, "and it looks for its server alone: %s" % wire.asked(r.begun))

    # The same switch with 5810 free: PhotonVision's server does not take it.
    board.shutdown(socket.SHUT_RDWR)
    board.close()
    check(until(lambda: NT not in listening(), 10), "the board's own NetworkTables server is gone, 5810 free")
    refusals = r.text().count("NT4 server socket error: address already in use")
    save("10.9.9.50", True)
    check(until(lambda: network("fresh")["runNTServer"], 15), "Run NetworkTables Server, with 5810 free: saved")
    check(until(lambda: r.text().count("NT4 server socket error: address already in use") > refusals, 10), "PhotonVision's is told it is in use")
    taken = until(lambda: NT in listening(), 10)
    check(not taken and get("/")[0] == 200 and get("/api/status")[0] == 200, "5810 stays free, and PhotonVision carries on")
    board = listener(NT)
    check(get("/", NT)[1] == HELIOS, "and the board's own can take it")

    # Factory Reset.
    check(get("/api/utils/nukeConfigDirectory", method="POST")[0] == 200, "Factory Reset")
    check(r.ends(60) == 0, "ends it")
    r.stop()
    r = Run("fresh")
    check(r.ready(), "it is ready again")
    time.sleep(QUIET)
    check(not wire.asked(r.begun), "and looks for nobody %s" % wire.asked(r.begun))

    # Imported network settings: PhotonVision's defaults, and a server run here.
    net = network("fresh")
    net.update(ntServerAddress="0", runNTServer=True)
    edge = "x" * 24
    body = '--%s\r\nContent-Disposition: form-data; name="data"; filename="networkConfig.json"\r\n\r\n%s\r\n--%s--\r\n' % (edge, json.dumps(net), edge)
    status, _ = get("/api/settings/networkConfig", method="POST", body=body, headers={"Content-Type": "multipart/form-data; boundary=" + edge})
    check(status == 200 and r.ends(60) == 0, "imported network settings (HTTP %d) end it" % status)
    r.stop()
    check(network("fresh")["ntServerAddress"] == "0" and network("fresh")["runNTServer"], "they are what it has saved")
    r = Run("fresh")
    check(r.ready(), "it is ready again")
    time.sleep(QUIET)
    check(not wire.asked(r.begun) and not network("fresh")["runNTServer"], "it looks for nobody and runs no server %s" % wire.asked(r.begun))
    r.stop()
    check(not java(), "stopped, no Java is left")
    helios.close()
    board.close()
    print("start: PASS" if not failures else "start: FAIL (%d): %s" % (len(failures), "; ".join(failures)))
    sys.exit(bool(failures))


main()
