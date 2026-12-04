/* Place the hottest ~20 KiB of R8 Eidos AprilTag relock inner loops directly in
 * ESP32-C3's 160 MHz zero-wait-state Internal IRAM (`.rwtext.hot`), preserving
 * ~25 KiB `.stack` headroom.
 *
 * CRITICAL ESP32-C3 RULE: IRAM (`0x40380000+`) and DRAM (`0x3FC80000+`) share the
 * same physical SRAM bank, so emit `.rwdata_hot_dummy (NOLOAD)` before `.data` so
 * `.data`/`.bss` advance past `.rwtext.hot` with zero physical overlap!
 */
SECTIONS {
  .rwtext.hot : ALIGN(4)
  {
    *(.text._R*lobe_edge*)
    *(.text._R*relock_range_into*)
    *(.text._R*fast_1d_interior_steps_q22*)
    *(.text._R*sample_packed_bytes*)
    *(.text._R*btc4_to_r8_and_rgb565_u32_band_impl*)
    *(.text._R*r8_downsample_to_rgb565_u32_band_impl*)
    . = ALIGN(4);
  } > RWTEXT
}
INSERT BEFORE .rwtext.wifi;

SECTIONS {
  .rwdata_hot_dummy (NOLOAD) : ALIGN(4)
  {
    . = . + SIZEOF(.rwtext.hot);
  } > RWDATA
}
INSERT BEFORE .data;
