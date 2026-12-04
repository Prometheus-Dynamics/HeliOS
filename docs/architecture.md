# HeliOS `next` Architecture

HeliOS `next` is a thin FRC vision product shell over independently maintained components. Every frame stays a zero-copy Styx `styx:frame` handle across graph and plugin boundaries (see `AGENTS.md`).

## Layered Overview

```mermaid
flowchart TD
    UI["Web UI / Operator"]
    Robot["FRC Robot (NT4)"]

    subgraph Shell["HeliOS Shell"]
        API["helios-api (:5800)"]
        Seam1["Vision Host (Seam 1: TBD)"]
    end

    subgraph Runtime["Core Stack"]
        Orion["Orion (IPC / WS / NT4)"]
        Daedalus["Daedalus Runtime"]
        Eidos["Eidos cdylib Plugin"]
        Styx["Styx (styx:frame)"]
        Lemnos["Lemnos (Board / IMU)"]
    end

    subgraph Platform["OS & Hardware"]
        Raze["Gaia / Atlas (Raze Linux)"]
    end

    UI --> API
    UI --> Orion
    Robot <--> Orion
    API <--> Orion
    Seam1 <--> Orion
    Seam1 --> Daedalus
    Daedalus --> Eidos
    Styx --> Daedalus
    Lemnos --> Orion
    Orion --> Raze
    Styx --> Raze
    Lemnos --> Raze
```

## Architecture Seam Decisions

| Seam | Decision | Notes |
|---|---|---|
| **Seam 1 — Vision Host** | **TBD**: pure `daedalusd` plugins vs thin `helios-visiond` | To be settled right after the Wave 0 baseline Raze image boots with all stack daemons running. |
| **Seam 2 — CV Operators** | **Full Eidos op catalog in `cdylib`** | Eidos ships its full operator catalog as a dynamically loaded Daedalus plugin (`daedalus_loader` / `daedalus_cpu_plugin`), keeping `helios-api` free of CV dependencies. |
| **Seam 3 — Network Ports** | **Separate Orion WS + HeliOS `:5800` ports** | Browser clients talk to `helios-api` on `:5800` for control/state and directly to Orion's WebSocket port for high-rate telemetry/streams—no proxy hop in `helios-api`. |
| **Seam 4 — Robot Sync (NT4)** | **Live runtime NT4 updates in Orion** | Orion owns NetworkTables 4 sessions and live runtime topic updates directly, without bouncing frames or high-rate poses through `helios-api`. |
| **Seam 5 — Stream Overlays** | **Both client-side & burned-in overlays** | Support lightweight client-side vector overlays in the Web UI and optional burned-in overlays for MJPEG/recording sinks and field diagnostics. |

## Target Support

- **Primary target**: Raze (Raspberry Pi CM5 + OV9782) running static `aarch64-unknown-linux-musl` binaries assembled by Gaia and deployed via Atlas.
- **Future target**: `#![no_std]` MCU crate(s) in the same Cargo workspace without pulling `std`-only dependencies into workspace defaults.
