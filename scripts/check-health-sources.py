#!/usr/bin/env python3
"""Every file: health source a slot trial waits for is made by the image that carries the board file.

A board file's system-slots device may name `file:<path>` health sources: a trial confirms only while each
file exists and was modified since the boot began (Lemnos docs/boards.md, "Trial settings"). A path nothing
in the image makes is never good, so every trial of that image would fall back. For every image of every
product (merged as Gaia merges `extends`, through scripts/product-view.py) whose components install the
board's Lemnos file (`from = { description = "lemnos" }`), each `file:` source must be:
  - made by an ExecStartPost= line of a systemd drop-in some component of that image installs
    (`%N` read as the drop-in's unit name), and
  - removed by an ExecStopPost= line of the same drop-in, so a stopped unit's mark does not outlive it.

Run from the repository root. `--self-test` checks the rule on fixtures.
"""

import importlib.util
import os
import re
import sys
import tempfile
import tomllib

HERE = os.path.dirname(os.path.abspath(__file__))


def product_view():
    spec = importlib.util.spec_from_file_location("product_view", os.path.join(HERE, "product-view.py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def load(path):
    with open(path, "rb") as handle:
        return tomllib.load(handle)


def health_files(lemnos_board):
    """The file: paths in the board file's system-slots health lists."""
    out = []
    for device in load(lemnos_board).get("devices", []):
        if device.get("driver") == "system-slots":
            for source in device.get("config", {}).get("health", []):
                if source.startswith("file:"):
                    out.append(source[len("file:"):])
    return out


def marks(component_dir, data):
    """{path: (made, removed)} from the drop-ins this component installs."""
    out = {}
    for entry in data.get("install", []):
        src, to = entry.get("from", {}), entry.get("to", "")
        m = re.match(r"^/(?:etc|usr/lib)/systemd/system/([^/]+)\.service\.d/[^/]+\.conf$", to)
        if not (m and isinstance(src, dict) and "file" in src):
            continue
        unit = m[1]
        with open(os.path.join(component_dir, src["file"]), encoding="utf-8") as handle:
            text = handle.read().replace("%N", unit)
        for line in text.splitlines():
            for key, slot in (("ExecStartPost=", 0), ("ExecStopPost=", 1)):
                if line.startswith(key):
                    for path in re.findall(r"(/run/\S+?)(?=['\"\s]|$)", line):
                        got = out.setdefault(path, [False, False])
                        got[slot] = True
    return out


def check(devices):
    bad = []
    view = product_view()
    for product in sorted(os.listdir(os.path.join(devices, "products"))):
        path = os.path.join(devices, "products", product, "product.toml")
        if not os.path.isfile(path):
            continue
        merged, _bases = view.merged(path)
        base = os.path.dirname(path)
        comps = merged.get("components", {})
        for image in merged.get("images", []):
            names = image.get("components", [])
            dirs = {n: os.path.normpath(os.path.join(base, os.path.dirname(comps[n]))) for n in names if n in comps}
            datas = {n: load(os.path.join(d, "component.toml")) for n, d in dirs.items()}
            carries = any(
                isinstance(e.get("from"), dict) and e["from"].get("description") == "lemnos"
                for d in datas.values()
                for e in d.get("install", [])
            )
            if not carries or "board" not in image:
                continue
            board = os.path.normpath(os.path.join(base, image["board"]))
            lemnos = load(board).get("descriptions", {}).get("lemnos")
            if not lemnos:
                continue
            lemnos_board = os.path.join(os.path.dirname(board), lemnos)
            made = {}
            for n, d in dirs.items():
                for p, (start, stop) in marks(d, datas[n]).items():
                    got = made.setdefault(p, [False, False])
                    got[0] |= start
                    got[1] |= stop
            for p in health_files(lemnos_board):
                start, stop = made.get(p, (False, False))
                where = f"{product} ({os.path.relpath(lemnos_board, devices)})"
                if not start:
                    bad.append(f"{where}: the trial waits for file:{p}, and no drop-in of the image makes it at a unit's start: every trial would fall back")
                elif not stop:
                    bad.append(f"{where}: file:{p} is made at a unit's start but never removed at its stop: a dead unit would still look healthy")
    return bad


def self_test():
    board_toml = '[descriptions]\nlemnos = "lemnos-board.toml"\n'
    lemnos = '[[devices]]\nid = "slots"\ndriver = "system-slots"\nconfig = {{ health = [{health}] }}\n'
    comp_board = '[[install]]\nfrom = { description = "lemnos" }\nto = "/etc/lemnos/board.toml"\n'
    comp_mark = '[[install]]\nfrom = { file = "files/mark.conf" }\nto = "/etc/systemd/system/svc.service.d/40.conf"\n'
    good_mark = "[Service]\nExecStartPost=+/bin/sh -c 'touch /run/h/%N'\nExecStopPost=+/bin/rm -f /run/h/%N\n"
    product = (
        '[components]\nb = "../../components/b/component.toml"\nm = "../../components/m/component.toml"\n'
        '[[images]]\nboard = "../../boards/x/board.toml"\ncomponents = ["b", "m"]\n'
    )
    cases = {
        "made and removed": ('"file:/run/h/svc"', good_mark, True),
        "no health file": ('"device:gadget"', good_mark, True),
        "never made": ('"file:/run/h/other"', good_mark, False),
        "never removed": ('"file:/run/h/svc"', "[Service]\nExecStartPost=+/bin/touch /run/h/%N\n", False),
    }
    failed = []
    for name, (health, mark, ok) in cases.items():
        with tempfile.TemporaryDirectory() as devices:
            for sub in ("boards/x", "components/b", "components/m/files", "products/p"):
                os.makedirs(os.path.join(devices, sub))
            files = {
                "boards/x/board.toml": board_toml,
                "boards/x/lemnos-board.toml": lemnos.format(health=health),
                "components/b/component.toml": comp_board,
                "components/m/component.toml": comp_mark,
                "components/m/files/mark.conf": mark,
                "products/p/product.toml": product,
            }
            for rel, text in files.items():
                with open(os.path.join(devices, rel), "w") as handle:
                    handle.write(text)
            bad = check(devices)
            if (not bad) != ok:
                failed.append(f"{name}: expected {'pass' if ok else 'fail'}, got {bad or 'pass'}")
    if failed:
        print("check-health-sources: self-test FAILED:\n  " + "\n  ".join(failed))
        return 1
    print(f"check-health-sources: self-test passed ({len(cases)} fixtures)")
    return 0


def main():
    if "--self-test" in sys.argv[1:]:
        return self_test()
    bad = check("devices")
    if bad:
        print("check-health-sources: FAILED\n  " + "\n  ".join(bad))
        return 1
    print("check-health-sources: every file: health source is made at a unit's start and removed at its stop")
    return 0


if __name__ == "__main__":
    sys.exit(main())
