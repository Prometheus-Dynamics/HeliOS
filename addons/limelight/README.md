# Limelight compatibility

Robot code written for Limelight's library (`LimelightHelpers`) works with a HeliOS board's cameras, unchanged: the
same NetworkTables keys, the same pipeline numbers, the same commands. The vision is HeliOS's own. This add-on reads
its results from the board's Orion and says them again as the library's keys; nothing is imitated where the two differ.

- Each camera has a table: the first is `limelight` (what robot code reads when it names none), any other
  `limelight-<camera>`. The names are the add-on's claims, set in Atlas.
- `pipeline` picks one of ten slots, set on the add-on's page. Your own new pipelines take the lowest free slot. A slot
  never changes by itself otherwise, and one that is empty switches nothing.
- `json` goes out only while a slot with its JSON switch on runs: it is a few kB a frame.

## What robot code reads

`tv tx ty txnc tync ta tid tl cl hb getpipe getpipetype t2d botpose* botpose_orb* targetpose_* camerapose_*
botpose_targetspace rawfiducials rawdetections tdclass tclass tcclass json`.

- Robot code's mount is written only when it differs from the one the board keeps, so code that sets it at every
  start writes nothing new. A mount set later in Atlas counts until robot code sends a different one.
- The pose's field is 16.541 by 8.069 m. A pose is the robot's when the camera's place on it is known (Calibration in
  Atlas, or `camerapose_robotspace_set`), else as if the camera sat at the robot's middle, facing ahead.
- `tl` is the time from the frame being taken to the result being ready; `cl` is 0, so the two add up to the same.
- `botpose_orb*` is the pose with the turn the robot gives: the tags stay where they were found and the robot is put back
  from them at its own yaw, as it was when the frame was taken. Until the robot has said `robot_orientation_set`
  it is empty, and the library says there is no estimate.
- A result is nothing (`tv` 0) half a second after the last one.

## What robot code sets

| Key | Does |
|---|---|
| `pipeline` | runs that slot's pipeline on the camera |
| `ledMode` | 0 the board's own lights, 1 off, 2 and 6 to 8 blinking, 3 to 5 on |
| `priorityid` | the tag `tx` and `ty` aim at |
| `fiducial_id_filters_set` | the only tags that count, for the keys and for the field pose |
| `fiducial_offset_set` | a point beside the tag to aim at |
| `camerapose_robotspace_set` | where the camera is on the robot, kept on the board as Atlas's calibration mount is: it lasts a restart, and whichever of the two was set later counts |
| `robot_orientation_set` | the robot's turn |

Nothing is done with the rest: `stream`, `crop`, `keystone_set`, `snapshot`, `throttle_set`,
`fiducial_downscale_set`, `imumode_set`, `imuassistalpha_set`, `rewind_enable_set`, `capture_rewind`, `llrobot`. `stddevs`
and `imu` are not said yet. There is no web page on 5801 and no 5807.

## Checking it

`scripts/check.sh addon limelight`. `packaging/pack.sh` makes a package for a bench board.
`tests/Robot.java` is a robot's side of it, with Limelight's own library, run by hand against a board.
`tests/robot/LimelightChecks.java` is the same checks inside a robot program (WPILib 2027), called from
robotPeriodic, for a run on a robot controller with a team number.

### Against truth, on a PC

`tests/replay/replay.sh` (its head says how) renders views of the 2026 field from a robot's camera with the truth of
each (`render_field.py`), and runs them as a board would: helios-api with a Daedalus host carrying Eidos's plugin, a
Styx camera stand-in, the add-on, and the board's Orion (`replay/`, a test board) whose own NetworkTables gateway
carries the keys to a NetworkTables server. That server is the robot: Limelight's library v1.14, unchanged, on WPILib
2026 (`LLReplay.java`), sets the camera's mount, gives the robot's heading every 20 ms, and reads `botpose_wpiblue`
(MegaTag1) and `botpose_orb_wpiblue` (MegaTag2) for each frame. `compare.py` puts them against the truth.

Quote these, from 2026-12-11 (Eidos 5a8c06e, add-on 0.1.0 and this tree), 240 views at 1280x800, each held 0.6 s:

| | Estimates | Position p50 | Position p95 | Heading p50 | Heading p95 |
|---|---|---|---|---|---|
| Clean renders, MegaTag1 | 239 of 240 | 0.1 cm | 2.8 cm | 0.00° | 0.32° |
| Clean renders, MegaTag2, true heading | 239 of 240 | 0.0 cm | 0.8 cm | given | given |
| Hard renders, MegaTag1 | 239 of 240 | 2.7 cm | 8.7 cm | 0.19° | 1.18° |
| Hard renders, MegaTag2, heading 1° off | 239 of 240 | 9.4 cm | 14.5 cm | 1.00° | 1.00° |

- Clean: a pinhole lens the board is told exactly, light blur and noise, no motion, nothing in front of a tag. This is
  the gate (MegaTag1 on 95% of frames, median 2 cm, p95 15 cm; MegaTag2 p95 3 cm).
- Hard: noise 6 and blur 1.2 grey levels and pixels, the board told a calibration 0.5% and 2 px off, the robot's
  heading 1° off. MegaTag2 is then off by the heading times the distance (about 1.7 cm a metre, from 3 cm at 1–2 m to
  15 cm past 7 m), as any estimate that takes the robot's heading must be; MegaTag1 is not, and is better here.
- By distance and by tag count: `report.md` beside each run. With one tag the hard set's MegaTag1 is 8 cm at the
  median; with three or more, 2.2 cm.
- The views are renders: the field has no walls or robots in front of tags, so most views hold three or more. The
  one frame without an estimate is a lone tag at 5 m.

The drive agent's renders of a robot driving the 2026 field (a 150° equal-angle fisheye, 3 ms of motion blur, the
true pose per frame) go through the same run: `drive2_truth.py DRIVE FRAMES CAMERA OUT` writes them as the replay
takes them, with the camera's mount from their `boards.json`, and marks each frame as a fast turn (over 180°/s) or a
tag-free stretch so `compare.py` splits the errors by it. Each frame is held still, so a moving robot's latency is
not in it.

### What `json` costs

Measured on this PC on 2026-12-11 (`limelight-replay --cost 30` with `LLCost.java`): the frame with the most tags in the
clean set (15), the camera at 33 a second, 30 s with the dump off and then 30 s on. Robot code read the poses and
`getLatestResults` every 20 ms.

| | Off | On |
|---|---|---|
| The add-on | 0.010 core | 0.016 core: +0.18 ms a frame |
| Orion and its gateway, with the pipeline | 0.105 core | 0.106 core |
| The robot (ntcore and the library) | 0.018 core | 0.060 core |
| The dump | | 8.75 kB a result, about 580 bytes a tag |
| `getLatestResults` | 0.006 ms | 0.58 ms median, 2.4 ms p99, on this PC |

At 120 results a second and 15 tags that is about 1 MB a second to the robot, whether robot code reads it or not.
Not measured: a Raze or a robot controller.

A PC has no helios-addond, so the harness asks the add-on for its NetworkTables names (`limelight --nt4-rules`) and
gives them to the board's gateway itself.

The icon is Limelight's site icon (https://limelightvision.io, fetched 2026-12-10, sha256
`6dd8bb7f332091f7385468daa258be57de019f9eca2b15637cfe9a43f897e1e8`), their trademark, used to say what this works with.
