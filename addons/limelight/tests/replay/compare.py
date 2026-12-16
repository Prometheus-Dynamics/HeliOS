#!/usr/bin/env python3
"""What Limelight's library read against the truth: compare.py FRAMES OUT [--gate]

With --gate it fails (exit 1) unless MegaTag1 gave an estimate on at least 95% of the frames, its position error
is at most 2 cm at the median and 15 cm at the 95th percentile, and MegaTag2's (given the true heading) at most
3 cm at the 95th percentile: the clean renders' figures with room, so a change that loses accuracy shows.

FRAMES holds truth.json (render_field.py); OUT holds estimates.jsonl (LLReplay.java). Writes OUT/report.md and
OUT/summary.json: for MegaTag1 (botpose_wpiblue) and MegaTag2 (botpose_orb_wpiblue, with the robot's true heading
given), how often there was an estimate, and the median and 95th percentile of the error in position (x, y) and
heading, by the mean distance from the camera to the tags the estimate used, and by how many tags it used.
"""
import json, math, os, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from render_field import TAGS

BINS = [(0, 2), (2, 3), (3, 4), (4, 5), (5, 7), (7, 99)]


def q(v, p):
    if not v:
        return float("nan")
    v = sorted(v)
    return v[min(len(v) - 1, int(len(v) * p))]


def wrap(d):
    return (d + 180) % 360 - 180


def main():
    frames, out = sys.argv[1], sys.argv[2]
    truth = json.load(open(os.path.join(frames, "truth.json")))
    got_lines = {}
    for l in open(os.path.join(out, "estimates.jsonl")):
        d = json.loads(l)
        got_lines[d["frame"]] = d
    # Every frame of the truth: one with nothing read counts as no estimate.
    lines = [got_lines.get(k, {"frame": k}) for k in range(len(truth["views"]))]
    where = {t[0]: t[1:4] for t in TAGS}
    rows = []
    for line in lines:
        view = truth["views"][line["frame"]]
        rx, ry, _, _, _, ryaw = view["robot"]
        cam = view["camera_position"]
        row = {"frame": line["frame"], "stretch": view.get("stretch"), "in_view": len(view.get("tag_m", {}))}
        for name in ("mt1", "mt2"):
            e = line.get(name)
            if not e or not e["valid"]:
                row[name] = None
                continue
            dist = [math.dist(cam, where[i]) for i in e["ids"] if i in where]
            row[name] = {
                "m": math.hypot(e["x"] - rx, e["y"] - ry),
                "deg": abs(wrap(e["yaw"] - ryaw)),
                "dist": sum(dist) / len(dist) if dist else float("nan"),
                "tags": e["tags"],
                "reported_dist": e["avg_dist"],
            }
        row["stddevs"] = line.get("stddevs") or []
        # Each error against the deviation said for it: MegaTag1 x, y, yaw; MegaTag2 x, y.
        d = row["stddevs"]
        z = {}
        if len(d) == 12:
            for name, off in (("mt1", 0), ("mt2", 6)):
                e = line.get(name)
                if e and e["valid"]:
                    z[name] = [abs(e["x"] - rx) / d[off] if d[off] > 0 else None,
                               abs(e["y"] - ry) / d[off + 1] if d[off + 1] > 0 else None]
                    if name == "mt1":
                        z[name].append(abs(wrap(e["yaw"] - ryaw)) / d[5] if d[5] > 0 else None)
        row["z"] = z
        rows.append(row)

    summary = {"frames": len(rows)}
    md = ["# Limelight add-on against truth", "",
          f"{len(rows)} rendered views of the 2026 field{' from ' + truth['render']['source'] if 'source' in truth.get('render', {}) else ''} ({truth['width']}x{truth['height']}, {truth['field']}),",
          "read through Limelight's own library. Position error is in x and y on the field; heading error in degrees.", ""]
    for name, title in (("mt1", "MegaTag1 (botpose_wpiblue)"), ("mt2", "MegaTag2 (botpose_orb_wpiblue, true heading given)")):
        got = [r[name] for r in rows if r[name]]
        s = {"estimates": len(got),
             "m_p50": q([g["m"] for g in got], .5), "m_p95": q([g["m"] for g in got], .95),
             "deg_p50": q([g["deg"] for g in got], .5), "deg_p95": q([g["deg"] for g in got], .95)}
        md += [f"## {title}", "",
               f"An estimate on {len(got)} of {len(rows)} frames. Position error median {100 * s['m_p50']:.1f} cm, "
               f"p95 {100 * s['m_p95']:.1f} cm; heading median {s['deg_p50']:.2f}°, p95 {s['deg_p95']:.2f}°.", "",
               "| Tags' mean distance | Frames | Position p50 | Position p95 | Heading p50 | Heading p95 |",
               "|---|---|---|---|---|---|"]
        s["by_distance"] = []
        for lo, hi in BINS:
            b = [g for g in got if lo <= g["dist"] < hi]
            if not b:
                continue
            m, d = [g["m"] for g in b], [g["deg"] for g in b]
            md.append(f"| {lo}–{hi if hi < 99 else '…'} m | {len(b)} | {100 * q(m, .5):.1f} cm | {100 * q(m, .95):.1f} cm "
                      f"| {q(d, .5):.2f}° | {q(d, .95):.2f}° |")
            s["by_distance"].append({"from": lo, "to": hi, "n": len(b), "m_p50": q(m, .5), "m_p95": q(m, .95),
                                     "deg_p50": q(d, .5), "deg_p95": q(d, .95)})
        md += ["", "| Tags used | Frames | Position p50 | Position p95 | Heading p50 | Heading p95 |", "|---|---|---|---|---|---|"]
        s["by_tags"] = []
        for label, ok in (("1", lambda n: n == 1), ("2", lambda n: n == 2), ("3 or more", lambda n: n >= 3)):
            b = [g for g in got if ok(g["tags"])]
            if not b:
                continue
            m, d = [g["m"] for g in b], [g["deg"] for g in b]
            md.append(f"| {label} | {len(b)} | {100 * q(m, .5):.1f} cm | {100 * q(m, .95):.1f} cm | {q(d, .5):.2f}° | {q(d, .95):.2f}° |")
            s["by_tags"].append({"tags": label, "n": len(b), "m_p50": q(m, .5), "m_p95": q(m, .95)})
        if any(r["stretch"] for r in rows):
            md += ["", "| What the robot was doing | Frames | Tags in view | Estimates | Position p50 | Position p95 | Heading p50 | Heading p95 |",
                   "|---|---|---|---|---|---|---|---|"]
            s["by_stretch"] = []
            for label in ("other", "fast turn", "tag-free"):
                these = [r for r in rows if r["stretch"] == label]
                if not these:
                    continue
                b = [r[name] for r in these if r[name]]
                m, d = [g["m"] for g in b], [g["deg"] for g in b]
                seen = sum(1 for r in these if r["in_view"])
                cells = (f"{100 * q(m, .5):.1f} cm | {100 * q(m, .95):.1f} cm | {q(d, .5):.2f}° | {q(d, .95):.2f}°"
                         if b else "– | – | – | –")
                md.append(f"| {label} | {len(these)} | {seen} | {len(b)} | {cells} |")
                s["by_stretch"].append({"stretch": label, "n": len(these), "in_view": seen, "estimates": len(b),
                                        "m_p50": q(m, .5), "m_p95": q(m, .95), "deg_p50": q(d, .5), "deg_p95": q(d, .95)})
        off = [abs(l[name]["frame_off_ms"]) for l in lines if l.get(name) and "frame_off_ms" in l[name]]
        if off:
            md += ["", f"Its timestamp against its frame's time: median {q(off, .5):.1f} ms, p95 {q(off, .95):.1f} ms off."]
            s["timestamp_off_ms_p50"] = q(off, .5)
        rd = [abs(g["reported_dist"] - g["dist"]) for g in got if not math.isnan(g["dist"])]
        md += ["", f"botpose's own average tag distance against the truth's: median off by {100 * q(rd, .5):.1f} cm.", ""]
        summary[name] = s
    worst = sorted((r for r in rows if r["mt1"]), key=lambda r: -r["mt1"]["m"])[:5]
    md += ["## Worst MegaTag1 frames", "", "| Frame | Error | Heading | Tags | Distance |", "|---|---|---|---|---|"]
    md += [f"| {r['frame']} | {100 * r['mt1']['m']:.1f} cm | {r['mt1']['deg']:.2f}° | {r['mt1']['tags']} | {r['mt1']['dist']:.1f} m |" for r in worst]
    devs = [r["stddevs"] for r in rows if r["stddevs"]]
    md += ["", f"stddevs: filled on {len(devs)} of {len(rows)} frames." + ("" if devs else " Not said: the board's results carried no covariance.")]
    if devs:
        md += ["", "How honest they are: the share of errors within one and two deviations (a Gaussian's: 68% and 95%), "
               "and the median deviation said.", "",
               "| | Errors | Within 1σ | Within 2σ | Median σ |", "|---|---|---|---|---|"]
        summary["stddevs"] = {}
        for name, k, label, unit, scale in (("mt1", 0, "MegaTag1 x", "cm", 100), ("mt1", 1, "MegaTag1 y", "cm", 100),
                                            ("mt1", 2, "MegaTag1 yaw", "°", 1), ("mt2", 0, "MegaTag2 x", "cm", 100),
                                            ("mt2", 1, "MegaTag2 y", "cm", 100)):
            zs = [r["z"][name][k] for r in rows if name in r.get("z", {}) and r["z"][name][k] is not None]
            if not zs:
                continue
            col = {"mt1": [0, 1, 5], "mt2": [6, 7]}[name][k]
            sig = [r["stddevs"][col] for r in rows if name in r.get("z", {})]
            one, two = sum(z <= 1 for z in zs) / len(zs), sum(z <= 2 for z in zs) / len(zs)
            md.append(f"| {label} | {len(zs)} | {100 * one:.0f}% | {100 * two:.0f}% | {scale * q(sig, .5):.2f} {unit} |")
            summary["stddevs"][label] = {"n": len(zs), "within_1": one, "within_2": two, "median_sigma": q(sig, .5)}
    faults = []
    if "--gate" in sys.argv:
        one, two = summary["mt1"], summary["mt2"]
        if one["estimates"] < 0.95 * len(rows):
            faults.append(f"MegaTag1 on {one['estimates']} of {len(rows)} frames, under 95%")
        if not one["m_p50"] <= 0.02:
            faults.append(f"MegaTag1 median {100 * one['m_p50']:.1f} cm, over 2")
        if not one["m_p95"] <= 0.15:
            faults.append(f"MegaTag1 p95 {100 * one['m_p95']:.1f} cm, over 15")
        if not two["m_p95"] <= 0.03:
            faults.append(f"MegaTag2 p95 {100 * two['m_p95']:.1f} cm, over 3")
        md += ["", "Gate: " + ("PASS" if not faults else "FAIL: " + "; ".join(faults))]
    open(os.path.join(out, "report.md"), "w").write("\n".join(md) + "\n")
    json.dump(summary, open(os.path.join(out, "summary.json"), "w"), indent=1)
    print("\n".join(md))
    sys.exit(1 if faults else 0)


if __name__ == "__main__":
    main()
