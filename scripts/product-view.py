#!/usr/bin/env python3
"""A view of devices/ in which every product file is whole.

A product may extend another (`extends = "<path>"`, Gaia's docs/extends.md):
it writes only what it adds, and Gaia merges the two. The checks that read
product files (scripts/check-devices.sh and the checkers the gate runs) read
them with grep and tomllib, so an extending file shows them only its
additions. This writes a tree the checks read instead:

    product-view.py <devices dir> <out dir>

<out dir> holds a link to every entry of <devices dir> but products/, and a
products/<name>/ per product holding a link to each entry of the product's
directory. A product that extends none keeps a link to its own file, so the
checks read exactly what they read before. An extending product's
product.toml is the merged product, merged as Gaia merges it (Gaia
crates/core/describe/src/product.rs, read_extending): each base path is
rewritten relative to the extending product's directory, so it names the
same file from there; and each entry of a base's directory that the
extending directory lacks (its os/ tree, its script-commands list) is
linked in, since the merged image is built from them.

    product-view.py --merged <product.toml>

prints the merged product alone. `--self-test` proves the merge.
"""

import json
import os
import sys
import tempfile
import tomllib

# The image lists an extending entry appends to the base image's
# (product.rs add_to_image).
IMAGE_LISTS = ("components", "data", "initramfs", "keep_setid", "removed_accounts",
               "keep_runtime_libs", "prune_libs", "assembled")


class ViewError(Exception):
    pass


def _rebase(rel, src_dir, dst_dir):
    return os.path.relpath(os.path.normpath(os.path.join(src_dir, rel)), dst_dir)


def _rebase_product(prod, src_dir, dst_dir):
    """Rewrites every path Gaia resolves against the file's directory
    (product.rs Product::resolve): path sources, components, image boards
    and OS fragments."""
    for src in prod.get("sources", {}).values():
        if isinstance(src, dict) and "path" in src:
            src["path"] = _rebase(src["path"], src_dir, dst_dir)
    comps = prod.get("components", {})
    for name in comps:
        comps[name] = _rebase(comps[name], src_dir, dst_dir)
    for image in prod.get("images", []):
        if "board" in image:
            image["board"] = _rebase(image["board"], src_dir, dst_dir)
        frags = image.get("os", {}).get("fragments")
        if frags:
            image["os"]["fragments"] = [_rebase(f, src_dir, dst_dir) for f in frags]


def merged(path, _chain=None):
    """The product at `path`, merged with each product it extends. Paths are
    relative to `path`'s directory. Returns (product, [base files, nearest
    first])."""
    path = os.path.abspath(path)
    chain = (_chain or []) + [os.path.realpath(path)]
    with open(path, "rb") as f:
        prod = tomllib.load(f)
    ext = prod.pop("extends", None)
    if ext is None:
        return prod, []
    here = os.path.dirname(path)
    base_path = os.path.normpath(os.path.join(here, ext))
    if not os.path.isfile(base_path):
        raise ViewError(f"{path}: extends: `{ext}` is not a file: the product this one extends is missing")
    if os.path.realpath(base_path) in chain:
        raise ViewError(f"{path}: extends: the products extend each other in a cycle at {base_path}")
    base, bases = merged(base_path, chain)
    _rebase_product(base, os.path.dirname(base_path), here)
    out = base
    for key in ("name", "description"):
        if key in prod:
            out[key] = prod[key]
    for table in ("sources", "components"):
        for name, value in prod.get(table, {}).items():
            if name in out.setdefault(table, {}):
                raise ViewError(f"{path}: {table}.{name}: `{name}` is in the {table} of {base_path} too")
            out[table][name] = value
    for i, add in enumerate(prod.get("images", [])):
        image = next((im for im in out.get("images", []) if im["name"] == add["name"]), None)
        if image is None:
            for field in ("board", "recipe"):
                if field not in add:
                    raise ViewError(f"{path}: images[{i}].{field}: a new image `{add['name']}` names its {field}")
            out.setdefault("images", []).append(add)
            continue
        for field in ("board", "recipe"):
            if field in add:
                raise ViewError(f"{path}: images[{i}].{field}: the image `{add['name']}` is the extended product's")
        for field in ("provider", "source"):
            if field in add.get("os", {}):
                raise ViewError(f"{path}: images[{i}].os.{field}: the image `{add['name']}` is the extended product's")
        frags = add.get("os", {}).get("fragments", [])
        if frags:
            if "os" not in image:
                raise ViewError(f"{path}: images[{i}].os.fragments: the image `{add['name']}` has no OS")
            image["os"].setdefault("fragments", []).extend(frags)
        if "budget" in add:
            image["budget"] = add["budget"]
        for field in IMAGE_LISTS:
            if field in add:
                image.setdefault(field, []).extend(add[field])
        for key, value in add.get("settings", {}).items():
            image.setdefault("settings", {})[key] = value
    return out, [base_path] + bases


def load(path):
    """The product at `path`, whole (merged with what it extends), its paths relative to `path`'s directory."""
    return merged(path)[0]


def entry(product_dir, name):
    """The path of `name` (os/busybox.config, script-commands) for the product in `product_dir`: its own when its
    directory has it, else the nearest base's, as the view links it. None when none has it."""
    own = os.path.join(product_dir, name)
    if os.path.lexists(own):
        return own
    pfile = os.path.join(product_dir, "product.toml")
    for base in (merged(pfile)[1] if os.path.isfile(pfile) else []):
        there = os.path.join(os.path.dirname(base), name)
        if os.path.lexists(there):
            return there
    return None


def _value(v):
    if isinstance(v, bool):
        return "true" if v else "false"
    if isinstance(v, (int, float)):
        return repr(v)
    if isinstance(v, str):
        return json.dumps(v)
    if isinstance(v, list):
        return "[" + ", ".join(_value(x) for x in v) + "]"
    if isinstance(v, dict):
        return "{ " + ", ".join(f"{json.dumps(k)} = {_value(x)}" for k, x in v.items()) + " }"
    raise ViewError(f"cannot write {v!r} as TOML")


def _key(k):
    return k if k.replace("-", "").replace("_", "").isalnum() else json.dumps(k)


def _table(lines, header, table):
    """Writes `table`'s plain keys under `header`, then its sub-tables and
    arrays of tables, in the one-line form the grep checks expect."""
    if header:
        lines.append("")
        lines.append(header)
    subs = []
    for k, v in table.items():
        if isinstance(v, dict) and header is not None and k != "os":
            subs.append((k, v))
        elif isinstance(v, list) and v and all(isinstance(x, dict) for x in v):
            subs.append((k, v))
        else:
            lines.append(f"{_key(k)} = {_value(v)}")
    return subs


def to_toml(prod, note):
    lines = [f"# {note}"]
    top = {k: v for k, v in prod.items() if k not in ("sources", "components", "images")}
    _table(lines, "", top)
    for name, src in prod.get("sources", {}).items():
        _table(lines, f"[sources.{_key(name)}]", src)
    if prod.get("components"):
        _table(lines, "[components]", prod["components"])
    for image in prod.get("images", []):
        for k, v in _table(lines, "[[images]]", image):
            if isinstance(v, dict):
                _table(lines, f"[images.{_key(k)}]", v)
            else:
                for entry in v:
                    _table(lines, f"[[images.{_key(k)}]]", entry)
    return "\n".join(lines) + "\n"


def _link(src, dst):
    os.symlink(os.path.abspath(src), dst)


def build_view(dev, out):
    dev = os.path.abspath(dev)
    os.makedirs(out, exist_ok=True)
    for entry in sorted(os.listdir(dev)):
        if entry != "products":
            _link(os.path.join(dev, entry), os.path.join(out, entry))
    pdir = os.path.join(dev, "products")
    os.makedirs(os.path.join(out, "products"))
    if not os.path.isdir(pdir):
        return
    for name in sorted(os.listdir(pdir)):
        src = os.path.join(pdir, name)
        dst = os.path.join(out, "products", name)
        if not os.path.isdir(src):
            _link(src, dst)
            continue
        os.makedirs(dst)
        pfile = os.path.join(src, "product.toml")
        bases = []
        if os.path.isfile(pfile):
            prod, bases = merged(pfile)
        # The product's own entries first, then each base's: a name both have is the product's, except a directory
        # both have (an app's os/ beside the base's), which is merged the same way one level down.
        dirs = [src] + [os.path.dirname(b) for b in bases]
        _merge_into(dst, dirs, top=bool(bases))
        if not bases:
            continue
        note = (f"The merged view of products/{name}/product.toml and the products it extends "
                f"({', '.join(os.path.relpath(b, dev) for b in bases)}), written by scripts/product-view.py.")
        with open(os.path.join(dst, "product.toml"), "w") as f:
            f.write(to_toml(prod, note))


def _merge_into(dst, dirs, top):
    """Links into `dst` each name in `dirs`, the first directory's first. A name that is a directory in the first
    directory holding it and in a later one is made a directory and merged in turn. At the top of an extending
    product its own product.toml is left out (the merged file is written instead) and a base's gaia.lock never
    comes in: the lock is the product's own."""
    names = sorted({n for d in dirs for n in os.listdir(d)})
    for n in names:
        if top and n == "product.toml":
            continue
        have = [os.path.join(d, n) for d in dirs if os.path.lexists(os.path.join(d, n))]
        if top and n == "gaia.lock":
            have = have[:1] if os.path.lexists(os.path.join(dirs[0], n)) else []
        if not have:
            continue
        subdirs = [h for h in have if os.path.isdir(h) and not os.path.islink(h)]
        if os.path.isdir(have[0]) and len(subdirs) > 1:
            os.makedirs(os.path.join(dst, n))
            _merge_into(os.path.join(dst, n), subdirs, top=False)
        else:
            _link(have[0], os.path.join(dst, n))


def self_test():
    with tempfile.TemporaryDirectory() as t:
        def w(rel, text):
            p = os.path.join(t, rel)
            os.makedirs(os.path.dirname(p), exist_ok=True)
            with open(p, "w") as f:
                f.write(text)
        w("dev/boards/b/board.toml", "")
        w("dev/products/base/os/data-owners", "x\n")
        w("dev/products/base/product.toml", """version = 1
name = "base"
[sources.br]
git = "https://example.invalid/br.git"
ref = "1"
[components]
a = "../../components/a/component.toml"
[[images]]
name = "img"
board = "../../boards/b/board.toml"
components = ["a"]
os = { provider = "buildroot", source = "br", fragments = ["os/base.fragment"] }
recipe = "slot-disk"
[images.settings]
product = "base"
id = "base"
level = 6
[[images.prune_libs]]
lib = "l"
reason = "r"
""")
        w("dev/products/app/product.toml", """version = 1
extends = "../base/product.toml"
name = "app"
[components]
b = "../../components/b/component.toml"
[[images]]
name = "img"
components = ["b"]
os = { fragments = ["os/app.fragment"] }
[images.settings]
product = "app"
id = "app"
""")
        w("dev/products/base/os/busybox.config", "CONFIG_SLEEP=y\n")
        w("dev/products/app/os/data-owners", "own\n")
        w("dev/products/app/os/app.fragment", "")
        prod, bases = merged(os.path.join(t, "dev/products/app/product.toml"))
        want = {
            "version": 1, "name": "app",
            "sources": {"br": {"git": "https://example.invalid/br.git", "ref": "1"}},
            "components": {"a": "../../components/a/component.toml", "b": "../../components/b/component.toml"},
            "images": [{
                "name": "img", "board": "../../boards/b/board.toml", "components": ["a", "b"],
                "os": {"provider": "buildroot", "source": "br",
                       "fragments": ["../base/os/base.fragment", "os/app.fragment"]},
                "recipe": "slot-disk",
                "settings": {"product": "app", "id": "app", "level": 6},
                "prune_libs": [{"lib": "l", "reason": "r"}],
            }],
        }
        assert prod == want, f"merged product differs:\n{prod}\n{want}"
        assert bases == [os.path.join(t, "dev/products/base/product.toml")], bases
        build_view(os.path.join(t, "dev"), os.path.join(t, "view"))
        vf = os.path.join(t, "view/products/app/product.toml")
        assert not os.path.islink(vf), "the extending product's view is not its merged file"
        with open(vf, "rb") as f:
            assert tomllib.load(f) == want, "the view's file does not read back as the merged product"
        assert os.path.islink(os.path.join(t, "view/products/base/product.toml")), "a base product is not its own file"
        with open(os.path.join(t, "view/products/app/os/data-owners")) as f:
            assert f.read() == "own\n", "the product's own os/data-owners is not the one in its view"
        assert os.path.isfile(os.path.join(t, "view/products/app/os/busybox.config")), "the base's os/ files are not merged in"
        assert os.path.isfile(os.path.join(t, "view/products/app/os/app.fragment")), "the product's own os/ files are lost"
        assert not os.path.lexists(os.path.join(t, "view/products/app/gaia.lock")), "a base's lock came into the view"
        assert os.path.isfile(os.path.join(t, "view/products/app/../../boards/b/board.toml")), "the board path does not resolve"
        app = os.path.join(t, "dev/products/app")
        assert entry(app, "os/data-owners") == os.path.join(t, "dev/products/app/os/data-owners"), "entry() takes the base's over the product's own"
        assert entry(app, "os/busybox.config") == os.path.join(t, "dev/products/base/os/busybox.config"), "entry() misses the base's file"
        assert entry(app, "script-commands") is None, "entry() finds a file nobody has"
        assert load(os.path.join(app, "product.toml")) == want, "load() is not the merged product"
        for bad, said in [
            ('version = 1\nextends = "../base/product.toml"\nname = "x"\n[components]\na = "z"\n', "components.a"),
            ('version = 1\nextends = "../base/product.toml"\nname = "x"\n[[images]]\nname = "img"\nrecipe = "r"\n', "images[0].recipe"),
            ('version = 1\nextends = "../base/product.toml"\nname = "x"\n[[images]]\nname = "new"\n', "images[0].board"),
            ('version = 1\nextends = "../nowhere/product.toml"\nname = "x"\n', "is missing"),
        ]:
            w("dev/products/bad/product.toml", bad)
            try:
                merged(os.path.join(t, "dev/products/bad/product.toml"))
            except ViewError as e:
                assert said in str(e), f"wrong refusal for {said}: {e}"
            else:
                raise AssertionError(f"no refusal for {said}")
    print("product-view: self-test passed")


def main(argv):
    try:
        if argv[1:] == ["--self-test"]:
            self_test()
        elif len(argv) == 3 and argv[1] == "--merged":
            prod, bases = merged(argv[2])
            sys.stdout.write(to_toml(prod, f"merged from {argv[2]} and {', '.join(bases) or 'no base'}"))
        elif len(argv) == 3:
            build_view(argv[1], argv[2])
        else:
            sys.exit("usage: product-view.py <devices dir> <out dir> | --merged <product.toml> | --self-test")
    except ViewError as e:
        sys.exit(f"product-view: {e}")


if __name__ == "__main__":
    main(sys.argv)
