# The PhotonVision add-on

Stock PhotonVision on HeliOS: upstream's Java, UI and offline manual unmodified; native libraries
and bundled models removed. Our native library stands in for theirs. The release it is made from is pinned in
`packaging/upstream.toml` (version and the release jars' sha256); `packaging/payload.py` redoes the
add-on's jar from that release, and the lane checks the result entry for entry against it.

- `adapter/`: the Rust library that stands in for the native libraries PhotonVision's Java loads
  from upstream: OpenCV's Java API, WPILib's AprilTag and cscore JNI, and photon-targeting's JNI,
  over Eidos and Styx. Its JNI exports are generated from the natives the pinned jar declares;
  anything not provided yet throws an exception naming the function. `adapter/tools/natives.py
  check` fails the build on a native PhotonVision's bytecode can reach that is neither implemented
  nor listed, with the step that brings it, in `adapter/pending.list`.
- `packaging/`: `payload.py` (strip, the checks, the overlay), `keep.list`, `added.list` and its
  page; and `build.sh`, which has Gaia build the package ("The package", below).
- `start/`: the program the add-on's unit runs, and what it preloads ("How it is started", below).
- `stand/`: PhotonVision's page on a PC with a recording for a camera (`stand/README.md`).
- `tests/`: the replay: PhotonVision's own AprilTag pipeline (`java/.../Replay.java`, compiled
  against the stripped jar) run from the release jar with its natives and from the payload,
  compared against each other and the truth (`replay/compare.py`, `replay/known-gaps.txt`); the
  resize oracle (`resize/`); the Styx wire check (`styx-wire/`: `run.sh` and its probe); the start
  program's test on the real jar (`start/`).

Its Gaia product and component are in `devices/addons/photonvision/`.

## What works, and what does not yet

The package summary says the same, so a team reads it before installing.

| PhotonVision's | On the add-on |
|---|---|
| AprilTag pipeline, 2D and 3D | Works |
| ArUco pipeline (its 36h11 and 16h5), 2D and 3D | Works: Eidos's detector stands in for OpenCV's ArUco one, below |
| Driver Mode | Works |
| Calibration in PhotonVision's page (Start Calibration), chessboard and ChArUco | Works: Eidos's board finders and camera solve stand in for OpenCV's, below |
| A calibration imported (from Atlas, stock PhotonVision, or Import Settings) | Works |
| Import Settings | Works for the above; other pipelines become AprilTag ones, below |
| Reflective, Colored Shape, Object Detection | **Not yet: refused** |
| Focus Mode | **Not yet: refused** |

**Refused** (`start/java/.../Guard.java`): choosing one of these types, adding a pipeline of one, and
Focus Mode are dropped before the camera takes them. The camera goes on as it was;
PhotonVision's log and, for ten seconds, the streamed picture say what is not there yet and what works.
A camera saved on such a type, from an imported stock export or from before alpha-2.11, has those
pipelines made AprilTag pipelines of the same names and camera settings at the start, before
PhotonVision reads them, and a camera saved in Focus Mode starts on its first pipeline; the log and
the picture (two minutes) name each change. A camera saved in Calibration starts in it again, as on
stock. (Before calibration worked, alpha-2.10, a camera left in it on a Raze failed at every frame and
grew to the add-on's 768 MB until the system ended it, over and over; alpha-2.11 to 2.14 refused it.)

**Under it** (`adapter/src/lib.rs`, `missing`): a function the adapter lacks throws nothing. It is
logged once, the first time, and returns nothing found. Before this, one thrown into PhotonVision's
camera thread outside its pipeline's own catch (the HSV threshold of Reflective and Colored Shape)
ended that thread: the camera gave no results and no picture until PhotonVision was started again,
and, the type being saved, not even then. Where OpenCV's own Java converts what a missing function
gives back (`findContours`'s contours), its wrapper still throws on the empty result; that is inside
a pipeline, which PhotonVision catches each frame, logging it each time: so those types are refused
rather than left to run. What each type would need is in `adapter/pending.list` (groups c and d).

**ArUco** (`adapter/src/aruco.rs`, from alpha-2.14): OpenCV's ArUco detector is Eidos's tag detector with
OpenCV's dictionary, every frame a full search, corners in OpenCV's order and pixel convention;
`errorCorrectionRate` is OpenCV's, the dictionary's correction bits times it; the adaptive-threshold and
ArUco3 parameters have no counterpart and are kept unused. PhotonVision's own corner refinement
(`cornerSubPix`, `adapter/src/subpix.rs`) and square-tag solve follow, as on stock. On the replay's
frames it finds the tags stock's ArUco finds, corners within 0.01 px of stock's (`tests/replay`).

**Calibration** (`adapter/src/calibrate.rs`, from alpha-2.15): PhotonVision's own calibration, both its
OpenCV path and `MrCalJNI.mrcal_calibrate_camera` (from alpha-2.16, backed by Eidos's solver). `findChessboardCorners` is Eidos's chessboard detector, a board it cannot
place whole not found; PhotonVision's `cornerSubPix` follows, as on stock. ChArUco (`CharucoBoard`,
`detectBoard`, `matchImagePoints`) is Eidos's ChArUco board and detector, legacy pattern included, corner ids
as OpenCV numbers them; OpenCV's ChArUco detector parameters have no counterpart and are kept unused.
`calibrateCameraExtended` is Eidos's camera solve: OpenCV's five coefficients (k1, k2, p1, p2, k3), from
PhotonVision's guess, per-view poses and errors, the intrinsics' deviations from its covariance (the poses'
are not given: PhotonVision does not read them). Snapshots are saved as PNG, as on stock.
`tests/calibration` renders both boards through a known camera, 13 views each, neither board square (a 9 x 7
chessboard, an 8 x 6 ChArUco), and runs PhotonVision's calibration pipeline from the release jar and from the
add-on. The adapter finds every view stock finds. Its chessboard corners are stock's (0.19 px from the truth,
median, both); its ChArUco corners are 0.22 px from it, against stock's 0.74. Its solve is cv2.calibrateCamera's
on the same points, within 0.001 px. Against the true camera each leg's fx, fy, cx and cy are within 2 of their
own standard deviations (OpenCV's, on the same points), and that is the gate, at 3: what 13 views pin down bounds
every solver alike (cv2 on the true corners plus 0.25 px of noise misses the true camera by 3 to 12 px over the
boards' area, by the noise alone), so a solve is not judged against stock's luck. Stock's page reports about 1 px
per view where its own camera reprojects its points at 0.2 to 0.3 px (cv2's); the add-on reports its 0.2.
The stand test calibrates through the page itself (`tests/calibration/stand.sh`): Start Calibration, 20
snapshots, End Calibration, and the calibration saved for the camera's mode from every snapshot, each view's
mean error within 0.5 px, fx and fy within 1% of the truth. The snapshots are held in memory until End Calibration, as on stock: the Java grew from about
200 to 256 MiB over 20 of 1280 x 800 on the PC.

## What ships of upstream's

`payload.py strip` copies the release jar entry for entry, in order, every entry's bytes, time and
attributes unchanged, and leaves out every native library (any `.so`/`.dll`/`.dylib`/`.jnilib`
name or ELF file) not in `packaging/keep.list` and every bundled model. PhotonVision's offline
manual (`web/docs/`) ships unmodified as bundled in the release jar (beginning alpha-2.16). Left out of the board's jar
(`linuxarm64`; the PC's differs only in the architecture of the native libraries):

| left out | files | size | packed |
|---|---:|---:|---:|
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
`linux/<arch>/shared/libpvadapter-opencv_java4130-apriltagjni-cscorejni-photontargetingJNI-mrcal_jni.so`.
Their loader, unmodified, reads our list ahead of theirs, extracts ours where we replace a library
and theirs otherwise, and loads the adapter for each of the five names in its file name. What we
leave out is never listed, so never extracted: asked for it (TensorFlow Lite, RKNN,
libcamera), their loader reports "Could not find library", and PhotonVision carries on as on a
board without it.

## How it is started

`start/` is the program the add-on's unit runs; it runs PhotonVision's Java and stays while it does.

- **The page's port.** PhotonVision's `Main` has 5800 compiled in, which is HeliOS's on a board.
  `libpvport.so`, preloaded into its Java, turns the bind of a TCP socket to 5800 into one to the
  port HeliOS assigned (`HELIOS_CLAIM_WEB`, from the claim named `web`); every other bind, the
  camera streams' (1181 on) among them, is the kernel's untouched, but the one to 5810, below.
  Without the library the dynamic linker only warns, and PhotonVision, its port taken, runs on without a page: so `start` refuses
  to start without the library or the port, and checks that the library is loaded.
- **Ready means the page answers.** `start` asks for the page on the assigned port, then tells
  systemd (`READY=1`, for a unit of `Type=notify`). A page that does not come, or stops answering,
  ends the add-on; its unit starts it again. **Known gap:** an image up to dev.1277 does
  not read the manifest's `ready = "notify"`: its `running` comes early, when the process starts.
- **No robot is looked for unless somebody sets one.** A fresh PhotonVision has team 0 and tries
  every address a robot may have. `Start.java`, before PhotonVision's own `Main`, gives such a
  PhotonVision the server `255.255.255.255`, which the kernel refuses to connect to without sending
  a packet (127.0.0.1 may be the board's own server), with a space at its end, so that its settings
  page says the address is not set; at every start, since a factory reset or an
  import brings team 0 back. A server or team number set in PhotonVision's settings is kept.
  PhotonVision's clock-sync client also sends a datagram a second to 127.0.0.1:5810, which nothing
  but its own code sets; it stays on the board.
- **"Run NetworkTables Server"** does nothing: `libpvport.so` answers a TCP bind to 5810 that the
  port is in use, whether or not it is, so PhotonVision's server never takes it from the board's
  own. The setting is also put off at every start.
- **The host's commands.** PhotonVision runs them as `bash -c`; `start` is the `bash` it finds. A
  restart of its service ends its Java, and the unit starts it again; Download Logs gets the
  add-on's own log; everything else (reboot, nmcli, ...) is refused. Offline Update fails by itself:
  the add-on's tree is read-only.

  | Button on PhotonVision's Settings page | What it does on a board |
  |---|---|
  | Reboot Device | Nothing. The page says the request could not be fulfilled, and PhotonVision's log (View Logs) that the board is restarted from Atlas |
  | Restart Software | Ends PhotonVision alone; its unit starts it again |
  | Factory Reset, Import Settings | Change PhotonVision's own settings, then as Restart Software; whose cameras an import's are is below |
  | Offline Update | Nothing: the request fails |

## Cameras and streams

PhotonVision's cameras are Styx's: the adapter's cscore (`adapter/src/cscore/`) offers each camera
of Styx's camera service that has a frame socket (its control socket is `PV_STYX_CONTROL`, else
`/run/styx/control.sock`) as a USB camera: path and other path `styx:<id>`, name a USB camera's own
(its product string), a ribbon camera's connector (`cam0`), else its id. A camera PhotonVision saved
under a socket path (before 2027.0.0-alpha-2.4) is to be added again. Frames are read from the
camera's processed output (ISP output 0, then 1) or its own socket
and timed by their Styx capture time on WPILib's clock; their pixels are made only when read
(below). Modes are the service's (a camera with none, such as a
replay, offers its frames' size), and a switch names the mode's format where the size alone does not
say it (a USB camera has most sizes both as YUYV and as MJPG). Controls are its controls under the
V4L2 names PhotonVision's settings look for, set through the control socket; one Styx reports
inactive (a USB camera's exposure or white balance while it is automatic) is offered too, since
setting it makes it manual. `CvSource` and `MjpegServer` are the adapter's
own, encoded by styx-jpeg only while someone watches. CameraServer's event listener is taken and
sends no events (PhotonVision listens to none).
Exposure is given in 100 µs, as V4L2 and so PhotonVision's settings have a USB camera's: its default,
20, is 2 ms. A ribbon camera's is too, for the same default: 20 µs, as upstream takes it, is a black
picture.

Camera Gain works on every camera that has a gain; a camera without one shows no slider. Stock
PhotonVision keeps a gain only for a few cameras it knows by their ids, and forgets any other's at
the next change of pipeline, so `Gain.java` marks the board's as cameras with one. A camera starts at
the gain it has when PhotonVision first has it, and is no longer on automatic gain from then on: 0 to
100 is 1 to 10 times on a ribbon camera, as upstream has it, and a USB camera's own numbers, up to
its most. `tests/exposure/` holds it on Styx's test camera; not yet tried on a board.

### Snapshots

The camera icon on a stream, and a robot's snapshot requests, save that picture as a JPEG
(`adapter/src/imgcodecs.rs`) in the add-on's own storage; the Cameras page's Show Saved Snapshots
shows them to download. Nothing limits how many there are, and the page deletes none but by a
factory reset. As in stock PhotonVision, that list's Camera Nickname, Stream Type and Time Created
are wrong: it reads them from the file's name, which ends with the match. An imported calibration's
pictures show with it. `tests/exposure/` saves one of each stream; not yet tried on a board.

### Settings from a stock PhotonVision

Import Settings takes a stock PhotonVision's export: its pipelines, calibrations, camera names, robot address and field.
PhotonVision ties each camera's settings to the USB port the camera was in, which no camera here has, so `CarryOver.java`
gives them at every start to the board's camera that can only be that one: of the same USB vendor and product, and of
several alike the one of the same serial number. Left disconnected, to be set up again: a camera that is not plugged in,
several alike that nothing tells apart, and a ribbon camera's settings. A resolution this camera has not here goes to the
first in its list, and the add-on's log says to choose it again; one it has may still be another than before, since
PhotonVision saves the resolution's place in the list, so look at each. Tried on a PC with an export made by hand
(`tests/java/.../CarryOverTest.java` holds the choosing), not yet with a team's or on a board.

### The size PhotonVision was told

PhotonVision reads the camera's size, and picks its calibration by it, when it sets a mode and not
again. So `adapter/src/cscore/camera.rs` answers a set with the size of the frames that then come
(output 0 is the mode's own size; a Raze's output 1 is 640 wide, and read as 1280x800 would give
wrong positions), whether the set was taken or refused. Frames of another size after that, because
something else changed the camera, do not reach PhotonVision: its log says why, and choosing the
resolution again reads the new size. A camera may be another's to change (docs/addons.md,
`addon.cameras.set`): then every set is refused, the log says it has to be given to PhotonVision in
Atlas, and its picture is still shown.

### Frames are made when read

A grab does not convert the frame: the RawFrame's buffer gets a recipe (`adapter/src/lazy.rs`),
the camera frame held in its Styx lease, and so does every Mat over it (`wrapRawFrame`,
`Mat(ByteBuffer)` over the buffer) and every `copyTo` of it. `cvtColor`, `resize` and the drawing
calls (`line`, `rectangle`, `circle`, `putText`, `drawContours`) are recorded on their result the
same way. A recipe runs the first time its pixels are read or written through the adapter, or handed by
address to a native that reads them (`AprilTagDetector.detect`, and `CvSource.putFrame` only when
a stream client watches); `Mat.dataAddr()` itself makes nothing. A write runs first any recipe
that reads the pixels it overwrites; replacing every pixel drops the storage's own recipe unrun.
So a frame nobody streams costs no BGR and no drawing.

A USB camera's JPEG frames are held as the JPEG and decoded when read (`adapter/src/unjpeg.rs`, by
zune-jpeg): as grey for the detector, which is the JPEG's own luma and makes no colour, and again as
BGR only for a stream someone watches. A JPEG that does not decode is logged and its pixels not made.

Frames are held, not copied: the camera holds at most one, the last grab's, and lets it go when the
next is there to take. If some Mat still needs it then, it is copied out of its lease, and only then, so a
Mat kept across frames never holds the camera's ring. Styx cuts off a reader that keeps more than the
ring can spare, and reconnecting loses frames: holding two ran vivid at 44 fps
of 60, holding one at 60. A cut-off is logged as a warning.

What PhotonVision draws on a picture (tag boxes, axes, the crosshair, ids) is recorded, and drawn when
the picture's pixels are read: only for a stream someone watches (`adapter/src/draw.rs`). It is held
to OpenCV's own drawing, to within a pixel of an edge (`tests/draw/draw_oracle.py`).

Where it draws a tag's 3D box follows OpenCV's Java, quirk included: `projectPoints` takes its distortion as a
`MatOfDouble` through `Mat_to_vector_double`, which reads only an n x 1 column, so a calibration's 1 x n row (every
PhotonVision calibration) projects with no distortion at all. PhotonVision's AprilTag and ArUco boxes rely on that:
they project, then put the lens in once with `OpenCVHelp.distortPoints`. Up to alpha-2.15 the adapter read the row and
the box got the lens twice, unseen on a narrow lens and 9 px off on the stand's 150-degree one at 0.64 m (150 px near
the edges). `tests/lens/run.sh` holds it, on stock and the adapter: the box's floor on the tag's corners out to the
picture's edges (0.00 px), and the adapter's AprilTag pose within 2 mm and 0.15 degrees of the truth up to 30 degrees
off the axis (1.7 mm and 0.11 at 2 m; stock's own, from the same corners, is 6.5 mm and 5.5 degrees there).

A tag pipeline's streamed picture is grey with drawing on it, which PhotonVision makes BGR for the drawing's colours.
No BGR is made: the drawing goes on the grey, its colours into the chroma, and those are encoded
(`Jpeg::encode_drawn`), to the same JPEG byte for byte. A picture is encoded while the next is put, so a slow client
does not hold up PhotonVision. `adapter/examples/watched.rs` times the steps.

### Grey is the frame's luma

`BGR2GRAY` of an untouched camera frame is the frame's luma, not OpenCV's grey of the converted
BGR: a GREY frame as it is; YUV's Y, range-expanded by the frame's own matrix in one pass
(`((Y - offset)·scale + 128) >> 8`, the value a neutral pixel's BGR has). No BGR is made. On greys
this is exactly OpenCV's grey; on saturated colours it differs, deliberately: a BT.709 frame's luma
weighs green 0.7152 where BT.601's grey (OpenCV's) weighs it 0.587, so full-saturation green and
magenta differ by 33 levels, red and cyan by 22, blue and yellow by 10 (75 % bars: 24, 16, 8),
pinned by a unit test. What PhotonVision does with grey is find black-and-white targets, and the
colour truths show the luma loses nothing there (the checks, below).

### BGR follows the frame's tag

When something reads BGR (the stream, HSV, drawing), it is Styx's conversion by the frame's colour
tag: within 1 of cv2 for a frame tagged as cv2 assumes, and correct to the frame's tag otherwise
(cv2's `YUV2BGR` assumes BT.601 limited range whatever the frame is). One place decides a frame's
colour, Styx's tag; an untagged frame (Styx converts it as BT.709 limited) is Styx's to tag.

### Camera settings

Exposure, gain and mode changes go to the camera through Styx's control socket. On a board Styx takes
them only from `control_users` and from the add-on a camera has been given to (the board's
`addon.cameras.set`). Until a camera is given to PhotonVision, its exposure slider and the rest move
and do nothing: each refusal is in the add-on's log, and written over the streamed pictures for ten
seconds, since PhotonVision's page has no place for it. What was refused is sent when the camera
changes hands, since PhotonVision does not send it again. `tests/exposure/` holds what PhotonVision
shows to what the camera has.

## What a team gets

PhotonVision takes the newest frame each time and skips those it has no time for. The image sets it no CPU limit.

## Speed against stock

### On a board (2026-12-11)

Raze #1 (Compute Module 5), two cores, with no camera running, the lights off and every other pipeline stopped.

**Finding tags.** PhotonVision's own AprilTag pipeline at its defaults, on recorded 1280x800 grey frames: the unmodified
release jar with its own libraries, and ours. Two sets: a 16h5 wall seen by a Raze (40 frames), and a simulated 36h11
scene (80 frames). Medians of three rounds of each, in turn, in one run; the rounds agree within 8%.

| | stock: a frame | frames a second | ours: a frame | frames a second |
|---|---:|---:|---:|---:|
| 16h5, 2D | 30.1 ms | 33 | 1.9 ms | 518 |
| 16h5, 3D | 30.0 ms | 33 | 1.9 ms | 528 |
| 36h11, 2D | 22.8 ms | 44 | 2.1 ms | 482 |
| 36h11, 3D | 23.2 ms | 43 | 2.1 ms | 481 |

The same runs' CPU, of all threads: 47.6 ms a frame against 2.8 (16h5, 2D), 33.1 against 2.8 (36h11, 2D).

- Tags found, as a share of the frames, the same in 2D and 3D:

| | 16h5: 3 | 5 | 6 | 36h11: 18 | 19 | 20 |
|---|---:|---:|---:|---:|---:|---:|
| stock | 100% | 100% | 5% | 44% | 100% | 100% |
| ours | 100% | 100% | 88% | 44% | 100% | 100% |

- Poses: where a tag is differs from stock's by 0.2 to 1.1% of its distance (medians, by tag). On 36h11 tags 19 and 20
  the way it faces differs by over 5 degrees in 28 of 160; which is right was not checked.
- It is the pipeline alone, from a grey frame in memory to tags and poses, and publishing them with nobody connected. No
  camera or stream, so these are not rates or latencies a team sees. Stock on a board cannot be compared whole with a
  ribbon camera: its driver for those needs libraries the image has not (libcamera, EGL, GBM, OpenGL).
- The test is `tests/java/.../Rate.java`.

### The watched picture (2026-12-10)

Raze #1, with no camera running, the lights off and every other pipeline stopped, on frames of the same wall, one thread, not pinned: what one streamed picture costs, from grey to
JPEG, with alpha-2.6's way and alpha-2.7's. `adapter/examples/watched.rs`. The JPEGs are the same size.

| | alpha-2.6 | alpha-2.7 | of which the JPEG itself |
|---|---:|---:|---:|
| 2D | 15.3 ms | 7.6 ms | 6.0 ms |
| 3D | 15.0 ms | 7.2 ms | 6.1 ms |

### On a PC

The add-on is not offered until its per-frame path is at least as fast as stock's on the board.
Against stock, PC, rough: 1280×720 BGR, the fastest of 200 calls, the adapter's kernels against
cv2 4.13 (the OpenCV PhotonVision ships is close to it), measured on a loaded build machine at
`nice 19` (`PV_TIMING=1 cargo test --release --lib resize::timing`, `PV_ADAPTER_THREADS` for 1
thread; cv2 with `setNumThreads`). 
| call | adapter, 1 thread | stock, 1 thread | adapter, 4 threads | stock, 4 threads |
|---|---:|---:|---:|---:|
| cvtColor BGR2GRAY | 473 µs | 252 µs | 387 µs | 80 µs |
| cvtColor BGR2HSV | 2710 µs | 1076 µs | 1194 µs | 314 µs |
| resize to ½ | 356 µs | 210 µs | 349 µs | 72 µs |
| resize to ¼ | 397 µs | 106 µs | 382 µs | 110 µs |

These are each kernel's cost when it runs. Since frames are made when read, the per-frame
AprilTag path runs none of them (grey is the frame's luma; BGR, resizes and drawing are made only
for a watched stream).

On the board (Raze #1, Compute Module 5, one thread, the fastest of 200 calls, three runs of each,
the stock tag pipeline and a camera running beside it): resize to ½ went from 1044-1055 µs to
578-597 with NEON, and to ¼ from 918-919 µs to 323-325 as the mean of each block's middle four
pixels. A staged BGR2HSV was slower there (6.2 ms to 6.8) and was left out. Not taken on more than
one thread: the board lost power as that run began.

The whole per-frame path, each side through its own camera path (stock's cscore, the adapter's
Styx at `4af41472`) on vivid, 1280×720 YUYV at 60 fps, the same AprilTag pipeline (36h11, decimate
1, 4 threads). CPU is the time of all threads, the Styx service's included, per processed frame.
Medians (and range) of three alternating rounds, no stream client, on a loaded PC (load average 76
to 149 on 32 threads):

| PhotonVision may use | adapter, CPU a frame | stock, CPU a frame |
|---|---:|---:|
| 4 CPUs | 9.0 ms (8.5-9.4) | 23.0 ms (21.1-24.8) |
| all 32 | 9.8 ms (8.8-10.0) | 47.5 ms (46.1-60.1) |

Most of stock's time on all 32 is OpenCV spreading its conversions over them, which a board's four
cores cannot do: the 4-CPU row is the one to read. Split by a small program making PhotonVision's
calls, on 4 CPUs: capture 1.8 ms against 6.2, with grey 2.3 against 8.1, with the detector 6.4
against 19.4.

With a client the adapter took 20.1 ms a frame at full size and 10.6 at a quarter (all 32 CPUs).
Stock's, 63.3 and 50.8, are inflated the same way and are no comparison; and stock drew its
overlays there, the adapter then did not.

Not a comparison either: frame rates. The adapter kept to 60; stock ran at 21 to 54 fps on the
same settings, by how loaded the PC was. Nor can this PC show what stock's four detector threads
are worth: a plain four-thread program gained little on it too. And vivid's picture has no tags.

Holding the camera's frame (and so reading its luma from the lease) against copying it at the grab
costs nothing: 60-61 fps both ways at 1280×720, 121-123 at 320×180 and 120 fps.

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
  What it draws on the streamed picture, in 2D and in 3D, must be what stock draws.
- `tests/draw/draw_oracle.py`: the adapter's lines, circles, outlines and text are cv2's, to within a
  pixel of an edge.
- `tests/exposure/`: PhotonVision's exposure, at its default and two other values, is in force on the
  camera as that time, by Styx's own account, on Styx's test camera as a USB camera.
- `tests/resize/resize_oracle.py`: the adapter's `resize` (INTER_LINEAR) is cv2's byte for byte, on
  PhotonVision's divisors and odd sizes, 1, 3 and 4 channels; a unit test holds `cvtColor`
  (BGR2GRAY, GRAY2BGR, BGR2HSV) to cv2's on every 8-bit colour.
- Styx on the wire (`tests/styx-wire/run.sh`): the adapter's Styx rev, which must be the one rev in
  `adapter/Cargo.lock` (Eidos's pin), and the image's pin (`devices/products/helios-raze/
  components/styx-service/component.toml`) each build the camera service and a probe of the
  adapter's calls; each probe reads each service, the truth frames replayed as a camera must come
  through byte for byte, every control, device and mode line must parse, and on each service the
  two revs' readings must be the same line for line. Else the lane fails with "move Eidos's Styx
  pin". The first real (non-loopback) V4L2 node is a device camera too, found by Styx's scan
  (`sysfs:<its device>`; the lane's PC has vivid): it must answer ranged controls, device
  controls and modes, read alike by both revs. With none, its answers are not read, and the lane
  log says "NOT CHECKED".
- The deferred pixels (`adapter/src/lazy/tests.rs`): a camera Mat is made when read and only then;
  `copyTo` passes the recipe on without making either; grey of a camera frame is its luma and
  makes no BGR (exact on a grey ramp, every matrix and range; the colour-bar difference pinned);
  a drawn Mat is drawn for every reader (read, written, fed to `cvtColor`, `resize` or `copyTo`,
  handed on by address); a write runs the recipes that read the old pixels; PhotonVision's steady
  pipeline copies no frame and holds at most one; a Mat kept across twenty frames holds none.
- The colour truths (`adapter/src/truth_tests/colour.rs`): each truth frame as a saturated colour
  scene (black-and-white tags) and under saturated green light, encoded as BT.709 limited NV12 and
  YUYV, through the camera path's grey (the luma) to the truth's tolerances, printed beside cv2's
  grey of cscore's BT.601 BGR through the same detector. The luma meets the truth on all 36 tags;
  under green light it is at least as close as cv2's grey (worst corner 0.20 px against 0.28).

On the board (the board test, run only with the user's OK): (c) the running PhotonVision's
`/proc/<pid>/maps` holds none of upstream's OpenCV, cscore, AprilTag or photon-targeting libraries
(every one of those names resolves to the adapter), only `keep.list`'s, the adapter, the Java
runtime's and the system's.

## The package

Gaia builds it from `devices/addons/photonvision` (docs/addons.md 2 and 15): its one component's
`make/Makefile` does what this directory's lane does, for the board, from sources `gaia.lock` pins,
and `packaging/build.sh build <out dir>` gives the signed file. The manifest (`addon.toml`) and the
icon are beside the component, where Gaia takes a package's members from. The icon is PhotonVision's
own round logo, from the pinned release jar's `web/docs/_static/RoundLogo.png` (501×501, sha256
`6c3497f6…f1178750`), scaled to 256×256 by Pillow 12.2's `resize((256, 256), LANCZOS)` and saved
with `optimize=True` (30656 bytes, sha256 `8fdc43ff…2688b881d0`); its own blue disc reads on dark
and light, so there is no dark variant. Gaia checks it against docs/addons.md 4.1.

After a change here run `packaging/build.sh lock` and commit `gaia.lock`, which holds the digests of
`adapter/`, `start/` and `packaging/`; the lane says so when it is out of date. A change to what is
fetched (a `Cargo.lock`, the release's pin, the Makefile) moves the prefetch's `FETCHES` too, and
the lane (`packaging/check_product.py`) gives its new value. Both scripts run through run.sh, with
`ATLAS_GAIA_CACHE` naming where the pinned Gaia is when this worktree has not built it.

## Kept small

No upstream source, jars, images or calibration files are committed. Everything fetched is pinned
by hash in `packaging/upstream.toml` or the product's `gaia.lock` (and in the lab's downloads.md
when fetched). The one generated file
committed is `adapter/natives.list`, every native the jars declare: it is generated from the pinned
jar (`adapter/tools/natives.py declare`), which an offline build doesn't have, and the lane checks
it against both jars. `natives.table`, `pending.list` and `keep.list` are written by hand.

Licence: GPL-2.0-or-later, as the rest of HeliOS (`LICENSE` at the repository root). PhotonVision
itself is GPL-3.0; the add-on runs its Java and UI unmodified, with the one page above added.
