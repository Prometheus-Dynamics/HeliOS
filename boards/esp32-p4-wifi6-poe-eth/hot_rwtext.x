/* Place the hottest ~48 KiB of every-frame (63.6 Hz) Eidos AprilTag relock,
 * UYVY discovery-slice thresholding, IPPE 6-DOF pose, and AR cube wireframe
 * inner loops directly in ESP32-P4's 400 MHz zero-wait-state Internal L2MEM
 * (`.rwtext.hot` inside `RWTEXT`, bounded by `_rwtext_start.._rwtext_end`).
 * This eliminates QIO Flash XIP I-cache misses and prevents hot instruction
 * fetches from evicting `1.84 MB` CSI UYVY data out of the shared 256 KiB L2 cache.
 *
 * Only non-`.text.unlikely.*` hot sections and UYVY stride-2 (`Kj2_`) kernels are
 * matched so `.rwtext.hot` stays compact (~48 KiB) while preserving ~48 KiB of
 * Core 0 `.stack` headroom.
 */
SECTIONS {
  .rwtext.hot : ALIGN(4)
  {
    /* Eidos AprilTag direct-relock, corner refinement, & UYVY luma sampling */
    *(.text._R*lobe_edge*)
    *(.text._R*packed2_bilinear_steps_q22*)
    *(.text._R*fast_1d_interior_steps_q22*)
    *(.text._R*sample_full_grid_mean3x3_at*)
    *(.text._R*sample_perspective_mean3x3*)
    *(.text._R*sample_packed_bytes*)
    *(.text._R*decode_packed_key*)
    *(.text._R*relock_range_into*)

    /* Eidos UYVY (stride=2, `Kj2_`) discovery-slice & Pass #7 tile_extrema FULL thresholding */
    *(.text._R*radius3_row_bits_into_runsKj2_*)
    *(.text._R*adaptive_mean_strided_compact_runs_range_u16Kj2_*)
    *(.text._R*tile_luma_runs_range*)
    *(.text._R*tile_box_downscaled_runs_range*)
    *(.text._R*produce_tile_row_downscaled*)
    *(.text._R*reduce_rows_stats*)
    *(.text._R*box4_coarse_row_direct*)
    *(.text._R*h3_filter*)
    *(.text._R*v3_cutoffs*)
    *(.text._R*threshold_row_with_cutoffs*)

    /* Styx Batch 89 dynamic vision graph kernels (Sobel / ColorBlobs) */
    *(.text._R*r8_sobel_mag_band*)
    *(.text._R*rgb565_color_mask_band*)
    *(.text._R*r8_find_blobs*)

    /* IPPE 6-DOF pose, coplanar consensus, & AR wireframe inner loops */
    *(.text._R*estimate_tag_pose_solution_f32*)
    *(.text._R*disambiguate_coplanar_poses_with_prior_f32*)
    *(.text._R*project_smoothed_ar_cubes_f32_with_scratch*)
    *(.text._R*draw_line_rgb565*)
    . = ALIGN(4);
  } > RWTEXT
}
INSERT BEFORE .rwtext.wifi;
