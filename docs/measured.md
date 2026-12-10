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
