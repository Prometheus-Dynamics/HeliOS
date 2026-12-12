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
| `imumode_set` | where MegaTag2's heading comes from (below) |
| `imuassistalpha_set` | how fast modes 3 and 4 draw the board's heading (Limelight's default 0.001) |

Nothing is done with the rest: `stream`, `crop`, `keystone_set`, `snapshot`, `throttle_set`,
`fiducial_downscale_set`, `rewind_enable_set`, `capture_rewind`, `llrobot`. There is no web page on 5801 and no 5807.

### `stddevs`

The twelve deviations (MegaTag1's x, y, z in metres and roll, pitch, yaw in degrees, then MegaTag2's) come from the
solve's own uncertainty: Eidos's covariance of the pose (`robot_pose.covariance`, from the corners' residuals, the
calibration's uncertainty and the tag size's), turned into the robot's place and roll, pitch and yaw. Empty when the
board gives no covariance (Eidos before 14238b6d). 1.1 µs a frame.

MegaTag2 takes the tags' centre from the solve and puts the robot back from it with the heading it is given, so its
place's deviations are the solve's at the tags plus the heading's own: the heading's deviation times the distance to
the tags, across the line to them. Its yaw deviation is the heading's; roll and pitch are the solve's. The heading's
deviation is:

- with the robot's heading (`imumode_set` 0 and 1): the page's **Robot gyro error** for that camera's table, 1°
  unless set (0° to 45°, kept with the slots);
- with the board's (2 to 4): the board's own, from where it was last set or drawn. It grows with time (the gyro's
  noise, 0.014°/√s, and what is left of its bias, 0.01°/s) and with turning (0.008° per √degree turned, fitted to
  drive2's P1: on its four boards 82% of errors within one deviation, 96% within two), and comes back as it is drawn
  toward the robot's (mode 4, by the gyro error above) or MegaTag1's (mode 3, by MegaTag1's yaw deviation). A board
  heading never set to the field's (mode 2 with no seed) has 180°.

How honest they are (the replay, Eidos 14238b6d built here, 240 views each; `compare.py` scores each error against
its deviation; the robot's gyro off by a draw of N(0, 1°) at each view, the page's default):

| | Calibration told | Within 1σ / 2σ: MegaTag1 x | y | yaw | MegaTag2 x | y |
|---|---|---|---|---|---|---|
| Clean renders | exact, said known to 0.5 px | 99% / 100% | 100% / 100% | 100% / 100% | (gyro exact) 100% / 100% | 100% / 100% |
| Hard renders | 0.5% and 2 px off, said known to that | 75% / 100% | 64% / 100% | 67% / 100% | 67% / 98% | 69% / 97% |

A Gaussian has 68% and 95%: on the hard set they are what they should be, on the clean set cautious (the clean set's
gyro is exact, its deviation still 1°). Medians on the hard set: MegaTag1 2.3 cm, 1.8 cm, 0.26°; MegaTag2 3.3 cm,
7.9 cm. A gyro off by exactly its deviation every time (1° fixed) puts 58% and 27% within 1σ and 100% within 2σ.

A calibration with no uncertainty of its own (one imported without it) is taken by Eidos as a self-calibration's: 2%
of the focal length and 40 px of the centre. The deviations are then about 20 times too large (12 cm and 2.2° on the
clean set). A calibration solved on the board carries its own.

### The board's IMU and `imumode_set`

This is only for robot code written for a Limelight. HeliOS's own pose uses the board's IMU by default (Eidos's
`localization.imu_fuse` in the default pipeline), with none of these keys. The numbers keep Limelight's meanings so
robot code reads as it would against a Limelight.

Interim: the heading below is summed in the add-on until HeliOS's own fusion gives a heading about up (ordered
2026-12-11). Then the modes read that, and the add-on's own filter goes; the modes, the alpha and the limits below
stay as they are.

The board's own IMU (the Raze's BMI088, Lemnos's `lemnos.imu.values`) stands in for a Limelight 4's. The add-on reads
it all the time it runs, and sums the gyro's rate about the way up the accelerometer finds: a heading of the board's
own that needs no word of how the board is mounted (any way up, any turn, as long as the robot drives on a level
floor), with the gyro's bias learnt while the robot stands still. Each frame gets the heading of the instant it was
taken (the IMU and the camera are on the same clock).

| Mode | MegaTag2's heading |
|---|---|
| 0 | the robot's, as Limelight's: the board's IMU is not used for it |
| 1 | the robot's, and the board's set to it each time the robot says it |
| 2 | the board's, from where mode 1 (or 3 or 4) last set it; never set, it counts from where the add-on started |
| 3 | the board's, drawn toward MegaTag1's heading by the alpha at each frame MegaTag1 solved from two tags or more (one tag can be read the wrong way round, so it does not count); set to it outright the first time |
| 4 | the board's, drawn toward the robot's by the alpha each time the robot says it; set to it outright the first time |

Limelight's advice holds: mode 1 while disabled, 4 (or 3) when enabled. What it cannot do, or does differently:

- The alpha is applied each time a heading to draw toward comes (each `robot_orientation_set`, or each frame for 3),
  not each IMU reading; Limelight does not say which it uses.
- Lemnos reads the IMU at 100 Hz today (a 200 Hz chip, its newest reading), not a Limelight 4's rate; a turn between
  two readings more than 50 ms apart is lost, and counted.
- A tilted robot (a ramp, a bump) turns about the robot's own up, not the field's: the heading drifts by what the tilt
  turns it, until the next seed or assist.
- On the rendered drive (`drive2`, Bosch's typical noise and bias for the BMI088, 200 Hz, 30 s still first), the
  heading stayed within 0.46° of the truth over 14 s of driving with turns of 480°/s, on each of four boards mounted
  four ways (`cargo test -- --ignored against_a_drives_truth`, with `LL_IMU_DRIVE` and `LL_IMU_BOARD`). A real chip
  also has scale and axis errors the drive does not.

What it costs the add-on (`cargo test --release -- --ignored --nocapture what_the_imu_costs`, this PC): 0.12 µs a
reading (0.0001 of a core at 1 kHz), 0.4 µs a frame to find its heading, against about 300 µs a frame for the rest of
the add-on. Not measured: Orion carrying the readings to it, and lemnosd reading the IMU all the time the add-on runs
(Lemnos reads it only while someone subscribes).

`imu` is the ten numbers Limelight's library reads, as a Limelight's: [the heading MegaTag2 used, roll, pitch, the
board's heading on the field, three rates, three forces], degrees and degrees a second. What differs: roll and pitch
are the board's own tilt from up and the first two rates are about the chip's own x and y (how the chip sits in the
board is not written down), the third rate is about up, and the forces are the chip's in m/s². Empty while the board's
IMU says nothing.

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

A drive can also be played as it happened (`limelight-replay --imu <drive>/imu/<board>_200hz_noisy.csv` with
`LLDrive.java`): the frames at their own times at 60 a second, the board's IMU readings at theirs, robot code giving its
gyro's heading every 20 ms (mode 1 while it waits at the start, then the mode asked) and reading MegaTag1 and MegaTag2
as a moving robot does; each estimate is matched to its frame by its timestamp. On the 2 s check the timestamps landed
on their frames' times to under 0.1 ms.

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
