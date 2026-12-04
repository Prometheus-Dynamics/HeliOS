# HeliOS `next` Roadmap

Ground-up rebuild checklist for `HeliOS next` (legacy reference preserved on `archive/pre-groundup-next`).

## Wave 0 — OS & Firmware Home Consolidation + Baseline Raze Image
- [x] Reset `next` to a clean Cargo workspace (`edition = "2024"`, `resolver = "3"`)
- [x] Implement zero-dependency `helios-api` shell (`/`, `/health`, `/v1/info`, `404`, clean `SIGTERM`/`SIGINT`)
- [x] Verify static `aarch64-unknown-linux-musl` release binary build and footprint
- [x] Consolidate all Gaia Linux OS & flasher recipes (`devices/`) and standalone recipe validation/build scripts (`scripts/`) into HeliOS
- [x] Consolidate Waveshare ESP32 bare-metal board firmwares (`boards/`, `QIO 80MHz` `espflash.toml`) cleanly isolated from the Linux Cargo workspace
- [x] Package `helios-api` alongside Lemnos, Orion, Styx, Daedalus, and Eidos in `devices/products/helios-raze`
- [ ] Boot `helios-raze` baseline image on Raze hardware and verify `/health` and `/v1/info` on `:5800`

## Wave 1 — Seam 1 Execution (Option A: Pure `daedalusd` + `foreign_types` Plugins)
- [x] Finalize **Seam 1 = Option A** (pure `daedalusd` + `foreign_types` `cdylib` plugins; no separate `helios-visiond`) in `docs/architecture.md`
- [ ] Wire live Styx camera capture -> `daedalusd` graph -> Eidos `cdylib` plugin (Seam 2) with zero-copy `styx:frame` handles
- [ ] Validate end-to-end `daedalus.*` and `styx.*` control & telemetry over Orion on Raze

## Wave 2 — Orion-Native Vision Domain Glue & Robot Integration
- [ ] Camera & pipeline CRUD backed by versioned Daedalus `GraphDoc` documents (`requires` validated) over Orion (`daedalus.*`, `helios.*`)
- [ ] Connect `helios-api` thin domain glue to the universal Orion bus (`lemnos.*`, `styx.*`, `daedalus.*`, `orion.*`, `helios.*`)
- [ ] Wire live runtime NT4 telemetry & pose publishing through Orion (Seam 4)
- [ ] Support both client-side overlay metadata and burned-in overlay streams (Seam 5)
- [ ] Calibration workflow (camera intrinsics, extrinsics, IMU)

## Wave 3 — Atlas Unified Web UI Hosting
- [ ] Host the shared Atlas Web UI static bundle from `helios-api` (`:5800`), talking directly to Orion WS (Seam 3)
- [ ] Live camera stream view with client-side & burned-in overlay toggle
- [ ] Pipeline graph editor & node profiler powered by Daedalus `explain_plan`
- [ ] Static asset packaging into the `helios-raze` Gaia OS image

## Wave 4 — `#![no_std]` MCU Shared Crate & Firmware Integration
- [ ] Add `crates/helios-mcu` `#![no_std]` crate for ESP32 / companion microcontrollers and wire `boards/` to it
- [ ] Share Orion/HeliOS wire and telemetry types cleanly across Linux and `#![no_std]` ESP32 firmwares
