#!/usr/bin/env python3
"""An image that names its board at runtime carries no static hostname.

On a read-only root a board's name cannot be written to /etc/hostname, so a component writes the kernel's hostname at
boot (orion-node-name: <prefix>-<last 8 serial digits>). Buildroot's BR2_TARGET_GENERIC_HOSTNAME (default "buildroot")
would still put a static name in /etc/hostname and a "127.0.1.1 <name>" line in /etc/hosts, so every board of the
product says "buildroot" there (Raze #1, pv1495, 2026-11-30). With it set to "" Buildroot writes neither, systemd gets
no fallback name, and nsswitch's myhostname answers for the runtime name.

For every image of every product (merged as Gaia merges `extends`, scripts/product-view.py) with a component named in
RUNTIME_NAMERS that installs a file writing /proc/sys/kernel/hostname, the image's Buildroot fragments must set
BR2_TARGET_GENERIC_HOSTNAME="" (the last line naming it wins, as in Kconfig), and must turn on
BR2_PACKAGE_SYSTEMD_MYHOSTNAME when they name it at all (it is on by default with systemd).

Run from the repository root. `--self-test` checks the rule on fixtures.
"""

import importlib.util
import os
import re
import sys
import tempfile
import tomllib

HERE = os.path.dirname(os.path.abspath(__file__))
SETTER = "/proc/sys/kernel/hostname"
# Components that name the board at runtime with no static fallback. bench-hostname is not here: it keeps the base's
# static name when the serial cannot be read (its script says so), so its products carry one on purpose.
RUNTIME_NAMERS = {"orion-node-name"}


def product_view():
    spec = importlib.util.spec_from_file_location("product_view", os.path.join(HERE, "product-view.py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def load(path):
    with open(path, "rb") as handle:
        return tomllib.load(handle)


def sets_hostname(component_dir, data):
    """True when a file this component installs writes the kernel's hostname."""
    for entry in data.get("install", []):
        src = entry.get("from", {})
        if isinstance(src, dict) and "file" in src:
            path = os.path.join(component_dir, src["file"])
            if os.path.isfile(path):
                with open(path, encoding="utf-8", errors="replace") as handle:
                    if SETTER in handle.read():
                        return True
    return False


def last_value(fragments, symbol):
    """The value the last line naming `symbol` gives it across the fragments, in order; None when none names it."""
    value = None
    pattern = re.compile(rf"^(?:{symbol}=(.*)|# {symbol} is not set)\s*$")
    for path in fragments:
        with open(path, encoding="utf-8") as handle:
            for line in handle:
                m = pattern.match(line.strip())
                if m:
                    value = m[1] if m[1] is not None else "n"
    return value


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
            os_ = image.get("os") or {}
            if os_.get("provider") != "buildroot":
                continue
            setters = []
            for n in image.get("components", []):
                if n not in comps or n not in RUNTIME_NAMERS:
                    continue
                d = os.path.normpath(os.path.join(base, os.path.dirname(comps[n])))
                if sets_hostname(d, load(os.path.join(d, "component.toml"))):
                    setters.append(n)
            if not setters:
                continue
            frags = [os.path.normpath(os.path.join(base, f)) for f in os_.get("fragments", [])]
            where = f"{product} image {image.get('name', '?')} (hostname set at runtime by {', '.join(setters)})"
            name = last_value(frags, "BR2_TARGET_GENERIC_HOSTNAME")
            if name != '""':
                bad.append(
                    f"{where}: its fragments leave BR2_TARGET_GENERIC_HOSTNAME {'unset (Buildroot default buildroot)' if name is None else '= ' + name}: "
                    f"/etc/hostname and /etc/hosts would carry a static name; set it to \"\""
                )
            myhost = last_value(frags, "BR2_PACKAGE_SYSTEMD_MYHOSTNAME")
            if myhost not in (None, "y"):
                bad.append(f"{where}: BR2_PACKAGE_SYSTEMD_MYHOSTNAME is off: nothing would resolve the runtime name")
    return bad


def self_test():
    setter = "#!/bin/sh\nprintf '%s' x > /proc/sys/kernel/hostname\n"
    comp = '[[install]]\nfrom = { file = "files/name" }\nto = "/usr/libexec/name"\n'
    product = (
        '[components]\norion-node-name = "../../components/n/component.toml"\n'
        '[[images]]\nname = "i"\ncomponents = ["orion-node-name"]\n'
        'os = {{ provider = "buildroot", source = "buildroot", fragments = ["os.fragment"] }}\n'
    )
    cases = {
        "empty name": ('BR2_TARGET_GENERIC_HOSTNAME=""\n', setter, True),
        "default name": ("BR2_PACKAGE_SYSTEMD=y\n", setter, False),
        "static name": ('BR2_TARGET_GENERIC_HOSTNAME="buildroot"\n', setter, False),
        "emptied then named again": ('BR2_TARGET_GENERIC_HOSTNAME=""\nBR2_TARGET_GENERIC_HOSTNAME="x"\n', setter, False),
        "myhostname off": ('BR2_TARGET_GENERIC_HOSTNAME=""\n# BR2_PACKAGE_SYSTEMD_MYHOSTNAME is not set\n', setter, False),
        "no runtime name": ("BR2_PACKAGE_SYSTEMD=y\n", "#!/bin/sh\ntrue\n", True),
    }
    failed = []
    for name, (fragment, script, ok) in cases.items():
        with tempfile.TemporaryDirectory() as devices:
            for sub in ("components/n/files", "products/p"):
                os.makedirs(os.path.join(devices, sub))
            files = {
                "components/n/component.toml": comp,
                "components/n/files/name": script,
                "products/p/product.toml": product.format(),
                "products/p/os.fragment": fragment,
            }
            for rel, text in files.items():
                with open(os.path.join(devices, rel), "w") as handle:
                    handle.write(text)
            bad = check(devices)
            if (not bad) != ok:
                failed.append(f"{name}: expected {'pass' if ok else 'fail'}, got {bad or 'pass'}")
    if failed:
        print("check-runtime-hostname: self-test FAILED:\n  " + "\n  ".join(failed))
        return 1
    print(f"check-runtime-hostname: self-test passed ({len(cases)} fixtures)")
    return 0


def main():
    if "--self-test" in sys.argv[1:]:
        return self_test()
    bad = check("devices")
    if bad:
        print("check-runtime-hostname: FAILED\n  " + "\n  ".join(bad))
        return 1
    print("check-runtime-hostname: every image named at runtime carries no static hostname")
    return 0


if __name__ == "__main__":
    sys.exit(main())
