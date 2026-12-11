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

All with the PhotonVision add-on's Eidos built without NEON (a fault found on 2026-12-11). They are the add-on as it was, and are to be measured again once it is fixed.

### On the tag wall, Raze #2

cam0, 1280x800 at 60 a second, tag16h5 ids 1, 3, 5 and 6 in view, our own pipeline stopped, LEDs off. CPU is cores used by PhotonVision's process, of the board's four; "watched" is one reader of its processed picture.

| Add-on | Image | Readings | 2D | 2D, watched | 3D | 3D, watched |
|---|---|---|---|---|---|---|
| alpha-2.4 | dev.1290 | one, 10 s | | | 0.89 | 1.80 |
| alpha-2.6 | dev.1307 | three, 20 s | 0.75, 0.71, 0.73 | 1.74, 1.75, 1.73 | 0.85, 0.76, 0.74 | 1.77, 1.75, 1.75 |
| alpha-2.8 | dev.1307 | three, 20 s | 0.67, 0.67, 0.67 | 1.06, 1.06, 1.07 | 0.71, 0.68, 0.69 | 1.06, 1.07, 1.07 |

The frame's latency as PhotonVision gives it was 21.5 to 22.7 ms with alpha-2.8, about 23 ms with alpha-2.4.

At 120 a second with its picture watched, the bench supply gives out and the board resets (twice in a row, alpha-2.4), so 60 a second is the mode to quote.

### What robot code gets, Raze #2

Quote these: alpha-2.8 on dev.1307, one 20 s run at 04:47Z. Robot code on stock PhotonLib, on a PC that stood in for the robot and ran the NetworkTables server. cam0 as above.

- Results at robot code: 59.9 a second, 1,199 of them, 0 missed.
- A result's age, frame taken to robot code reading it: median 33.5 ms, p99 44.4 ms, longest 48.6 ms. Frame taken to publishing: median 21.9 ms, p99 24.4 ms. The loop read every 20 ms, as a robot's does.
- Tags in 1,199 of 1,199 results: ids 1, 3 and 5 in every one, 6 in 1,149.
- Driver mode from robot code: on in 0.29 s, off in 0.34 s.

Not shown: accuracy. The lens was a made-up one, so the distances mean nothing, and the wall's tag positions are not known, so no multi-tag result was made (0 of 1,199).

### Against stock PhotonVision's own libraries, Raze #1

Quote rounds 2 and 3, and say it is the tag pipeline alone: the same 160 stored 1280x800 pictures through each side's native library, two cores, 16h5, no camera, no page, no robot. dev.1307, 2026-12-11, three rounds.

| | Frames a second, 2D / 3D | Milliseconds a frame, 2D / 3D | CPU a frame, 2D / 3D |
|---|---|---|---|
| Stock, round 1 | 33.7 / 33.5 | 29.66 / 29.89 | 47.69 / 48.56 ms |
| Stock, round 2 | 33.0 / 33.8 | 30.27 / 29.61 | 47.81 / 48.31 ms |
| Stock, round 3 | 33.1 / 33.9 | 30.19 / 29.50 | 47.94 / 48.13 ms |
| Ours, round 1 | 101.3 / 98.4 | 9.87 / 10.16 | 15.50 / 16.25 ms |
| Ours, round 2 | 126.7 / 123.0 | 7.89 / 8.13 | 8.31 / 8.81 ms |
| Ours, round 3 | 126.1 / 122.1 | 7.93 / 8.19 | 8.44 / 8.88 ms |

- Tags found in the 160 pictures: ids 3 and 5 in all of them on both sides; id 6 in 140 with ours and 8 with stock's.
- Round 1 of ours is slower, in CPU too, and nobody knows why yet. A kit that times each step is being made for it.

### A watched picture, Raze #1

Time to draw and encode one 1280x800 tag picture for the page, before and after alpha-2.7, dev.1307: 15.3 to 7.6 ms in 2D, 15.0 to 7.2 ms in 3D. The JPEG is the same size both ways.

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
