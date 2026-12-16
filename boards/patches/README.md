# Patched crates

## xtensa-lx-rt 0.23.0: `Reset` as one item

The two ESP32-S3 boards (Xtensa) never reached `main` once the workspace moved to the 1.100 Xtensa toolchain
(`esp-rs/rust-build` 1.100.0.0, HeliOS ea95ff86). xtensa-lx-rt 0.23.0 writes the `Reset` handler as three
`global_asm!` items: the stack, `__pre_init`, `.bss` and `.data` set-up up to a `memw`; the `CCOMPARE` writes; and
`VECBASE`, `__post_init` and `main`. The new toolchain does not emit separate `global_asm!` items in source order.
The S3 ELFs at dev.1219 put the third item (with the second) before the first, so `Reset` ended at the `memw` and ran
on into `__default_naked_exception`, mid-instruction. The chip took an illegal-instruction exception before any Rust
ran, so it never reached the panic handler and printed nothing after the bootloader's `Set actual ota_seq=1`.
`scripts/check-boot-qemu.sh` caught it: both S3 images "never ran the slot trial step", while every helios-mcu image
built with the earlier toolchain (12-06, 591e7aca and before) boots there.

The fix is upstream's: xtensa-lx-rt 0.24.0 (2026-12-07), "`Reset` now reaches `main` when built with the rustc 1.99
Xtensa toolchain" (esp-hal #6497), joins the three into one `cfg_global_asm!` item. 0.24 needs esp-hal 1.3, which
moves the whole esp crate set (esp-sync 0.4, esp-config 0.9, ...) on every board. This copy is the crates.io 0.23.0
source (the .crate cargo checked as sha256 07933551193a68b5b0a94a7c428e9626adb559661e0f4b048ac5ec1fa4bed334) with only that change to
`src/lib.rs`, identical to 0.24.0's `Reset` but for its comment. Drop the `[patch.crates-io]` entry in
`boards/Cargo.toml` and this directory with the esp-hal 1.3 move.
