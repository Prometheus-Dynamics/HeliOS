#!/usr/bin/env python3
"""Every product's console follows the board's security switch (PR B44; LOCK: Lemnos 46143a55 drivers/system-security/src/flow.rs:499).

For every image of every product under `devices/products/` (merged as Gaia merges `extends`, via
`scripts/product-view.py`):
  - reads the image's installed Lemnos board file (`/etc/lemnos/board.toml`, resolved through the
    board's `[descriptions]`) to see whether the board carries a `system-security` device;
  - reads the planned image's getty units (`[[services]]` enabling `serial-getty@*`, `getty@*`, or
    `autovt@*`, `BR2_TARGET_GENERIC_GETTY=y` in Buildroot OS fragments, and any kernel `console=`
    in the board's `[kernel] cmdline`, which makes `systemd-getty-generator` spawn a serial/VT getty);
  - refuses `console=tty1` (VT keyboard console) on any `system-security` board (B13 ruling 2026-11-23);
  - when a board with `system-security` starts a getty on any tty (including via kernel `console=`),
    the image must install an `ExecCondition=<script>` drop-in on all three getty templates
    (`serial-getty@.service.d`, `getty@.service.d`, `autovt@.service.d`), and that condition script
    is run against every view case:
      absent                      -> 0 (off: the console is open)
      off, generation N           -> 0
      on, generation N            -> 1 (no empty-password login under security ON)
      malformed (any other)       -> 1 (corrupt is ON)
  - a product with no console/getty at all passes.

Run from the repository root:
  check-console-gate.py              check every product under `devices/`
  check-console-gate.py --self-test  refuse the bad fixture cases and pass the real tree
"""

import importlib.util
import os
import re
import stat
import subprocess
import sys
import tempfile
import tomllib

HERE = os.path.dirname(os.path.abspath(__file__))
BOARD_TO = "/etc/lemnos/board.toml"
UNITS = ["serial-getty@.service.d", "getty@.service.d", "autovt@.service.d"]
GETTY_SERVICE = re.compile(r"^(serial-getty|getty|autovt)@.*\.service$")
EXEC_CONDITION = re.compile(r"^\s*ExecCondition\s*=\s*(\S+)\s*$")

CASES = [
    ("the view is absent", None, 0),
    ("off, generation 3", "off\ngeneration 3\n", 0),
    ("on, generation 3", "on\ngeneration 3\n", 1),
    ("empty file", "", 1),
    ("one line only", "on\n", 1),
    ("three lines", "off\ngeneration 3\nextra\n", 1),
    ("no generation line", "off\nfoo 3\n", 1),
    ("a bad generation number", "off\ngeneration x\n", 1),
    ("an unknown state word", "maybe\ngeneration 3\n", 1),
    ("no newline at the end", "off\ngeneration 3", 1),
]


def product_view():
    spec = importlib.util.spec_from_file_location("product_view", os.path.join(HERE, "product-view.py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def load(path):
    with open(path, "rb") as handle:
        return tomllib.load(handle)


def last_value(fragments, symbol):
    value = None
    pattern = re.compile(rf"^(?:{symbol}=(.*)|# {symbol} is not set)\s*$")
    for path in fragments:
        if not os.path.isfile(path):
            continue
        with open(path, encoding="utf-8") as handle:
            for line in handle:
                m = pattern.match(line.strip())
                if m:
                    value = m[1] if m[1] is not None else "n"
    return value


def board_file(board_dir, name):
    board = load(os.path.join(board_dir, "board.toml"))
    names = board.get("descriptions")
    if names is None and "extends" in board:
        family = os.path.normpath(os.path.join(board_dir, board["extends"]))
        names = load(family).get("descriptions")
    if not names or name not in names:
        return None
    return os.path.normpath(os.path.join(board_dir, names[name]))


def board_cmdline_consoles(board_dir):
    """Return kernel `console=<target>` values declared in board.toml (or its extended family.toml)."""
    if not board_dir:
        return []
    bfile = os.path.join(board_dir, "board.toml")
    if not os.path.isfile(bfile):
        return []
    board = load(bfile)
    cmdline = (board.get("kernel") or {}).get("cmdline")
    if cmdline is None and "extends" in board:
        family = os.path.normpath(os.path.join(board_dir, board["extends"]))
        if os.path.isfile(family):
            cmdline = (load(family).get("kernel") or {}).get("cmdline")
    if not isinstance(cmdline, str):
        return []
    consoles = []
    for token in cmdline.split():
        if token.startswith("console="):
            consoles.append(token[len("console="):])
    return consoles


def board_has_security(path):
    board = load(path)
    return any(device.get("driver") == "system-security" for device in board.get("devices", []))


def run_script(script_path, view_text, directory):
    env = dict(os.environ)
    path = os.path.join(directory, "security")
    if view_text is None:
        path = os.path.join(directory, "no-such-view")
    else:
        with open(path, "w", encoding="utf-8") as handle:
            handle.write(view_text)
    env["LEMNOS_SECURITY_VIEW"] = path
    return subprocess.run(["sh", script_path], env=env, capture_output=True, text=True).returncode


def parse_exec_conditions(text):
    out = []
    for raw in text.splitlines():
        line = raw.strip()
        if not line or line[0] in "#;":
            continue
        m = EXEC_CONDITION.match(line)
        if m:
            out.append(m.group(1))
    return out


def is_executable(src_path, mode_str):
    if mode_str:
        try:
            if int(mode_str, 8) & 0o111:
                return True
            return False
        except ValueError:
            pass
    try:
        return bool(os.stat(src_path).st_mode & stat.S_IXUSR)
    except OSError:
        return False


def check(devices):
    problems = []
    gated_images = []
    view = product_view()
    products_dir = os.path.join(devices, "products")
    if not os.path.isdir(products_dir):
        return problems, gated_images

    tested_scripts = {}

    for product in sorted(os.listdir(products_dir)):
        pfile = os.path.join(products_dir, product, "product.toml")
        if not os.path.isfile(pfile):
            continue
        merged, _bases = view.merged(pfile)
        base = os.path.dirname(pfile)
        comps = merged.get("components", {})

        for image in merged.get("images", []):
            label = f"{product} image {image.get('name', '?')}"
            board_rel = image.get("board")
            board_dir = os.path.dirname(os.path.normpath(os.path.join(base, board_rel))) if board_rel else None

            installed_files = {}  # target -> (src_path, mode, component_name)
            enabled_gettys = []
            board_desc_name = None

            for comp_name in image.get("components", []):
                if comp_name not in comps:
                    continue
                cdir = os.path.normpath(os.path.join(base, os.path.dirname(comps[comp_name])))
                cfile = os.path.join(cdir, "component.toml")
                if not os.path.isfile(cfile):
                    continue
                comp = load(cfile)
                for svc in comp.get("services", []):
                    unit = svc.get("unit", "")
                    if svc.get("enable") and GETTY_SERVICE.match(unit):
                        enabled_gettys.append(f"{comp_name}:{unit}")
                for item in comp.get("install", []):
                    to = item.get("to", "")
                    src = item.get("from", {})
                    if to == BOARD_TO and isinstance(src, dict) and "description" in src:
                        board_desc_name = src["description"]
                    if isinstance(src, dict) and "file" in src:
                        installed_files[to] = (
                            os.path.normpath(os.path.join(cdir, src["file"])),
                            item.get("mode"),
                            comp_name,
                        )

            os_ = image.get("os") or {}
            frags = [os.path.normpath(os.path.join(base, f)) for f in os_.get("fragments", [])]
            if os_.get("provider") == "buildroot" and last_value(frags, "BR2_TARGET_GENERIC_GETTY") == "y":
                port = last_value(frags, "BR2_TARGET_GENERIC_GETTY_PORT") or "default"
                enabled_gettys.append(f"buildroot:getty({port.strip('\"')})")

            kernel_consoles = board_cmdline_consoles(board_dir)
            for console in kernel_consoles:
                enabled_gettys.append(f"kernel:console={console}")

            if not enabled_gettys:
                continue

            # Only images whose board file carries system-security have the board security switch.
            if not board_dir or not board_desc_name:
                continue
            bpath = board_file(board_dir, board_desc_name)
            if not bpath or not os.path.isfile(bpath) or not board_has_security(bpath):
                continue

            gated_images.append(label)

            for console in kernel_consoles:
                tty = console.split(",", 1)[0]
                if tty == "tty1":
                    problems.append(
                        f"{label}: board [kernel] cmdline sets console={console}; "
                        f"B13 forbids console=tty1 on system-security boards"
                    )

            # Every getty template must carry a drop-in with an ExecCondition= pointing to an installed script.
            scripts_used = set()
            for unit in UNITS:
                prefix = f"/etc/systemd/system/{unit}/"
                drop_ins = [
                    (to, info)
                    for to, info in sorted(installed_files.items())
                    if to.startswith(prefix) and to.endswith(".conf")
                ]
                conds = []
                for to, (src_path, _mode, _cname) in drop_ins:
                    if os.path.isfile(src_path):
                        with open(src_path, encoding="utf-8", errors="replace") as handle:
                            conds.extend((to, c) for c in parse_exec_conditions(handle.read()))
                if not conds:
                    problems.append(
                        f"{label}: starts getty ({', '.join(enabled_gettys)}) on a board with system-security, "
                        f"but installs no ExecCondition= drop-in under {prefix}"
                    )
                else:
                    for _to, script_target in conds:
                        scripts_used.add(script_target)

            for script_target in sorted(scripts_used):
                if script_target not in installed_files:
                    problems.append(
                        f"{label}: getty drop-in names ExecCondition={script_target}, "
                        f"which no component of the image installs"
                    )
                    continue
                src_path, mode_str, _cname = installed_files[script_target]
                if not os.path.isfile(src_path) or not is_executable(src_path, mode_str):
                    problems.append(f"{label}: condition script {script_target} ({src_path}) is missing or not executable")
                    continue
                if src_path not in tested_scripts:
                    script_probs = []
                    for case_label, view_text, expected in CASES:
                        with tempfile.TemporaryDirectory() as directory:
                            code = run_script(src_path, view_text, directory)
                        if code != expected:
                            script_probs.append(f"{case_label}: exit {code}, the rule needs {expected}")
                    tested_scripts[src_path] = script_probs
                for sp in tested_scripts[src_path]:
                    problems.append(f"{label} ({script_target}): {sp}")

    return problems, gated_images


def self_test():
    def write_files(root, files, executables=()):
        for rel, text in files.items():
            full = os.path.join(root, rel)
            os.makedirs(os.path.dirname(full), exist_ok=True)
            with open(full, "w", encoding="utf-8") as handle:
                handle.write(text)
            if rel in executables:
                os.chmod(full, 0o755)

    board_toml = 'version = 1\nname = "b"\n[descriptions]\nlemnos = "lemnos-board.toml"\n'
    lemnos_board = (
        'format = "lemnos.board"\nschema_version = 1\n'
        '[[devices]]\nid = "security"\ndriver = "system-security"\n'
    )
    board_comp = (
        'version = 1\nname = "board"\n'
        '[[install]]\nfrom = { description = "lemnos" }\nto = "/etc/lemnos/board.toml"\n'
    )
    product_toml = (
        'version = 1\nname = "p"\n'
        '[components]\n'
        'board = "../../components/board/component.toml"\n'
        'files = "../../components/files/component.toml"\n'
        '[[images]]\nname = "img"\nboard = "../../boards/b/board.toml"\n'
        'components = ["board", "files"]\n'
        'os = { provider = "buildroot", source = "buildroot", fragments = ["os.fragment"] }\n'
    )
    dropin = "[Service]\nExecCondition=/usr/lib/lemnos/console-allowed\n"
    gated_comp = (
        'version = 1\nname = "files"\n'
        '[[services]]\nunit = "serial-getty@ttyGS0.service"\nenable = true\n'
        '[[install]]\nfrom = { file = "files/console-allowed" }\nto = "/usr/lib/lemnos/console-allowed"\nmode = "0755"\n'
        '[[install]]\nfrom = { file = "files/30-security-console.conf" }\nto = "/etc/systemd/system/serial-getty@.service.d/30-security-console.conf"\n'
        '[[install]]\nfrom = { file = "files/30-security-console.conf" }\nto = "/etc/systemd/system/getty@.service.d/30-security-console.conf"\n'
        '[[install]]\nfrom = { file = "files/30-security-console.conf" }\nto = "/etc/systemd/system/autovt@.service.d/30-security-console.conf"\n'
    )
    ungated_comp = (
        'version = 1\nname = "files"\n'
        '[[services]]\nunit = "serial-getty@ttyGS0.service"\nenable = true\n'
    )
    no_console_comp = 'version = 1\nname = "files"\n'

    base = {
        "boards/b/board.toml": board_toml,
        "boards/b/lemnos-board.toml": lemnos_board,
        "components/board/component.toml": board_comp,
        "products/p/product.toml": product_toml,
        "products/p/os.fragment": "BR2_INIT_SYSTEMD=y\n",
    }

    cases = [
        (
            "getty via systemd service without gate is refused",
            {**base, "components/files/component.toml": ungated_comp},
            (),
            False,
        ),
        (
            "getty via Buildroot fragment without gate is refused",
            {
                **base,
                "components/files/component.toml": no_console_comp,
                "products/p/os.fragment": 'BR2_INIT_SYSTEMD=y\nBR2_TARGET_GENERIC_GETTY=y\nBR2_TARGET_GENERIC_GETTY_PORT="ttyS0"\n',
            },
            (),
            False,
        ),
        (
            "gate that opens the console under on is refused",
            {
                **base,
                "components/files/component.toml": gated_comp,
                "components/files/files/30-security-console.conf": dropin,
                "components/files/files/console-allowed": "#!/bin/sh\nexit 0\n",
            },
            ("components/files/files/console-allowed",),
            False,
        ),
        (
            "product with no console at all passes",
            {**base, "components/files/component.toml": no_console_comp},
            (),
            True,
        ),
        (
            "kernel console= without gate is refused",
            {
                **base,
                "boards/b/board.toml": board_toml + '[kernel]\ncmdline = "console=serial0,115200"\n',
                "components/files/component.toml": no_console_comp,
            },
            (),
            False,
        ),
        (
            "kernel console=tty1 on a system-security board is refused",
            {
                **base,
                "boards/b/board.toml": board_toml + '[kernel]\ncmdline = "console=serial0,115200 console=tty1"\n',
                "components/files/component.toml": gated_comp,
                "components/files/files/30-security-console.conf": dropin,
                "components/files/files/console-allowed": (
                    "#!/bin/sh\n"
                    'V="${LEMNOS_SECURITY_VIEW:-/run/board/security}"\n'
                    '[ ! -e "$V" ] && exit 0\n'
                    'awk \'NR==1 && $0=="off"{ok1=1} NR==2 && $0~/^generation [0-9]+$/{ok2=1} END{exit !(NR==2 && ok1 && ok2)}\' "$V"\n'
                ),
            },
            ("components/files/files/console-allowed",),
            False,
        ),
    ]

    failed = []
    for label, files, execs, should_pass in cases:
        with tempfile.TemporaryDirectory() as devices:
            write_files(devices, files, execs)
            problems, _ = check(devices)
            if (not problems) != should_pass:
                failed.append(f"{label}: expected {'pass' if should_pass else 'fail'}, got {problems or 'pass'}")

    # Real tree (including raze-base, raze-bench, raze-app-example) must pass.
    real_problems, gated = check("devices")
    if real_problems:
        failed.append(f"real devices/ failed: {real_problems}")
    elif not any(g.startswith("raze-base ") for g in gated):
        failed.append(f"real devices/ did not check raze-base (checked: {gated})")

    if failed:
        print("check-console-gate: self-test FAILED:\n  " + "\n  ".join(failed), file=sys.stderr)
        return 1
    print(f"check-console-gate: self-test passed ({len(cases)} fixtures + {len(gated)} real gated image(s))")
    return 0


def main(argv):
    if "--self-test" in argv:
        return self_test()
    problems, gated = check("devices")
    for problem in problems:
        print(f"check-console-gate: FAIL {problem}", file=sys.stderr)
    if problems:
        return 1
    if not gated:
        print("check-console-gate: FAIL checked 0 gated images under devices/products/", file=sys.stderr)
        return 1
    print(
        f"check-console-gate: passed ({len(gated)} gated image(s): {', '.join(gated)}; "
        f"{len(CASES)} view cases: absent and off open the console, on and malformed refuse it)"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
