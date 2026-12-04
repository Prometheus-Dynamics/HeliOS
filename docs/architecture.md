# HeliOS `next` Architecture

HeliOS `next` is the **OS & Firmware Home** for Prometheus Dynamics devices: all Gaia Linux OS & flasher recipes (`devices/`), bare-metal ESP32 / smart-sensor firmwares (`boards/`), and thin Orion-native vision domain glue + static UI host (`crates/`). Every vision frame stays a zero-copy Styx `styx:frame` handle across graph and plugin boundaries (see `AGENTS.md`).

## System Boundaries

- **HeliOS** — OS & Firmware Home (`devices/` Gaia recipes, `boards/` ESP32 / smart-sensor firmwares, `crates/` thin Orion-native vision domain glue & static UI host).
- **Atlas** — Unified UI & Device Manager (Desktop Tauri app + shared Web UI bundle for cameras, SystemCores, ESP32s, and non-camera sensors).
- **Orion** — Universal Control/Comms/NT4 API Bus spanning all stack domains (`lemnos.*`, `styx.*`, `daedalus.*`, `orion.*`, `helios.*`).

## Layered Overview

```mermaid
flowchart TD
    Atlas["Atlas (Desktop Tauri + Shared Web UI)"]
    Robot["FRC Robot (NT4)"]

    subgraph OrionBus["Orion Universal Bus (IPC / WS / NT4)"]
        Topics["lemnos.* | styx.* | daedalus.* | orion.* | helios.*"]
    end

    subgraph HeliOSRuntime["HeliOS Linux Runtime (Raze / SystemCore)"]
        API["helios-api (:5800) — Static UI Host & Vision Glue"]
        Daedalus["daedalusd (Seam 1: Option A — Pure Plugin Host)"]
        Eidos["Eidos cdylib Plugin (foreign_types)"]
        Styx["Styx (styx-service / styx:frame)"]
        Lemnos["Lemnos (lemnosd / Board / IMU / Slots)"]
    end

    subgraph Firmware["HeliOS OS & Firmware Home"]
        Devices["devices/ — Gaia Linux OS & Flasher Recipes"]
        Boards["boards/ — Bare-Metal ESP32 / Smart-Sensor Firmwares"]
    end

    Atlas --> API
    Atlas <--> OrionBus
    Robot <--> OrionBus
    API <--> OrionBus
    Daedalus <--> OrionBus
    Styx <--> OrionBus
    Lemnos <--> OrionBus
    Styx --> Daedalus
    Daedalus --> Eidos
    Devices -.-> HeliOSRuntime
    Boards <--> OrionBus
```

## Architecture Seam Decisions

| Seam | Decision | Notes |
|---|---|---|
| **Seam 1 — Vision Host** | **Option A: Pure `daedalusd` + `foreign_types` `cdylib` plugins** | No custom `helios-visiond` daemon. `daedalusd` hosts vision graphs directly and loads `cdylib` plugins (such as `libeidos_daedalus_plugin.so`) via `foreign_types` across the zero-copy `styx:frame` boundary, exposing control/state on Orion (`daedalus.*`). |
| **Seam 2 — CV Operators** | **Full Eidos op catalog in `cdylib`** | Eidos ships its full operator catalog as a dynamically loaded Daedalus plugin (`daedalus_loader` / `daedalus_cpu_plugin`), keeping `helios-api` free of CV dependencies. |
| **Seam 3 — Network Ports** | **Separate Orion WS + HeliOS `:5800` ports** | Atlas / browser clients fetch the static UI bundle and thin domain endpoints from `helios-api` on `:5800` and connect directly to Orion's WebSocket bus (`lemnos.*`, `styx.*`, `daedalus.*`, `orion.*`, `helios.*`) for high-rate telemetry/streams—no proxy hop in `helios-api`. |
| **Seam 4 — Robot Sync (NT4)** | **Live runtime NT4 updates in Orion** | Orion owns NetworkTables 4 sessions and live runtime topic updates directly, without bouncing frames or high-rate poses through `helios-api`. |
| **Seam 5 — Stream Overlays** | **Both client-side & burned-in overlays** | Support lightweight client-side vector overlays in the Atlas Web UI and optional burned-in overlays for MJPEG/recording sinks and field diagnostics. |

## Target Support

- **Linux SBCs & Vision Cameras (`devices/`)**: Assembled by Gaia (`raze-base`, `raze-bench`, `helios-raze`, `flasher-bcm2712`, `flasher-rk35xx`, `systemcore-package`, `zero-3e-bench`, etc.), led by Raze (Raspberry Pi CM5 + OV9782) with static `aarch64-unknown-linux-musl` services alongside glibc-dynamic `daedalusd` + `libeidos_daedalus_plugin.so`.
- **Bare-Metal ESP32 / Smart Sensors (`boards/`)**: Isolated `#![no_std]` Cargo workspace covering Waveshare ESP32-C3, ESP32-C5, ESP32-S3, and ESP32-P4 boards with `QIO 80MHz` flash config enforced via `boards/espflash.toml`.
