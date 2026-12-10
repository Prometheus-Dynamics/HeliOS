#!/usr/bin/env python3
"""The add-on's icons against docs/addons.md 4.1, so the lane refuses what the board would: SVG or
PNG, at most 64 KiB, a PNG at most 256x256; an SVG with no script, no event handler and no
reference outside itself.

  check_icons.py <icon>...
"""
import re
import struct
import sys
import xml.etree.ElementTree as ET

MAX_BYTES = 64 * 1024


def svg_problems(text):
    bad = []
    if re.search(r"<!ENTITY|<!DOCTYPE", text):
        bad.append("a DOCTYPE or entity")
    try:
        root = ET.fromstring(text)
    except ET.ParseError as e:
        return bad + ["not XML: %s" % e]
    for el in root.iter():
        tag = el.tag.rsplit("}", 1)[-1]
        if tag in ("script", "foreignObject", "image", "use", "a", "iframe", "style"):
            bad.append("element <%s>" % tag)
        for k, v in el.attrib.items():
            name = k.rsplit("}", 1)[-1]
            if name.lower().startswith("on"):
                bad.append("event handler %s" % name)
            if name == "href" or "url(" in v or "javascript:" in v.lower():
                bad.append("reference %s=%r" % (name, v))
    return bad


def problems(path):
    with open(path, "rb") as fh:
        data = fh.read()
    if len(data) > MAX_BYTES:
        return ["%d bytes, over 64 KiB" % len(data)]
    if path.endswith(".png"):
        if data[:8] != b"\x89PNG\r\n\x1a\n":
            return ["not a PNG"]
        w, h = struct.unpack(">II", data[16:24])
        return ["%dx%d, over 256x256" % (w, h)] if w > 256 or h > 256 else []
    if path.endswith(".svg"):
        return svg_problems(data.decode("utf-8"))
    return ["neither .svg nor .png"]


def main(paths):
    bad = False
    for p in paths:
        for line in problems(p):
            print("icon %s: %s" % (p, line))
            bad = True
    print("icons: %d checked, %s" % (len(paths), "FAILED" if bad else "ok"))
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
