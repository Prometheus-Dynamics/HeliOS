/* Custom GNU ld linker script for Waveshare ESP32-S3-LCD-3.16 (mirrors `esp-hal`'s
 * `linkall.x` + `esp32s3.x` verbatim, adding `.rwtext.hot` inside `_rwtext_start.._rwtext_end`
 * and adding `+ SIZEOF(.rwtext.hot)` to `.rwdata_dummy` so shared D/IRAM has zero overlap!).
 *
 * Keep each function's `.literal.<fn>` immediately before `.text.<fn>` in the same `*(...)`
 * group so Xtensa `L32R` stays within reach.
 */
INCLUDE "memory.x"
INCLUDE "alias.x"
INCLUDE "exception.x"

SECTIONS {
  .rotext_dummy (NOLOAD) :
  {
    . = ALIGN(ALIGNOF(.rodata));
    . = ALIGN(ALIGNOF(.rodata.wifi));
    . = . + SIZEOF(.flash.appdesc);
    . = . + SIZEOF(.rodata);
    . = . + SIZEOF(.rodata.wifi);
    . = ALIGN(0x10000) + 0x20;
    _rotext_reserved_start = .;
  } > ROTEXT
}
INSERT BEFORE .text;

SECTIONS {
  .rwdata_dummy (NOLOAD) : ALIGN(4)
  {
    . = . + SIZEOF(.rwtext) + SIZEOF(.rwtext.hot) + SIZEOF(.rwtext.wifi) + SIZEOF(.vectors);
  } > RWDATA
}
INSERT BEFORE .data;

SECTIONS {
  .rwtext : ALIGN(4)
  {
    . = ALIGN(4);
    _rwtext_start = .;
    *(.rwtext.literal .rwtext .rwtext.literal.* .rwtext.*)
    *:esp_rom_spiflash.*(.literal .text .literal.* .text.*)
    . = ALIGN(4);
  } > RWTEXT

  .rwtext.hot : ALIGN(4)
  {
    *(.literal._R*lobe_edge* .text._R*lobe_edge*)
    *(.literal._R*relock_range_into* .text._R*relock_range_into*)
    *(.literal._R*decode_packed_key* .text._R*decode_packed_key*)
    *(.literal._R*sample_packed_bytes* .text._R*sample_packed_bytes*)
    *(.literal._R*fast_1d_interior_steps_q22* .text._R*fast_1d_interior_steps_q22*)
    *(.literal._R*sample_full_grid_mean3x3_at* .text._R*sample_full_grid_mean3x3_at*)
    *(.literal._R*sample_perspective_mean3x3* .text._R*sample_perspective_mean3x3*)
    *(.literal._R*adaptive_mean_radius3_fused_row_compact_runs_scalar* .text._R*adaptive_mean_radius3_fused_row_compact_runs_scalar*)
    *(.literal._R*adaptive_mean_strided_compact_runs_range_u16Kj1_* .text._R*adaptive_mean_strided_compact_runs_range_u16Kj1_*)
    *(.literal._R*radius3_row_bits_into_runsKj1_* .text._R*radius3_row_bits_into_runsKj1_*)
    *(.literal._R*tile_luma_runs_range* .text._R*tile_luma_runs_range*)
    *(.literal._R*tile_box_downscaled_runs_range* .text._R*tile_box_downscaled_runs_range*)
    *(.literal._R*produce_tile_row_downscaled* .text._R*produce_tile_row_downscaled*)
    *(.literal._R*reduce_rows_stats* .text._R*reduce_rows_stats*)
    *(.literal._R*box4_coarse_row_direct* .text._R*box4_coarse_row_direct*)
    *(.literal._R*h3_filter* .text._R*h3_filter*)
    *(.literal._R*v3_cutoffs* .text._R*v3_cutoffs*)
    *(.literal._R*threshold_row_with_cutoffs* .text._R*threshold_row_with_cutoffs*)
    *(.literal._R*btc4_to_r8_and_rgb565_u32_band_impl* .text._R*btc4_to_r8_and_rgb565_u32_band_impl*)
    *(.literal._R*r8_downsample_to_rgb565_u32_band_impl* .text._R*r8_downsample_to_rgb565_u32_band_impl*)
    *(.literal._R*r8_sobel_mag_band* .text._R*r8_sobel_mag_band*)
    *(.literal._R*r8_find_blobs* .text._R*r8_find_blobs*)
    . = ALIGN(4);
  } > RWTEXT

  .rwtext.wifi :
  {
    . = ALIGN(4);
    *( .wifi0iram  .wifi0iram.*)
    *( .wifirxiram  .wifirxiram.*)
    *( .wifislprxiram  .wifislprxiram.*)
    *( .wifislpiram  .wifislpiram.*)
    *( .phyiram  .phyiram.*)
    *( .iram1  .iram1.*)
    *( .wifiextrairam.* )
    *( .coexiram.* )
    *( .high_perf_code_iram* )
    *( .coexsleepiram* )
    *( .wifiorslpiram* )
    *( .isr_iram* )
    *( .conn_iram* )
    *( .sleep_iram* )
    . = ALIGN(4);
    _rwtext_end = .;
    _rwtext_len = . - ORIGIN(RWTEXT);
  } > RWTEXT

  INCLUDE "rwdata.x"
}

INCLUDE "rodata.x"
INCLUDE "text.x"
INCLUDE "rtc_fast.x"
INCLUDE "rtc_slow.x"
INCLUDE "stack.x"
INCLUDE "dram2.x"
INCLUDE "dcache_reclaimed.x"
INCLUDE "metadata.x"
INCLUDE "eh_frame.x"
INCLUDE "hal-defaults.x"
