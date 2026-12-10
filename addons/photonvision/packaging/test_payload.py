#!/usr/bin/env python3
"""payload.py's checks fail on what they exist to catch: run on small jars made here, so each check
is shown failing on a tampered payload, not only passing on the real one."""
import contextlib
import io
import os
import sys
import tempfile
import unittest
import zipfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import payload  # noqa: E402

REAL_ADDED_LIST = payload.added_list

ELF = b"\x7fELF" + bytes(60)
KIND = "linuxx86-64"


def make_jar(path, entries):
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as z:
        for name, data in entries:
            z.writestr(zipfile.ZipInfo(name, payload.STAMP), data)


RELEASE = [
    ("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\n"),
    ("org/photonvision/Main.class", b"\xca\xfe\xba\xbe main"),
    ("LICENSE", b"one licence"),
    ("LICENSE", b"another licence, same name"),
    ("web/index.html", b"<html></html>"),
    ("web/docs/index.html", b"<html>the manual</html>"),
    ("web/docs/_images/big.png", b"\x89PNG"),
    ("ResourceInformation.json", b'{"hash": "x", "platforms": {}, "versions": ["v"]}'),
    ("linux/x86-64/shared/libopencv_java4130.so", ELF),
    ("linux/x86-64/shared/libntcore.so", ELF),
    ("linux/x86-64/shared/libntcorejni.so", ELF),
    ("org/sqlite/native/Windows/x86_64/sqlitejdbc.dll", b"MZ"),
    ("models/yolo.tflite", b"weights"),
    ("org/example/hidden.bin", ELF),
]


class PayloadChecks(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.release = self.path("release.jar")
        make_jar(self.release, RELEASE)
        page = b"<html>the manual is not bundled</html>"
        self.page = page
        payload.added_list = lambda: {"web/docs/index.html": (payload.hashlib.sha256(page).hexdigest(), page)}
        payload.keep_list = lambda kind: {
            "linux/x86-64/shared/libntcore.so": "wpilib",
            "linux/x86-64/shared/libntcorejni.so": "wpilib",
        }
        self.stripped = self.path("stripped.jar")
        self.assertEqual(payload.cmd_strip(KIND, self.release, self.stripped), 0)

    def tearDown(self):
        self.dir.cleanup()

    def path(self, name):
        return os.path.join(self.dir.name, name)

    def quiet(self, fn, *args):
        with contextlib.redirect_stdout(io.StringIO()):
            return fn(*args)

    def entries(self, jar):
        with zipfile.ZipFile(jar) as z:
            return [(i.filename, z.read(i)) for i in z.infolist()]

    def test_strip_leaves_out_only_natives_and_models(self):
        names = [n for n, _ in self.entries(self.stripped)]
        self.assertEqual(names, ["META-INF/MANIFEST.MF", "org/photonvision/Main.class", "LICENSE",
                                 "LICENSE", "web/index.html", "web/docs/index.html",
                                 "ResourceInformation.json",
                                 "linux/x86-64/shared/libntcore.so",
                                 "linux/x86-64/shared/libntcorejni.so"])
        self.assertEqual(self.quiet(payload.cmd_verify, KIND, self.release, self.stripped), 0)

    def tampered(self, change):
        e = change(self.entries(self.stripped))
        jar = self.path("tampered.jar")
        make_jar(jar, e)
        return self.quiet(payload.cmd_verify, KIND, self.release, jar)

    def test_verify_fails_on_a_changed_class(self):
        self.assertEqual(self.tampered(lambda e: [(n, d + b"!" if n.endswith(".class") else d) for n, d in e]), 1)

    def test_verify_fails_on_an_added_entry(self):
        self.assertEqual(self.tampered(lambda e: e + [("org/photonvision/Extra.class", b"x")]), 1)

    def test_verify_fails_on_a_missing_ui_entry(self):
        self.assertEqual(self.tampered(lambda e: [x for x in e if x[0] != "web/index.html"]), 1)

    def test_verify_fails_on_a_reorder(self):
        self.assertEqual(self.tampered(lambda e: [e[1], e[0]] + e[2:]), 1)

    def test_verify_fails_on_a_swapped_duplicate(self):
        def swap(e):
            i = [k for k, (n, _) in enumerate(e) if n == "LICENSE"]
            e[i[0]], e[i[1]] = e[i[1]], e[i[0]]
            return e
        self.assertEqual(self.tampered(swap), 1)

    def test_the_added_page_is_in_the_manuals_place(self):
        self.assertIn(("web/docs/index.html", self.page), self.entries(self.stripped))

    def test_verify_fails_on_a_shipped_manual_page(self):
        self.assertEqual(self.tampered(lambda e: e + [("web/docs/_images/big.png", b"\x89PNG")]), 1)

    def test_verify_fails_on_a_second_added_file(self):
        self.assertEqual(self.tampered(lambda e: e + [("web/docs/other.html", self.page)]), 1)

    def test_verify_fails_on_a_changed_page(self):
        self.assertEqual(self.tampered(
            lambda e: [(n, d + b"!" if n == "web/docs/index.html" else d) for n, d in e]), 1)

    def test_scan_passes_the_added_page_only_with_its_hash(self):
        self.assertEqual(self.quiet(payload.cmd_scan, KIND, [self.stripped]), 0)
        jar = self.path("page.jar")
        make_jar(jar, [("web/docs/index.html", self.page + b"!")])
        self.assertEqual(self.quiet(payload.cmd_scan, KIND, [jar]), 1)

    def test_scan_fails_on_a_manual_page(self):
        jar = self.path("docs.jar")
        make_jar(jar, [("web/docs/index.html", b"<html></html>")])
        self.assertEqual(self.quiet(payload.cmd_scan, KIND, [jar]), 1)

    def test_verify_fails_on_a_shipped_native(self):
        self.assertEqual(self.tampered(lambda e: e + [("linux/x86-64/shared/libopencv_java4130.so", ELF)]), 1)

    def test_scan_passes_the_stripped_jar_and_the_overlay(self):
        adapter = self.path("libpvadapter.so")
        with open(adapter, "wb") as fh:
            fh.write(ELF)
        overlay = self.path("overlay.jar")
        self.assertEqual(payload.cmd_overlay(KIND, self.stripped, adapter, overlay), 0)
        self.assertEqual(self.quiet(payload.cmd_scan, KIND, [overlay, self.stripped]), 0)

    def test_scan_fails_on_an_unlisted_native(self):
        for name in ("org/example/hidden.bin", "lib/thing.so.3", "x/y.dylib", "x/y.jnilib", "x/Y.dll"):
            jar = self.path("planted.jar")
            make_jar(jar, [(name, ELF if name.endswith(".bin") else b"not elf")])
            self.assertEqual(self.quiet(payload.cmd_scan, KIND, [jar]), 1, name)

    def test_scan_fails_on_a_loose_native_and_a_model(self):
        loose = self.path("libopencv_core.so.413")
        with open(loose, "wb") as fh:
            fh.write(ELF)
        self.assertEqual(self.quiet(payload.cmd_scan, KIND, [loose]), 1)
        jar = self.path("model.jar")
        make_jar(jar, [("models/yolo.rknn", b"weights")])
        self.assertEqual(self.quiet(payload.cmd_scan, KIND, [jar]), 1)

    def test_scan_fails_on_an_overlay_that_shadows_a_class(self):
        overlay = self.path("overlay.jar")
        make_jar(overlay, [("ResourceInformation.json", b"{}"), (payload.adapter_path(KIND), ELF),
                           ("org/photonvision/jni/CombinedRuntimeLoader.class", b"\xca\xfe\xba\xbe")])
        self.assertEqual(self.quiet(payload.cmd_scan, KIND, [overlay]), 1)

    def test_a_kept_native_outside_its_jar_is_not_allowed(self):
        # keep.list allows a path inside the stripped jar; the same name in the overlay is not ours.
        overlay = self.path("overlay.jar")
        make_jar(overlay, [("ResourceInformation.json", b"{}"), (payload.adapter_path(KIND), ELF),
                           ("linux/x86-64/shared/libntcore.so", ELF)])
        self.assertEqual(self.quiet(payload.cmd_scan, KIND, [overlay]), 1)


class AddedList(unittest.TestCase):
    def test_the_committed_page_has_the_listed_hash(self):
        self.assertEqual(list(REAL_ADDED_LIST()), ["web/docs/index.html"])

    def test_a_changed_page_without_its_hash_fails(self):
        import shutil
        with tempfile.TemporaryDirectory() as d:
            for f in ("added.list", "docs-index.html"):
                shutil.copy(os.path.join(payload.HERE, f), d)
            with open(os.path.join(d, "docs-index.html"), "ab") as fh:
                fh.write(b"<!-- changed -->")
            here, payload.HERE = payload.HERE, d
            try:
                with self.assertRaises(SystemExit):
                    REAL_ADDED_LIST()
            finally:
                payload.HERE = here


if __name__ == "__main__":
    unittest.main()
