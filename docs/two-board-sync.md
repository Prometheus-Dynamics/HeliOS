# Two-board sync, for depth from two cameras

Two Razes on one robot can give depth from their two views only if their frames are matched in time. At
500°/s a 1 ms difference between the two exposures is about 5 px at the image centre. So either:

- both sensors expose within about 0.1 ms of each other; or
- each frame's exposure time is known on one shared clock to about 0.1 ms, and the second view is corrected with
  the mapper's pose at its own time.

This note has two parts. The first is the software path for today's boards, exactly as built. The second is the
hardware changes that make sync exact and cheap on future boards. Figures are marked *measured* or *expected*;
an expected figure is a design value until a board run measures it.

## Software path (today's Razes)

### Offset between the boards' clocks

One sync estimator (`crates/helios-api/src/clock_sync.rs`) takes several methods; `board.clock.peers` answers its
estimate for each peer. Each method gives `(offset_ns, sigma_ns, valid, at_ns)`. The
estimator says which method it is using, and its σ.

| Method | Needs | Accuracy | Notes |
|---|---|---|---|
| PTP over Ethernet (`end0`), hardware timestamps | Ethernet wired; the MAC's timestamp unit (kept in the kernel) | under 1 µs between the clocks, *expected* | Most robots use Ethernet, so this is the main method. Through a switch that does not handle PTP, queueing under load adds error. Not wired on the bench yet. |
| Orion clock exchange (`orion.peers.clock`) over any link | a topic subscription from one board to the other | within ±delay/2 of each probe; the hour-long PC proof is due from Orion. Over the USB link, tens of µs, *expected* | A burst of 8 probes every second; the least-delay probe is kept. |
| IMU cross-correlation | the gyro FIFO with stamped samples (Lemnos `read_batch_stamped`) | per sample, 0.1 to 0.3 ms worst (*simulated*). Over a 2 s window with turns of 10 rad/s² or more, σ of a few µs (*expected*, Eidos) | Needs no link. Strongest when the robot turns fast, which is when sync matters. Invalid on a still robot. The gyro read today, with the FIFO off, is stamped only at the read: 0 to 5 ms late at 200 Hz (*measured* on Raze #2). That is too coarse. |
| Visual: each camera's own rotation rate | frames | Eidos to measure on drive2 | Uses the same estimator as the IMU method. |

### Exposure alignment

- **Styx phase lock** (setting `phase_lock`, off by default). It lengthens or shortens single frames by whole
  lines (7.58 µs a line), so each frame's exposure middle lands on a shared grid. It holds within ±1 line, a
  residual of ±3.8 µs plus the frame stamp's error.
  - HeliOS picks the grid once, in the shared time base. Each board converts it to its own clock with the
    estimator's offset.
  - Both cameras run the same mode, rate and exposure.
- **If the lock is off or not locked**, each frame's exposure middle is still known on its board's clock. The
  depth path corrects the second view with the mapper's pose at that frame's time.

### Data between the boards

- The board-to-board USB link is a USB 2 device port, at 150 to 300 Mb/s (*expected*). That is 19 to 37 MB/s.
- One camera's full frames do not fit: 1280×800 8-bit at 120 fps is 123 MB/s.
- What fits instead:
  - features and results: about 1000 keypoints of 40 B, 4.8 MB/s at 120 fps;
  - a reduced picture: 320×200 grey, 7.7 MB/s at 120 fps;
  - finished depth from each board.
- Boards chain as a tree: a board's device port goes into the next board's host port, and a chain of three
  works. Each hop shares the upstream port's bandwidth.

## Hardware path (future boards)

| Change | What it buys | Cost on the board |
|---|---|---|
| **Frame-sync line.** A 2-pin connector (sync and ground) on each board, wired to the sensor's frame-sync input (`FSIN`) through a buffer and level shifter. A GPIO can also drive the line, so any board can lead. | Exposures start together to within the sensor's line time (a few µs), with no software loop. Phase lock and the pose correction are no longer needed. | One connector, a buffer, two traces from the sensor's input, one GPIO, and a cable between boards. |
| **Leader for the frame-sync line.** One board drives it from a GPIO timed on its PTP clock, or from the MAC's timer pulse output if it is brought to a pin. | The whole robot's cameras follow PTP time. Frames from boards on different cables still line up. | Nothing beyond the line, if the timer's pulse pin is free. |
| **Ethernet with PTP** (already brought out on the Raze) | Clock agreement under 1 µs, *expected*, over the robot's own network with no new cable. | None on the Raze. On the robot, a switch with PTP support (transparent clock) keeps the figure under load. |
| **Fast board-to-board link for full frames.** A second Ethernet port behind a small 3-port gigabit switch chip with PTP transparent clock. Each board then has an in port and an out port. | About 110 MB/s per link, so full frames at about 100 fps. A daisy chain with PTP through every hop, using the robot network's cable type. | One switch chip, a second jack and magnetics, and board area. A USB 3 device port would also do it (about 400 MB/s), but today's module has USB 3 for host only, so it would need a different module. |
| **Daisy-chain topology** | With the 3-port switch: a line of boards from one robot port, and no host/device roles. With USB: a tree, limited by the USB 2 port nearest the root. | The switch chip above. |
| **IMU interrupt or sync input.** Route the gyro's data-ready interrupt (INT3) to a GPIO, or use an IMU with a sync input driven by the frame-sync line. | The interrupt stamps each gyro sample within a few µs to tens of µs (*expected*), against 0.1 to 0.3 ms from the FIFO model today. With a sync input, IMU samples and frames are aligned exactly, so the IMU method is exact. | One trace and one GPIO; or an IMU part with a sync pin. |

## Board checks still to run

When the coordinator gives a slot:

- `ethtool -T end0` on a Raze, to confirm hardware stamps;
- the Orion clock exchange over the USB link between two Razes;
- the Styx phase lock on two sensors;
- the gyro FIFO stamps at 1000 Hz.

The PTP run goes on the run sheet once Ethernet is wired on the bench.
