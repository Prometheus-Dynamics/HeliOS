#!/usr/bin/env python3
"""The add-on's payload: upstream's Java and UI unmodified; native libraries, models and the offline
manual removed; one page added where the manual was; our native library in place of theirs.

  payload.py strip   --kind K --pinned <release jar> --out <jar>
      Copies the pinned release jar entry for entry, in order, with each entry's bytes and metadata
      unchanged, leaving out every native library not in keep.list for K, every bundled model, and
      the bundled manual (web/docs/); added.list's one page goes where the manual's index was.
  payload.py verify  --kind K --pinned <release jar> --stripped <jar>
      Check (b): the stripped jar is the release jar's entries in order, each with its name, bytes
      (sha256), time and attributes, less exactly the native libraries keep.list does not keep, the
      models and the manual, plus added.list's entries with the bytes it hashes; nothing else added.
  payload.py overlay --kind K --stripped <jar> --adapter <libpvadapter.so> --out <jar>
      The overlay jar, placed before the stripped jar on the classpath. It holds no classes: only
      the adapter library and a ResourceInformation.json that lists it and the kept WPILib
      libraries. PhotonVision's own loader (org.photonvision.jni.CombinedRuntimeLoader, unmodified)
      reads that file from the classpath, extracts what it lists after checking each MD5, and
      loads a library by the first extracted file whose path contains its name; the adapter's file
      name contains opencv_java4130, apriltagjni, cscorejni and photontargetingJNI, so each of
      those loads the adapter instead.
  payload.py scan    --kind K <file|dir>...
      Check (a): no file in the payload, and no entry of a jar in it, is a native library (ELF
      magic, or a .so/.dll/.dylib/.jnilib name) other than keep.list's for K and the adapter, no
      model and no page of the manual but added.list's, and the overlay holds only the adapter and
      its list.
  payload.py table   --pinned-dir <dir>
      The README's table of what is kept, with sizes, per jar.
"""
import copy
import hashlib
import json
import os
import re
import sys
import warnings
import zipfile

# The release jar repeats some names; zipfile warns on reading and writing them, as it should.
warnings.filterwarnings("ignore", message="(Duplicate name|Overlapped entries)", category=UserWarning)

HERE = os.path.dirname(os.path.abspath(__file__))
KINDS = {"linuxx86-64": "linux/x86-64", "linuxarm64": "linux/arm64"}
ADAPTER = "libpvadapter-opencv_java4130-apriltagjni-cscorejni-photontargetingJNI.so"
NATIVE_NAME = re.compile(r"\.(so(\.\d+)*|dll|dylib|jnilib)$")
MODEL_NAME = re.compile(r"\.(tflite|rknn|onnx)$")
DOCS = "web/docs/"
STAMP = (1980, 2, 1, 0, 0, 0)


def keep_list(kind):
    out = {}
    with open(os.path.join(HERE, "keep.list")) as fh:
        for line in fh:
            line = line.split("#", 1)[0].split()
            if not line:
                continue
            if line[0] not in KINDS:
                sys.exit("keep.list: unknown jar kind %s" % line[0])
            if line[0] == kind:
                out[line[1]] = line[2]
    return out


def is_native(name, head):
    return bool(NATIVE_NAME.search(name.rsplit("/", 1)[-1])) or head[:4] == b"\x7fELF"


def is_model(name):
    return name.startswith("models/") or bool(MODEL_NAME.search(name))


def is_docs(name):
    """PhotonVision's offline manual, bundled into the UI: not shipped (the coordinator's ruling,
    2026-12-10; it is upstream's manual, much of it for stock installs and hardware)."""
    return name.startswith(DOCS) and name != DOCS  # the directory itself stays: added.list's page is in it


def removed(kind, keep, info, data):
    """Why a release-jar entry is left out, or None if it ships."""
    if is_docs(info.filename):
        return "docs"
    if info.is_dir():
        return None
    if is_model(info.filename):
        return "model"
    if is_native(info.filename, data[:4]) and info.filename not in keep:
        return "native"
    return None


def adapter_path(kind):
    return KINDS[kind] + "/shared/" + ADAPTER


def added_list():
    """{path: (sha256, bytes)} from added.list; exits if a source's bytes do not have its hash."""
    out = {}
    with open(os.path.join(HERE, "added.list")) as fh:
        for line in fh:
            line = line.split("#", 1)[0].split()
            if not line:
                continue
            path, sha, source = line
            with open(os.path.join(HERE, os.path.relpath(source, "packaging")), "rb") as src:
                data = src.read()
            if hashlib.sha256(data).hexdigest() != sha:
                sys.exit("added.list: %s does not have the sha256 the list names for %s" % (source, path))
            out[path] = (sha, data)
    return out


def shipped(kind, src):
    """The stripped jar's entries, in order, as (release entry, bytes, added): the release's entries
    less those left out, and each added.list entry in place of the release's entry of that name."""
    keep = keep_list(kind)
    added = added_list()
    placed = set()
    for info in src.infolist():
        data = src.read(info)
        if info.filename in added and info.filename not in placed:
            placed.add(info.filename)
            yield info, added[info.filename][1], True
        elif not removed(kind, keep, info, data):
            yield info, data, False
    missing = sorted(set(added) - placed)
    if missing:
        sys.exit("added.list: the release jar has no entry to put these in place of: %s" % ", ".join(missing))


def cmd_strip(kind, pinned, out):
    keep = keep_list(kind)
    seen = set()
    tmp = out + ".part"
    with zipfile.ZipFile(pinned) as src, zipfile.ZipFile(tmp, "w") as dst:
        for info, data, _ in shipped(kind, src):
            seen.add(info.filename)
            out_info = copy.copy(info)
            dst.writestr(out_info, data, compress_type=info.compress_type)
            # zipfile gives an entry with no attributes ?rw------- as it writes it; the attributes
            # live only in the central directory, written on close, so the release's are put back.
            out_info.external_attr = info.external_attr
    missing = sorted(set(keep) - seen)
    if missing:
        os.unlink(tmp)
        sys.exit("strip: keep.list names entries the jar does not have: %s" % ", ".join(missing))
    os.replace(tmp, out)
    return 0


def cmd_verify(kind, pinned, stripped):
    bad = []
    # The release jar repeats some names (licence and notice files of the libraries it bundles), so
    # the stripped jar is compared as a sequence: the release's entries, in order, less those left
    # out, each with the release's name, bytes and metadata; and in place of the release's entry of
    # the same name, each added.list entry with the bytes the list hashes.
    with zipfile.ZipFile(pinned) as a, zipfile.ZipFile(stripped) as b:
        total = len(a.infolist())
        expect = []
        n_added = 0
        for info, data, is_added in shipped(kind, a):
            n_added += is_added
            expect.append((info.filename, hashlib.sha256(data).hexdigest(), info.date_time, info.external_attr))
        got = [(i.filename, hashlib.sha256(b.read(i)).hexdigest(), i.date_time, i.external_attr)
               for i in b.infolist()]
    if got != expect:
        ref = {e[0] for e in expect}
        for n, (g, e) in enumerate(zip(got, expect)):
            if g != e:
                what = "bytes or metadata differ" if g[0] == e[0] else "the release has %s here" % e[0]
                bad.append("entry %d: %s: %s" % (n, g[0], what))
                break
        bad += ["added: %s" % g[0] for g in got if g[0] not in ref][:20]
        if len(got) != len(expect):
            bad.append("%d entries, expected %d" % (len(got), len(expect)))
    for line in bad:
        print("verify: " + line)
    print("verify %s: %d of the release's %d entries ship with the release's bytes, %d left out, "
          "%d added in place (added.list), %s"
          % (kind, len(got) - n_added, total, total - len(got), n_added, "FAILED" if bad else "ok"))
    return 1 if bad else 0


def md5(data):
    return hashlib.md5(data).hexdigest()


def cmd_overlay(kind, stripped, adapter, out):
    keep = keep_list(kind)
    shared = KINDS[kind] + "/shared/"
    hashes = {}
    with zipfile.ZipFile(stripped) as z:
        for n in sorted(keep):
            if n.startswith(shared):
                hashes["/" + n] = md5(z.read(n))
        with z.open("ResourceInformation.json") as fh:
            versions = json.load(fh).get("versions", [])
    with open(adapter, "rb") as fh:
        lib = fh.read()
    hashes["/" + adapter_path(kind)] = md5(lib)
    combined = md5("".join("%s %s\n" % kv for kv in sorted(hashes.items())).encode())
    platform, arch = KINDS[kind].split("/")
    info = {
        "hash": combined,
        "platforms": {platform: {"architectures": {arch: {"fileHashes": hashes}}}},
        "versions": versions + ["HeliOS photonvision add-on: " + ADAPTER],
    }
    tmp = out + ".part"
    with zipfile.ZipFile(tmp, "w", zipfile.ZIP_DEFLATED) as z:
        for name, data in (("ResourceInformation.json", json.dumps(info, indent=2).encode() + b"\n"),
                           (adapter_path(kind), lib)):
            zi = zipfile.ZipInfo(name, STAMP)
            zi.compress_type = zipfile.ZIP_DEFLATED
            zi.external_attr = 0o644 << 16
            z.writestr(zi, data)
    os.replace(tmp, out)
    return 0


def cmd_scan(kind, paths):
    keep = keep_list(kind)
    added = added_list()
    ours = {adapter_path(kind)}
    bad = []
    count = [0, 0]

    def check_jar(label, z):
        names = set(z.namelist())
        overlay = bool(names & ours)
        if overlay and names != ours | {"ResourceInformation.json"}:
            # The overlay shadows nothing of upstream's: no class, no resource but the loader's list.
            extra = sorted(names - ours - {"ResourceInformation.json"})
            bad.append("%s: the overlay holds more than the adapter and its list: %s" % (label, ", ".join(extra)))
        allowed = ours if overlay else set(keep)
        for info in z.infolist():
            if info.is_dir():
                continue
            with z.open(info) as fh:
                head = fh.read(4)
            n = info.filename
            if is_model(n):
                bad.append("%s: a model: %s" % (label, n))
            if is_docs(n) and not (n in added and hashlib.sha256(z.read(info)).hexdigest() == added[n][0]):
                bad.append("%s: the bundled manual: %s" % (label, n))
            if is_native(n, head):
                count[1] += 1
                if n not in allowed:
                    bad.append("%s: a native library neither kept nor ours: %s" % (label, n))

    def check_file(path):
        with open(path, "rb") as fh:
            head = fh.read(4)
        if head[:2] == b"PK" and path.endswith(".jar"):
            with zipfile.ZipFile(path) as z:
                check_jar(path, z)
        elif is_native(path, head):
            count[1] += 1
            if os.path.basename(path) != ADAPTER:
                bad.append("a native library neither kept nor ours: %s" % path)
        count[0] += 1

    for p in paths:
        if os.path.isdir(p):
            for dp, _, fs in os.walk(p):
                for f in sorted(fs):
                    check_file(os.path.join(dp, f))
        else:
            check_file(p)
    for line in bad:
        print("scan: " + line)
    print("scan %s: %d files, %d native libraries, %s" % (kind, count[0], count[1], "FAILED" if bad else "ok"))
    return 1 if bad else 0


def cmd_table(pinned_dir):
    import glob
    for kind in KINDS:
        jars = glob.glob(os.path.join(pinned_dir, "photonvision-*-%s.jar" % kind))
        if len(jars) != 1:
            sys.exit("table: expected one %s jar in %s" % (kind, pinned_dir))
        keep = keep_list(kind)
        with zipfile.ZipFile(jars[0]) as z:
            print("| %s | group | size | packed |" % kind)
            print("|---|---|---:|---:|")
            for n, g in sorted(keep.items(), key=lambda kv: (kv[1], kv[0])):
                i = z.getinfo(n)
                print("| `%s` | %s | %s | %s |" % (n, g, format(i.file_size, ","), format(i.compress_size, ",")))
        print()
    return 0


def main(argv):
    opts = {}
    rest = []
    it = iter(argv[2:])
    for a in it:
        if a.startswith("--"):
            opts[a[2:]] = next(it)
        else:
            rest.append(a)
    cmd = argv[1] if len(argv) > 1 else ""
    kind = opts.get("kind")
    if cmd != "table" and kind not in KINDS:
        print(__doc__)
        return 2
    if cmd == "strip":
        return cmd_strip(kind, opts["pinned"], opts["out"])
    if cmd == "verify":
        return cmd_verify(kind, opts["pinned"], opts["stripped"])
    if cmd == "overlay":
        return cmd_overlay(kind, opts["stripped"], opts["adapter"], opts["out"])
    if cmd == "scan":
        return cmd_scan(kind, rest)
    if cmd == "table":
        return cmd_table(opts["pinned-dir"])
    print(__doc__)
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv))
