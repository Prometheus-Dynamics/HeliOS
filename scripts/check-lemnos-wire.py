#!/usr/bin/env python3
"""Every Lemnos client an image ships speaks its lemnosd's wire.

lemnosd refuses a hello whose core or part hashes are not its own (Lemnos docs/wire.md, "Hashes"), before any device
is involved, so a stale client fails every call while the board shows its devices Ready. That hid for two days: the
Eidos plugin's lemnos-client stayed at 79ad3f3c, from before Lemnos a19ada09 moved the core hash, and every Coral
inference on every image since 2026-12-10 failed with "the NPU link to lemnosd failed" (Raze #2, 2026-12-11).

The rule, for each product: the commit its lemnosd is built from (the gaia.lock source `lemnosd.src`) gives the
hashes docs/wire.md states at that commit. Every other git source in the product's gaia.lock that has a Cargo.lock at
its commit, and this repository's crates/Cargo.lock (helios-api), may hold Lemnos's wire crates (lemnos-wire,
lemnos-client) only at commits whose
docs/wire.md states the same core hash and part hashes.

It reads git, so it needs the network the first time: bare mirrors are kept under <cache>/lemnos-wire-mirrors/
(<cache> as scripts/version-rule.sh's helios_cache_root). scripts/build-product.sh runs it before a build.

Usage, from the repository root: check-lemnos-wire.py [PRODUCT...] (every product with a lemnosd when none is named);
`--self-test` checks the rule on fixtures.
"""

import glob
import hashlib
import os
import re
import subprocess
import sys
import tomllib

LEMNOS = "github.com/Prometheus-Dynamics/Lemnos"
LOCKED_LEMNOS = re.compile(r'source = "git\+https://github\.com/Prometheus-Dynamics/Lemnos(?:\.git)?\?[^#"]*#([0-9a-f]{40})"')
HASH_LINE = re.compile(r"^`((?:core hash)|(?:[a-z-]+ part hash)): (0x[0-9a-f]+)`$", re.M)


def wire_hashes(wire_md):
    """The hashes one docs/wire.md states, as {name: value}."""
    return dict(HASH_LINE.findall(wire_md))


WIRE_CRATES = {"lemnos-wire", "lemnos-client"}


def lemnos_revs(cargo_lock):
    """The Lemnos commits one Cargo.lock's wire crates come from (lemnos-wire, lemnos-client: what says hello to
    lemnosd). Its other crates (shm rings, contracts, the HAL) carry no hash a hello checks."""
    revs = set()
    for package in cargo_lock.split("[[package]]"):
        name = re.search(r'^name = "([^"]+)"', package, re.M)
        if name and name.group(1) in WIRE_CRATES:
            revs.update(LOCKED_LEMNOS.findall(package))
    return revs


def judge(product, daemon_rev, daemon_hashes, users, hashes_of):
    """What is wrong, as sentences. users: [(who, lemnos revs)]; hashes_of(rev) gives a rev's wire hashes."""
    if "core hash" not in daemon_hashes:
        return [f"{product}: lemnosd's Lemnos {daemon_rev[:8]} states no core hash in docs/wire.md"]
    errors = []
    for who, revs in users:
        for rev in sorted(revs):
            got = hashes_of(rev)
            differ = sorted(k for k in set(daemon_hashes) | set(got) if daemon_hashes.get(k) != got.get(k))
            if differ:
                errors.append(
                    f"{product}: {who} holds Lemnos {rev[:8]}, whose wire differs from lemnosd's {daemon_rev[:8]} in "
                    + ", ".join(f"{k} ({got.get(k, 'none')} vs {daemon_hashes.get(k, 'none')})" for k in differ)
                    + ": lemnosd refuses its hello, so every call it makes fails; move its Lemnos pin"
                )
    return errors


class Mirrors:
    def __init__(self, root, git_local=None):
        self.root = root
        self.git_local = list(git_local or [])
        os.makedirs(root, exist_ok=True)

    def path(self, url):
        name = hashlib.sha256(url.removesuffix(".git").encode()).hexdigest()[:24]
        return os.path.join(self.root, name + ".git")

    def show(self, url, rev, file):
        """The file at rev, or None when the rev has no such file. Checks --git-local clones before fetching remote."""
        norm = url.removesuffix(".git")
        for local_url, local_path in self.git_local:
            if local_url.removesuffix(".git") == norm and os.path.isdir(local_path):
                have_local = subprocess.run(
                    ["git", "-C", local_path, "cat-file", "-e", f"{rev}^{{commit}}"],
                    capture_output=True,
                )
                if have_local.returncode == 0:
                    got = subprocess.run(
                        ["git", "-C", local_path, "show", f"{rev}:{file}"],
                        capture_output=True,
                        text=True,
                    )
                    return got.stdout if got.returncode == 0 else None
        repo = self.path(url)
        if not os.path.isdir(repo):
            subprocess.run(["git", "init", "-q", "--bare", repo], check=True)
        have = subprocess.run(["git", "-C", repo, "cat-file", "-e", f"{rev}^{{commit}}"], capture_output=True)
        if have.returncode != 0:
            subprocess.run(["git", "-C", repo, "fetch", "-q", "--filter=blob:none", url, rev], check=True)
        got = subprocess.run(["git", "-C", repo, "show", f"{rev}:{file}"], capture_output=True, text=True)
        return got.stdout if got.returncode == 0 else None


def check_product(product, mirrors):
    with open(f"devices/products/{product}/gaia.lock", "rb") as f:
        lock = tomllib.load(f)
    sources = lock.get("source", {})
    daemon = sources.get("lemnosd.src")
    if daemon is None:
        return []
    lemnos_url = daemon["url"]
    daemon_rev = daemon["commit"]
    cache = {}

    def hashes_of(rev):
        if rev not in cache:
            cache[rev] = wire_hashes(mirrors.show(lemnos_url, rev, "docs/wire.md") or "")
        return cache[rev]

    users, seen = [], set()
    for name, source in sorted(sources.items()):
        url, rev = source.get("url", ""), source.get("commit", "")
        if source.get("kind") != "git" or LEMNOS in url or not rev or (url, rev) in seen:
            continue
        seen.add((url, rev))
        cargo_lock = mirrors.show(url, rev, "Cargo.lock")
        if cargo_lock:
            users.append((f"{name} ({url.rsplit('/', 1)[-1].removesuffix('.git')} {rev[:8]})", lemnos_revs(cargo_lock)))
    with open("crates/Cargo.lock") as f:
        users.append(("crates/Cargo.lock (helios-api)", lemnos_revs(f.read())))
    return judge(product, daemon_rev, hashes_of(daemon_rev), users, hashes_of)


def self_test():
    md = lambda core, part: f"x\n\n`core hash: {core}`\n\n`jobs part hash: {part}`\n"
    assert wire_hashes(md("0x1", "0x2")) == {"core hash": "0x1", "jobs part hash": "0x2"}
    src = lambda rev: f'source = "git+https://github.com/Prometheus-Dynamics/Lemnos.git?rev={rev[:8]}#{rev}"\n'
    lock = (f'[[package]]\nname = "lemnos-client"\nversion = "1.0.0"\n{src("a" * 40)}'
            f'[[package]]\nname = "shm-ring"\nversion = "1.0.0"\n{src("b" * 40)}')
    assert lemnos_revs(lock) == {"a" * 40}, lemnos_revs(lock)
    hashes = {"d" * 40: wire_hashes(md("0xbeef", "0x2")), "o" * 40: wire_hashes(md("0xdead", "0x2")),
              "s" * 40: wire_hashes(md("0xbeef", "0x2"))}
    of = hashes.__getitem__
    # The 2026-12-10 fault: a client from before the core hash moved.
    bad = judge("p", "d" * 40, of("d" * 40), [("eidos-plugin.src", {"o" * 40})], of)
    assert len(bad) == 1 and "core hash (0xdead vs 0xbeef)" in bad[0], bad
    # Another commit with the same wire passes, so a client need not match lemnosd's commit.
    assert judge("p", "d" * 40, of("d" * 40), [("styx", {"s" * 40, "d" * 40})], of) == []
    # A part hash moving alone fails too.
    hashes["q" * 40] = wire_hashes(md("0xbeef", "0x3"))
    assert "jobs part hash" in judge("p", "d" * 40, of("d" * 40), [("x", {"q" * 40})], of)[0]
    assert judge("p", "d" * 40, {}, [], of)[0].endswith("states no core hash in docs/wire.md")
    print("check-lemnos-wire: self-test passed")


def main(argv):
    if argv == ["--self-test"]:
        self_test()
        return 0
    git_local, products = [], []
    i = 0
    while i < len(argv):
        if argv[i] == "--git-local" and i + 1 < len(argv):
            u, _, p = argv[i + 1].partition("=")
            if u and p:
                git_local.append((u, p))
            i += 2
        else:
            products.append(argv[i])
            i += 1
    root = os.environ.get("CARGO_TARGET_DIR") or os.path.join(
        os.environ.get("XDG_CACHE_HOME") or os.path.expanduser("~/.cache"), "atlas")
    mirrors = Mirrors(os.path.join(root, "lemnos-wire-mirrors"), git_local=git_local)
    products = products or sorted(
        os.path.basename(os.path.dirname(lock)) for lock in glob.glob("devices/products/*/gaia.lock")
        if 'source."lemnosd.src"' in open(lock).read())
    errors = [e for product in products for e in check_product(product, mirrors)]
    for e in errors:
        print(f"check-lemnos-wire: {e}", file=sys.stderr)
    if not errors:
        print(f"check-lemnos-wire: every Lemnos client of {', '.join(products)} speaks its lemnosd's wire")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
