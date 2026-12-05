# MCU firmware

The firmware for the microcontroller boards, one crate per board, plus `demo-common` (the vision
node, dashboard and serial protocol they share). It is its own Cargo workspace, kept out of the
root one so a Linux build never compiles it.

| Crate | Board | Target | Toolchain |
|---|---|---|---|
| `esp32-c3-lcd-147` | Waveshare ESP32-C3-LCD-1.47 (SKU 34663) | `riscv32imc-unknown-none-elf` | pinned (`rust-toolchain.toml`) |
| `esp32-c5-lcd-147` | Waveshare ESP32-C5-LCD-1.47 (SKU 34961) | `riscv32imac-unknown-none-elf` | pinned |
| `esp32-p4-wifi6-poe-eth` | Waveshare ESP32-P4-WIFI6-POE-ETH (SKU 32834) | `riscv32imafc-unknown-none-elf` | pinned |
| `esp32-p4-cv-bench` | the same P4 board, the CV bench firmware | `riscv32imafc-unknown-none-elf` | pinned |
| `esp32-s3-lcd-147b` | Waveshare ESP32-S3-LCD-1.47B (SKU 31501) | `xtensa-esp32s3-none-elf` | `esp` (Xtensa) |
| `esp32-s3-lcd-316` | Waveshare ESP32-S3-LCD-3.16 (SKU 31786) | `xtensa-esp32s3-none-elf` | `esp` (Xtensa) |

## Dependencies

The stack's crates (Daedalus, Eidos, Lemnos, Styx) are git pins in `[workspace.dependencies]` of
`boards/Cargo.toml`, one line each. A re-pin changes the rev there and nowhere else. Nothing here
depends on a path outside this repository.

## Check

From the repository root, `cargo check --release` of every crate for its target, or of one:

```bash
scripts/check.sh boards
```

```bash
scripts/check.sh boards esp32-c5-lcd-147
```

## Build

A RISC-V board (C3, C5, P4), from `boards/`:

```bash
cargo build --release -p esp32-c5-lcd-147 --target riscv32imac-unknown-none-elf
```

An Xtensa board (the two S3 boards), from `boards/`, with the `esp` toolchain on the path
(`source ~/export-esp.sh`):

```bash
cargo +esp build --release -p esp32-s3-lcd-316 --target xtensa-esp32s3-none-elf -Z build-std=core,alloc --ignore-rust-version
```

Building these with Gaia, as images with size checks and an OTA bundle, is the `waveshare-lab`
product. It is not in `devices/` yet (`TODO.md`).

## Flash

List the serial ports that belong to these boards (Espressif's USB-Serial-JTAG, and the P4 board's
bridge), then flash and watch the one you checked:

```bash
boards/scripts/esp-ports.sh
```

```bash
espflash flash --port <PORT> --monitor <ELF>
```

`boards/espflash.toml` sets the flash mode (QIO, 80 MHz); a crate's own `espflash.toml` wins inside
that crate.
