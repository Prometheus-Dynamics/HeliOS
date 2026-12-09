# HeliOS

HeliOS is the home of the OS and the firmware for the Prometheus Dynamics vision and sensor
boards: the device recipes every image is built from, the MCU firmware, and `helios-api`, the one
program HeliOS adds to a board.

## The stack

| Repo | Role |
|---|---|
| **HeliOS** (this repo) | The OS and firmware: `devices/` (Gaia recipes for every image and flasher), `boards/` (MCU firmware), `crates/helios-api` (serves the web UI on a board and gives it the board over HTTP). |
| **Atlas** | The one UI, desktop and web, and the device manager: discovery, flashing, fleet, live views. Its web build is what a board serves. |
| **Orion** | The API everything talks over: IPC, network, WebSocket and live NetworkTables 4 (`lemnos.*`, `styx.*`, `daedalus.*`, `orion.*`). |
| **Lemnos** | Board hardware: peripherals, IMU, A/B slots and storage, sensor drivers. |
| **Styx** | Camera capture, ISP and tuning, zero-copy `styx:frame`, preview and recording. |
| **Daedalus** | Graphs: planning and the `daedalusd` daemon, which loads plugins. |
| **Eidos** | The vision operators, loaded by `daedalusd` as a plugin, and `no_std` CV crates for MCUs. |
| **Gaia** | Builds every image, flasher, package and firmware from `devices/`. |

## Layout

- `devices/`: families, boards, components and products (`devices/README.md`). The products:
  `raze-base`, `raze-bench`, `raze-dev`, `helios-raze` (raze-base plus Styx, `daedalusd`, the Eidos
  plugin, `helios-api` and the web UI), `systemcore-package` (seven `.ipk` packages for a
  SystemCore), `flasher-bcm2712`, `flasher-rk35xx`, `helios-mcu` (HeliOS for microcontrollers: one firmware
  image per MCU board, built from `boards/`, with OTA bundles), and bring-up images for other boards.
- `scripts/`: `check.sh` (the local check, by lane), `check-devices.sh` (validates and plans every
  product with Gaia at the commit `devices/gaia.lock` names), the other rules of the `devices` lane
  (`check-*.py`, the kernel and U-Boot configuration checks, the config-only build),
  `build-product.sh` (a real build of one product).
- `crates/testing/orion-settings`: a test crate of the `devices` lane. It reads every setting an
  image gives Orion with the pinned Orion's own code.
- `boards/`: the MCU firmware, one crate per board, its own Cargo workspace (`boards/README.md`).
- `api/board.toml`: the HeliOS board API described once (calls, update topics, result shapes, the module
  each needs). `scripts/api-gen` generates the same table into `crates/helios-api/src/api.rs` and
  `boards/helios-mcu/src/api.rs`; the `api` and `boards` lanes check the files match.
- `crates/helios-api/`: see below.
- `docs/architecture.md`: how the parts fit and the decisions behind it.
- `TODO.md`: what is done and what is next. `AGENTS.md`: the rules for working here.

## `helios-api`

One static binary on the board, port 5800 (`HELIOS_BIND`; 5808 on a SystemCore, where WPILib holds
5800 to 5805). It is an Orion client and a `daedalusd` client; it holds no vision code.

| Route | What it does |
|---|---|
| `GET /` and static paths | Atlas's web UI from `HELIOS_WEB_DIR` (default `/usr/share/helios-ui`), with a status page when no UI is installed |
| `GET /health`, `GET /v1/info` | Health probe; product, version, architecture, whether a UI and the bridge are present |
| `POST /call` | One named call, `{"name": ..., "args": ...}`: board info and telemetry, NT4 and hostname settings, slots, LED ring and locate, power switches, files, logs (`board.*`), and pipelines on `daedalusd` (`board.pipeline.*`: list, catalog, activate, deploy, patch, rename, delete, stop, heatmap, detections) |
| `GET /updates?after=N` | Long poll: the topics that changed since `N` |
| `GET /stream` | MJPEG of a camera's preview topic (`?topic=`; with none, the first camera's, as Styx lists it) |

Other boards on the network are found through Orion and shown in the same page (`HELIOS_PEERS`
adds fixed ones).

## Check and build

```bash
scripts/check.sh
```

runs the `api` and `devices` lanes; `scripts/check.sh boards` checks the firmware
(`AGENTS.md`, "Working here").

The Cargo workspace is `crates/` (the images build `helios-api` from that directory), so cargo
runs from there, with its output outside it:

```bash
(cd crates && CARGO_TARGET_DIR=../target cargo build --release --target aarch64-unknown-linux-musl -p helios-api)
```

```bash
scripts/build-product.sh helios-raze --plan
```

## History

The line before the ground-up rewrite (once the `next` branch, now `dev`) is in this branch's own history, up to commit `2bb5bb05`.

## License

GPL-2.0-or-later. See `LICENSE`.
