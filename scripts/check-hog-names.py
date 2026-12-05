#!/usr/bin/env python3
"""Every gpio-hog's line name fits the kernel's, off the board.

A board file's `[[lines]]` entry with a `boot` level is a hold, and Lemnos's tree generator makes the held line a
`gpio-hog` in the board's overlay whose `line-name` is the entry's `reason` (Lemnos `service/devtree`, `line_name`:
control characters, quotes and backslashes dropped, spaces collapsed). The kernel keeps 31 characters of a hog's name
and cuts the rest: the Raze's fan line showed as "the fan header's line: held hig" (2026-12-05). So each held line's
reason, cleaned as Lemnos cleans it, is at most 31 characters; what the line is for goes in a comment beside it.

Run from the repository root; it self-tests first (a reason that fits passes, one a character over fails).
  check-hog-names.py    every devices/boards/*/lemnos-board.toml
"""

import glob
import os
import sys
import tomllib

KERNEL_MAX = 31


def line_name(text):
    """The hog's line name as Lemnos writes it into the overlay."""
    clean = "".join(c for c in text if c.isprintable() and c not in '"\\')
    return " ".join(clean.split())


def too_long(board):
    """(line, name) for each held line of a parsed board file whose hog name the kernel would cut."""
    out = []
    for entry in board.get("lines", []):
        if "boot" not in entry:
            continue
        name = line_name(entry.get("reason", ""))
        if len(name) > KERNEL_MAX:
            out.append((entry.get("line", "?"), name))
    return out


def self_test():
    fits = {"lines": [{"line": "gpio:x:1", "boot": "high", "reason": "fan header:   held high at boot"}]}
    over = {"lines": [{"line": "gpio:x:2", "boot": "low", "reason": "x" * (KERNEL_MAX + 1)}]}
    unheld = {"lines": [{"line": "gpio:x:3", "reason": "x" * 80}]}
    assert not too_long(fits), "a 29-character name was refused"
    assert too_long(over) == [("gpio:x:2", "x" * (KERNEL_MAX + 1))], "a 32-character name passed"
    assert not too_long(unheld), "a line with no boot level is no hog, yet was checked"


def main():
    self_test()
    bad = 0
    files = sorted(glob.glob(os.path.join("devices", "boards", "*", "lemnos-board.toml")))
    if not files:
        sys.exit("check-hog-names: no devices/boards/*/lemnos-board.toml (run from the repository root)")
    for path in files:
        with open(path, "rb") as handle:
            board = tomllib.load(handle)
        for line, name in too_long(board):
            print(f"{path}: {line}'s hog name is {len(name)} characters, over the kernel's {KERNEL_MAX}: {name!r}",
                  file=sys.stderr)
            bad += 1
    if bad:
        sys.exit(f"check-hog-names: {bad} hog name(s) the kernel would cut: shorten the reason, explain in a comment")
    print(f"check-hog-names: every held line's hog name fits {KERNEL_MAX} characters ({len(files)} board files)")


if __name__ == "__main__":
    main()
