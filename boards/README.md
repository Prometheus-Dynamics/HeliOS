# HeliOS for microcontrollers

HeliOS on the MCU boards: `helios-mcu`, the core every board runs (the main loop, `helios_mcu::run`,
with the vision node, the screen's dashboard and the serial protocol), and one thin crate per board:
its pins, its memory, its drivers handed to the core as a `helios_mcu::Board` (`board.rs`), and a
`main.rs` that brings the hardware up and calls `run`. The C5 is on the core loop; the other boards
follow one at a time. It is its own Cargo workspace, kept out of `crates/` so a Linux build never
compiles it.

| Crate | Board | Target | Toolchain |
|---|---|---|---|
| `helios-mcu` | the core, shared by every board | each board's | |
| `esp32-c3-lcd-147` | Waveshare ESP32-C3-LCD-1.47 (SKU 34663) | `riscv32imc-unknown-none-elf` | pinned (`rust-toolchain.toml`) |
| `esp32-c5-lcd-147` | Waveshare ESP32-C5-LCD-1.47 (SKU 34961) | `riscv32imac-unknown-none-elf` | pinned |
| `esp32-p4-wifi6-poe-eth` | Waveshare ESP32-P4-WIFI6-POE-ETH (SKU 32834) | `riscv32imafc-unknown-none-elf` | pinned |
| `esp32-s3-lcd-147b` | Waveshare ESP32-S3-LCD-1.47B (SKU 31501) | `xtensa-esp32s3-none-elf` | `esp` (Xtensa) |
| `esp32-s3-lcd-316` | Waveshare ESP32-S3-LCD-3.16 (SKU 31786) | `xtensa-esp32s3-none-elf` | `esp` (Xtensa) |
| `bench/esp32-p4-cv-bench` | the P4 board as the vision bench (a test tool, not a product image) | `riscv32imafc-unknown-none-elf` | pinned |

The firmware's version is HeliOS's version rule (`scripts/version-rule.sh`): `helios_mcu::FW_VERSION`
is `HELIOS_VERSION` at build time, and the OTA manifests and fleet release carry the version
`scripts/build-product.sh` gives them.

## The API

The calls, update topics and result shapes a board serves are described once in `api/board.toml`, with
the module each needs. `scripts/api-gen` generates `helios-mcu/src/api.rs` from it (the same file as
`helios-api`'s); the `boards` lane fails when they differ.

## Modules

A board turns on the core's modules it has, as features of `helios-mcu`: `screen` (the dashboard), `vision`
(the pipeline and the tag tracker, on a rendered scene) and `camera` (with `vision`). A board's camera is a
`helios_mcu::Camera` handed to the core in `Vision::source`: it states its frame's layout and size and hands
over each whole frame in its own buffer, which the core reads in place (the tracker wraps it as a Styx frame,
the viewport and the preview read its luma). The loop is then paced by the camera's frames. `board.camera.frame`
answers the newest frame as an `80x60` 4-bit grey BMP (base64), refreshed when asked and at most every 200 ms.
A board whose camera is absent or fails its checks runs on the scene. The P4 has all three (`camera.rs`, the
OV5647 at 1280x720 UYVY through the chip's inline ISP).

## A panic

A board that panics restarts: never a halt. `helios_mcu::esp::panic` (feature `esp-panic`, on in every board)
is the panic handler. It writes the panic's text (the message, where, and the backtrace's addresses) to a record in
the chip's RTC fast memory, which a restart keeps (magic, length, CRC-32, text). It prints the same text on the
board's port, waits 200 ms for the host to read it, and resets the chip. Orion keeps the printed text as the port's
`last_fault`. On the next boot the link takes the record once: the journal says "previous boot panicked: …", and
every `board` entry of that boot carries the text as `last_panic`, so a host that subscribes late still sees it. The
record is cleared once taken: the next clean boot, a power-on or a clean restart has no `last_panic`.

The backtrace's addresses are return addresses less one instruction, from the panic up to the entry frame
(`_start`), and resolve against the firmware's ELF: `llvm-addr2line -e <elf> -f -C -i <address>…`.
`scripts/build-product.sh --out` puts each image's ELF beside it (`<image>.elf`, the one its size report measured). The RISC-V boards (C3, C5, P4) keep frame pointers for it
(`boards/.cargo/config.toml`); without them the walk finds no frame and the text ends at "backtrace:". The S3s walk
their register windows and need none.

To see it on the bench, build a board with the feature `bench-panic` (each board crate passes it to
`helios-mcu`). That build serves one more call, `support.panic`, which answers and then panics. A shipping
image never has it: `scripts/build-product.sh` fails a firmware image that holds the call, and the
`boards` lane tests `helios-mcu` both with and without the feature.

## Firmware slots

Every board's partition table is `partitions-ab.csv`: two firmware slots, `a` (`ota_0`) and `b` (`ota_1`), 1.875 MiB
each, with `otadata` saying which one boots, and `nvs` for the settings. The first flash with this table goes over USB,
through Atlas; after that a new firmware goes over the board's link, by `board.slots.install` (`helios-mcu/src/slots.rs`
has the rules, `api/board.toml` the call): Gaia's OTA bundle image (the merged `.bin`) in order, in chunks of at most
the answer's `max_chunk` bytes (base64 in `data`), each with the image's `total` and `sha256`. A chunk at offset 0
starts over; a chunk out of order, past the end, or of another image is refused and changes nothing. The board writes
the app into the slot it is not running; at the last chunk it checks the image's table is its own (a new table goes
over USB), the SHA-256 is the image's and the app is for its chip, and only then sets the slot to boot, on trial, and
restarts. A cut install leaves the running slot and `otadata` as they were.

The trial: the first boot of the new slot puts it on trial and arms the RTC watchdog (30 s), which the link's loop
feeds; `board.slots.confirm` keeps the slot. A boot that finds the slot still on trial (the firmware panicked, hung
until the watchdog reset it, or was restarted before a confirm) marks it failed and restarts into the slot before.
`board.slots.rollback` goes back at once. The step runs first thing once the heap is up (`helios_mcu::esp::boot`; it
reads the partition table into the heap, and run before it, it panicked at every boot: dev.1158), so the window a failed
firmware is not caught in is what runs before it: the bootloader, `esp_hal::init` and the heap's setup. A firmware that
never gets that far is not caught; one that fails at any later point is. Each built image is booted in QEMU by the
boards lane (`scripts/check-boot-qemu.sh`) to its first line after the step, so an image that cannot get that far is
red before a board sees it.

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

Gaia builds every board's firmware from this directory as the `helios-mcu` product
(`devices/products/helios-mcu/`), one image per board (`helios-<board>`): each ELF is checked for
its target, float ABI, forbidden symbols and size budgets, packed into one merged `.bin` and an OTA
bundle, and gathered into a fleet release. The S3 firmware is built with Espressif's Rust and GCC,
which the product pins. The product's lock holds this directory's tree, so a change here needs
`scripts/check-devices.sh --write-locks`.

```bash
scripts/build-product.sh helios-mcu --plan
```

A real build needs a clone of Eidos (a private repository) that holds the commit `Cargo.lock`
names:

```bash
scripts/build-product.sh helios-mcu --jobs 6 --git-local https://github.com/Prometheus-Dynamics/Eidos.git=<clone>
```

A build by hand, to try a change: a RISC-V board (C3, C5, P4) from `boards/`, with
`CARGO_TARGET_DIR` set outside the repository:

```bash
cargo build --release -p esp32-c5-lcd-147 --target riscv32imac-unknown-none-elf
```

An Xtensa board (the two S3 boards), with the `esp` toolchain on the path (`source ~/export-esp.sh`):

```bash
cargo +esp build --release -p esp32-s3-lcd-316 --target xtensa-esp32s3-none-elf -Z build-std=core,alloc --ignore-rust-version
```

## Flash

Boards are flashed through Atlas, with an image the `helios-mcu` product built. To find which
serial ports belong to these boards (Espressif's USB-Serial-JTAG, and the P4 board's bridge):

```bash
boards/scripts/esp-ports.sh
```

## Tools

- `scripts/esp-ports.sh`: the serial ports that belong to these boards.
- `bench/`: the vision bench. `esp32-p4-cv-bench` is its firmware, `p4-cv-bench-host.py` runs it from
  the host and sends it its input frames, `capture-ov5647-clip.py` records a clip from the P4 board's
  camera into `fixtures/clips/` (run it from `boards/`).
- `fixtures/clips/`: recorded OV5647 wall-tag clips (BTC4), replayed by the bench and the P4 and S3-3.16
  firmware, and packaged as clip bundles by `helios-mcu`.
