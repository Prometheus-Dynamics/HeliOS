# HeliOS (`next`)

HeliOS `next` is a ground-up, slim FRC vision shell built on top of the Prometheus Dynamics stack rather than re-implementing it in a monolith.

## Stack

HeliOS composes dedicated crates and daemons instead of bundling duplicate subsystems:

| Layer | Component | Role |
|---|---|---|
| Hardware & sensors | **Lemnos** | Board peripherals, IMU, sensor drivers |
| Transport & robot link | **Orion** | IPC, telemetry, WebSocket stream, live NetworkTables 4 |
| Camera & frame leases | **Styx** | Zero-copy `styx:frame` capture & DMA-BUF leases |
| Graph runtime | **Daedalus** | Graph planning, execution (`daedalusd`), and dynamic plugin loading |
| Computer vision ops | **Eidos** | Full CV op catalog loaded as a Daedalus `cdylib` plugin |
| OS image assembly | **Gaia** | Reproducible Raze Linux image builder |
| Device & fleet ops | **Atlas** | Raze board support, discovery, flashing, recovery |
| FRC shell & UI | **HeliOS** | Lean control API (`helios-api`), web UI, and future `#![no_std]` MCU crate |

## Workspace Layout

- `crates/helios-api/` — Zero-dependency HTTP control API shell (default bind `0.0.0.0:5800`, override via `HELIOS_BIND`).
  - `GET /` — Minimal HTML status page
  - `GET /health` — Health probe JSON
  - `GET /v1/info` — Product, version, architecture, and stack metadata JSON
- `docs/architecture.md` — Layered architecture diagram and the five seam decisions.
- `TODO.md` — Ground-up wave checklist starting from Wave 0.
- `AGENTS.md` — Daedalus `next` / Styx frame boundary rules.

## Building & Testing

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release --target aarch64-unknown-linux-musl -p helios-api
```

## Legacy Reference

The previous `dev`-era monolith is preserved intact on branch `archive/pre-groundup-next` for reference.

## License

GPL-2.0-only. See `COPYING` and `LICENSE`.
