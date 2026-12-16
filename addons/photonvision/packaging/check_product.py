#!/usr/bin/env python3
"""The add-on's Gaia product against its sources, so the lane fails where the package build would.

  check_product.py <addons/photonvision> <devices/addons/photonvision>
      The product's version is the manifest's (the board refuses a package whose two differ), and the
      prefetch's FETCHES is the hash of the files that say what it fetches: both Cargo.locks, the
      release's pin and the Makefile. Without it, gaia lock would not see that one had changed.
"""
import hashlib
import os
import sys
import tomllib


def load(*path):
    with open(os.path.join(*path), "rb") as fh:
        return tomllib.load(fh)


def main(addon, product):
    bad = []
    component = os.path.join(product, "components", "photonvision")
    manifest = load(component, "addon.toml")["addon"]["version"]
    version = load(product, "product.toml")["images"][0]["settings"]["version"]
    if version != manifest:
        bad.append("product.toml's version is %s and addon.toml's %s" % (version, manifest))
    digest = hashlib.sha256()
    for path in ((addon, "adapter", "Cargo.lock"), (addon, "start", "Cargo.lock"),
                 (addon, "packaging", "upstream.toml"), (component, "make", "Makefile")):
        with open(os.path.join(*path), "rb") as fh:
            digest.update(hashlib.sha256(fh.read()).digest())
    fetches = load(component, "component.toml")["prefetch"]["env"]["FETCHES"]
    if fetches != digest.hexdigest():
        bad.append('what the prefetch fetches has changed: set FETCHES = "%s" in component.toml, set the git sources\' '
                   "refs to Cargo.lock's, and run gaia lock" % digest.hexdigest())
    for line in bad:
        print("check_product: " + line)
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:]))
