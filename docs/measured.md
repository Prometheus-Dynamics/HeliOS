# Measured on boards

Figures other documents and the videos quote, each with the board, image and test it came from.

## Limelight add-on (2026-12-10)

Quote these, from Raze #1 on dev.1290 (HeliOS ae12a936), add-on 0.1.0, one 20 s run at 17:41Z:

- Results at robot code: 120.0 a second (gap: median 8.35 ms, p99 10.43 ms, longest 11.32 ms).
- A result's age, frame taken to robot code reading it: median 18.6 ms, p99 23.5 ms, longest 26.5 ms. Robot code read it every 20 ms, as a robot's loop does.
- Switching pipeline by slot: 0.13 s to slot 1 (`mapping-3d-live`), 0.09 s back to slot 0 (`apriltag-live`); one switch each way. An empty slot switches nothing.
- Setting the camera's mount from robot code: 0.02 s.
- MegaTag2, once robot code gives its turn: answered on 958 of 959 reads.

What it ran against:

- Limelight's own Java library, unmodified: LimelightHelpers v1.14 (LimelightVision/limelightlib-wpijava 7a3f8139; the file's sha256 is 2cc1ac95…1446f4), on WPILib 2026.2.2.
- A PC stood in for the robot: it ran that library and the NetworkTables server, with the board on its USB.
- No AprilTag was in view. So this shows the results arriving and the commands working. It shows no pose, distance or accuracy: every estimate was empty (`tags 0`, not valid), the MegaTag2 ones too.

The test is `addons/limelight/tests/Robot.java`; `Robot 20 0 1` ran it.

Before, on Raze #2 with dev.1277 at 16:13Z: 120 a second, age median 17.2 ms and p99 63.8 ms, gap median 10.28 ms and longest 15.8 ms, MegaTag2 968 of 968. Slots were not tried. The median is on another board, so it is not a comparison of the two images. The p99 is what dev.1290's change was for: results sent as they come instead of on a 5 ms tick.

### With AprilTags in view, on Raze #2

Quote these, from Raze #2 on dev.1299, add-on 0.1.0, one 20 s run at 03:24Z on 2026-12-11. `apriltag-live` looked for tag16h5 on cam0, 1280x800 at 120 a second; tags were in view. The same Java test, library and PC as above, run as `Robot 20`.

| What robot code called | What came back |
|---|---|
| `getTV` | true: a target is seen |
| `getFiducialID` | 5, one of the ids on the wall (1, 3, 5 and 6) |
| `getRawFiducials` | 2 tags |
| `getTX`, `getTY`, `getTA` | -19.89, 8.90, 0.061 |
| `getT2DArray` | 17 numbers, two targets in them |
| `getCurrentPipelineIndex`, `getCurrentPipelineType` | 0, `pipe_fiducial` |
| `setCameraPose_RobotSpace` | taken, read back 0.02 s later |

- Results at robot code: 120.0 a second (gap: median 8.39 ms, p99 10.31 ms, longest 12.83 ms).
- A result's age, frame taken to robot code reading it: median 19.3 ms, p99 24.9 ms, longest 26.7 ms.

**No pose was checked.** The wall's tag positions are not known, so `getBotPoseEstimate_wpiBlue` was empty (`tags 0`, not valid), and the distance to the tag was not measured against anything. MegaTag2's entry was there on 707 of 707 reads, but nothing says it was right. Switching pipelines was not tried in this run: the figures for that are the dev.1290 run's, above.

Limelight was turned off and on before the run: on dev.1299 an add-on had no cameras after a restart of the board. That is fixed in dev.1307 and later.

## PhotonVision add-on (2026-12-11)

From alpha-2.9 on, Eidos is built with NEON; before it was not (a fault found on 2026-12-11). Quote alpha-2.9.

### On the tag wall, Raze #2

Quote these: alpha-2.9 on dev.1312, 07:52 to 08:08Z. cam0, 1280x800, tag16h5, our own pipeline stopped, the add-on held to two cores and started over a minute before. CPU is cores used by PhotonVision's process, of the board's four, three readings of 20 s each; "watched" is one reader of its processed picture.

| | 2D | 3D |
|---|---|---|
| 60 a second | 0.19, 0.18, 0.20 | 0.21, 0.20, 0.21 |
| 60 a second, watched | 0.64, 0.62, 0.61 | 0.64, 0.63, 0.65 |
| 60 a second, CPU clock held at 2.4 GHz | 0.14, 0.14, 0.14 | 0.16, 0.17, 0.15 |
| 120 a second, for a minute | | 0.35, 0.35, 0.35 |

- PhotonVision gave every frame's result at 60, and 120 to 122 a second at 120. Its own latency: 15.1 ms at 60, 14.8 ms at 120.
- Lowest voltage read: 4.16 V.
- The board slows its CPU when it has little to do, so the same work reads as more of a core. With the clock held, it is about a quarter less.

Before, on the same wall at 60 a second:

| Add-on | Image | Readings | 2D | 2D, watched | 3D | 3D, watched |
|---|---|---|---|---|---|---|
| alpha-2.4 | dev.1290 | one, 10 s | | | 0.89 | 1.80 |
| alpha-2.6 | dev.1307 | three, 20 s | 0.75, 0.71, 0.73 | 1.74, 1.75, 1.73 | 0.85, 0.76, 0.74 | 1.77, 1.75, 1.75 |
| alpha-2.8 | dev.1307 | three, 20 s | 0.67, 0.67, 0.67 | 1.06, 1.06, 1.07 | 0.71, 0.68, 0.69 | 1.06, 1.07, 1.07 |

alpha-2.4 at 120 a second with its picture watched reset the board twice in a row on the bench supply. That has not been tried since.

### What robot code gets, Raze #2

Quote these: alpha-2.9 on dev.1312, one 20 s run at 08:15Z. Robot code on stock PhotonLib, on a PC that stood in for the robot and ran the NetworkTables server. cam0 at 60 a second, 3D.

- Results at robot code: 59.9 a second, 1,199 of them, 0 missed.
- A result's age, frame taken to robot code reading it: median 26.4 ms, p99 36.9 ms, longest 38.6 ms. Frame taken to publishing: median 14.9 ms, p99 17.1 ms. The loop read every 20 ms, as a robot's does.
- Tags in 1,199 of 1,199 results: ids 3 and 5 in every one, 6 in 1,139. Tag 1 was hidden.
- Driver mode from robot code: on in 0.28 s, off in 0.29 s.
- Before, alpha-2.8 on dev.1307: age median 33.5 ms, p99 44.4 ms; taken to publishing 21.9 ms.

Not shown: accuracy. The lens was a made-up one, so the distances mean nothing, and the wall's tag positions are not known, so no multi-tag result was made (0 of 1,199).

### Against stock PhotonVision's own libraries, Raze #1

Say it is the tag pipeline alone: PhotonVision's own AprilTag pipeline at its defaults, on stored 1280x800 grey pictures, with the release's own libraries and with ours (NEON on). Two cores, no camera, no page, nobody connected. 2026-12-11, medians of three rounds in one run; the rounds agree within 8%.

| | Stock: a frame | Frames a second | Ours: a frame | Frames a second |
|---|---:|---:|---:|---:|
| 16h5, 2D | 30.1 ms | 33 | 1.9 ms | 518 |
| 16h5, 3D | 30.0 ms | 33 | 1.9 ms | 528 |
| 36h11, 2D | 22.8 ms | 44 | 2.1 ms | 482 |
| 36h11, 3D | 23.2 ms | 43 | 2.1 ms | 481 |

- 16h5 is 40 pictures of a wall seen by a Raze; 36h11 is 80 of a simulated scene.
- Tags found, as a share of the pictures: 16h5 ids 3 and 5 in all of them on both sides, id 6 in 88% with ours and 5% with stock's; 36h11 the same on both sides.
- These are not rates or latencies a team sees: there is no camera and no stream in them. Poses, and what differs in them, are in the add-on's README ("Speed against stock").

### A watched picture, Raze #1

Time to draw and encode one 1280x800 tag picture for the page, before and after alpha-2.7, dev.1307: 15.3 to 7.6 ms in 2D, 15.0 to 7.2 ms in 3D. The JPEG is the same size both ways.

## Our vision beside an add-on (2026-12-11)

`apriltag-live` on Raze #2, dev.1312: tag16h5 on cam0 at 1280x800, with an add-on working at the same time. 20 s each; no run lost power. PhotonVision is alpha-2.8, whose Eidos was built without NEON, so its CPU here is more than it is now. "Tag find" is the time to find the tags in a frame; "all work" is the whole pipeline's.

| Beside it | Ours, a second | Tag find, average / p99 | All work, average | Add-on's CPU | Lowest voltage |
|---|---:|---:|---:|---:|---:|
| At 120 a second: | | | | | |
| nothing | 120.1 | 1.04 / 1.70 ms | 1.37 ms | | 4.17 V |
| Limelight | 120.1 | 1.07 / 1.70 ms | 1.39 ms | 0.03 core | 4.18 V |
| PhotonVision on its own camera (USB, 30 a second) | 120.1 | 1.04 / 1.70 ms | 1.37 ms | 0.35 core | 4.14 V |
| PhotonVision on the same camera | 120.1 | 1.50 / 6.82 ms | 1.83 ms | 1.17 cores | 4.03 V |
| At 60 a second: | | | | | |
| nothing but Limelight, idle | 60.1 | 1.10 / 1.70 ms | 1.47 ms | | 4.21 V |
| PhotonVision on the same camera | 60.1 | 1.31 / 1.97 ms | 1.53 ms | 0.70 core | 4.14 V |
| PhotonVision on the same camera, its picture watched | 60.1 | 1.26 / 2.36 ms | 1.50 ms | 1.05 cores | 4.11 V |

- Ours kept the camera's full rate in every run.
- Sharing a camera at 120 a second, PhotonVision kept 96 of the 120; at 60 it kept all 60.
- Limelight ran with no robot connected. Not shown: either add-on with one connected.
- A tag was found in 33 to 40 of 40 results looked at, in every run; people moved in front of the wall, so tags are not compared between runs.

## What an add-on may do

True of the code today; each line says how it is known. "Test" is an automated test, "board" a try on a Raze, "code" is read from the code and not tried.

| | What is so | Known by |
|---|---|---|
| Before it runs | The package is read whole before anything changes: every file's hash, the list signed, the signature. One changed byte is refused. | test |
| | With the security switch off (as boards come), a package nobody signed runs too. With it on, only one a key the board trusts signed; adding its key starts it, taking the key back stops it. | test; the switch has not been on on a board |
| What it runs as | Its own account, no more rights than that, no devices, the system read-only, a folder of its own to write to. | code |
| What it may claim | Ports, a network name, a NetworkTables name, the LED ring. The board's own are never given out. Nothing stops an add-on with a port from opening others. | code |
| Cameras | Only those it is given. The board's own pipelines keep theirs, and can share one. | board |
| What it may ask of the board | Switch off: anything any program may, over Orion or over HTTP from inside its account. | code |
| | Switch on: over Orion, pipelines, camera mounts and calibrations, LEDs and its own robot keys; over HTTP nothing, from inside the board too. | test |
| How much it may use | The board's own programs go first (CPU and disk weight 20 against 100). There is no ceiling on its CPU, and one on memory only if the add-on sets it. | code |
| If it stops or dies | It is started again after 2 s: Limelight was running 7 s after being killed, PhotonVision 12 s. Five failures in a row and it stays stopped. | board; the five in a row, code |
| | Its camera goes back to the board's settings at once, and is its own again when it is back. | test, board |
| If it takes the board down | After two boots cut off within a minute, add-ons start late, one at a time, so the board can be reached. | test, board |
| When it is removed | Its programs, settings and data go; the data stays if asked. What it had HeliOS pass to and from robot code stops. | test |

## Power at the bench: four busy cores (2026-12-10)

The bench feed's limit, by the user's ruling; not a fault of the board. The LED ring was dark in both runs, on Raze #1. Currents rest on the board file's 0.010 ohm shunt, which the schematic has not confirmed.

| | Cameras and pipeline off (dev.1271, 13:07Z) | Cameras on, 120 and 20 a second (dev.1287, 17:01Z) |
|---|---|---|
| At rest | not compared | 4.06 to 4.09 V, 0.68 to 0.69 A, 2.8 W |
| Four cores busy | median 3.85 V, 1.01 A, 3.9 W; most 1.07 A, 4.1 W | 3.55 to 3.60 V, 1.28 to 1.32 A, 4.6 to 4.7 W |
| Lowest voltage read | 3.800 V (1,908 readings) | 3.550 V (11 readings) |
| Outcome | held the whole 60 s | reset; the last reading came 0.7 s after the cores went busy |
| Firmware's reset register | no reset | 0x1000: power was lost (a planned restart reads 0x1020) |

The supply was read about 18 times a second in the second run, so the voltage at the moment of the reset is not known, only that it was at or under about 3.55 V.

## The camera's ISP after a service is killed (2026-12-10)

Fixed at its cause by Lemnos 606283b1 (in dev.1287 and later): the ISP's back end stops when the program using it goes away. Before, a killed styx-service left it running and the next one was refused (`isp down … set_input: Status(-16)`) until lemnosd restarted.

From the boards' own journals:

| Image | Lemnos | Times styx-service was killed | Refused after |
|---|---|---|---|
| dev.1232 | 6facce68 | 1 | 1 |
| dev.1271 | 1f895485 | 0 | never tried |
| dev.1277 | a19ada09 | 15 | 15 |
| dev.1277 with Lemnos's fix under test | (trial) | 8 | 0 |
| dev.1287 and dev.1290 | bfd6340a, 71efcfbe | 9 | 0 |

So dev.1271 was not free of it: nobody had killed the service there. Styx's retry (e2e3ce66) has never fired on a board; it would say `isp down, trying again` or `isp up after`, and neither is in any journal kept.
