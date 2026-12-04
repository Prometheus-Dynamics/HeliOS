/* Place the hottest ~22 KiB of R8 Eidos AprilTag relock & thresholding inner loops
 * directly in ESP32-C5's 240 MHz zero-wait-state Internal HP SRAM (`.rwtext.hot`),
 * preserving ~27 KiB `.stack` headroom while eliminating Flash XIP I-cache misses.
 */
SECTIONS {
  .rwtext.hot : ALIGN(4)
  {
    *(.text._R*lobe_edge*)
    *(.text._R*relock_range_into*)
    *(.text._R*fast_1d_interior_steps_q22*)
    *(.text._R*sample_packed_bytes*)
    *(.text._R*adaptive_mean_strided_compact_runs_range_u16Kj1_*)
    *(.text._R*h3_filter*)
    *(.text._R*v3_cutoffs*)
    *(.text._R*threshold_row_with_cutoffsKj4_*)
    *(.text._R*threshold_row_with_cutoffsKj8_*)
    *(.text._R*btc4_to_r8_and_rgb565_u32_band_impl*)
    *(.text._R*r8_downsample_to_rgb565_u32_band_impl*)
    . = ALIGN(4);
  } > RWTEXT
}
INSERT BEFORE .rwtext.wifi;
