#!/usr/bin/env python3
"""The data roots a start check insists on are made by a tmpfiles line of their own.

orion-comm's ExecStartPre lines (raze-base-files 30-raze-ways-in.conf, and any drop-in of the same form) refuse
to start when a data root such as /data/app is not owned and moded as they say. An application's tmpfiles line
for a directory below that root (d /data/app/photonvision ...) makes the root itself, as root:root 0755, when no
line names the root, and orion-comm then never starts (Raze #1, pv1494, 2026-11-30). So for every path such a
check names:
  1. a tmpfiles.d file some component installs has a d/D/z line for exactly that path, owner, group and mode;
  2. with systemd-tmpfiles on this machine: in a scratch root holding those tmpfiles files plus a child line in a
     file that sorts first, a --dry-run makes the root before the child (the root's line, not the child's
     parent-making, decides its owner).

Run from the repository root. `--self-test` checks the rule on fixtures.
"""

import glob
import os
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib

# p=<path>; ... install -d -m <mode> -o <user> -g <group> "$$p"
CHECK = re.compile(r"p=(/\S+?);.*?install -d -m (\d+) -o (\S+) -g (\S+) ")


def installs(devices):
    """(component dir, from file, to path) for every [[install]] of a file, in every component under devices."""
    out = []
    for toml in sorted(glob.glob(os.path.join(devices, "**", "component.toml"), recursive=True)):
        with open(toml, "rb") as handle:
            data = tomllib.load(handle)
        for entry in data.get("install", []):
            src = entry.get("from", {})
            if isinstance(src, dict) and "file" in src and "to" in entry:
                out.append((os.path.dirname(toml), src["file"], entry["to"]))
    return out


def required(devices):
    """{path: (mode, user, group, where)} from every installed file's start checks."""
    want = {}
    for comp, src, _to in installs(devices):
        path = os.path.join(comp, src)
        if not os.path.isfile(path):
            continue
        with open(path, encoding="utf-8", errors="replace") as handle:
            for line in handle:
                if not line.startswith("ExecStartPre="):
                    continue
                for m in CHECK.finditer(line):
                    want[m[1]] = (m[2].lstrip("0") or "0", m[3], m[4], path)
    return want


def tmpfiles(devices):
    """[(installed name, source path)] of every tmpfiles.d file a component installs."""
    return [
        (os.path.basename(to), os.path.join(comp, src))
        for comp, src, to in installs(devices)
        if re.match(r"^/(usr/lib|etc)/tmpfiles\.d/[^/]+\.conf$", to)
    ]


def lines(path):
    with open(path, encoding="utf-8") as handle:
        for line in handle:
            parts = line.split()
            if parts and not parts[0].startswith("#"):
                yield parts


def check(devices):
    bad = []
    want = required(devices)
    files = tmpfiles(devices)
    made = {}
    for _name, src in files:
        for parts in lines(src):
            if len(parts) >= 5 and parts[0] in ("d", "D", "z"):
                made[parts[1]] = (parts[2].lstrip("0") or "0", parts[3], parts[4], src)
    for path, (mode, user, group, where) in sorted(want.items()):
        got = made.get(path)
        if got is None:
            bad.append(
                f"{path}: {where} refuses to start unless it is {user}:{group} {mode}, and no component's tmpfiles.d "
                f"line makes it: a tmpfiles line for a directory below it would make it root:root 0755"
            )
        elif got[:3] != (mode, user, group):
            bad.append(f"{path}: {got[3]} makes it {got[1]}:{got[2]} {got[0]}, but {where} wants {user}:{group} {mode}")
    tool = shutil.which("systemd-tmpfiles")
    if tool and want and not bad:
        bad += order(tool, files, want)
    return bad


def order(tool, files, want):
    """The dry run: each root is made before a child named in a file that sorts first."""
    bad = []
    with tempfile.TemporaryDirectory() as root:
        os.makedirs(os.path.join(root, "etc"))
        os.makedirs(os.path.join(root, "usr/lib/tmpfiles.d"))
        groups = {g for _m, _u, g, _w in want.values()} | {"root"}
        users = {u for _m, u, _g, _w in want.values()} | {"root"}
        with open(os.path.join(root, "etc/group"), "w") as handle:
            for n, g in enumerate(sorted(groups)):
                handle.write(f"{g}:x:{0 if g == 'root' else 900 + n}:\n")
        with open(os.path.join(root, "etc/passwd"), "w") as handle:
            for n, u in enumerate(sorted(users)):
                uid = 0 if u == "root" else 900 + n
                handle.write(f"{u}:x:{uid}:{uid}::/:/bin/sh\n")
        for name, src in files:
            shutil.copy(src, os.path.join(root, "usr/lib/tmpfiles.d", name))
        with open(os.path.join(root, "usr/lib/tmpfiles.d", "00-0-a-child.conf"), "w") as handle:
            for path in want:
                handle.write(f"d {path}/child 0755 root root -\n")
        run = subprocess.run(
            [tool, f"--root={root}", "--create", "--dry-run"], capture_output=True, text=True, check=False
        )
        said = [line.replace(root, "", 1) for line in (run.stdout + run.stderr).splitlines()]
        for path in sorted(want):
            mine = f"Would create directory {path}"
            child = f"Would create directory {path}/child"
            if mine not in said or child not in said or said.index(mine) > said.index(child):
                bad.append(
                    f"{path}: systemd-tmpfiles --dry-run does not make it before a child named in a file that sorts "
                    f"first; it said: {said}"
                )
    return bad


def self_test():
    good_comp = """
[[install]]
from = { file = "files/drop.conf" }
to = "/etc/systemd/system/orion-comm.service.d/30.conf"
[[install]]
from = { file = "files/roots.conf" }
to = "/usr/lib/tmpfiles.d/00-roots.conf"
"""
    drop = (
        "[Service]\nExecStartPre=+/bin/sh -c 'p=/data/app; [ -d \"$$p\" ] || install -d -m 2770 -o root -g appdata "
        '"$$p" || exit\'\n'
    )
    cases = {
        "good": (good_comp, "d /data/app 2770 root appdata -\n", True),
        "no root line": (good_comp, "d /data/app/photonvision 2770 root appdata -\n", False),
        "wrong owner": (good_comp, "d /data/app 0755 root root -\n", False),
        "not installed": (good_comp.split("[[install]]\nfrom = { file = \"files/roots.conf\" }")[0], "", False),
    }
    failed = []
    for name, (comp, roots, ok) in cases.items():
        with tempfile.TemporaryDirectory() as devices:
            c = os.path.join(devices, "components", "x")
            os.makedirs(os.path.join(c, "files"))
            with open(os.path.join(c, "component.toml"), "w") as handle:
                handle.write(comp)
            with open(os.path.join(c, "files/drop.conf"), "w") as handle:
                handle.write(drop)
            with open(os.path.join(c, "files/roots.conf"), "w") as handle:
                handle.write(roots)
            bad = check(devices)
            if (not bad) != ok:
                failed.append(f"{name}: expected {'pass' if ok else 'fail'}, got {bad or 'pass'}")
    if failed:
        print("check-data-owners: self-test FAILED:\n  " + "\n  ".join(failed))
        return 1
    print(f"check-data-owners: self-test passed ({len(cases)} fixtures)")
    return 0


def main():
    if "--self-test" in sys.argv[1:]:
        return self_test()
    bad = check("devices")
    if bad:
        print("check-data-owners: FAILED\n  " + "\n  ".join(bad))
        return 1
    print(f"check-data-owners: {len(required('devices'))} data roots are made by their own tmpfiles lines")
    return 0


if __name__ == "__main__":
    sys.exit(main())
