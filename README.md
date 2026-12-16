# HeliOS

**Documentation:** [docs.prometheus-dynamics.ca](https://docs.prometheus-dynamics.ca/) · **HeliOS Releases:** [OS, SystemCore & Add-ons](https://github.com/Prometheus-Dynamics/HeliOS/releases) · **Atlas Installer:** [Atlas Hardware Manager](https://github.com/Prometheus-Dynamics/Atlas-Hardware-Manager/releases) · **Robot SDK:** [PDLib 2027](https://github.com/Prometheus-Dynamics/PDLib/releases)

HeliOS is the home of the OS and the firmware for the Prometheus Dynamics vision and sensor
boards: the device recipes every image is built from, the MCU firmware, and `helios-api`, the one
program HeliOS adds to a board.

## Quick Start & Flashing

### 1. First-Time USB Boot Flash (New or Recovery Raze)
1. Install **Atlas Hardware Manager** from [Atlas Releases](https://github.com/Prometheus-Dynamics/Atlas-Hardware-Manager/releases) (Linux `.deb`/`.rpm`/`.AppImage`, Windows `.msi`/`.exe`, macOS `.dmg`).
2. Hold **BOOT** on the Raze while connecting USB-C to your computer.
3. Open **Flash** in Atlas, select the latest `helios-raze-*.flash` image from [HeliOS Releases](https://github.com/Prometheus-Dynamics/HeliOS/releases) (or pick from the built-in Releases dropdown), choose the detected Raze bootloader device, and click **Flash**.

### 2. Over-the-Air A/B Slot Updates
1. Open **Atlas** (or visit `http://<hostname>.local:5800/` on the board).
2. Go to **Updates / Slots**, pick a release (or drop a `.flash` / `.bundle`), and flash the inactive slot. Automatic watchdog verification rolls back cleanly if a slot fails to become healthy.

### 3. Add-ons & Robot Integration
- **Add-ons (`.addon`):** Install **PhotonVision** or **Limelight compatibility** directly from Atlas → **Add-ons** → **Install**.
- **SystemCore:** Install SystemCore Orion/Daedalus `.ipk` packages via Atlas → **SystemCore**.
- **WPILib 2027 Robot Code (PDLib):** Add via **WPILib: Manage Vendor Libraries → Install new libraries (online)** using:
  ```text
  https://raw.githubusercontent.com/Prometheus-Dynamics/PDLib/refs/heads/main/vendordeps/PDLib-2027.json
  ```

## The stack

| Repo | Role |
|---|---|
| **HeliOS** ([repo](https://github.com/Prometheus-Dynamics/HeliOS)) | The OS and firmware: `devices/` (Gaia recipes for every image and flasher), `boards/` (MCU firmware), `crates/helios-api` (serves the web UI on a board and gives it the board over HTTP). |
| **Atlas** ([repo](https://github.com/Prometheus-Dynamics/Atlas-Hardware-Manager)) | The one UI, desktop and web, and the device manager: discovery, flashing, fleet, live views. Its web build is what a board serves. |
| **PDLib** ([repo](https://github.com/Prometheus-Dynamics/PDLib)) | 2027 WPILib SystemCore & multi-language robot SDK (Java, C++20, Python, Rust, C11) reading live Orion telemetry & Daedalus pipeline outputs. |
| **Orion** ([repo](https://github.com/Prometheus-Dynamics/Orion)) | The API everything talks over: IPC, network, WebSocket and live NetworkTables 4 (`lemnos.*`, `styx.*`, `daedalus.*`, `orion.*`). |
| **Lemnos** ([repo](https://github.com/Prometheus-Dynamics/Lemnos)) | Board hardware: peripherals, IMU, A/B slots and storage, sensor drivers. |
| **Styx** ([repo](https://github.com/Prometheus-Dynamics/Styx)) | Camera capture, ISP and tuning, zero-copy `styx:frame`, preview and recording. |
| **Daedalus** ([repo](https://github.com/Prometheus-Dynamics/Daedalus)) | Graphs: planning and the `daedalusd` daemon, which loads plugins. |
| **Eidos** ([repo](https://github.com/Prometheus-Dynamics/Eidos)) | The vision operators, loaded by `daedalusd` as a plugin, and `no_std` CV crates for MCUs. |
| **Gaia** ([repo](https://github.com/Prometheus-Dynamics/Gaia-Image-Builder)) | Builds every image, flasher, package and firmware from `devices/`. |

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

This repository ships cleanly from `main` (and active development on `dev`); earlier rewrite history is preserved in `dev`'s git history up to commit `2bb5bb05`.

## License

GPL-2.0-or-later. See `LICENSE`.
