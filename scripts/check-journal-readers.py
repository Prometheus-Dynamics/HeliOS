#!/usr/bin/env python3
"""helios-api can read the journal on every image and package that runs it.

board.journal, board.journal.units and board.logs.fetch read the journal, where the board's stack logs (its units
write there, not to files). journald lets a user read the system journal through the group `systemd-journal`, so
every systemd unit under `devices/` that starts `/usr/bin/helios-api` must run it as root, as a member of that group
through its own `SupplementaryGroups=` or `Group=`, or as a user the unit's product's sysusers files put in it
(`m <user> systemd-journal`). A plain install of the product is then enough: nothing needs adding on the board.

Run from the repository root:
  check-journal-readers.py              check every unit under devices/
  check-journal-readers.py --self-test  refuse the bad fixture cases and pass the good ones
"""

import os
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
DEVICES = os.path.join(os.path.dirname(HERE), "devices")
GROUP = "systemd-journal"
EXEC = re.compile(r"^\s*ExecStart\s*=\s*[-@:+!]*(\S+)")
KEY = re.compile(r"^\s*(User|Group|SupplementaryGroups)\s*=\s*(.*?)\s*$")
MEMBER = re.compile(r"^\s*m\s+(\S+)\s+(\S+)")


def unit_facts(text):
    """The unit's ExecStart programs, its User, Group and supplementary groups."""
    programs, user, group, extra = [], None, None, []
    for line in text.splitlines():
        m = EXEC.match(line)
        if m:
            programs.append(m[1])
        m = KEY.match(line)
        if m:
            key, value = m[1], m[2]
            if key == "User":
                user = value
            elif key == "Group":
                group = value
            elif value:
                extra.extend(value.split())
            else:
                extra = []  # an empty assignment resets the list
    return programs, user, group, extra


def members(sysusers_texts):
    """The users each sysusers text puts in the journal group."""
    found = set()
    for text in sysusers_texts:
        for line in text.splitlines():
            m = MEMBER.match(line)
            if m and m[2] == GROUP:
                found.add(m[1])
    return found


def problem(text, journal_members):
    """Why the unit's helios-api cannot read the journal, or None."""
    programs, user, group, extra = unit_facts(text)
    if not any(p.endswith("/helios-api") for p in programs):
        return None
    if user in (None, "root", "0"):
        return None
    if group == GROUP or GROUP in extra or user in journal_members:
        return None
    return f"runs helios-api as {user} without the group {GROUP} (SupplementaryGroups=, or `m {user} {GROUP}` in sysusers)"


def product_dir(path):
    """The product directory a file under devices/products belongs to (the tree it installs with)."""
    parts = os.path.relpath(path, DEVICES).split(os.sep)
    if len(parts) > 2 and parts[0] == "products":
        return os.path.join(DEVICES, parts[0], parts[1])
    return os.path.dirname(path)


def check_tree():
    units, sysusers = [], {}
    for root, _dirs, files in os.walk(DEVICES):
        for name in files:
            path = os.path.join(root, name)
            if name.endswith(".service"):
                units.append(path)
            elif os.sep + "sysusers.d" + os.sep in path + os.sep or name.endswith(".sysusers"):
                with open(path, encoding="utf-8") as handle:
                    sysusers.setdefault(product_dir(path), []).append(handle.read())
    failures, checked = [], 0
    for path in sorted(units):
        with open(path, encoding="utf-8") as handle:
            text = handle.read()
        if not any(p.endswith("/helios-api") for p in unit_facts(text)[0]):
            continue
        checked += 1
        why = problem(text, members(sysusers.get(product_dir(path), [])))
        if why:
            failures.append(f"{os.path.relpath(path, os.path.dirname(DEVICES))}: {why}")
    return failures, checked


def self_test():
    good = [
        ("supplementary group", "[Service]\nUser=helios\nSupplementaryGroups=orion systemd-journal\nExecStart=/usr/bin/helios-api\n", set()),
        ("primary group", "[Service]\nUser=helios\nGroup=systemd-journal\nExecStart=/usr/bin/helios-api\n", set()),
        ("sysusers member", "[Service]\nUser=helios\nExecStart=/usr/bin/helios-api\n", {"helios"}),
        ("root", "[Service]\nExecStart=/usr/bin/helios-api\n", set()),
        ("another program", "[Service]\nUser=x\nExecStart=/usr/bin/orion\n", set()),
    ]
    bad = [
        ("no journal group", "[Service]\nUser=helios\nSupplementaryGroups=orion\nExecStart=/usr/bin/helios-api\n", set()),
        ("list reset", "[Service]\nUser=helios\nSupplementaryGroups=systemd-journal\nSupplementaryGroups=\nExecStart=/usr/bin/helios-api\n", set()),
        ("another user is the member", "[Service]\nUser=helios\nExecStart=/usr/bin/helios-api\n", {"orion"}),
    ]
    ok = True
    for name, text, users in good:
        if problem(text, users):
            print(f"check-journal-readers: self-test: good case refused: {name}", file=sys.stderr)
            ok = False
    for name, text, users in bad:
        if not problem(text, users):
            print(f"check-journal-readers: self-test: bad case passed: {name}", file=sys.stderr)
            ok = False
    if members(["u helios 907 x /\nm helios systemd-journal\nm helios orion\n"]) != {"helios"}:
        print("check-journal-readers: self-test: sysusers member not read", file=sys.stderr)
        ok = False
    return ok


def main():
    if sys.argv[1:] == ["--self-test"]:
        if not self_test():
            sys.exit(1)
        print("check-journal-readers: self-test passed (good units pass, bad ones are refused)")
    failures, checked = check_tree()
    if failures:
        for failure in failures:
            print(f"check-journal-readers: {failure}", file=sys.stderr)
        sys.exit(1)
    if checked == 0:
        print("check-journal-readers: no unit runs helios-api: nothing was checked", file=sys.stderr)
        sys.exit(1)
    print(f"check-journal-readers: ok ({checked} helios-api units can read the journal)")


if __name__ == "__main__":
    main()
