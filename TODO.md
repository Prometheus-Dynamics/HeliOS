# HeliOS `next`

What is done, and what is next. An item marked done on a board was run there by the team that
built it.

## Wave 0: the OS and firmware home, and a baseline Raze image
- [x] A clean Cargo workspace with `helios-api` as its only crate
- [x] `helios-api` shell: `/`, `/health`, `/v1/info`, clean `SIGTERM`/`SIGINT`
- [x] Static `aarch64-unknown-linux-musl` release binary
- [x] All Gaia recipes (`devices/`) and their check and build scripts (`scripts/`) in HeliOS
- [x] The MCU firmware (`boards/`) in HeliOS, outside the Linux workspace
- [x] `helios-api` packaged with Lemnos, Orion, Styx, Daedalus and Eidos in `helios-raze`
- [x] `helios-raze` booted on a Raze, `/health` and `/v1/info` answering on `:5800`

## Wave 1: `daedalusd` hosts the vision graphs
- [x] `daedalusd` with plugins is the vision host; no HeliOS vision daemon (`docs/architecture.md`)
- [x] Live Styx capture into a `daedalusd` graph into the Eidos plugin, on a Raze
- [x] Styx control and telemetry over Orion (`styx.*`: preview to 120 fps, live `styx.set_preview`, camera controls)
- [ ] `daedalusd` control over Orion (`daedalus.*`); `helios-api` uses `daedalusd`'s own socket today

## Wave 2: the vision glue and the robot
- [x] `helios-api` on the Orion bus: board info, telemetry at 30 Hz, actions, slots, LED ring and locate, files, logs
- [x] Live NT4 and hostname settings through Orion (`board.nt4.*`, `board.hostname.*`)
- [x] Several boards in one page (peers found through Orion) and SystemCore support
- [x] AprilTag pipeline on `daedalusd` started and tuned from the UI (`board.pipeline.*`), detections and poses to the UI
- [ ] Pipelines as stored, versioned graph documents: `requires` filled and checked, more than the one AprilTag graph
- [ ] Poses published to NT4 through Orion
- [ ] Burned-in overlay stream (the UI already draws its own from the detections)
- [ ] Calibration: intrinsics, extrinsics, IMU; the AprilTag graph uses nominal lens numbers until then

## Wave 3: Atlas's web UI on the board
- [x] `helios-api` serves the Atlas web UI (`:5800`; `:5808` on a SystemCore)
- [x] Live camera view (`GET /stream`)
- [x] Per-node timing, the plan and the node catalog for the pipeline view (`board.pipeline.heatmap`, `board.pipeline.catalog`)
- [x] The web UI's files in the `helios-raze` image and the SystemCore package
- [x] The web UI built by Gaia from a pinned Atlas commit (`devices/components/helios-ui`), in the `helios-raze` image and the SystemCore package

## Wave 4: MCU firmware
- [x] Firmware for the five Waveshare ESP32 boards (`full-v3`: vision node, pipeline graph over USB serial), dependencies as git pins
- [x] The `waveshare-lab` Gaia product in `devices/`: the C3, C5 and P4 firmware from `boards/`, their fleet release, checked and planned
- [ ] A real Gaia build of `waveshare-lab`: its vendor step cannot fetch Eidos, a private git dependency of the firmware (needs Gaia to vendor with the host's git and credentials)
- [ ] The two ESP32-S3 firmwares in `waveshare-lab` (needs Espressif's Xtensa Rust toolchain as a Gaia toolchain source)
- [ ] OTA bundles in `waveshare-lab` (needs a Gaia `esp-flash-ota` recipe that takes a build)
- [x] The lab's host tools and recorded clips in `boards/` (`scripts/`, `tools/m3-bridge`, `fixtures/clips`), the clips as `clip-bundle` images of `waveshare-lab`
- [ ] The vision-node protocol and wire types shared between Linux and the firmware (today in `boards/demo-common`)

## SystemCore
- [x] `systemcore-package`: Orion, Lemnos (`lemnosd`, `lemnos-ctl`, `lemnos-orion`), `helios-api`, the web UI and config (five CAN buses) as `.ipk` packages

## Housekeeping
- [x] One local check, by lane (`scripts/check.sh`)
- [ ] `devices/` is HeliOS's alone: Atlas reads it at a pinned HeliOS commit
- [ ] `helios-api` in `devices/` built from this checkout's own commit, not a pinned earlier one
- [x] `devices/gaia.lock` at Gaia `next` with the firmware recipes and the directory install (`6917e8a6`)
- [ ] A fresh `helios-raze` image on a Raze, with the board check
