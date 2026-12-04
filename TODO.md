# HeliOS `next` Roadmap

Ground-up rebuild checklist for `HeliOS next` (legacy reference preserved on `archive/pre-groundup-next`).

## Wave 0 — Baseline Lean All-Stack Raze Image
- [x] Reset `next` to a clean Cargo workspace (`edition = "2024"`, `resolver = "3"`)
- [x] Implement zero-dependency `helios-api` shell (`/`, `/health`, `/v1/info`, `404`, clean `SIGTERM`/`SIGINT`)
- [x] Verify static `aarch64-unknown-linux-musl` release binary build and footprint
- [ ] Package `helios-api` alongside Lemnos, Orion, Styx, Daedalus, and Eidos in the lean Gaia/Atlas Raze baseline image
- [ ] Boot baseline image on Raze hardware and verify `/health` and `/v1/info` on `:5800`

## Wave 1 — Seam 1 Architecture Decision
- [ ] Benchmark & compare pure `daedalusd` plugin hosting vs thin `helios-visiond` coordinator on Raze
- [ ] Record Seam 1 ruling in `docs/architecture.md`
- [ ] Wire live Styx camera capture -> Daedalus graph -> Eidos `cdylib` plugin (Seam 2) with zero-copy `styx:frame` handles

## Wave 2 — Core FRC API & Robot Integration
- [ ] Camera & pipeline CRUD backed by versioned Daedalus `GraphDoc` documents (`requires` validated)
- [ ] Connect `helios-api` control plane to Orion IPC
- [ ] Wire live runtime NT4 telemetry & pose publishing through Orion (Seam 4)
- [ ] Support both client-side overlay metadata and burned-in overlay streams (Seam 5)
- [ ] Calibration workflow (camera intrinsics, extrinsics, IMU)

## Wave 3 — Web UI (`ui-next`)
- [ ] Connect `ui-next` to `helios-api` (`:5800`) and Orion WS directly (Seam 3)
- [ ] Live camera stream view with client-side & burned-in overlay toggle
- [ ] Pipeline graph editor & node profiler powered by Daedalus `explain_plan`
- [ ] Static asset packaging into the Raze OS image

## Wave 4 — `#![no_std]` MCU Support
- [ ] Add `crates/helios-mcu` `#![no_std]` workspace crate for ESP32 / companion microcontrollers
- [ ] Share wire/telemetry types cleanly without pulling `std` into MCU builds
