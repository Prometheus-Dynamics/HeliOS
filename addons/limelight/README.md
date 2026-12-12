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

The icon is Limelight's site icon (https://limelightvision.io, fetched 2026-12-10, sha256
`6dd8bb7f332091f7385468daa258be57de019f9eca2b15637cfe9a43f897e1e8`), their trademark, used to say what this works with.
