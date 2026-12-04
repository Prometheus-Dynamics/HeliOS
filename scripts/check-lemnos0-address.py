#!/usr/bin/env python3
"""The Raze's lemnos0 address (scheme serial-hash-v1), off the board.

Runs the component's shipped script, devices/components/lemnos0-addressing/files/lemnos0-address, with the
serial and output directory pointed at fixtures (LEMNOS0_SERIAL, LEMNOS0_OUT) and the component's own
data file (LEMNOS0_CONF). Checks:
  - the six dev vectors (INPUTS "RULING": the address for each serial8);
  - Raze #1's serial 0708c973b00a37bc, which must give 172.31.12.81/29 (the bench reading). A mismatch
    means the bench reading or the scheme is not what we think: the check fails and says so;
  - the failure cases: an unreadable serial, a non-hex serial, a serial shorter than 8 digits, and an
    unknown scheme each write NO network file and NO peer file, exit non-zero, and print one sentence;
  - each vector also writes /run/lemnos0/orion-peer.env with ORION_PEER_LISTEN=<address>:9200 (the board's own
    address, never a wildcard), which the comm core reads.
  - the DHCP server the network file sets up (PR B43): `DHCPServer=yes`; a pool that is exactly the /29's hosts minus
    the board's own address (no network, broadcast or board address handed out, nothing outside the /29); a lease of
    the conf's `lease_seconds`; no default route and no DNS offered (`EmitRouter=no`, `EmitDNS=no`: the PC must not
    route through the board, which keeps it safe for a PC's network manager to bring the link up by itself). A
    refusal names the file and the key.
The derivation is the same algorithm as dev's (crates/atlas-devices/src/gadget.rs, lib.sh board_gadget_subnet
at 675bd03). The host side, parked with the gateway work, reads the same conf file's values.

Run from the repository root.
  check-lemnos0-address.py                    the component in this tree, and the server checks' own self-test
  check-lemnos0-address.py --devices DIR      every product under DIR/products that ships lemnos0 addressing, by the
                                              component path its product.toml names (check-devices runs this on its
                                              product view)
  check-lemnos0-address.py --self-test        the server checks refuse each planted network file (one per refusal)
"""

import configparser
import ipaddress
import os
import re
import subprocess
import sys
import tempfile
import tomllib

COMPONENT = os.path.join("devices", "components", "lemnos0-addressing", "files")
SCRIPT = os.path.join(COMPONENT, "lemnos0-address")
CONF = os.path.join(COMPONENT, "lemnos0-addressing.conf")

# (full serial text as the device tree gives it, the address and prefix the script must write)
VECTORS = [
    ("a317bcbee5226d57", "172.31.209.217/29"),  # Raze #2: serial8 e5226d57
    ("abcdef01", "172.31.0.113/29"),
    ("00000000", "172.31.43.201/29"),
    ("ffffffff", "172.31.141.25/29"),
    ("deadbeef", "172.31.209.1/29"),
    ("cfc0641d", "172.31.254.9/29"),  # index past the excluded 172.31.250.0/24
    ("0708c973b00a37bc", "172.31.12.81/29"),  # Raze #1, the bench reading
]

# (serial text or None for an unreadable file, why it must refuse)
REFUSALS = [
    (None, "the board serial"),  # no serial file at all
    ("zzzz1234", "not hex"),
    ("abc123", "fewer than 8"),
]

ADDRESS = re.compile(r"^Address=(\S+)$", re.M)


def run(serial, out_dir, scheme_conf=None, peer_env=None, script=None):
    env = dict(os.environ)
    env.pop("LEMNOS0_PEER_ENV", None)
    if peer_env is not None:
        env["LEMNOS0_PEER_ENV"] = peer_env
    env["LEMNOS0_CONF"] = scheme_conf or CONF
    env["LEMNOS0_OUT"] = out_dir
    env["LEMNOS0_PEER_DIR"] = os.path.join(out_dir, "peer")
    if serial is None:
        env["LEMNOS0_SERIAL"] = os.path.join(out_dir, "no-such-serial")
    else:
        path = os.path.join(out_dir, "serial")
        with open(path, "w", encoding="ascii") as handle:
            handle.write(serial)
        env["LEMNOS0_SERIAL"] = path
    result = subprocess.run(["sh", script or SCRIPT], env=env, capture_output=True, text=True)
    return result


def network_file(out_dir):
    path = os.path.join(out_dir, "10-lemnos0.network")
    if not os.path.isfile(path):
        return None
    with open(path, encoding="utf-8") as handle:
        return handle.read()


def peer_file(out_dir):
    path = os.path.join(out_dir, "peer", "orion-peer.env")
    if not os.path.isfile(path):
        return None
    with open(path, encoding="utf-8") as handle:
        return handle.read()


def conf_values(path):
    values = {}
    with open(path, encoding="utf-8") as handle:
        for line in handle:
            line = line.strip()
            if line and not line.startswith("#") and "=" in line:
                key, value = line.split("=", 1)
                values[key.strip()] = value.strip()
    return values


def server_problems(text, lease_seconds, where):
    """The DHCP server a network file sets up, against the scheme: each problem names `where` and the key."""
    parser = configparser.ConfigParser(strict=False, interpolation=None)
    parser.optionxform = str
    try:
        parser.read_string(text)
    except configparser.Error as error:
        return [f"{where}: not a network file ({error})"]

    def get(section, key):
        return parser.get(section, key, fallback=None)

    problems = []
    if get("Network", "DHCPServer") != "yes":
        problems.append(f"{where}: [Network] DHCPServer is {get('Network', 'DHCPServer')!r}, not 'yes': the PC gets no address")
    try:
        interface = ipaddress.ip_interface(get("Network", "Address") or "")
    except ValueError:
        return problems + [f"{where}: [Network] Address {get('Network', 'Address')!r} is not an address with a prefix"]
    network = interface.network
    want = set(network.hosts()) - {interface.ip}
    offset, size = get("DHCPServer", "PoolOffset"), get("DHCPServer", "PoolSize")
    if offset is None or size is None or not offset.isdigit() or not size.isdigit():
        problems.append(f"{where}: [DHCPServer] PoolOffset={offset} PoolSize={size}: the pool must be given, as numbers")
    else:
        first = int(network.network_address) + int(offset)
        pool = {ipaddress.ip_address(first + n) for n in range(int(size))}
        if pool != want:
            def span(addresses):
                return f"{min(addresses)}-{max(addresses)}" if addresses else "nothing"
            problems.append(
                f"{where}: [DHCPServer] PoolOffset={offset} PoolSize={size} hands out {span(pool)}; the scheme's pool is "
                f"{span(want)}: the /29's hosts minus the board's {interface.ip} (no network, broadcast or board address, "
                "nothing outside the /29)"
            )
    lease = get("DHCPServer", "DefaultLeaseTimeSec")
    if lease != str(lease_seconds):
        problems.append(f"{where}: [DHCPServer] DefaultLeaseTimeSec is {lease!r}; the conf's lease_seconds is {lease_seconds}")
    longest = get("DHCPServer", "MaxLeaseTimeSec")
    if longest is not None and longest != str(lease_seconds):
        problems.append(f"{where}: [DHCPServer] MaxLeaseTimeSec is {longest!r}; the conf's lease_seconds is {lease_seconds}")
    for key, what in (("EmitRouter", "a default route"), ("EmitDNS", "DNS")):
        if get("DHCPServer", key) != "no":
            problems.append(
                f"{where}: [DHCPServer] {key} is {get('DHCPServer', key)!r} (networkd's default offers it): the server "
                f"would offer {what}, and the PC must not route through the board"
            )
    return problems


# One planted network file per refusal (PR B43): each must be refused, naming its key; the good one must pass.
GOOD = """[Match]
Name=lemnos0

[Network]
Address=172.31.209.217/29
DHCP=no
DHCPServer=yes

[DHCPServer]
PoolOffset=2
PoolSize=5
DefaultLeaseTimeSec=120
EmitRouter=no
EmitDNS=no
"""
PLANTS = [
    ("no DHCP server", ("DHCPServer=yes", "DHCPServer=no"), "[Network] DHCPServer"),
    ("the board's own address in the pool", ("PoolOffset=2\nPoolSize=5", "PoolOffset=1\nPoolSize=6"), "[DHCPServer] PoolOffset=1 PoolSize=6"),
    ("the broadcast address in the pool", ("PoolSize=5", "PoolSize=6"), "[DHCPServer] PoolOffset=2 PoolSize=6"),
    ("a pool short of the /29", ("PoolSize=5", "PoolSize=3"), "[DHCPServer] PoolOffset=2 PoolSize=3"),
    ("no pool given", ("PoolOffset=2\n", ""), "[DHCPServer] PoolOffset=None"),
    ("another lease", ("DefaultLeaseTimeSec=120", "DefaultLeaseTimeSec=600"), "[DHCPServer] DefaultLeaseTimeSec"),
    ("a longest lease beside it", ("DefaultLeaseTimeSec=120", "DefaultLeaseTimeSec=120\nMaxLeaseTimeSec=3600"), "[DHCPServer] MaxLeaseTimeSec"),
    ("a default route", ("EmitRouter=no", "EmitRouter=yes"), "[DHCPServer] EmitRouter"),
    ("DNS by networkd's default", ("EmitDNS=no\n", ""), "[DHCPServer] EmitDNS"),
]


def server_self_test():
    problems = []
    if server_problems(GOOD, 120, "good"):
        problems.append(f"self-test: the good network file was refused: {server_problems(GOOD, 120, 'good')}")
    for name, (old, new), key in PLANTS:
        if old not in GOOD:
            problems.append(f"self-test: plant {name!r} does not apply")
            continue
        found = server_problems(GOOD.replace(old, new, 1), 120, "planted.network")
        if not any(problem.startswith(f"planted.network: {key}") for problem in found):
            problems.append(f"self-test: {name} was not refused naming {key!r} (got {found})")
    return problems


def products_with_addressing(devices):
    """(product, component dir) for every product under `devices` whose product.toml names lemnos0-addressing."""
    found = []
    products = os.path.join(devices, "products")
    for name in sorted(os.listdir(products)):
        path = os.path.join(products, name, "product.toml")
        if not os.path.isfile(path):
            continue
        with open(path, "rb") as handle:
            product = tomllib.load(handle)
        component = product.get("components", {}).get("lemnos0-addressing") if isinstance(product.get("components"), dict) else None
        if component is None:
            continue
        found.append((name, os.path.dirname(os.path.normpath(os.path.join(products, name, component)))))
    return found


def check_devices(devices):
    """The DHCP server each product's lemnos0 addressing sets up, run as the board runs it, for every vector."""
    problems, checked = [], []
    for product, component in products_with_addressing(devices):
        script = os.path.join(component, "files", "lemnos0-address")
        conf = os.path.join(component, "files", "lemnos0-addressing.conf")
        lease = conf_values(conf).get("lease_seconds", "")
        where = os.path.relpath(script, devices)
        checked.append(product)
        for serial, expected in VECTORS:
            with tempfile.TemporaryDirectory() as out:
                result = run(serial, out, scheme_conf=conf, script=script)
                text = network_file(out)
                if result.returncode != 0 or text is None:
                    problems.append(f"{product}: {where} refused serial {serial} ({result.stderr.strip()})")
                    continue
                for problem in server_problems(text, lease, f"{product}: {where}'s network file (serial {serial})"):
                    problems.append(problem)
    return problems, checked


def check():
    problems = []
    for serial, expected in VECTORS:
        with tempfile.TemporaryDirectory() as out:
            result = run(serial, out)
            text = network_file(out)
            if result.returncode != 0 or text is None:
                problems.append(f"serial {serial}: the script refused ({result.stderr.strip()})")
                continue
            found = ADDRESS.search(text)
            got = found.group(1) if found else None
            peer = peer_file(out)
            want_peer = f"ORION_PEER_LISTEN={expected.split('/')[0]}:9200\n"
            if peer != want_peer:
                problems.append(f"serial {serial}: the peer file is {peer!r}, the vector needs {want_peer!r}")
            if got != expected:
                problems.append(f"serial {serial}: wrote {got}, the vector is {expected}")
            elif "Name=lemnos0" not in text or "DHCPServer=yes" not in text or "IPv6AcceptRA=no" not in text:
                problems.append(f"serial {serial}: the network file lacks Name=lemnos0, DHCPServer=yes or IPv6AcceptRA=no")
            elif "EmitRouter=no" not in text or "EmitDNS=no" not in text:
                problems.append(f"serial {serial}: the DHCP server would announce a router or DNS")
    # A product that keeps its listener to the interface says LEMNOS0_PEER_ENV=off: the address is written as ever, no
    # peer file is, and one left by an earlier run is removed.
    serial, expected = VECTORS[0]
    with tempfile.TemporaryDirectory() as out:
        run(serial, out)
        if peer_file(out) is None:
            problems.append("peer env off: the first run wrote no peer file to remove")
        result = run(serial, out, peer_env="off")
        found = ADDRESS.search(network_file(out) or "")
        if result.returncode != 0 or not found or found.group(1) != expected:
            problems.append(f"peer env off: the address was not written as the vector gives it ({result.stderr.strip()})")
        if peer_file(out) is not None:
            problems.append("peer env off: a peer file is still there")
    for serial, why in REFUSALS:
        with tempfile.TemporaryDirectory() as out:
            result = run(serial, out)
            if result.returncode == 0:
                problems.append(f"serial {serial!r} ({why}): the script exited 0")
            if network_file(out) is not None or peer_file(out) is not None:
                problems.append(f"serial {serial!r} ({why}): the script wrote a network or peer file")
            if not result.stderr.strip().startswith("lemnos0-address:"):
                problems.append(f"serial {serial!r} ({why}): no one-sentence reason was printed")
    with tempfile.TemporaryDirectory() as out:
        bad = os.path.join(out, "scheme.conf")
        with open(bad, "w", encoding="utf-8") as handle:
            handle.write("scheme=other\nbase=172.31.0.0/16\nprefix=29\nexclude=\n")
        result = run("0708c973b00a37bc", out, scheme_conf=bad)
        if result.returncode == 0 or network_file(out) is not None:
            problems.append("an unknown scheme was not refused without writing a network file")
    return problems


def main():
    args = sys.argv[1:]
    if args[:1] == ["--devices"] and len(args) == 2:
        problems, checked = check_devices(args[1])
        for problem in problems:
            print(f"FAIL {problem}")
        if problems:
            return 1
        print(f"check-lemnos0-address: the DHCP server of {', '.join(checked) or 'no product'} follows the scheme "
              f"({len(VECTORS)} serials each)")
        return 0
    if args not in ([], ["--self-test"]):
        print("usage: check-lemnos0-address.py [--self-test | --devices DIR]", file=sys.stderr)
        return 2
    problems = check() + server_self_test()
    for problem in problems:
        print(f"check-lemnos0-address: FAIL {problem}", file=sys.stderr)
    if problems:
        return 1
    print(f"check-lemnos0-address: passed ({len(VECTORS)} vectors incl. Raze #1 172.31.12.81/29; {len(REFUSALS)} refusals, "
          f"and an unknown scheme, write nothing; the DHCP server checks refuse {len(PLANTS)} planted network files)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
