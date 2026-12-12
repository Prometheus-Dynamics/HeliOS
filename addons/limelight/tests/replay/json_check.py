#!/usr/bin/env python3
"""Lays LLJson's steps beside the add-on's log of when json is read, and says whether json followed its readers.

json_check.py OUT: OUT holds json_marks.txt (LLJson's) and addon.err.log (the add-on's lines "<table>: json read: sent (at
MS ms)" and "... not read: not made (at MS ms)"). Each reader must turn json on within 1 s of coming and off within
1 s of going; with no reader, or one that asks only for topic names, it stays off.
"""
import re, sys

out = sys.argv[1]
marks, results = {}, None
for line in open(f"{out}/json_marks.txt"):
    parts = line.split()
    if parts[0] == "helpers_results":
        results = (int(parts[1]), int(parts[2]))
    else:
        marks[parts[0]] = int(parts[1])
events = [(int(m.group(2)), m.group(1) == "read: sent")
          for m in re.finditer(r"json (read: sent|not read: not made) \(at (\d+) ms\)", open(f"{out}/addon.err.log").read())]

def state(at):
    on = False
    for t, s in events:
        if t <= at:
            on = s
    return on

def turns(start, to, limit=1000):
    """The first change to `to` after `start`, in ms, if it comes within `limit` and json was the other way at start."""
    if state(start) == to:
        return None
    for t, s in events:
        if t > start and s == to:
            return t - start if t - start <= limit else None
    return None

def stays_off(start, end):
    return not state(start) and not any(s and start < t < end for t, s in events)

failed = 0
def check(ok, what):
    global failed
    print(("ok    " if ok else "FAIL  ") + what)
    failed += not ok

check(stays_off(marks["none"], marks["helpers"]), "nothing reads it: json stays off")
for come, go, who in (("helpers", "helpers_gone", "robot code's getLatestResults (the server's own side)"),
                      ("dashboard", "dashboard_gone", "a dashboard subscribed to every topic"),
                      ("exact", "exact_gone", "a client subscribed to the json topic")):
    on, off = turns(marks[come], True), turns(marks[go], False)
    check(on is not None, f"{who}: on in {on} ms" if on is not None else f"{who}: not on within 1 s")
    check(off is not None, f"{who} gone: off in {off} ms" if off is not None else f"{who} gone: not off within 1 s")
check(stays_off(marks["topicsonly"], marks["exact"]), "a client asking only for topic names: json stays off")
if results:
    check(results[0] > 0, f"getLatestResults read tags in {results[0]} of {results[1]} calls")
print("ALL OK" if not failed else f"{failed} FAILED")
sys.exit(1 if failed else 0)
