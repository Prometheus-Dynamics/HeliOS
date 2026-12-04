# Waveshare ESP32 Board Firmware Workspace

One crate per Waveshare board (plus `demo-common` for the shared `172x320` M1+M2
Lemnos/Styx/Eidos demo), built through `/mnt/nvme-wd/agy/lab/scripts/run.sh lab`
(so builds use `/mnt/nvme-wd/agy/target/lab` at shared nice/CPUWeight).

## ESP32-C5-LCD-1.47 (SKU 34961)

Build (release ELF, stable Rust):
```bash
./scripts/run.sh lab cargo build \
  --manifest-path boards/Cargo.toml \
  -p esp32-c5-lcd-147 \
  --target riscv32imac-unknown-none-elf \
  --release
```

## ESP32-S3-LCD-1.47B (SKU 31501)

Build (release ELF, Xtensa `+esp` toolchain):
```bash
source ~/export-esp.sh
./scripts/run.sh lab cargo +esp build \
  --manifest-path boards/Cargo.toml \
  -p esp32-s3-lcd-147b \
  --target xtensa-esp32s3-none-elf \
  -Z build-std=core,alloc \
  --ignore-rust-version \
  --release
```

## ESP32-C3-LCD-1.47 (SKU 34663)

Build (release ELF, stable Rust, `portable-atomic` via `esp-hal/esp32c3` for no-CAS `riscv32imc`):
```bash
./scripts/run.sh lab cargo build \
  --manifest-path boards/Cargo.toml \
  -p esp32-c3-lcd-147 \
  --target riscv32imc-unknown-none-elf \
  --release
```

## ESP32-S3-LCD-3.16 (SKU 31786)

Build (release ELF, Xtensa `+esp` toolchain, ST7701S + 16-bit RGB565 `LCD_CAM` + Octal PSRAM):
```bash
source ~/export-esp.sh
./scripts/run.sh lab cargo +esp build \
  --manifest-path boards/Cargo.toml \
  -p esp32-s3-lcd-316 \
  --target xtensa-esp32s3-none-elf \
  -Z build-std=core,alloc \
  --ignore-rust-version \
  --release
```

## Flashing

Check connected Espressif (`303a`) ports before flashing:
```bash
./scripts/esp-ports.sh
```

Flash & monitor (replace `<PORT>` and `<ELF>` with the verified port & binary):
```bash
./scripts/run.sh lab espflash flash --port <PORT> --monitor <ELF>
```
