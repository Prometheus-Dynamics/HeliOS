#!/usr/bin/env python3
"""A HeliOS plugin that puts out another plugin's type is built from that plugin's rev.

daedalusd refuses a plugin whose type is defined differently from the same key in a plugin already loaded (Daedalus
docs/plugins.md, the check at load). helios-fusion-source puts out Eidos's `eidos:multi_tag_pose`, taken from the
eidos-daedalus crate; when its Eidos is not the Eidos plugin's, the two definitions can differ and daedalusd drops
the fusion plugin at boot (dev.1368, 2026-12-12: a hand copy of the type, missing Eidos's new `corners`).

The rule: for each product with both an `eidos-plugin` and a `helios-fusion-source` component, every Eidos crate in
crates/Cargo.lock (the fusion plugin's lock) is at the `eidos-plugin` component's `[sources.src] ref`.

Run from the repository root. `--self-test` checks the rule on fixtures.
"""

import glob
import os
import re
import sys
import tomllib

EIDOS_SOURCE = re.compile(r'source = "git\+https://github\.com/Prometheus-Dynamics/Eidos(?:\.git)?\?[^#"]*#([0-9a-f]{40})"')


def judge(product, plugin_rev, lock_text):
    """What is wrong, as sentences."""
    revs = set(EIDOS_SOURCE.findall(lock_text))
    if not revs:
        return [f"{product}: crates/Cargo.lock holds no Eidos crate, but helios-fusion-source puts out Eidos's types"]
    return [
        f"{product}: crates/Cargo.lock (helios-fusion-source) holds Eidos {rev[:8]}, but the image's Eidos plugin is "
        f"{plugin_rev[:8]}: daedalusd refuses a type defined differently in two plugins; move both to one rev"
        for rev in sorted(revs)
        if rev != plugin_rev
    ]


def check():
    lock_path = (
        "crates/helios-fusion-source/Cargo.lock"
        if os.path.exists("crates/helios-fusion-source/Cargo.lock")
        else "crates/Cargo.lock"
    )
    with open(lock_path) as f:
        lock_text = f.read()
    errors, covered = [], []
    for product in sorted(glob.glob("devices/products/*/")):
        plugin = os.path.join(product, "components/eidos-plugin/component.toml")
        fusion = os.path.join(product, "components/helios-fusion-source/component.toml")
        if not (os.path.exists(plugin) and os.path.exists(fusion)):
            continue
        with open(plugin, "rb") as f:
            rev = tomllib.load(f)["sources"]["src"]["ref"]
        name = os.path.basename(product.rstrip("/"))
        covered.append(name)
        errors += judge(name, rev, lock_text)
    return errors, covered


def self_test():
    src = lambda rev: f'source = "git+https://github.com/Prometheus-Dynamics/Eidos.git?rev={rev[:8]}#{rev}"\n'
    a, b = "a" * 40, "b" * 40
    assert judge("p", a, src(a) + src(a)) == []
    bad = judge("p", a, src(a) + src(b))
    assert len(bad) == 1 and "Eidos bbbbbbbb" in bad[0], bad
    assert "holds no Eidos crate" in judge("p", a, "")[0]
    print("check-plugin-revs: self-test passed (one rev passes, another rev and no Eidos fail)")


def main(argv):
    if argv == ["--self-test"]:
        self_test()
        return 0
    errors, covered = check()
    for e in errors:
        print(f"check-plugin-revs: {e}", file=sys.stderr)
    if not errors:
        print(f"check-plugin-revs: the fusion plugin's Eidos is the Eidos plugin's in {', '.join(covered) or 'no product'}")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
