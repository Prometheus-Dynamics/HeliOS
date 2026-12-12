#!/usr/bin/env python3
"""Every Cargo.lock an image is built from can be vendored.

Gaia vendors a Rust build's whole lock (`cargo vendor`), and `cargo vendor` refuses a lock that holds one package
name and version from two sources ("found duplicate version of package ... vendored from two sources"). Cargo itself
builds such a lock, so the api lane passes and only an image build fails: on 2026-12-12 Styx fa084507 locked Daedalus
f5e7fbc3 while HeliOS pinned e2c0a8fb, the next commit, and helios-fusion-source could not be vendored.

The rule: in each lock below, no package name and version comes from more than one source. The fix is to move the
pins together (the other repository's pin, or ours), never a second copy.

Run from the repository root. `--self-test` checks the rule on fixtures.
"""

import sys
import tomllib

# The locks Gaia builds from: the HeliOS crates, the MCU firmware, and the PhotonVision add-on's programs (its
# component's sources). The Limelight replay is a PC tool, not built into anything.
LOCKS = ["crates/Cargo.lock", "boards/Cargo.lock", "addons/photonvision/adapter/Cargo.lock",
         "addons/photonvision/start/Cargo.lock"]


def check_lock(name, lock):
    """What is wrong with one parsed Cargo.lock, as sentences."""
    sources = {}
    for package in lock.get("package", []):
        key = (package["name"], package["version"])
        sources.setdefault(key, set()).add(package.get("source", "this workspace"))
    split = {}
    for (pkg, version), got in sorted(sources.items()):
        if len(got) > 1:
            split.setdefault(tuple(sorted(got)), []).append(f"{pkg} {version}")
    return [
        f"{name}: {', '.join(pkgs)} come from {len(got)} sources ({', '.join(got)}); `cargo vendor` refuses that, so "
        "Gaia cannot build it: move the pins together"
        for got, pkgs in split.items()
    ]


def self_test():
    git = "git+https://github.com/Prometheus-Dynamics/Daedalus.git?rev="
    good = {"package": [{"name": "daedalus", "version": "3.0.1", "source": git + "a#a"},
                        {"name": "serde", "version": "1.0.0", "source": "registry+x"},
                        {"name": "serde", "version": "1.0.1", "source": "registry+x"}]}
    bad = {"package": [{"name": "daedalus", "version": "3.0.1", "source": git + "a#a"},
                       {"name": "daedalus", "version": "3.0.1", "source": git + "b#b"}]}
    if check_lock("good", good):
        sys.exit("check-vendorable-locks: self-test: a lock with one source per version was refused")
    errors = check_lock("bad", bad)
    if len(errors) != 1 or "daedalus 3.0.1" not in errors[0]:
        sys.exit(f"check-vendorable-locks: self-test: a lock with two sources of one version passed: {errors}")
    print("check-vendorable-locks: self-test passed (one source per version passes, two are refused)")


def main():
    if sys.argv[1:] == ["--self-test"]:
        self_test()
        return
    errors = []
    for path in LOCKS:
        with open(path, "rb") as f:
            errors += check_lock(path, tomllib.load(f))
    if errors:
        sys.exit("\n".join(f"check-vendorable-locks: {e}" for e in errors))
    print(f"check-vendorable-locks: {len(LOCKS)} locks, one source for every package version")


main()
