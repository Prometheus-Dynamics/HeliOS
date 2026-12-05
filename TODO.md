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
- [x] Firmware for the five Waveshare ESP32 boards (vision node, pipeline graph over USB serial), dependencies as git pins
- [x] The `helios-mcu` Gaia product in `devices/`: one image per board from `boards/` (the S3 boards with Espressif's Rust), their OTA bundles and fleet release, versioned by HeliOS's version rule, budgets measured plus 10%
- [x] A real Gaia build: five merged images, five OTA bundles, the fleet release and the two clip bundles (Eidos from a clone, `--git-local`)
- [x] The host tools and recorded clips in `boards/` (`scripts/`, `tools/m3-bridge`, `fixtures/clips`); the vision bench in `boards/bench/`
- [x] `boards/helios-mcu`: the HeliOS MCU core the board crates share
- [x] The HeliOS API described once (`api/board.toml`) and generated for `helios-api` and `helios-mcu`
- [ ] The `helios-mcu` main loop; board crates thin (pins, memory, drivers)
- [ ] The API over the Orion device session on USB serial; the text protocol, the telemetry lines and `m3-bridge` replaced
- [ ] Screen, vision and camera as modules a board's `board.toml` turns on
- [ ] A/B firmware update (`board.slots.*`)
- [ ] IP links (USB network, Ethernet, Wi-Fi), all on at once beside USB serial; HTTP on each
- [ ] The web UI in its own partition on every board, inside 4 MB with two firmware slots

## SystemCore
- [x] `systemcore-package`: Orion, Lemnos (`lemnosd`, `lemnos-ctl`, `lemnos-orion`), `helios-api`, the web UI and config (five CAN buses) as `.ipk` packages

## Housekeeping
- [x] One local check, by lane (`scripts/check.sh`)
- [ ] `devices/` is HeliOS's alone: Atlas reads it at a pinned HeliOS commit
- [x] `helios-api` in `devices/` built from this checkout (`crates/` as a path source), not a pinned earlier commit
- [x] `devices/gaia.lock` at Gaia `next` with the firmware recipes, the directory install, the Xtensa toolchain source and private dependencies from a clone (`162c1512`)
- [ ] A fresh `helios-raze` image on a Raze, with the board check
