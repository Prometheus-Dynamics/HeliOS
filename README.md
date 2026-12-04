# HeliOS (`next`)

HeliOS `next` is the **OS & Firmware Home** for the Prometheus Dynamics robotics vision and smart-sensor platform—housing all Gaia Linux OS & flasher recipes, bare-metal ESP32 / smart-sensor firmwares, and thin Orion-native vision domain glue + static UI host, rather than re-implementing the stack in a monolith.

## Architecture & Stack Roles

| Layer / Repo | Role |
|---|---|
| **HeliOS** *(this repo)* | **The OS & Firmware Home**: Gaia Linux OS & flasher recipes (`devices/`), bare-metal ESP32 / smart-sensor firmwares (`boards/`), and thin Orion-native vision domain glue + static UI host (`crates/`). |
| **Atlas** | **The Unified UI & Device Manager**: Desktop Tauri app + shared Web UI bundle for cameras, SystemCores, ESP32s, and non-camera sensors (discovery, flashing, fleet ops, live UI). |
| **Orion** | **The Universal Control/Comms/NT4 API Bus**: Single IPC, telemetry, WebSocket, and live NetworkTables 4 control bus (`lemnos.*`, `styx.*`, `daedalus.*`, `orion.*`, `helios.*`). |
| **Lemnos** | Board hardware abstraction, peripherals, IMU, A/B slot boot & storage, sensor drivers. |
| **Styx** | Zero-copy `styx:frame` camera capture, ISP/tuning, DMA-BUF leases, and recording (`styx-service`, `styx-record`). |
| **Daedalus** | Graph planning, execution (`daedalusd`), and dynamic `cdylib` plugin hosting (**Seam 1 = Option A**: pure `daedalusd` + `foreign_types` `cdylib` plugins). |
| **Eidos** | Full computer vision operator catalog loaded as a Daedalus `cdylib` plugin (`libeidos_daedalus_plugin.so`) plus `#![no_std]` CV crates for MCUs. |
| **Gaia** | Reproducible OS, flasher, and package image builder consuming `devices/`. |

## Repository Layout

- `devices/` — All Gaia Linux OS & flasher recipes (`families/`, `boards/`, `components/`, `products/`, `tests/`, `gaia.lock`), including `raze-base`, `raze-bench`, `helios-raze`, `flasher-bcm2712`, `flasher-rk35xx`, `systemcore-package`, and `zero-3e-bench`.
- `scripts/` — Standalone Gaia recipe validation (`scripts/check-devices.sh`, slot/setid/mount/seccomp/user/script checks) and image build driver (`scripts/build-product.sh`).
- `boards/` — Isolated Waveshare ESP32 bare-metal firmware workspace (`esp32-c3-lcd-1.47`, `esp32-c5-lcd-1.47`, `esp32-s3-lcd-1.47b`, `esp32-s3-lcd-3.16`, `esp32-p4-wifi6-poe-eth`, `esp32-p4-cv-bench`, `demo-common`, and `espflash.toml` enforcing `QIO 80MHz`). Excluded from the root Linux Cargo workspace so host Linux builds stay fast and zero-bloat.
- `crates/helios-api/` — Zero-dependency HTTP control API & static UI host shell (default bind `0.0.0.0:5800`, override via `HELIOS_BIND`):
  - `GET /` — Minimal HTML status page / static UI entry
  - `GET /health` — Health probe JSON
  - `GET /v1/info` — Product, version, architecture, and stack metadata JSON
- `docs/architecture.md` — Layered architecture diagram and the finalized five seam decisions (including **Seam 1 = Option A**).
- `TODO.md` — Ground-up wave checklist.
- `AGENTS.md` — Daedalus `next` / Styx frame boundary rules.

## Building & Testing

Linux workspace checks:
```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release --target aarch64-unknown-linux-musl -p helios-api
```

Gaia OS & flasher recipe verification and builds:
```bash
./scripts/check-devices.sh
./scripts/build-product.sh helios-raze --plan
```

Waveshare ESP32 MCU firmwares (see `boards/README.md` for per-board target flags and Xtensa `+esp` commands):
```bash
cargo build --manifest-path boards/Cargo.toml -p esp32-c5-lcd-147 --target riscv32imac-unknown-none-elf --release
```

## Legacy Reference

The previous `dev`-era monolith is preserved intact on branch `archive/pre-groundup-next` for reference.

## License

GPL-2.0-only. See `COPYING` and `LICENSE`.
