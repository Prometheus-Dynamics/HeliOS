#!/usr/bin/env python3
"""Every Lemnos program says the commit it was built from.

lemnosd, lemnos-ctl and lemnos-slot-init print `<program> <version> (<commit>)` (Lemnos docs/building.md, "The source
revision"). Gaia builds from a source with no .git, so the commit comes from LEMNOS_SOURCE_REV, which a component sets
to the lock's commit of its source (`@source-rev:src@`, Gaia docs/git-sources.md); LEMNOS_REQUIRE_SOURCE_REV=1 fails a
build that has none instead of shipping "(unknown)", as both Razes' lemnosd did (2026-12-05).

The rule: a component under devices/ whose `src` source is a Lemnos git source and whose build is a Rust build sets, in
its [build] env, LEMNOS_SOURCE_REV = "@source-rev:src@" and LEMNOS_REQUIRE_SOURCE_REV = "1". What each built image's
lemnosd holds is checked by scripts/build-product.sh (scripts/check-built-version.sh --lemnosd).

Run from the repository root. `--self-test` checks the rule on fixtures.
"""

import glob
import sys
import tomllib

LEMNOS = "github.com/Prometheus-Dynamics/Lemnos"
WANT = {"LEMNOS_SOURCE_REV": "@source-rev:src@", "LEMNOS_REQUIRE_SOURCE_REV": "1"}


def check_one(name, component):
    """What is wrong with one parsed component.toml, as sentences; none for a component the rule does not cover."""
    src = component.get("sources", {}).get("src", {})
    build = component.get("build", {})
    if LEMNOS not in str(src.get("git", "")) or build.get("builder") != "rust" or build.get("source") != "src":
        return []
    env = build.get("env", {})
    return [
        f"{name}: [build] env {key} is {env.get(key)!r}, not {want!r} (a Lemnos program says the commit it was built from)"
        for key, want in WANT.items()
        if env.get(key) != want
    ]


def check(paths):
    errors, covered = [], 0
    for path in sorted(paths):
        with open(path, "rb") as handle:
            component = tomllib.load(handle)
        found = check_one(path, component)
        src = component.get("sources", {}).get("src", {})
        if LEMNOS in str(src.get("git", "")) and component.get("build", {}).get("builder") == "rust":
            covered += 1
        errors += found
    return errors, covered


def self_test():
    good = tomllib.loads(
        '[sources.src]\ngit = "https://github.com/Prometheus-Dynamics/Lemnos"\nref = "x"\n'
        '[build]\nbuilder = "rust"\nsource = "src"\n'
        'env = { LEMNOS_SOURCE_REV = "@source-rev:src@", LEMNOS_REQUIRE_SOURCE_REV = "1" }\n'
    )
    assert check_one("good", good) == [], "a component with both is refused"
    missing = tomllib.loads(
        '[sources.src]\ngit = "https://github.com/Prometheus-Dynamics/Lemnos"\nref = "x"\n'
        '[build]\nbuilder = "rust"\nsource = "src"\n'
    )
    assert len(check_one("missing", missing)) == 2, "a component with neither passes"
    loose = tomllib.loads(
        '[sources.src]\ngit = "https://github.com/Prometheus-Dynamics/Lemnos"\nref = "x"\n'
        '[build]\nbuilder = "rust"\nsource = "src"\nenv = { LEMNOS_SOURCE_REV = "@source-rev:src@" }\n'
    )
    assert len(check_one("loose", loose)) == 1, "a component without REQUIRE passes"
    other = tomllib.loads(
        '[sources.src]\ngit = "https://github.com/Prometheus-Dynamics/Orion"\nref = "x"\n'
        '[build]\nbuilder = "rust"\nsource = "src"\n'
    )
    assert check_one("other", other) == [], "a component of another repository is held to the rule"
    module = tomllib.loads(
        '[sources.src]\ngit = "https://github.com/Prometheus-Dynamics/Lemnos"\nref = "x"\n'
        '[build]\nbuilder = "kernel-module"\nsource = "src"\n'
    )
    assert check_one("module", module) == [], "the kernel module is held to the rule"
    print("check-lemnos-source-rev self-test: ok")


def main():
    if sys.argv[1:] == ["--self-test"]:
        self_test()
        return 0
    errors, covered = check(glob.glob("devices/**/component.toml", recursive=True))
    for e in errors:
        print(f"FAIL: {e}", file=sys.stderr)
    if errors:
        return 1
    if covered == 0:
        print("FAIL: no Lemnos Rust component found under devices/: run from the repository root", file=sys.stderr)
        return 1
    print(f"check-lemnos-source-rev: ok ({covered} Lemnos programs say the commit they were built from)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
