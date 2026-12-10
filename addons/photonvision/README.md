# The PhotonVision add-on

Stock PhotonVision on HeliOS: upstream's Java and UI unmodified; native libraries, models and the offline manual removed; one page added where the manual was. Our native library stands in for theirs. The release it is made from is pinned in `upstream.toml` (version and the
release jars' sha256); `packaging/payload.py` redoes the add-on's jar from that release, and the
lane checks the result entry for entry against it.

- `adapter/`: the Rust library that stands in for the native libraries PhotonVision's Java loads
  from upstream: OpenCV's Java API, WPILib's AprilTag and cscore JNI, and photon-targeting's JNI,
  over Eidos and Styx. Its JNI exports are generated from the natives the pinned jar declares;
  anything not provided yet throws an exception naming the function. `adapter/tools/natives.py
  check` fails the build on a native PhotonVision's bytecode can reach that is neither implemented
  nor listed, with the step that brings it, in `adapter/pending.list`.
- `packaging/`: `payload.py` (strip, the checks, the overlay), `keep.list`, `added.list` and its
  page, and the add-on's icon (`icon.svg`, `icon-dark.svg`: a drawing of our own, not
  PhotonVision's logo; `check_icons.py` holds them to docs/addons.md 4.1 in the lane until Gaia
  packs them, then goes: the rule lives in helios-addons' icon.rs and Gaia's icon_check). The
  HeliOS add-on manifest, the launch line and the runtime recipe come with step (f): `addon.toml`
  here beside the icons, with `icon = "icon.svg"` and `icon-dark = "icon-dark.svg"` under
  `[addon]` (member names at the package root); the component's `[package] members` are
  `"addon.toml"`, then `{ file = "icon.svg", icon = true }`, then `{ file = "icon-dark.svg", icon =
  true }`, in that order (Gaia 5f77fe0a on, which checks them at plan time).
- `tests/`: the replay: PhotonVision's own AprilTag pipeline (`java/.../Replay.java`, compiled
  against the stripped jar) run from the release jar with its natives and from the payload,
  compared against each other and the truth (`replay/compare.py`, `replay/known-gaps.txt`).

Its Gaia product and component are in `devices/addons/photonvision/`.

## What ships of upstream's

`payload.py strip` copies the release jar entry for entry, in order, every entry's bytes, time and
attributes unchanged, and leaves out every native library (any `.so`/`.dll`/`.dylib`/`.jnilib`
name or ELF file) not in `packaging/keep.list`, every bundled model, and PhotonVision's offline
manual. One page is added (`packaging/added.list`), in place of the manual's index; nothing else
is added and no class of theirs is replaced. Left out of the board's jar
(`linuxarm64`; the PC's differs only in the architecture of the native libraries):

| left out | files | size | packed |
|---|---:|---:|---:|
| PhotonVision's offline manual (`web/docs/`; its index replaced by our page) | 313 | 56,984,547 | 47,176,697 |
| sqlite-jdbc's copies for other OSes and architectures | 22 | 22,069,404 | 12,058,567 |
| OpenCV | 16 | 32,972,112 | 12,049,698 |
| YOLO models and their licence (`models/`) | 5 | 14,888,274 | 10,480,372 |
| TensorFlow Lite and its libraries | 67 | 12,133,184 | 3,110,409 |
| RKNN and RGA | 3 | 5,537,776 | 1,776,236 |
| JNA's copies for other OSes and architectures | 25 | 3,979,262 | 1,411,243 |
| photon-targeting | 2 | 2,329,208 | 1,383,984 |
| mrcal | 1 | 2,332,120 | 1,004,765 |
| cscore | 2 | 817,736 | 278,838 |
| AprilTag library and JNI | 2 | 532,584 | 187,052 |
| diozero (every architecture) | 7 | 291,336 | 90,222 |
| libcamera JNI | 1 | 165,176 | 48,417 |

The manual is upstream's, much of it for stock installs and hardware. In its place, at
`web/docs/index.html` (the page the UI's Docs tab frames), the strip puts `packaging/docs-index.html`:
a short static page saying the manual is not bundled, giving the pinned version's manual
(`https://docs.photonvision.org/en/v2027.0.0-alpha-2/`), and that its camera, image and install
pages describe stock hardware. It is in the stripped jar rather than the overlay because
PhotonVision's web server (Javalin, `staticFiles.add("web")`) serves `web/` from the one classpath
entry that resolves it: an overlay page under `web/` is either never served or takes the whole UI's
`web/` root with it (both tried on the pinned jar). Without any page, the tab showed the server's
plain-text 404. A pin move updates the page's version and its hash in `added.list`.

Kept, for the board's architecture only (`payload.py table` prints the same for linuxx86-64, the
PC the lane runs on); sizes are bytes unpacked and as packed in the jar:

| linuxarm64 | why | size | packed |
|---|---|---:|---:|
| `linux/arm64/shared/libntcore.so`, `libntcorejni.so` | WPILib's NetworkTables, the same library the robot runs: PhotonVision's link to the robot | 1,617,032 | 496,192 |
| `linux/arm64/shared/libwpiutil.so`, `libwpiutiljni.so` | WPILib runtime, which NetworkTables and PhotonVision's Java load | 1,107,984 | 421,154 |
| `linux/arm64/shared/libwpinet.so`, `libwpinetjni.so` | WPILib runtime (networking, under NetworkTables) | 1,594,072 | 458,687 |
| `linux/arm64/shared/libdatalog.so`, `libdatalogjni.so` | WPILib runtime (data log, under NetworkTables) | 237,480 | 84,121 |
| `linux/arm64/shared/libwpimath.so`, `libwpimathjni.so` | WPILib runtime (math, loaded by PhotonVision's loader) | 4,769,592 | 1,357,690 |
| `linux/arm64/shared/libwpiHal.so`, `libwpiHaljni.so` | WPILib runtime (HAL, loaded by PhotonVision's loader) | 1,271,880 | 371,002 |
| `org/sqlite/native/Linux/aarch64/libsqlitejdbc.so` | sqlite-jdbc: PhotonVision's settings database | 1,025,304 | 543,133 |
| `com/sun/jna/linux-aarch64/libjnidispatch.so` | JNA, which oshi uses for the metrics on every Linux board | 162,288 | 44,555 |

Not kept although PhotonVision's Java can load it: diozero's native, reached only when the hardware
config names LED pins, which no HeliOS board does.

## How ours load

PhotonVision loads every native library through its own loader,
`org.photonvision.jni.CombinedRuntimeLoader`: it reads `/ResourceInformation.json` from the
classpath, extracts each file listed there after checking its MD5, and loads a library by the first
extracted file whose path contains the library's name. The add-on runs it as `java -cp
overlay.jar:photonvision.jar org.photonvision.Main`. `overlay.jar` (`payload.py overlay`) holds two
entries and no class: our `ResourceInformation.json`, listing the kept WPILib libraries (in the
stripped jar) and the adapter, and the adapter itself, at
`linux/<arch>/shared/libpvadapter-opencv_java4130-apriltagjni-cscorejni-photontargetingJNI.so`.
Their loader, unmodified, reads our list ahead of theirs, extracts ours where we replace a library
and theirs otherwise, and loads the adapter for each of the four names in its file name. What we
leave out is never listed, so never extracted: asked for it (mrcal, TensorFlow Lite, RKNN,
libcamera), their loader reports "Could not find library", and PhotonVision carries on as on a
board without it.

## The checks

In the lane (`check.sh`), failing the build otherwise:

- (a) `payload.py scan`: no file of the payload, nor any entry of a jar in it, is a native library
  other than `keep.list`'s (in the stripped jar) and the adapter (in the overlay), and the overlay
  holds nothing but the adapter and its list, so nothing of theirs can be shadowed.
- (b) `payload.py verify`: the stripped jar is the release jar's entries, in order, each with the
  release's bytes (sha256), time and attributes, less exactly what `keep.list` and the model and
  manual rules leave out, plus `added.list`'s one page, in the place of the release's entry of that
  name and with the bytes the list hashes; anything else added fails.
- `packaging/test_payload.py`: each check is run on tampered jars (a changed class, an added or
  missing or reordered entry, a second added file, a changed added page or one whose source no
  longer has the listed hash, a planted ELF file, a page of the manual, a shadowing overlay) and
  must fail.
- `natives.py check` against the pinned jar, and `natives.list` equal to what both jars declare.
- The replay (`tests/replay/run.sh`): PhotonVision's own AprilTag pipeline, called as its server
  calls it, run once from the release jar with its own natives and once from the x86-64 payload
  (overlay first), on the lab's truth frames (tags rendered by the AprilTag library at known
  poses) and two 2024 field images. Both must meet the truth: every tag found, corners within
  0.5 px, poses within 2 cm + 1 % of range and 2°, multi-tag within 3 cm and 1°. The adapter's
  multi-tag pose must match OpenCV's SQPNP on its own corners. It must find the tags stock finds,
  except the recall gaps listed in `known-gaps.txt` (Eidos's, which tags are found being Eidos's),
  and nothing stock doesn't. A gap that closes fails too, until it is taken off the list.

On the board (the board test, run only with the user's OK): (c) the running PhotonVision's
`/proc/<pid>/maps` holds none of upstream's OpenCV, cscore, AprilTag or photon-targeting libraries
(every one of those names resolves to the adapter), only `keep.list`'s, the adapter, the Java
runtime's and the system's.

## Kept small

No upstream source, jars, images or calibration files are committed. Everything fetched is pinned
by hash in `upstream.toml` (and in the lab's downloads.md when fetched). The one generated file
committed is `adapter/natives.list`, every native the jars declare: it is generated from the pinned
jar (`adapter/tools/natives.py declare`), which an offline build doesn't have, and the lane checks
it against both jars. `natives.table`, `pending.list` and `keep.list` are written by hand.

Licence: GPL-2.0-or-later, as the rest of HeliOS (`LICENSE` at the repository root). PhotonVision
itself is GPL-3.0; the add-on runs its Java and UI unmodified, with the one page above added.
