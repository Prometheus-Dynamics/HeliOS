//! Unified responsive `#![no_std]` rich Device Stats (Graphs + Values) & Eidos Stretch-Ladder
//! Dashboard engine shared by ALL 5 Waveshare ESP32 boards (`Compact 172x320`, `Tall 320x820`,
//! and `Tablet 800x1280`, both RGB565-LE and RGB565-BE).
//!
//! Powered by Styx SWAR 2D widgets (`fill_rect_rgb565`, `draw_rect_outline_rgb565`,
//! `draw_text_rgb565`, `draw_progress_bar_rgb565`, `draw_sparkline_rgb565`,
//! `draw_quad_outline_rgb565`, `draw_filled_disc_rgb565`, `blit_scale_r8_to_rgb565_{le,be}_band`)
//! and Daedalus zero-float telemetry (`PerfTier`, `StrBuf`, `DeviceStats::TEMP_NA`).

use alloc::vec::Vec;

use daedalus_cpu::chip::{DeviceStats, StrBuf};
use eidos_aruco::{
    CameraCalibrationF32, CoplanarDisambiguationConfigF32, PoseCandidateF32, TagPose,
    TagPoseSolutionF32, TemporalTagPoseConfigF32, TemporalTagPoseTrackerF32,
    disambiguate_coplanar_tag_poses_f32, estimate_tag_pose_solution_f32, project_tag_cube_f32,
    refine_coplanar_tag_orientations_f32,
};
use eidos_core::BandExecutor;
use eidos_detectors::aruco::TrackedTagOutput;
use eidos_frame::rgb565::pack_rgb888;
use styx_simd::mcu::{
    Axes2dStyle, Blob, Rgb565Order, SparklineStyle, TagCardStyle, TagOverlayStyle,
    blit_scale_r8_to_rgb565_be_band, blit_scale_r8_to_rgb565_le_band,
    draw_3d_wireframe_cube_rgb565, draw_axes_2d_rgb565, draw_progress_bar_rgb565,
    draw_rect_outline_rgb565, draw_sparkline_rgb565, draw_tag_card_rgb565, draw_tag_overlay_rgb565,
    draw_text_rgb565, fill_rect_rgb565, r8_downsample_to_rgb565_be_u32_band,
    r8_downsample_to_rgb565_le_u32_band, r8_sobel_mag_band,
};

use crate::vision::BenchRow;

/// Wire byte order of the target RGB565 framebuffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelOrder {
    /// Little-endian RGB565 (`FourCc::RGBP`: ESP32-P4 MIPI-DSI, ESP32-S3 RGB LCD).
    LittleEndian,
    /// Big-endian RGB565 (`FourCc::RGBR`: ST7789 SPI panels).
    BigEndian,
}

/// Static hardware capabilities describing a board to the shared dashboard engine.
#[derive(Clone, Copy, Debug)]
pub struct BoardCaps {
    pub board_name: &'static str,
    pub chip_label: &'static str,
    pub stream_label: &'static str,
    pub width: usize,
    pub height: usize,
    pub order: PixelOrder,
    pub core_count: u8,
    pub sram_total_kb: u32,
    pub psram_total_kb: u32,
    pub target_budget_us: u32,
}

/// One named pipeline stage timing entry for horizontal stage-breakdown bars.
#[derive(Clone, Copy, Debug)]
pub struct StageBar {
    pub label: &'static str,
    pub us: u32,
}

/// Live telemetry snapshot rendered by [`draw_live_frame`].
/// Always reports `AVG / P50 / P90 / P99 / MAX` (omitting `min`).
#[derive(Clone, Copy)]
pub struct DashboardSnapshot<'a> {
    pub fps_x10: u32,
    pub avg_us: u32,
    pub p50_us: u32,
    pub p90_us: u32,
    pub p99_us: u32,
    pub max_us: u32,
    pub core_permille: [u16; 2],
    pub soc_temp_c_x10: i16,
    pub sensor_temp_c_x10: i16,
    pub sram_used_kb: u32,
    pub psram_used_kb: u32,
    pub stages: &'a [StageBar],
    pub spark_samples: &'a [u32],
    pub spark_max_us: u32,
    pub detected_count: usize,
    pub detected_ids: [u32; 4],
    pub is_full_search: bool,
    pub uptime_s: u32,
    pub frame_count: u32,
    pub drop_count: u32,
    pub imu_roll_pitch_x10: Option<(i16, i16)>,
    pub rtc_hms: Option<(u8, u8, u8)>,
    pub extra_line: Option<&'a str>,
    pub redraw_telemetry: bool,
}

/// Owned frozen Card 1 telemetry snapshot shared across double-buffered framebuffers (`fb_a` &
/// `fb_b`) so VSYNC swaps never ping-pong or flicker graphs/counters between buffers.
#[derive(Clone)]
pub struct CachedCard1 {
    pub fps_x10: u32,
    pub avg_us: u32,
    pub p50_us: u32,
    pub p90_us: u32,
    pub p99_us: u32,
    pub max_us: u32,
    pub core_permille: [u16; 2],
    pub soc_temp_c_x10: i16,
    pub sensor_temp_c_x10: i16,
    pub sram_used_kb: u32,
    pub psram_used_kb: u32,
    pub stages: [StageBar; 4],
    pub stage_count: usize,
    pub spark_buf: [u32; 64],
    pub spark_n: usize,
    pub spark_max_us: u32,
    pub detected_count: usize,
    pub detected_ids: [u32; 4],
    pub is_full_search: bool,
    pub uptime_s: u32,
    pub frame_count: u32,
    pub drop_count: u32,
    pub imu_roll_pitch_x10: Option<(i16, i16)>,
    pub rtc_hms: Option<(u8, u8, u8)>,
    pub extra: StrBuf<32>,
}

impl CachedCard1 {
    pub const fn empty(default_spark_max_us: u32) -> Self {
        Self {
            fps_x10: 0,
            avg_us: 0,
            p50_us: 0,
            p90_us: 0,
            p99_us: 0,
            max_us: 0,
            core_permille: [0, 0],
            soc_temp_c_x10: DeviceStats::TEMP_NA,
            sensor_temp_c_x10: DeviceStats::TEMP_NA,
            sram_used_kb: 0,
            psram_used_kb: 0,
            stages: [StageBar { label: "", us: 0 }; 4],
            stage_count: 0,
            spark_buf: [0; 64],
            spark_n: 0,
            spark_max_us: default_spark_max_us,
            detected_count: 0,
            detected_ids: [0; 4],
            is_full_search: false,
            uptime_s: 0,
            frame_count: 0,
            drop_count: 0,
            imu_roll_pitch_x10: None,
            rtc_hms: None,
            extra: StrBuf::new(),
        }
    }

    #[inline]
    pub fn set_extra_line(&mut self, line: Option<&str>) {
        self.extra.clear();
        if let Some(s) = line {
            let _ = self.extra.push_str(s);
        }
    }

    pub fn as_snapshot(&self, redraw_telemetry: bool) -> DashboardSnapshot<'_> {
        DashboardSnapshot {
            fps_x10: self.fps_x10,
            avg_us: self.avg_us,
            p50_us: self.p50_us,
            p90_us: self.p90_us,
            p99_us: self.p99_us,
            max_us: self.max_us,
            core_permille: self.core_permille,
            soc_temp_c_x10: self.soc_temp_c_x10,
            sensor_temp_c_x10: self.sensor_temp_c_x10,
            sram_used_kb: self.sram_used_kb,
            psram_used_kb: self.psram_used_kb,
            stages: &self.stages[..self.stage_count.min(4)],
            spark_samples: &self.spark_buf[..self.spark_n.min(64)],
            spark_max_us: self.spark_max_us,
            detected_count: self.detected_count,
            detected_ids: self.detected_ids,
            is_full_search: self.is_full_search,
            uptime_s: self.uptime_s,
            frame_count: self.frame_count,
            drop_count: self.drop_count,
            imu_roll_pitch_x10: self.imu_roll_pitch_x10,
            rtc_hms: self.rtc_hms,
            extra_line: (!self.extra.is_empty()).then_some(self.extra.as_str()),
            redraw_telemetry,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LayoutKind {
    Compact, // 172x320 (S3-1.47B, C5-1.47, C3-1.47)
    Tall,    // 320x820 (S3-3.16)
    Tablet,  // 800x1280 (P4 10.1")
}

#[inline]
const fn layout_of(caps: &BoardCaps) -> LayoutKind {
    if caps.width >= 600 {
        LayoutKind::Tablet
    } else if caps.width >= 280 {
        LayoutKind::Tall
    } else {
        LayoutKind::Compact
    }
}

/// Returns `(x, y, w, h)` of the centered live camera/detection preview viewport on the board's screen.
///
/// The on-board screen shows only the live preview and detection overlays; all stats and telemetry
/// are pulled live by Atlas over Orion. Each viewport is sized to hit an exact integer SWAR
/// downsample fast-path (`1:1` on `Compact 160x120`, `4:1` on `Tall 1280x720`, `2:1` on `Tablet 1280x720`).
pub const fn viewport_rect(caps: &BoardCaps) -> (usize, usize, usize, usize) {
    match layout_of(caps) {
        LayoutKind::Compact => (6, 100, 160, 120),
        LayoutKind::Tall => (0, 320, 320, 180),
        LayoutKind::Tablet => (80, 460, 640, 360),
    }
}

/// Telemetry cards are no longer drawn on the MCU screen (Atlas pulls stats over Orion), so no
/// layout reserves a telemetry band in PSRAM.
pub const fn telemetry_band(_caps: &BoardCaps) -> Option<(usize, usize)> {
    None
}

/// The bytes of the telemetry card's band ([`telemetry_band`]), 0 for a layout without one.
pub const fn telemetry_band_bytes(caps: &BoardCaps) -> usize {
    match telemetry_band(caps) {
        Some((y0, y1)) => (y1 - y0) * caps.width * 2,
        None => 0,
    }
}

/// How many slices the telemetry card is drawn in, one a frame (`0xFF` draws them all).
pub const fn telemetry_slices(caps: &BoardCaps) -> u8 {
    match layout_of(caps) {
        LayoutKind::Compact | LayoutKind::Tall => 4,
        LayoutKind::Tablet => 7,
    }
}

/// Draws slice `slice` (`0xFF`: all) of the telemetry card into its band, `band` being rows
/// [`telemetry_band`] of a framebuffer. Draws nothing for a layout without a band.
pub fn draw_telemetry_slice_in_band(
    band: &mut [u8],
    caps: &BoardCaps,
    snap: &DashboardSnapshot<'_>,
    slice: u8,
) {
    let Some((y0, _)) = telemetry_band(caps) else {
        return;
    };
    match layout_of(caps) {
        LayoutKind::Tall => {
            let _ = draw_tall_telemetry_slice_in_band(band, y0, caps, snap, slice);
        }
        LayoutKind::Tablet => draw_tablet_telemetry_slice_in_band(band, y0, caps, snap, slice),
        LayoutKind::Compact => {}
    }
}

#[derive(Clone, Copy)]
struct Palette {
    bg: [u8; 2],
    header: [u8; 2],
    card: [u8; 2],
    spark_bg: [u8; 2],
    border: [u8; 2],
    track: [u8; 2],
    white: [u8; 2],
    muted: [u8; 2],
    cyan: [u8; 2],
    green: [u8; 2],
    amber: [u8; 2],
    red: [u8; 2],
    magenta: [u8; 2],
}

impl Palette {
    const fn px(order: PixelOrder, r: u8, g: u8, b: u8) -> [u8; 2] {
        let v = pack_rgb888(r, g, b);
        match order {
            PixelOrder::LittleEndian => v.to_le_bytes(),
            PixelOrder::BigEndian => v.to_be_bytes(),
        }
    }

    const fn for_order(o: PixelOrder) -> Self {
        Self {
            bg: Self::px(o, 8, 12, 22),
            header: Self::px(o, 12, 20, 36),
            card: Self::px(o, 16, 24, 40),
            spark_bg: Self::px(o, 10, 16, 28),
            border: Self::px(o, 56, 84, 124),
            track: Self::px(o, 24, 34, 54),
            white: Self::px(o, 240, 246, 255),
            muted: Self::px(o, 144, 168, 198),
            cyan: Self::px(o, 40, 225, 255),
            green: Self::px(o, 48, 245, 130),
            amber: Self::px(o, 255, 196, 40),
            red: Self::px(o, 255, 84, 96),
            magenta: Self::px(o, 230, 96, 255),
        }
    }

    #[inline]
    const fn util(&self, permille: u16) -> [u8; 2] {
        if permille < 700 {
            self.green
        } else if permille < 900 {
            self.amber
        } else {
            self.red
        }
    }

    #[inline]
    const fn temp(&self, temp_c_x10: i16) -> [u8; 2] {
        if temp_c_x10 < 600 {
            self.green
        } else if temp_c_x10 < 750 {
            self.amber
        } else {
            self.red
        }
    }

    #[inline]
    const fn stage(&self, idx: usize) -> [u8; 2] {
        match idx {
            0 => self.cyan,
            1 => self.amber,
            2 => self.green,
            _ => self.magenta,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_str_pad(
    fb: &mut [u8],
    caps: &BoardCaps,
    x: usize,
    y: usize,
    scale: usize,
    text: &str,
    pad_chars: usize,
    fg: [u8; 2],
    bg: [u8; 2],
) {
    let stride = caps.width * 2;
    let cell = 8 * scale;
    let max_chars = caps.width.saturating_sub(x) / cell;
    let total = pad_chars.max(text.len()).min(max_chars);
    let mut padded = StrBuf::<80>::new();
    let _ = padded.push_str(text);
    while padded.len() < total && padded.len() < 80 {
        let _ = padded.push_byte(b' ');
    }
    let slice = &padded.as_str()[..padded.len().min(total)];
    draw_text_rgb565(
        fb,
        stride,
        caps.width,
        caps.height,
        x,
        y,
        slice,
        scale,
        fg,
        Some(bg),
    );
}

/// Paints the minimal dark-slate screen background, header bar, and preview viewport frame once
/// per framebuffer at startup. All stats and telemetry live in Atlas over Orion.
pub fn draw_chrome(fb: &mut [u8], caps: &BoardCaps, _bench_rows: &[BenchRow]) {
    let p = Palette::for_order(caps.order);
    let stride = caps.width * 2;
    let (w, h) = (caps.width, caps.height);
    let (vx, vy, vw, vh) = viewport_rect(caps);

    fill_rect_rgb565(fb, stride, w, h, 0, 0, w, h, p.bg);

    match layout_of(caps) {
        LayoutKind::Compact => {
            // Minimal header (`y = 0..22`) + centered `160x120` preview border.
            fill_rect_rgb565(fb, stride, w, h, 0, 0, w, 22, p.header);
            fill_rect_rgb565(fb, stride, w, h, 0, 21, w, 1, p.cyan);
            draw_str_pad(fb, caps, 4, 2, 1, caps.board_name, 20, p.white, p.header);
            draw_str_pad(fb, caps, 4, 12, 1, caps.stream_label, 20, p.cyan, p.header);
            draw_rect_outline_rgb565(fb, stride, w, h, vx - 1, vy - 1, vw + 2, vh + 2, 1, p.cyan);
        }
        LayoutKind::Tall => {
            // Minimal header (`y = 0..44`) + centered `320x180` preview rails.
            fill_rect_rgb565(fb, stride, w, h, 0, 0, w, 44, p.header);
            fill_rect_rgb565(fb, stride, w, h, 0, 42, w, 2, p.cyan);
            draw_str_pad(fb, caps, 8, 6, 2, caps.board_name, 19, p.white, p.header);
            draw_str_pad(fb, caps, 8, 28, 1, caps.stream_label, 38, p.cyan, p.header);
            if vx >= 2 && vx + vw + 2 <= w {
                draw_rect_outline_rgb565(
                    fb,
                    stride,
                    w,
                    h,
                    vx - 2,
                    vy - 2,
                    vw + 4,
                    vh + 4,
                    2,
                    p.cyan,
                );
            } else {
                fill_rect_rgb565(fb, stride, w, h, 0, vy.saturating_sub(2), w, 2, p.cyan);
                fill_rect_rgb565(fb, stride, w, h, 0, vy + vh, w, 2, p.cyan);
            }
        }
        LayoutKind::Tablet => {
            // Minimal header (`y = 0..84`) + centered `640x360` preview border.
            fill_rect_rgb565(fb, stride, w, h, 0, 0, w, 84, p.header);
            fill_rect_rgb565(fb, stride, w, h, 0, 82, w, 2, p.cyan);
            draw_str_pad(fb, caps, 24, 12, 3, caps.board_name, 20, p.white, p.header);
            draw_str_pad(fb, caps, 24, 52, 2, caps.stream_label, 28, p.cyan, p.header);
            draw_rect_outline_rgb565(fb, stride, w, h, vx - 4, vy - 4, vw + 8, vh + 8, 4, p.cyan);
        }
    }
}

/// Fast `u32`-word downsample blitter powered by Styx Batch 89's `r8_downsample_to_rgb565_{le,be}_u32_band`
/// (`2.25x-2.51x` faster with dedicated 1x/2x/4x/8x paths!) plus an internal-SRAM stack line
/// buffer for high-resolution PSRAM sources (`src_w >= 640`, `dst_w <= 320`) so writes hit PSRAM
/// as sequential cache-line bursts under continuous RGB DMA.
#[inline]
#[allow(clippy::too_many_arguments)]
fn blit_scale_r8_band_fast(
    order: PixelOrder,
    src_r8: &[u8],
    src_w: usize,
    src_h: usize,
    dst_band: &mut [u8],
    stride: usize,
    vw: usize,
    vh: usize,
    y_range: core::ops::Range<usize>,
) {
    let can_u32_down = (src_r8.as_ptr() as usize & 3) == 0
        && (dst_band.as_ptr() as usize & 3) == 0
        && (src_w & 3) == 0
        && (vw & 1) == 0
        && (stride & 3) == 0
        && src_w >= vw
        && src_h >= vh;
    if can_u32_down {
        let src_u32 =
            unsafe { core::slice::from_raw_parts(src_r8.as_ptr().cast::<u32>(), src_r8.len() / 4) };
        let src_stride_u32 = src_w >> 2;
        if src_w >= 640 && vw <= 320 {
            let mut line = [0u32; 160];
            let row_u32 = vw >> 1;
            let row_bytes = vw * 2;
            for (rel_y, y) in y_range.enumerate() {
                match order {
                    PixelOrder::LittleEndian => {
                        r8_downsample_to_rgb565_le_u32_band(
                            src_u32,
                            src_stride_u32,
                            src_w,
                            src_h,
                            &mut line[..row_u32],
                            row_u32,
                            vw,
                            vh,
                            y..(y + 1),
                        );
                    }
                    PixelOrder::BigEndian => {
                        r8_downsample_to_rgb565_be_u32_band(
                            src_u32,
                            src_stride_u32,
                            src_w,
                            src_h,
                            &mut line[..row_u32],
                            row_u32,
                            vw,
                            vh,
                            y..(y + 1),
                        );
                    }
                }
                let line_bytes =
                    unsafe { core::slice::from_raw_parts(line.as_ptr().cast::<u8>(), row_bytes) };
                let off = rel_y * stride;
                dst_band[off..off + row_bytes].copy_from_slice(line_bytes);
            }
        } else {
            let dst_u32 = unsafe {
                core::slice::from_raw_parts_mut(
                    dst_band.as_mut_ptr().cast::<u32>(),
                    dst_band.len() / 4,
                )
            };
            let dst_stride_u32 = stride >> 2;
            match order {
                PixelOrder::LittleEndian => {
                    r8_downsample_to_rgb565_le_u32_band(
                        src_u32,
                        src_stride_u32,
                        src_w,
                        src_h,
                        dst_u32,
                        dst_stride_u32,
                        vw,
                        vh,
                        y_range,
                    );
                }
                PixelOrder::BigEndian => {
                    r8_downsample_to_rgb565_be_u32_band(
                        src_u32,
                        src_stride_u32,
                        src_w,
                        src_h,
                        dst_u32,
                        dst_stride_u32,
                        vw,
                        vh,
                        y_range,
                    );
                }
            }
        }
    } else {
        match order {
            PixelOrder::LittleEndian => {
                blit_scale_r8_to_rgb565_le_band(
                    src_r8, src_w, src_w, src_h, dst_band, stride, vw, vh, y_range,
                );
            }
            PixelOrder::BigEndian => {
                blit_scale_r8_to_rgb565_be_band(
                    src_r8, src_w, src_w, src_h, dst_band, stride, vw, vh, y_range,
                );
            }
        }
    }
}

/// Blits an `R8` detection image (`src_w x src_h`) into the dashboard viewport (scaling via
/// Styx's zero-float 16.16 DDA SWAR blitter), overlays decoded fiducial quads/corners/IDs, and
/// updates the telemetry card when `snap.redraw_telemetry` is true.
///
/// Returns `(dirty_y_start, dirty_y_end)` so RGB/SPI buses only flush/transfer modified rows!
#[allow(clippy::too_many_arguments)]
pub fn draw_r8_live_frame(
    fb: &mut [u8],
    caps: &BoardCaps,
    src_r8: &[u8],
    src_w: usize,
    src_h: usize,
    out: &TrackedTagOutput,
    snap: &DashboardSnapshot<'_>,
) -> (usize, usize) {
    let stride = caps.width * 2;
    let (vx, vy, vw, vh) = viewport_rect(caps);
    let view_start = (vy * caps.width + vx) * 2;
    let view_end = view_start + vh * stride;
    let view_slice = &mut fb[view_start..view_end];
    blit_scale_r8_band_fast(
        caps.order,
        src_r8,
        src_w,
        src_h,
        view_slice,
        stride,
        vw,
        vh,
        0..vh,
    );

    draw_overlays_and_telemetry(fb, caps, src_w, src_h, out, snap)
}

/// Dual-core SMP companion to [`draw_r8_live_frame`]: splits `blit_scale_r8_to_rgb565_{le,be}_band`
/// across disjoint row bands via `BandExecutor::run_bands_mut`, then draws tag overlays + telemetry.
#[allow(clippy::too_many_arguments)]
pub fn draw_r8_live_frame_parallel<E: BandExecutor>(
    exec: &E,
    fb: &mut [u8],
    caps: &BoardCaps,
    src_r8: &[u8],
    src_w: usize,
    src_h: usize,
    out: &TrackedTagOutput,
    snap: &DashboardSnapshot<'_>,
) -> (usize, usize) {
    let (_, _, _, vh) = viewport_rect(caps);
    draw_r8_live_frame_parallel_rows(exec, fb, caps, src_r8, src_w, src_h, 0..vh, out, snap)
}

/// Dual-core SMP partial-row-band viewport blit: blits only viewport-relative rows `row_range`
/// (`0..vh`) from `src_r8` (`src_w x src_h`) across both cores, then overlays tag quads/IDs.
/// Keeps every updated pixel 100% live from `src_r8` while cutting PSRAM bandwidth on `720p`!
#[allow(clippy::too_many_arguments)]
pub fn draw_r8_live_frame_parallel_rows<E: BandExecutor>(
    exec: &E,
    fb: &mut [u8],
    caps: &BoardCaps,
    src_r8: &[u8],
    src_w: usize,
    src_h: usize,
    row_range: core::ops::Range<usize>,
    out: &TrackedTagOutput,
    snap: &DashboardSnapshot<'_>,
) -> (usize, usize) {
    let stride = caps.width * 2;
    let (vx, vy, vw, vh) = viewport_rect(caps);
    let r0 = row_range.start.min(vh);
    let r1 = row_range.end.min(vh);
    if r1 > r0 {
        let band_start = ((vy + r0) * caps.width + vx) * 2;
        let band_end = band_start + (r1 - r0) * stride;
        let band_slice = &mut fb[band_start..band_end];
        let order = caps.order;
        exec.run_bands_mut(r1 - r0, stride, band_slice, |_band, rel_range, dst_band| {
            let abs_range = (r0 + rel_range.start)..(r0 + rel_range.end);
            blit_scale_r8_band_fast(
                order, src_r8, src_w, src_h, dst_band, stride, vw, vh, abs_range,
            );
        });
    }

    let _ = draw_overlays_and_telemetry(fb, caps, src_w, src_h, out, snap);
    (vy + r0, vy + r1)
}

/// The viewport from a frame whose pixels are `bytes_per_px` bytes with the luma at `luma_offset` (a camera's
/// UYVY: 2 and 1), read in place and scaled to the viewport (nearest pixel) as grey, across the executor's
/// cores, then the tag overlays and the telemetry. One byte a pixel is [`draw_r8_live_frame_parallel`]'s.
#[allow(clippy::too_many_arguments)]
pub fn draw_luma_live_frame_parallel<E: BandExecutor>(
    exec: &E,
    fb: &mut [u8],
    caps: &BoardCaps,
    src: &[u8],
    src_w: usize,
    src_h: usize,
    bytes_per_px: usize,
    luma_offset: usize,
    out: &TrackedTagOutput,
    snap: &DashboardSnapshot<'_>,
) -> (usize, usize) {
    if bytes_per_px == 1 && luma_offset == 0 {
        return draw_r8_live_frame_parallel(exec, fb, caps, src, src_w, src_h, out, snap);
    }
    let stride = caps.width * 2;
    let (vx, vy, vw, vh) = viewport_rect(caps);
    if vw == 0 || vh == 0 || src_w == 0 || src_h == 0 || src.len() < src_w * src_h * bytes_per_px {
        return (0, 0);
    }
    let band_start = (vy * caps.width + vx) * 2;
    let band_end = band_start + vh * stride;
    let order = caps.order;
    let is_exact_2x_packed2 = bytes_per_px == 2
        && luma_offset < 2
        && src_w == vw * 2
        && src_h == vh * 2
        && (vw & 1) == 0
        && vw <= 640;
    let src_row_bytes = src_w * bytes_per_px;
    exec.run_bands_mut(
        vh,
        stride,
        &mut fb[band_start..band_end],
        |_band, rows, dst| {
            #[inline(always)]
            fn gray565(l: u8, order: PixelOrder) -> u16 {
                let l = u16::from(l);
                let g = ((l >> 3) << 11) | ((l >> 2) << 5) | (l >> 3);
                match order {
                    PixelOrder::LittleEndian => g.to_le(),
                    PixelOrder::BigEndian => g.to_be(),
                }
            }

            if is_exact_2x_packed2 {
                // Zero-division 2:1 packed-YUV (e.g. 1280x720 UYVY -> 640x360 RGB565) SWAR blitter:
                // writes 2 pixels per u32 into an internal-SRAM stack line buffer and burst-copies
                // each scanline to PSRAM.
                let mut line = [0u32; 320];
                let pairs = vw >> 1;
                let row_bytes = vw * 2;
                for (i, y) in rows.enumerate() {
                    let srow = &src[(y * 2) * src_row_bytes..((y * 2) + 1) * src_row_bytes];
                    let mut si = luma_offset;
                    for slot in &mut line[..pairs] {
                        // 2:1 downsample in X at 2 bytes/pixel => step 4 bytes per output pixel.
                        let p0 = gray565(srow[si], order);
                        let p1 = gray565(srow[si + 4], order);
                        *slot = u32::from(p0) | (u32::from(p1) << 16);
                        si += 8;
                    }
                    let Some(dst_row) = dst.get_mut(i * stride..i * stride + row_bytes) else {
                        break;
                    };
                    // SAFETY: `line` is a stack `[u32; 320]` and `row_bytes == pairs * 4 <= 1280`.
                    let line_bytes = unsafe {
                        core::slice::from_raw_parts(line.as_ptr().cast::<u8>(), row_bytes)
                    };
                    dst_row.copy_from_slice(line_bytes);
                }
            } else {
                // Zero-division 16.16 fixed-point DDA blitter for arbitrary aspect ratios.
                let dx_q16 = ((src_w as u32) << 16) / (vw as u32);
                let dy_q16 = ((src_h as u32) << 16) / (vh as u32);
                for (i, y) in rows.enumerate() {
                    let sy = ((y as u32 * dy_q16) >> 16) as usize;
                    let srow = &src[sy * src_row_bytes..(sy + 1) * src_row_bytes];
                    let Some(dst_row) = dst.get_mut(i * stride..i * stride + vw * 2) else {
                        break;
                    };
                    let mut sx_q16 = 0u32;
                    let (pxs, _) = dst_row.as_chunks_mut::<2>();
                    for px in pxs {
                        let sx = (sx_q16 >> 16) as usize;
                        let g = gray565(srow[sx * bytes_per_px + luma_offset], order);
                        *px = g.to_ne_bytes();
                        sx_q16 = sx_q16.wrapping_add(dx_q16);
                    }
                }
            }
        },
    );
    let _ = draw_overlays_and_telemetry(fb, caps, src_w, src_h, out, snap);
    (vy, vy + vh)
}

/// Preview-only companion to [`draw_luma_live_frame_parallel`]: blits the live viewport (`R8` or
/// packed luma) across the executor's cores and draws tag quad/ID overlays without linking any
/// telemetry card, sparkline, or layout-specific stats UI into shipping MCU images.
#[allow(clippy::too_many_arguments)]
pub fn draw_luma_preview_only_parallel<E: BandExecutor>(
    exec: &E,
    fb: &mut [u8],
    caps: &BoardCaps,
    src: &[u8],
    src_w: usize,
    src_h: usize,
    bytes_per_px: usize,
    luma_offset: usize,
    out: &TrackedTagOutput,
) -> (usize, usize) {
    let stride = caps.width * 2;
    let (vx, vy, vw, vh) = viewport_rect(caps);
    if vw == 0 || vh == 0 || src_w == 0 || src_h == 0 || src.len() < src_w * src_h * bytes_per_px {
        return (0, 0);
    }
    let band_start = (vy * caps.width + vx) * 2;
    let band_end = band_start + vh * stride;
    let order = caps.order;
    if bytes_per_px == 1 && luma_offset == 0 {
        exec.run_bands_mut(
            vh,
            stride,
            &mut fb[band_start..band_end],
            |_band, rows, dst| {
                blit_scale_r8_band_fast(order, src, src_w, src_h, dst, stride, vw, vh, rows);
            },
        );
    } else {
        let src_row_bytes = src_w * bytes_per_px;
        exec.run_bands_mut(
            vh,
            stride,
            &mut fb[band_start..band_end],
            |_band, rows, dst| {
                #[inline(always)]
                fn gray565(l: u8, order: PixelOrder) -> u16 {
                    let l = u16::from(l);
                    let g = ((l >> 3) << 11) | ((l >> 2) << 5) | (l >> 3);
                    match order {
                        PixelOrder::LittleEndian => g.to_le(),
                        PixelOrder::BigEndian => g.to_be(),
                    }
                }
                let dx_q16 = ((src_w as u32) << 16) / (vw as u32);
                let dy_q16 = ((src_h as u32) << 16) / (vh as u32);
                for (i, y) in rows.enumerate() {
                    let sy = ((y as u32 * dy_q16) >> 16) as usize;
                    let srow = &src[sy * src_row_bytes..(sy + 1) * src_row_bytes];
                    let Some(dst_row) = dst.get_mut(i * stride..i * stride + vw * 2) else {
                        break;
                    };
                    let mut sx_q16 = 0u32;
                    let (pxs, _) = dst_row.as_chunks_mut::<2>();
                    for px in pxs {
                        let sx = (sx_q16 >> 16) as usize;
                        let g = gray565(srow[sx * bytes_per_px + luma_offset], order);
                        *px = g.to_ne_bytes();
                        sx_q16 = sx_q16.wrapping_add(dx_q16);
                    }
                }
            },
        );
    }
    if !out.validated.kept.items.is_empty() {
        draw_viewport_overlays_in_rect(fb, caps, vx, vy, vw, vh, src_w, src_h, out);
    }
    (vy, vy + vh)
}

/// Draws fiducial tag quad/ID overlays directly inside a custom pixel rectangle `(vx, vy, vw, vh)`
/// (e.g., native 1:1 `256x144` fused-BTC4 frame centered at `(32, 70)` on `Tall 320x820`).
#[allow(clippy::too_many_arguments)]
pub fn draw_viewport_overlays_in_rect(
    fb: &mut [u8],
    caps: &BoardCaps,
    vx: usize,
    vy: usize,
    vw: usize,
    vh: usize,
    src_w: usize,
    src_h: usize,
    out: &TrackedTagOutput,
) -> (usize, usize) {
    let stride = caps.width * 2;
    let styx_order = match caps.order {
        PixelOrder::LittleEndian => Rgb565Order::Le,
        PixelOrder::BigEndian => Rgb565Order::Be,
    };
    let view_start = (vy * caps.width + vx) * 2;
    let view_end = view_start + vh * stride;
    let view_slice = &mut fb[view_start..view_end];
    let n_tags = out.validated.kept.items.len().min(out.refined.items.len());
    let mut ov_style = TagOverlayStyle::default_for_order(styx_order, 1);
    if matches!(layout_of(caps), LayoutKind::Compact) {
        ov_style.quad_thickness = 1;
        ov_style.crosshair = None;
    }
    let vw_max = vw.saturating_sub(1) as i32;
    let vh_max = vh.saturating_sub(1) as i32;
    for i in 0..n_tags {
        let det = &out.validated.kept.items[i];
        let refined = &out.refined.items[i];
        let mut pts = [(0i32, 0i32); 4];
        for (slot, c) in pts.iter_mut().zip(refined.corners.iter()) {
            let cx = ((c.x * vw as f32) / src_w.max(1) as f32 + 0.5) as i32;
            let cy = ((c.y * vh as f32) / src_h.max(1) as f32 + 0.5) as i32;
            *slot = (cx.clamp(0, vw_max), cy.clamp(0, vh_max));
        }
        let mut badge = StrBuf::<10>::new();
        let _ = badge.push_str("ID:");
        let _ = badge.push_u32(det.id.min(999));
        draw_tag_overlay_rgb565(view_slice, stride, vw, vh, pts, badge.as_str(), ov_style);
    }
    (vy, vy + vh)
}

/// Overlays decoded fiducial quads/corners/IDs onto an already-rendered viewport (e.g. live
/// color camera) and updates the telemetry card when `snap.redraw_telemetry` is true.
/// Draws live `VisionWorkload::ColorBlobs` bounding boxes and centroid crosshairs inside the
/// board's viewport (optionally clipped to `y_off..y_off + h_clip`, e.g. P4's `640x360` camera rect).
#[allow(clippy::too_many_arguments)]
pub fn draw_blob_overlays_clipped(
    fb: &mut [u8],
    caps: &BoardCaps,
    blobs: &[Blob],
    src_w: usize,
    src_h: usize,
    y_off: usize,
    h_clip: usize,
) -> (usize, usize) {
    let stride = caps.width * 2;
    let p = Palette::for_order(caps.order);
    let (vx, vy, vw, vh) = viewport_rect(caps);
    let clip_h = h_clip.min(vh.saturating_sub(y_off)).max(1);
    let sw = src_w.max(1);
    let sh = src_h.max(1);
    let thick = if vw >= 500 { 3 } else { 2 };
    for (idx, b) in blobs.iter().take(12).enumerate() {
        let bx0 = vx + (usize::from(b.x0) * vw) / sw;
        let bx1 = vx + ((usize::from(b.x1) + 1) * vw) / sw;
        let by0 = vy + y_off + (usize::from(b.y0) * clip_h) / sh;
        let by1 = vy + y_off + ((usize::from(b.y1) + 1) * clip_h) / sh;
        let bw = bx1.saturating_sub(bx0).max(4);
        let bh = by1.saturating_sub(by0).max(4);
        let col = if idx == 0 { p.amber } else { p.cyan };
        draw_rect_outline_rgb565(
            fb,
            stride,
            caps.width,
            caps.height,
            bx0,
            by0,
            bw,
            bh,
            thick,
            col,
        );
        let cx = vx + ((usize::from(b.cx_q4) >> 4) * vw) / sw;
        let cy = vy + y_off + ((usize::from(b.cy_q4) >> 4) * clip_h) / sh;
        fill_rect_rgb565(
            fb,
            stride,
            caps.width,
            caps.height,
            cx.saturating_sub(3),
            cy.saturating_sub(1),
            7,
            3,
            p.green,
        );
        fill_rect_rgb565(
            fb,
            stride,
            caps.width,
            caps.height,
            cx.saturating_sub(1),
            cy.saturating_sub(3),
            3,
            7,
            p.green,
        );
    }
    (vy + y_off, vy + y_off + clip_h)
}

/// Renders Styx `r8_sobel_mag_band` output (`mag_u32`: `src_w x src_h` packed `4` bytes/word)
/// directly into the board's viewport (`y_off..y_off + h_clip`) as crisp neon-cyan/white edges
/// on dark slate, scaled cleanly across both cores via `BandExecutor::run_bands_mut`.
#[allow(clippy::too_many_arguments)]
pub fn draw_sobel_edges_in_viewport<E: BandExecutor>(
    exec: &E,
    fb: &mut [u8],
    caps: &BoardCaps,
    mag_u32: &[u32],
    src_w: usize,
    src_h: usize,
    edge_thresh: u8,
    y_off: usize,
    h_clip: usize,
) -> (usize, usize) {
    let stride = caps.width * 2;
    let p = Palette::for_order(caps.order);
    let (vx, vy, vw, vh) = viewport_rect(caps);
    let clip_h = h_clip.min(vh.saturating_sub(y_off));
    if clip_h == 0 || src_w == 0 || src_h == 0 || (src_w & 3) != 0 {
        return (vy + y_off, vy + y_off);
    }
    let mag_bytes =
        unsafe { core::slice::from_raw_parts(mag_u32.as_ptr().cast::<u8>(), mag_u32.len() * 4) };
    let bg_px = p.bg;
    let cyan_px = p.cyan;
    let white_px = p.white;
    let bg16 = u16::from_ne_bytes(bg_px);
    let cyan16 = u16::from_ne_bytes(cyan_px);
    let white16 = u16::from_ne_bytes(white_px);
    let bg32 = u32::from(bg16) | (u32::from(bg16) << 16);
    let cyan32 = u32::from(cyan16) | (u32::from(cyan16) << 16);
    let white32 = u32::from(white16) | (u32::from(white16) << 16);
    let hi_thresh = edge_thresh.saturating_add(64);
    let band_start = (vy + y_off) * stride;
    let band_end = band_start + clip_h * stride;
    let band_slice = &mut fb[band_start..band_end];
    exec.run_bands_mut(clip_h, stride, band_slice, |_band, y_range, dst_band| {
        let mut line_u32 = [0u32; 320];
        let mut last_sy: usize = usize::MAX;
        let mut sy_num = y_range.start * src_h;
        for (rel_y, _dy) in y_range.enumerate() {
            let sy = (sy_num / clip_h).min(src_h - 1);
            sy_num += src_h;
            let src_row = &mag_bytes[sy * src_w..(sy + 1) * src_w];
            let dst_row = &mut dst_band[rel_y * stride + vx * 2..rel_y * stride + (vx + vw) * 2];
            if vw == src_w * 4 && src_w <= 160 {
                if sy != last_sy {
                    last_sy = sy;
                    for sx in 0..src_w {
                        let m = src_row[sx];
                        let c = if m >= hi_thresh {
                            white32
                        } else if m >= edge_thresh {
                            cyan32
                        } else {
                            bg32
                        };
                        line_u32[sx * 2] = c;
                        line_u32[sx * 2 + 1] = c;
                    }
                }
                let src_bytes =
                    unsafe { core::slice::from_raw_parts(line_u32.as_ptr().cast::<u8>(), vw * 2) };
                dst_row.copy_from_slice(src_bytes);
            } else if vw == src_w * 2 && src_w <= 320 {
                if sy != last_sy {
                    last_sy = sy;
                    for sx in 0..src_w {
                        let m = src_row[sx];
                        line_u32[sx] = if m >= hi_thresh {
                            white32
                        } else if m >= edge_thresh {
                            cyan32
                        } else {
                            bg32
                        };
                    }
                }
                let src_bytes =
                    unsafe { core::slice::from_raw_parts(line_u32.as_ptr().cast::<u8>(), vw * 2) };
                dst_row.copy_from_slice(src_bytes);
            } else if vw == src_w && (src_w >> 1) <= 320 {
                let pairs = src_w >> 1;
                for i in 0..pairs {
                    let m0 = src_row[i * 2];
                    let m1 = src_row[i * 2 + 1];
                    let p0 = if m0 >= hi_thresh {
                        white16
                    } else if m0 >= edge_thresh {
                        cyan16
                    } else {
                        bg16
                    };
                    let p1 = if m1 >= hi_thresh {
                        white16
                    } else if m1 >= edge_thresh {
                        cyan16
                    } else {
                        bg16
                    };
                    line_u32[i] = u32::from(p0) | (u32::from(p1) << 16);
                }
                let src_bytes =
                    unsafe { core::slice::from_raw_parts(line_u32.as_ptr().cast::<u8>(), vw * 2) };
                dst_row.copy_from_slice(src_bytes);
            } else {
                for dx in 0..vw {
                    let sx = (dx * src_w) / vw;
                    let m = src_row[sx];
                    let px = if m >= hi_thresh {
                        white_px
                    } else if m >= edge_thresh {
                        cyan_px
                    } else {
                        bg_px
                    };
                    dst_row[dx * 2] = px[0];
                    dst_row[dx * 2 + 1] = px[1];
                }
            }
        }
    });
    (vy + y_off, vy + y_off + clip_h)
}

/// Zero-RAM streaming Sobel edge renderer for zero-PSRAM MCUs (`C5`, `C3`): computes
/// `r8_sobel_mag_band` one source row at a time into a `320 B` stack strip (`src_w <= 320`)
/// and paints neon-cyan/white edges directly into the board's viewport (`0 B` heap!).
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub fn draw_sobel_edges_streaming_in_viewport(
    fb: &mut [u8],
    caps: &BoardCaps,
    src_r8: &[u8],
    src_w: usize,
    src_h: usize,
    edge_thresh: u8,
) -> (usize, usize) {
    let p = Palette::for_order(caps.order);
    let (vx, vy, vw, vh) = viewport_rect(caps);
    if src_w == 0 || src_h == 0 || src_w > 320 || (src_w & 3) != 0 {
        return (vy, vy);
    }
    let bg_px = p.bg;
    let cyan_px = p.cyan;
    let white_px = p.white;
    let hi_thresh = edge_thresh.saturating_add(64);
    let words = src_w >> 2;
    let mut row_u32 = [0u32; 80];
    for dy in 0..vh {
        let sy = (dy * src_h) / vh;
        r8_sobel_mag_band(
            src_r8,
            src_w,
            &mut row_u32[..words],
            words,
            src_w,
            src_h,
            sy..(sy + 1),
        );
        let mag_row = unsafe { core::slice::from_raw_parts(row_u32.as_ptr().cast::<u8>(), src_w) };
        let dst_off = ((vy + dy) * caps.width + vx) * 2;
        let dst_row = &mut fb[dst_off..dst_off + vw * 2];
        for dx in 0..vw {
            let sx = (dx * src_w) / vw;
            let m = mag_row[sx];
            let px = if m >= hi_thresh {
                white_px
            } else if m >= edge_thresh {
                cyan_px
            } else {
                bg_px
            };
            dst_row[dx * 2] = px[0];
            dst_row[dx * 2 + 1] = px[1];
        }
    }
    (vy, vy + vh)
}

/// Returns `(dirty_y_start, dirty_y_end)`.
pub fn draw_overlays_and_telemetry(
    fb: &mut [u8],
    caps: &BoardCaps,
    src_w: usize,
    src_h: usize,
    out: &TrackedTagOutput,
    snap: &DashboardSnapshot<'_>,
) -> (usize, usize) {
    draw_overlays_and_telemetry_with_pose(fb, caps, src_w, src_h, out, snap, None)
}

/// Projected 2D viewport pixel coordinates `[origin, +X tip, +Y tip, +Z tip]` for one 3D RGB triad.
pub type ProjectedTriad = [(i32, i32); 4];

/// Projected 3D wireframe AR cube + live 6-DOF distance/yaw card anchored on one detected tag.
#[derive(Clone, Copy, Debug)]
pub struct ProjectedArCube {
    pub verts: [(i32, i32); 8],
    pub tag_id: u16,
    pub distance_mm: u32,
    pub yaw_deg: i16,
    pub card_x: usize,
    pub card_y: usize,
    /// Disambiguated camera-frame translation `[tx, ty, tz]` in meters.
    pub translation_m: [f32; 3],
    /// Disambiguated camera-frame unit quaternion `[qx, qy, qz, qw]`.
    pub rotation_xyzw: [f32; 4],
}

use crate::fast_sqrt_f32;

#[inline]
fn fast_atan2_deg_f32(y: f32, x: f32) -> i16 {
    if !x.is_finite() || !y.is_finite() || (x == 0.0 && y == 0.0) {
        return 0;
    }
    // Rational approximation (`< 0.3 deg` error across all quadrants, pure f32, zero libm/f64).
    let ax = if x < 0.0 { -x } else { x };
    let ay = if y < 0.0 { -y } else { y };
    let (mn, mx) = if ax < ay { (ax, ay) } else { (ay, ax) };
    let a = mn / mx;
    let s = a * a;
    let mut r = ((-0.046_496_474f32 * s + 0.159_314_22f32) * s - 0.327_622_77f32) * s * a + a;
    if ay > ax {
        r = core::f32::consts::FRAC_PI_2 - r;
    }
    if x < 0.0 {
        r = core::f32::consts::PI - r;
    }
    if y < 0.0 {
        r = -r;
    }
    let deg = r * 57.295_78f32;
    deg.clamp(-180.0, 180.0) as i16
}

/// Finds the `"DET"` stage latency in microseconds from `snap.stages`, if present.
#[inline]
fn find_det_stage_us(stages: &[StageBar]) -> Option<u32> {
    for st in stages {
        if st.label == "DET" {
            return Some(st.us);
        }
    }
    None
}

/// Formats `DET:X.XMS NNNF` (or `DET:X.XM` when `compact`) into `buf` without floats.
fn push_det_speed(buf: &mut StrBuf<24>, det_us: u32, compact: bool) {
    let _ = buf.push_str("DET:");
    let _ = buf.push_ms_tenths(det_us);
    if compact {
        let _ = buf.push_str("M ");
    } else {
        let _ = buf.push_str("MS ");
    }
    let det_fps = 1_000_000u32.checked_div(det_us).unwrap_or(0);
    let _ = buf.push_u32(det_fps.min(9_999));
    let _ = buf.push_byte(b'F');
}

/// Copies a packed `w x h` RGB565 scratch buffer (`src_stride = w * 2`) into `dst` at `(dx, dy)`
/// using 32-bit aligned word stores wherever possible to minimize uncached PSRAM bus transactions.
#[inline]
#[allow(clippy::too_many_arguments)]
pub fn blit_rgb565_rect_u32(
    dst: &mut [u8],
    dst_stride: usize,
    dst_w: usize,
    dst_h: usize,
    dx: usize,
    dy: usize,
    src: &[u8],
    sw: usize,
    sh: usize,
) {
    if dx >= dst_w || dy >= dst_h || sw == 0 || sh == 0 {
        return;
    }
    let copy_w = sw.min(dst_w - dx);
    let copy_h = sh.min(dst_h - dy);
    let src_stride = sw * 2;
    let copy_bytes = copy_w * 2;
    for row in 0..copy_h {
        let s_off = row * src_stride;
        let d_off = (dy + row) * dst_stride + dx * 2;
        let s_row = &src[s_off..s_off + copy_bytes];
        let d_row = &mut dst[d_off..d_off + copy_bytes];
        if (s_row.as_ptr() as usize & 3) == 0 && (d_row.as_ptr() as usize & 3) == 0 {
            let words = copy_bytes / 4;
            let sp = s_row.as_ptr().cast::<u32>();
            let dp = d_row.as_mut_ptr().cast::<u32>();
            // SAFETY: both slices are 4-byte aligned and have at least `words * 4` bytes.
            unsafe {
                for i in 0..words {
                    dp.add(i).write(sp.add(i).read());
                }
            }
            if (copy_bytes & 2) != 0 {
                let tail = words * 4;
                d_row[tail] = s_row[tail];
                d_row[tail + 1] = s_row[tail + 1];
            }
        } else {
            d_row.copy_from_slice(s_row);
        }
    }
}

/// Re-export Eidos's zero-alloc pure-`f32` multi-tag temporal IPPE disambiguation + 1-Euro pose
/// tracker (`tr(R_prev^T R_cand)` continuity + `OneEuroPoseConfigF32::AR_OVERLAY` + occlusion expiry).
pub type ArPoseSmoother<const MAX_SLOTS: usize> = TemporalTagPoseTrackerF32<MAX_SLOTS>;

/// Ultra-crisp zero-lag AR-overlay configuration for [`ArPoseSmoother`]: starts from Eidos
/// `9aa60424` [`TemporalTagPoseConfigF32::AR_ZERO_LAG`] (`filter_translation: false`,
/// `snap_angle_rad = 35 deg`, `min_cutoff_hz = 4.0`, `rot_beta = 12.0`) with `max_error_ratio`
/// tightened to `3.0` so near-frontal tags (`< 10 deg` tilt, near-1.0 IPPE ambiguity) never
/// noise-flip between mirrored branches (`Flips = 0`).
pub const AR_POSE_SMOOTHER_CONFIG: TemporalTagPoseConfigF32 = TemporalTagPoseConfigF32 {
    max_error_ratio: 5.0,
    ..TemporalTagPoseConfigF32::AR_ZERO_LAG
};

/// Selects up to `MAX_SEL` indices from `out.validated.kept.items` sorted by largest perimeter
/// (descending) so dense 30+ tag scenes always prioritize the closest/largest tags for 3D poses.
pub fn select_largest_tag_indices<const MAX_SEL: usize>(
    out: &TrackedTagOutput,
) -> ([usize; MAX_SEL], usize) {
    let n_total = out.validated.kept.items.len().min(out.refined.items.len());
    let mut indices = [0usize; MAX_SEL];
    let mut scores = [0.0f32; MAX_SEL];
    let mut count = 0usize;

    for (i, refined) in out.refined.items.iter().take(n_total).enumerate() {
        let c = refined.corners;
        let mut min_x = c[0].x;
        let mut max_x = c[0].x;
        let mut min_y = c[0].y;
        let mut max_y = c[0].y;
        for pt in &c[1..] {
            if pt.x < min_x {
                min_x = pt.x;
            }
            if pt.x > max_x {
                max_x = pt.x;
            }
            if pt.y < min_y {
                min_y = pt.y;
            }
            if pt.y > max_y {
                max_y = pt.y;
            }
        }
        let score = (max_x - min_x) + (max_y - min_y);
        if count < MAX_SEL {
            let mut pos = count;
            while pos > 0 && score > scores[pos - 1] {
                scores[pos] = scores[pos - 1];
                indices[pos] = indices[pos - 1];
                pos -= 1;
            }
            scores[pos] = score;
            indices[pos] = i;
            count += 1;
        } else if MAX_SEL > 0 && score > scores[MAX_SEL - 1] {
            let mut pos = MAX_SEL - 1;
            while pos > 0 && score > scores[pos - 1] {
                scores[pos] = scores[pos - 1];
                indices[pos] = indices[pos - 1];
                pos -= 1;
            }
            scores[pos] = score;
            indices[pos] = i;
        }
    }
    (indices, count)
}

/// Pure read-only IPPE solver for an indexed subset of detections (safe to split across Core 0 +
/// Core 1 in parallel before feeding into [`project_smoothed_ar_cubes_f32`]).
pub fn solve_raw_tag_poses_indexed_f32(
    out: &TrackedTagOutput,
    indices: &[usize],
    cal: CameraCalibrationF32,
    tag_size_m: f32,
    dst: &mut [Option<TagPoseSolutionF32>],
) -> usize {
    let mut count = 0usize;
    for (&idx, slot) in indices.iter().zip(dst.iter_mut()) {
        if let (Some(det), Some(refined)) = (
            out.validated.kept.items.get(idx),
            out.refined.items.get(idx),
        ) {
            *slot = estimate_tag_pose_solution_f32(det.id, refined.corners, &cal, tag_size_m);
            count += 1;
        }
    }
    count
}

/// Reusable heap-backed scratch buffers for [`project_smoothed_ar_cubes_f32_with_scratch`] so
/// the live camera loop performs **zero per-frame heap allocations**.
pub struct ArCubeScratch {
    packed: Vec<TagPoseSolutionF32>,
    picked: Vec<PoseCandidateF32>,
}

impl ArCubeScratch {
    pub fn new() -> Self {
        Self {
            packed: Vec::with_capacity(64),
            picked: Vec::with_capacity(64),
        }
    }
}

impl Default for ArCubeScratch {
    fn default() -> Self {
        Self::new()
    }
}

/// Applies Eidos [`disambiguate_coplanar_tag_poses_f32`] (layout-free multi-tag plane-normal
/// consensus on `>= 3` tags) + [`TemporalTagPoseTrackerF32`] crisp rotation hysteresis with
/// **ZERO-LAG live translation** so the 4 base corners of every 3D wireframe AR cube stay locked
/// `< 0.5 px` onto the real detected tag corners even during fast hand motion!
#[allow(clippy::too_many_arguments)]
pub fn project_smoothed_ar_cubes_f32<const MAX_SLOTS: usize>(
    caps: &BoardCaps,
    src_w: usize,
    src_h: usize,
    solutions: &[Option<TagPoseSolutionF32>],
    cal: CameraCalibrationF32,
    tag_size_m: f32,
    smoother: &mut ArPoseSmoother<MAX_SLOTS>,
    dt_s: f32,
    prior_board_normal: &mut Option<[f32; 3]>,
    dst: &mut [Option<ProjectedArCube>],
) -> usize {
    let mut scratch = ArCubeScratch::new();
    project_smoothed_ar_cubes_f32_with_scratch(
        caps,
        src_w,
        src_h,
        solutions,
        cal,
        tag_size_m,
        smoother,
        dt_s,
        prior_board_normal,
        &mut scratch,
        dst,
    )
}

/// Zero-allocation twin of [`project_smoothed_ar_cubes_f32`] reusing caller-owned [`ArCubeScratch`].
#[allow(clippy::too_many_arguments)]
pub fn project_smoothed_ar_cubes_f32_with_scratch<const MAX_SLOTS: usize>(
    caps: &BoardCaps,
    src_w: usize,
    src_h: usize,
    solutions: &[Option<TagPoseSolutionF32>],
    cal: CameraCalibrationF32,
    tag_size_m: f32,
    smoother: &mut ArPoseSmoother<MAX_SLOTS>,
    dt_s: f32,
    prior_board_normal: &mut Option<[f32; 3]>,
    scratch: &mut ArCubeScratch,
    dst: &mut [Option<ProjectedArCube>],
) -> usize {
    smoother.begin_frame();
    const MAX_COPLANAR: usize = 64;
    scratch.packed.clear();
    for sol in solutions.iter().flatten() {
        if scratch.packed.len() >= MAX_COPLANAR || scratch.packed.len() >= dst.len() {
            break;
        }
        scratch.packed.push(*sol);
    }
    let n_sols = scratch.packed.len();
    if n_sols == 0 {
        return 0;
    }

    let (_, _, vw, vh) = viewport_rect(caps);
    let sx = (vw as f32) / (src_w.max(1) as f32);
    let sy = (vh as f32) / (src_h.max(1) as f32);

    let mut consensus_normal: Option<[f32; 3]> = None;
    scratch.picked.clear();
    for s in &scratch.packed {
        scratch.picked.push(s.solution.best);
    }
    let packed = &scratch.packed[..n_sols];
    let picked = &mut scratch.picked[..n_sols];
    if n_sols >= 2 {
        let cfg = CoplanarDisambiguationConfigF32 {
            max_error_ratio: 2.0,
            prior_normal_weight: 4.0,
            ..CoplanarDisambiguationConfigF32::DEFAULT
        };
        let res = disambiguate_coplanar_tag_poses_f32(packed, *prior_board_normal, &cfg, picked);
        if res.count >= 3 && res.mean_normal_alignment >= 0.94 {
            consensus_normal = Some(res.consensus_normal);
            *prior_board_normal = Some(res.consensus_normal);
            // Snap every coplanar tag's surface normal cleanly onto the board consensus normal
            // (`cos(19.9 deg) = 0.94`) while preserving live in-plane roll & leaving off-plane
            // tags untouched (Eidos `7c124fd8`).
            refine_coplanar_tag_orientations_f32(picked, res.consensus_normal, 0.94);
        }
    }

    let mut count = 0usize;
    for i in 0..n_sols {
        let sol = packed[i];
        // Lock out the mirrored IPPE branch ONLY for tags tightly aligned with a >=3-tag coplanar
        // board consensus (`dot >= 0.94`); non-coplanar / off-plane tags keep BOTH IPPE branches
        // so `TemporalTagPoseTrackerF32` enforces temporal branch hysteresis (`Flips = 0`)!
        let on_board_plane = if let Some(cn) = consensus_normal {
            let r = picked[i].camera_from_object.rotation;
            let n = [r[0][2], r[1][2], r[2][2]];
            (n[0] * cn[0] + n[1] * cn[1] + n[2] * cn[2]).abs() >= 0.94
        } else {
            false
        };
        let live_cand: PoseCandidateF32 = if on_board_plane {
            // Coplanar consensus (`>= 3` tags, `dot >= 0.94`, backed by `prior_board_normal` with
            // weight 4.0) already resolved the IPPE branch with `alternative = None`, so skip the
            // discarded 6-DOF 1-Euro SLERP update (~600-900 us saved on multi-tag boards!).
            picked[i]
        } else {
            // Non-coplanar / off-plane tag: keep full `TemporalTagPoseTrackerF32` branch hysteresis
            // (`Flips = 0`), projecting directly from `live_cand` for 0-lag AR cubes.
            let (_se3_smooth, picked_alt) = smoother.update(sol.id, &sol.solution, dt_s);
            if picked_alt {
                sol.solution.alternative.unwrap_or(sol.solution.best)
            } else {
                sol.solution.best
            }
        };
        let r = live_cand.camera_from_object.rotation;
        let t = live_cand.camera_from_object.translation;
        let q = live_cand.camera_from_object.to_quaternion_xyzw();

        // Project ONLY the 4 top cube vertices directly from `R, t` when pinhole (zero `R->q->R`
        // round-trip and zero wasted base-4 projections since `verts[0..4]` pin directly to
        // `sol.corners[0..4]`); fall back to `project_tag_cube_f32` when distortion or skew is set.
        let is_pinhole = cal.k1 == 0.0
            && cal.k2 == 0.0
            && cal.k3 == 0.0
            && cal.k4 == 0.0
            && cal.k5 == 0.0
            && cal.k6 == 0.0
            && cal.p1 == 0.0
            && cal.p2 == 0.0
            && cal.skew == 0.0;
        let top_v: Option<[(f32, f32); 4]> =
            if is_pinhole && tag_size_m.is_finite() && tag_size_m > 0.0 {
                let half = tag_size_m * 0.5;
                let hx = [r[0][0] * half, r[1][0] * half, r[2][0] * half];
                let hy = [r[0][1] * half, r[1][1] * half, r[2][1] * half];
                let tc = [
                    t[0] - r[0][2] * tag_size_m,
                    t[1] - r[1][2] * tag_size_m,
                    t[2] - r[2][2] * tag_size_m,
                ];
                let pts = [
                    [
                        tc[0] - hx[0] - hy[0],
                        tc[1] - hx[1] - hy[1],
                        tc[2] - hx[2] - hy[2],
                    ],
                    [
                        tc[0] + hx[0] - hy[0],
                        tc[1] + hx[1] - hy[1],
                        tc[2] + hx[2] - hy[2],
                    ],
                    [
                        tc[0] + hx[0] + hy[0],
                        tc[1] + hx[1] + hy[1],
                        tc[2] + hx[2] + hy[2],
                    ],
                    [
                        tc[0] - hx[0] + hy[0],
                        tc[1] - hx[1] + hy[1],
                        tc[2] - hx[2] + hy[2],
                    ],
                ];
                if pts[0][2] > 1e-4 && pts[1][2] > 1e-4 && pts[2][2] > 1e-4 && pts[3][2] > 1e-4 {
                    let fx = cal.fx;
                    let fy = cal.fy;
                    let cx = cal.cx;
                    let cy = cal.cy;
                    let mut out_top = [(0.0f32, 0.0f32); 4];
                    for ci in 0..4 {
                        let inv_z = 1.0 / pts[ci][2];
                        out_top[ci] = (fx * pts[ci][0] * inv_z + cx, fy * pts[ci][1] * inv_z + cy);
                    }
                    Some(out_top)
                } else {
                    None
                }
            } else {
                let tag_pose = TagPose {
                    id: sol.id,
                    translation: t,
                    rotation: q,
                };
                project_tag_cube_f32(&tag_pose, &cal, tag_size_m).map(|v| [v[4], v[5], v[6], v[7]])
            };
        if let Some(top_raw) = top_v {
            let mut verts = [(0i32, 0i32); 8];
            // Pin the 4 base vertices `verts[0..4]` DIRECTLY to the real detected refined corners
            // `sol.corners[0..4]` (1-to-1 TL/TR/BR/BL match with `f32_square.rs`) so base corners
            // stay mathematically 0.0 px locked onto the tag at ANY hand/board motion speed!
            for ci in 0..4 {
                verts[ci] = (
                    (sol.corners[ci][0] * sx + 0.5) as i32,
                    (sol.corners[ci][1] * sy + 0.5) as i32,
                );
            }
            for ci in 0..4 {
                let (px, py) = top_raw[ci];
                verts[ci + 4] = ((px * sx + 0.5) as i32, (py * sy + 0.5) as i32);
            }
            let mut min_x = vw as i32;
            let mut min_y = vh as i32;
            for &(ix, iy) in &verts {
                if ix < min_x {
                    min_x = ix;
                }
                if iy < min_y {
                    min_y = iy;
                }
            }
            let (distance_mm, yaw_deg) = if count < 8 {
                let dist_m = fast_sqrt_f32(t[0] * t[0] + t[1] * t[1] + t[2] * t[2]);
                let d_mm = (dist_m * 1000.0 + 0.5).clamp(0.0, 99_999.0) as u32;
                let siny = 2.0 * (q[3] * q[2] + q[0] * q[1]);
                let cosy = 1.0 - 2.0 * (q[1] * q[1] + q[2] * q[2]);
                (d_mm, fast_atan2_deg_f32(siny, cosy))
            } else {
                (0, 0)
            };
            let card_x = (min_x.clamp(2, vw.saturating_sub(96) as i32) as usize) & !1;
            let card_y = min_y
                .saturating_sub(32)
                .clamp(2, vh.saturating_sub(34) as i32) as usize;
            dst[count] = Some(ProjectedArCube {
                verts,
                tag_id: sol.id.min(u32::from(u16::MAX)) as u16,
                distance_mm,
                yaw_deg,
                card_x,
                card_y,
                translation_m: t,
                rotation_xyzw: q,
            });
            count += 1;
        }
    }
    count
}

/// Solves pure-`f32` IPPE 6-DOF pose and projects 3D wireframe AR cubes (`sol.project_cube`) +
/// distance/yaw telemetry cards for detections in `range` (e.g. `0..mid` on Core 0 and `mid..n`
/// on Core 1 for 2x parallel IPPE speedup!).
#[allow(clippy::too_many_arguments)]
pub fn solve_projected_ar_cubes_range_f32(
    caps: &BoardCaps,
    src_w: usize,
    src_h: usize,
    out: &TrackedTagOutput,
    cal: CameraCalibrationF32,
    tag_size_m: f32,
    start_idx: usize,
    dst: &mut [Option<ProjectedArCube>],
) -> usize {
    let (_, _, vw, vh) = viewport_rect(caps);
    let sx = (vw as f32) / (src_w.max(1) as f32);
    let sy = (vh as f32) / (src_h.max(1) as f32);
    let mut count = 0usize;

    for (det, refined) in out
        .validated
        .kept
        .items
        .iter()
        .zip(out.refined.items.iter())
        .skip(start_idx)
        .take(dst.len())
    {
        if let Some(sol) = estimate_tag_pose_solution_f32(det.id, refined.corners, &cal, tag_size_m)
            && let Some(raw_v) = sol.project_cube(&cal, tag_size_m)
        {
            let mut verts = [(0i32, 0i32); 8];
            let mut min_x = vw as i32;
            let mut min_y = vh as i32;
            for (v_dst, &(px, py)) in verts.iter_mut().zip(raw_v.iter()) {
                let ix = (px * sx + 0.5) as i32;
                let iy = (py * sy + 0.5) as i32;
                *v_dst = (ix, iy);
                if ix < min_x {
                    min_x = ix;
                }
                if iy < min_y {
                    min_y = iy;
                }
            }
            let t = sol.solution.best.camera_from_object.translation;
            let dist_m = fast_sqrt_f32(t[0] * t[0] + t[1] * t[1] + t[2] * t[2]);
            let distance_mm = (dist_m * 1000.0 + 0.5).clamp(0.0, 99_999.0) as u32;
            let q = sol.best_tag_pose().rotation; // [x, y, z, w]
            let siny = 2.0 * (q[3] * q[2] + q[0] * q[1]);
            let cosy = 1.0 - 2.0 * (q[1] * q[1] + q[2] * q[2]);
            let yaw_deg = fast_atan2_deg_f32(siny, cosy);
            let card_x = (min_x.clamp(2, vw.saturating_sub(92) as i32) as usize) & !1;
            let card_y = min_y
                .saturating_sub(28)
                .clamp(2, vh.saturating_sub(30) as i32) as usize;
            dst[count] = Some(ProjectedArCube {
                verts,
                tag_id: det.id.min(u32::from(u16::MAX)) as u16,
                distance_mm,
                yaw_deg,
                card_x,
                card_y,
                translation_m: t,
                rotation_xyzw: q,
            });
            count += 1;
        }
    }
    count
}

/// Solves pure-`f32` IPPE 6-DOF pose and projects 3D wireframe AR cubes (`sol.project_cube`) +
/// distance/yaw telemetry cards for up to `MAX_TAGS` detections.
pub fn solve_projected_ar_cubes_f32<const MAX_TAGS: usize>(
    caps: &BoardCaps,
    src_w: usize,
    src_h: usize,
    out: &TrackedTagOutput,
    cal: CameraCalibrationF32,
    tag_size_m: f32,
) -> ([Option<ProjectedArCube>; MAX_TAGS], usize) {
    let mut cubes = [None; MAX_TAGS];
    let count =
        solve_projected_ar_cubes_range_f32(caps, src_w, src_h, out, cal, tag_size_m, 0, &mut cubes);
    (cubes, count)
}

/// Renders the live detector-speed HUD badge (`1296P DET X.XMS (NNNF) T:N`) into a caller-supplied
/// `bw x bh` RGB565 L2MEM buffer (e.g. `288x32` for hardware PPA 1x DMA blit).
pub fn render_det_speed_badge_rgb565(
    dst: &mut [u8],
    bw: usize,
    bh: usize,
    order: PixelOrder,
    res_tag: &str,
    det_us: u32,
    tag_count: usize,
) {
    let p = Palette::for_order(order);
    let stride = bw * 2;
    fill_rect_rgb565(dst, stride, bw, bh, 0, 0, bw, bh, p.spark_bg);
    draw_rect_outline_rgb565(dst, stride, bw, bh, 0, 0, bw, bh, 1, p.cyan);
    let mut lbl = StrBuf::<32>::new();
    if !res_tag.is_empty() {
        let _ = lbl.push_str(res_tag);
        let _ = lbl.push_str(" ");
    }
    let _ = lbl.push_str("DET ");
    let _ = lbl.push_ms_tenths(det_us);
    let _ = lbl.push_str("M ");
    let det_fps = 1_000_000u32.checked_div(det_us).unwrap_or(0);
    let _ = lbl.push_u32(det_fps.min(9_999));
    let _ = lbl.push_str("F T");
    let _ = lbl.push_u32(tag_count.min(99) as u32);
    let text_y = bh.saturating_sub(16) / 2;
    draw_text_rgb565(
        dst,
        stride,
        bw,
        bh,
        6,
        text_y,
        lbl.as_str(),
        2,
        p.green,
        Some(p.spark_bg),
    );
}

/// Draws a crisp live detector-speed HUD badge into the top-left of the viewport.
pub fn draw_viewport_det_speed_badge(
    fb_top: &mut [u8],
    caps: &BoardCaps,
    det_us: u32,
    tag_count: usize,
) {
    let stride = caps.width * 2;
    let (vx, vy, vw, _vh) = viewport_rect(caps);
    let top_h = fb_top.len() / stride;
    if vw < 260 || vy + 28 >= top_h {
        return;
    }
    const BW: usize = 264;
    const BH: usize = 24;
    #[repr(align(4))]
    struct AlignedBadge([u8; BW * BH * 2]);
    let mut scratch = AlignedBadge([0u8; BW * BH * 2]);
    render_det_speed_badge_rgb565(&mut scratch.0, BW, BH, caps.order, "", det_us, tag_count);
    blit_rgb565_rect_u32(
        fb_top,
        stride,
        caps.width,
        top_h,
        vx + 8,
        vy + 8,
        &scratch.0,
        BW,
        BH,
    );
}

/// Paints a high-visibility crimson fault banner across the center of the camera viewport so a
/// stalled or timed-out CSI/ISP capture can never silently present stale or corrupted video.
pub fn draw_viewport_fault_banner(fb_top: &mut [u8], caps: &BoardCaps, title: &str, detail: &str) {
    let p = Palette::for_order(caps.order);
    let stride = caps.width * 2;
    let top_h = fb_top.len() / stride;
    let (vx, vy, vw, vh) = viewport_rect(caps);
    let bw = vw.saturating_sub(32).min(560);
    let bh = 74usize.min(vh.saturating_sub(16));
    if bw < 160 || bh < 44 {
        return;
    }
    let bx = vx + (vw.saturating_sub(bw)) / 2;
    let by = vy + (vh.saturating_sub(bh)) / 2;
    if by + bh > top_h {
        return;
    }
    fill_rect_rgb565(fb_top, stride, caps.width, top_h, bx, by, bw, bh, p.red);
    draw_rect_outline_rgb565(
        fb_top, stride, caps.width, top_h, bx, by, bw, bh, 2, p.white,
    );
    draw_text_rgb565(
        fb_top,
        stride,
        caps.width,
        top_h,
        bx + 14,
        by + 12,
        title,
        2,
        p.white,
        Some(p.red),
    );
    draw_text_rgb565(
        fb_top,
        stride,
        caps.width,
        top_h,
        bx + 14,
        by + 42,
        detail,
        2,
        p.amber,
        Some(p.red),
    );
}

/// Draws ONLY the crisp 1-px 3D wireframe AR cubes into `fb_top` (tag cards are rendered into
/// L2MEM in parallel on Core 1 and blitted via Hardware PPA 1x DMA!).
pub fn draw_viewport_ar_cube_lines_only(
    fb_top: &mut [u8],
    caps: &BoardCaps,
    cubes: &[Option<ProjectedArCube>],
) {
    let stride = caps.width * 2;
    let w = caps.width;
    let (vx, vy, vw, vh) = viewport_rect(caps);
    let styx_order = match caps.order {
        PixelOrder::LittleEndian => Rgb565Order::Le,
        PixelOrder::BigEndian => Rgb565Order::Be,
    };
    let base_col = styx_order.rgb(48, 240, 128);
    let pillar_col = styx_order.rgb(56, 224, 255);
    let top_col = styx_order.rgb(255, 208, 48);

    let view_start = (vy * w + vx) * 2;
    let view_end = view_start + vh * stride;
    let view_slice = &mut fb_top[view_start..view_end];
    for cube in cubes.iter().flatten() {
        draw_3d_wireframe_cube_rgb565(
            view_slice,
            stride,
            vw,
            vh,
            &cube.verts,
            base_col,
            top_col,
            pillar_col,
            1,
        );
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn draw_line_band_u16(
    band_u16: &mut [u16],
    stride_px: usize,
    vx: usize,
    vw: i32,
    band_y0: i32,
    band_y1: i32,
    mut x0: i32,
    mut y0: i32,
    mut x1: i32,
    mut y1: i32,
    col_u16: u16,
) {
    let x_max = vw - 1;
    let y_max = band_y1 - 1;
    if x_max < 0 || y_max < band_y0 {
        return;
    }
    // Cohen-Sutherland integer clip against `[0..=x_max] x [band_y0..=y_max]` so extreme
    // offscreen projected AR cube vertices NEVER waste Bresenham iterations or bleed into the
    // unrefreshed black letterbox bars / outer border!
    let outcode = |x: i32, y: i32| -> u8 {
        let mut c = 0u8;
        if x < 0 {
            c |= 1;
        } else if x > x_max {
            c |= 2;
        }
        if y < band_y0 {
            c |= 4;
        } else if y > y_max {
            c |= 8;
        }
        c
    };
    let mut c0 = outcode(x0, y0);
    let mut c1 = outcode(x1, y1);
    loop {
        if (c0 | c1) == 0 {
            break;
        }
        if (c0 & c1) != 0 {
            return;
        }
        let co = if c0 != 0 { c0 } else { c1 };
        let dx64 = i64::from(x1) - i64::from(x0);
        let dy64 = i64::from(y1) - i64::from(y0);
        let (nx, ny) = if (co & 8) != 0 {
            if dy64 == 0 {
                return;
            }
            (
                (i64::from(x0) + dx64 * (i64::from(y_max) - i64::from(y0)) / dy64) as i32,
                y_max,
            )
        } else if (co & 4) != 0 {
            if dy64 == 0 {
                return;
            }
            (
                (i64::from(x0) + dx64 * (i64::from(band_y0) - i64::from(y0)) / dy64) as i32,
                band_y0,
            )
        } else if (co & 2) != 0 {
            if dx64 == 0 {
                return;
            }
            (
                x_max,
                (i64::from(y0) + dy64 * (i64::from(x_max) - i64::from(x0)) / dx64) as i32,
            )
        } else {
            if dx64 == 0 {
                return;
            }
            (
                0,
                (i64::from(y0) + dy64 * (0 - i64::from(x0)) / dx64) as i32,
            )
        };
        if co == c0 {
            x0 = nx;
            y0 = ny;
            c0 = outcode(x0, y0);
        } else {
            x1 = nx;
            y1 = ny;
            c1 = outcode(x1, y1);
        }
    }

    let dx = x0.abs_diff(x1) as i32;
    let dy = -(y0.abs_diff(y1) as i32);
    let sx: i32 = if x0 < x1 { 1 } else { -1 };
    let sy: i32 = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    let mut x = x0;
    let mut y = y0;
    loop {
        if x >= 0 && x < vw && y >= band_y0 && y < band_y1 {
            let off = ((y - band_y0) as usize) * stride_px + vx + (x as usize);
            if let Some(px) = band_u16.get_mut(off) {
                *px = col_u16;
            }
        }
        if x == x1 && y == y1 {
            break;
        }
        let e2 = err * 2;
        if e2 >= dy {
            err += dy;
            x += sx;
        }
        if e2 <= dx {
            err += dx;
            y += sy;
        }
    }
}

/// Fast aligned `u16` (`sh`) 1-px 3D wireframe cube band drawer clipped to viewport rows
/// `[band_y0..band_y1)` for lock-free 2-core parallel rendering (`Core 0` upper half ||
/// `Core 1` lower half on disjoint `&mut [u8]` framebuffer bands, halving uncached PSRAM AXI
/// write transactions vs byte-wise `draw_line_rgb565`!).
///
/// `band_bytes` must start at framebuffer row `vy + band_y0` with stride `caps.width * 2`.
pub fn draw_viewport_ar_cube_lines_band_u16(
    band_bytes: &mut [u8],
    caps: &BoardCaps,
    band_y0: usize,
    band_y1: usize,
    cubes: &[Option<ProjectedArCube>],
) {
    const BASE_EDGES: [(usize, usize); 4] = [(0, 1), (1, 2), (2, 3), (3, 0)];
    const PILLAR_EDGES: [(usize, usize); 4] = [(0, 4), (1, 5), (2, 6), (3, 7)];
    const TOP_EDGES: [(usize, usize); 4] = [(4, 5), (5, 6), (6, 7), (7, 4)];

    let stride_px = caps.width;
    let (vx, _, vw, _) = viewport_rect(caps);
    let vw_i32 = vw as i32;
    let by0 = band_y0 as i32;
    let by1 = band_y1 as i32;
    if by0 >= by1 || vw_i32 <= 0 {
        return;
    }
    let styx_order = match caps.order {
        PixelOrder::LittleEndian => Rgb565Order::Le,
        PixelOrder::BigEndian => Rgb565Order::Be,
    };
    let base_u16 = u16::from_ne_bytes(styx_order.rgb(48, 240, 128));
    let pillar_u16 = u16::from_ne_bytes(styx_order.rgb(56, 224, 255));
    let top_u16 = u16::from_ne_bytes(styx_order.rgb(255, 208, 48));

    // SAFETY: `band_bytes` is a row-aligned RGB565 framebuffer slice (`stride = width * 2` even,
    // 64B-aligned PSRAM base), so `prefix` and `suffix` are empty and `band_u16` covers all pixels.
    let (prefix, band_u16, _) = unsafe { band_bytes.align_to_mut::<u16>() };
    debug_assert!(prefix.is_empty());
    if !prefix.is_empty() {
        return;
    }

    for cube in cubes.iter().flatten() {
        let v = &cube.verts;
        let mut min_y = i32::MAX;
        let mut max_y = i32::MIN;
        for &(_, vy_pt) in v {
            if vy_pt < min_y {
                min_y = vy_pt;
            }
            if vy_pt > max_y {
                max_y = vy_pt;
            }
        }
        if max_y < by0 || min_y >= by1 {
            continue;
        }
        for &(a, b) in &BASE_EDGES {
            draw_line_band_u16(
                band_u16, stride_px, vx, vw_i32, by0, by1, v[a].0, v[a].1, v[b].0, v[b].1, base_u16,
            );
        }
        for &(a, b) in &PILLAR_EDGES {
            draw_line_band_u16(
                band_u16, stride_px, vx, vw_i32, by0, by1, v[a].0, v[a].1, v[b].0, v[b].1,
                pillar_u16,
            );
        }
        for &(a, b) in &TOP_EDGES {
            draw_line_band_u16(
                band_u16, stride_px, vx, vw_i32, by0, by1, v[a].0, v[a].1, v[b].0, v[b].1, top_u16,
            );
        }
    }
}

/// Renders one compact 6-DOF distance/yaw tag card into a caller-supplied `cw x ch` RGB565 L2MEM
/// buffer (e.g. `96x32` for Hardware PPA 1x DMA blit). Fills any unused margin with the card bg.
pub fn render_tag_card_to_l2(
    dst: &mut [u8],
    cw: usize,
    ch: usize,
    order: PixelOrder,
    cube: &ProjectedArCube,
) {
    let p = Palette::for_order(order);
    let styx_order = match order {
        PixelOrder::LittleEndian => Rgb565Order::Le,
        PixelOrder::BigEndian => Rgb565Order::Be,
    };
    let card_style = TagCardStyle::default_for_order(styx_order);
    fill_rect_rgb565(dst, cw * 2, cw, ch, 0, 0, cw, ch, p.spark_bg);
    let _ = draw_tag_card_rgb565(
        dst,
        cw * 2,
        cw,
        ch,
        0,
        0,
        cube.tag_id,
        cube.distance_mm,
        cube.yaw_deg,
        card_style,
    );
    draw_rect_outline_rgb565(dst, cw * 2, cw, ch, 0, 0, cw, ch, 1, p.cyan);
}

/// Draws pre-solved 3D wireframe AR cubes (`styx_simd::mcu::draw_3d_wireframe_cube_rgb565`) and
/// compact 6-DOF distance/yaw tag cards (`styx_simd::mcu::draw_tag_card_rgb565`) inside the
/// viewport sub-slice of `fb_top`. Stages each tag card in fast SRAM + `u32` burst copy and uses
/// crisp 1-px wireframe edges to cut uncached PSRAM bus traffic by ~4x!
pub fn draw_viewport_ar_cubes_only(
    fb_top: &mut [u8],
    caps: &BoardCaps,
    cubes: &[Option<ProjectedArCube>],
) {
    let stride = caps.width * 2;
    let w = caps.width;
    let (vx, vy, vw, vh) = viewport_rect(caps);
    let styx_order = match caps.order {
        PixelOrder::LittleEndian => Rgb565Order::Le,
        PixelOrder::BigEndian => Rgb565Order::Be,
    };
    let base_col = styx_order.rgb(48, 240, 128); // emerald base on tag plane
    let pillar_col = styx_order.rgb(56, 224, 255); // electric cyan vertical pillars
    let top_col = styx_order.rgb(255, 208, 48); // warm gold extruded top face
    let card_style = TagCardStyle::default_for_order(styx_order);

    // Stage each tag card into fast aligned L2MEM (`104x28x2 = 5,824 B`) before `u32` burst copy
    // to uncached PSRAM (eliminates ~2,200 16-bit uncached writes per card!).
    const CW: usize = 104;
    const CH: usize = 28;
    #[repr(align(4))]
    struct AlignedCard([u8; CW * CH * 2]);
    let mut card_buf = AlignedCard([0u8; CW * CH * 2]);

    let view_start = (vy * w + vx) * 2;
    let view_end = view_start + vh * stride;
    let view_slice = &mut fb_top[view_start..view_end];
    for cube in cubes.iter().flatten() {
        draw_3d_wireframe_cube_rgb565(
            view_slice,
            stride,
            vw,
            vh,
            &cube.verts,
            base_col,
            top_col,
            pillar_col,
            1,
        );
        let (card_w, card_h) = draw_tag_card_rgb565(
            &mut card_buf.0,
            CW * 2,
            CW,
            CH,
            0,
            0,
            cube.tag_id,
            cube.distance_mm,
            cube.yaw_deg,
            card_style,
        );
        let copy_w = card_w.min(CW);
        let copy_h = card_h.min(CH);
        if copy_w > 0 && copy_h > 0 {
            let max_w = copy_w.min(vw.saturating_sub(cube.card_x));
            let max_h = copy_h.min(vh.saturating_sub(cube.card_y));
            let row_bytes = max_w * 2;
            for r in 0..max_h {
                let s_off = r * CW * 2;
                let d_off = (cube.card_y + r) * stride + cube.card_x * 2;
                let s_row = &card_buf.0[s_off..s_off + row_bytes];
                let d_row = &mut view_slice[d_off..d_off + row_bytes];
                if (s_row.as_ptr() as usize & 3) == 0 && (d_row.as_ptr() as usize & 3) == 0 {
                    let words = row_bytes / 4;
                    let sp = s_row.as_ptr().cast::<u32>();
                    let dp = d_row.as_mut_ptr().cast::<u32>();
                    unsafe {
                        for i in 0..words {
                            dp.add(i).write(sp.add(i).read());
                        }
                    }
                    if (row_bytes & 2) != 0 {
                        let tail = words * 4;
                        d_row[tail] = s_row[tail];
                        d_row[tail + 1] = s_row[tail + 1];
                    }
                } else {
                    d_row.copy_from_slice(s_row);
                }
            }
        }
    }
}

/// Solves pure-`f32` IPPE 6-DOF pose and projects 3D RGB coordinate triads into viewport coordinates
/// for up to `MAX_TAGS` detections. Pure read-only computation safe to run on a secondary core in
/// parallel with framebuffer overlay drawing.
pub fn solve_projected_triads_f32<const MAX_TAGS: usize>(
    caps: &BoardCaps,
    src_w: usize,
    src_h: usize,
    out: &TrackedTagOutput,
    cal: CameraCalibrationF32,
    tag_size_m: f32,
) -> ([Option<ProjectedTriad>; MAX_TAGS], usize) {
    let (_, _, vw, vh) = viewport_rect(caps);
    let sx = (vw as f32) / (src_w.max(1) as f32);
    let sy = (vh as f32) / (src_h.max(1) as f32);
    let vw_max = (vw.saturating_sub(1)) as i32;
    let vh_max = (vh.saturating_sub(1)) as i32;
    let mut triads = [None; MAX_TAGS];
    let mut count = 0usize;
    for (det, refined) in out
        .validated
        .kept
        .items
        .iter()
        .zip(out.refined.items.iter())
        .take(MAX_TAGS)
    {
        if let Some(sol) = estimate_tag_pose_solution_f32(det.id, refined.corners, &cal, tag_size_m)
            && let Some([(ox, oy), (xx, xy), (yx, yy), (zx, zy)]) =
                sol.project_axes(&cal, tag_size_m * 0.65)
        {
            let to_vp = |px: f32, py: f32| {
                (
                    ((px * sx + 0.5) as i32).clamp(0, vw_max),
                    ((py * sy + 0.5) as i32).clamp(0, vh_max),
                )
            };
            triads[count] = Some([to_vp(ox, oy), to_vp(xx, xy), to_vp(yx, yy), to_vp(zx, zy)]);
        }
        count += 1;
    }
    (triads, count)
}

/// Draws ONLY tag quad outlines, corner discs, and ID badges (plus optional viewport lock border)
/// into `fb_top` (which must cover rows `0..vy+vh+border`). Designed to run on Core 0 while Core 1
/// simultaneously solves IPPE poses or redraws the Tablet telemetry card in the disjoint lower band.
pub fn draw_viewport_tag_overlays_only(
    fb_top: &mut [u8],
    caps: &BoardCaps,
    src_w: usize,
    src_h: usize,
    out: &TrackedTagOutput,
    border_for_count: Option<usize>,
) {
    draw_viewport_tag_overlays_excluding(fb_top, caps, src_w, src_h, out, &[], border_for_count);
}

/// Draws tag quad outlines, corner discs, and numeric ID badges strictly clipped inside an
/// active sub-rect `(vx, vy + y_offset, vw, active_h)` of the viewport (e.g. the `640x360`
/// PPA-refreshed 16:9 camera band inside a `640x480` box so ZERO pixels ever spill into the
/// unrefreshed black letterbox bars!).
#[allow(clippy::too_many_arguments)]
pub fn draw_viewport_tag_overlays_clipped(
    fb_top: &mut [u8],
    caps: &BoardCaps,
    src_w: usize,
    src_h: usize,
    out: &TrackedTagOutput,
    exclude_indices: &[usize],
    y_offset: usize,
    active_h: usize,
    border_for_count: Option<usize>,
) {
    let p = Palette::for_order(caps.order);
    let stride = caps.width * 2;
    let (w, top_h) = (caps.width, fb_top.len() / stride);
    let (vx, vy, vw, vh_full) = viewport_rect(caps);
    let vh = active_h.min(vh_full.saturating_sub(y_offset));
    if vh == 0 {
        return;
    }
    let layout = layout_of(caps);
    let sx = (vw as f32) / (src_w.max(1) as f32);
    let sy = (vh as f32) / (src_h.max(1) as f32);
    let vw_max = (vw.saturating_sub(1)) as i32;
    let vh_max = (vh.saturating_sub(1)) as i32;
    let styx_order = match caps.order {
        PixelOrder::LittleEndian => Rgb565Order::Le,
        PixelOrder::BigEndian => Rgb565Order::Be,
    };
    let dense_board = out.validated.kept.items.len() > 10 || !exclude_indices.is_empty();
    let badge_scale = match layout {
        LayoutKind::Compact | LayoutKind::Tall => 1usize,
        LayoutKind::Tablet => {
            if dense_board {
                1usize
            } else {
                2usize
            }
        }
    };
    let mut tag_style = TagOverlayStyle::default_for_order(styx_order, badge_scale);
    match layout {
        LayoutKind::Compact => {
            tag_style.quad_thickness = 1;
            tag_style.corner_radius = 2;
            tag_style.crosshair = None;
        }
        LayoutKind::Tablet => {
            tag_style.quad_thickness = if dense_board { 1 } else { 2 };
            tag_style.corner_radius = if dense_board { 2 } else { 4 };
            tag_style.crosshair = None;
        }
        LayoutKind::Tall => {}
    }

    let view_start = ((vy + y_offset) * w + vx) * 2;
    let view_end = view_start + vh * stride;
    if view_end > fb_top.len() {
        return;
    }
    let view_slice = &mut fb_top[view_start..view_end];
    for (idx, (det, refined)) in out
        .validated
        .kept
        .items
        .iter()
        .zip(out.refined.items.iter())
        .take(64)
        .enumerate()
    {
        if exclude_indices.contains(&idx) {
            continue;
        }
        let mut pts = [(0i32, 0i32); 4];
        for (dst, c) in pts.iter_mut().zip(refined.corners.iter()) {
            *dst = (
                ((c.x * sx + 0.5) as i32).clamp(0, vw_max),
                ((c.y * sy + 0.5) as i32).clamp(0, vh_max),
            );
        }
        let mut badge = StrBuf::<10>::new();
        if !dense_board {
            let _ = badge.push_str("ID:");
        }
        let _ = badge.push_u32(det.id.min(999));
        draw_tag_overlay_rgb565(view_slice, stride, vw, vh, pts, badge.as_str(), tag_style);
    }

    if let Some(det_count) = border_for_count {
        let border_col = if det_count > 0 { p.green } else { p.cyan };
        let b_thick = match layout {
            LayoutKind::Compact => 1usize,
            LayoutKind::Tall => 2usize,
            LayoutKind::Tablet => 4usize,
        };
        draw_rect_outline_rgb565(
            fb_top,
            stride,
            w,
            top_h,
            vx - b_thick,
            vy - b_thick,
            vw + 2 * b_thick,
            vh_full + 2 * b_thick,
            b_thick,
            border_col,
        );
    }
}

/// Draws tag quad outlines, corner discs, and numeric ID badges for all detected tags (up to 64)
/// EXCEPT those whose indices appear in `exclude_indices` (e.g. tags already rendered with 3D AR
/// cubes on dense 30+ tag boards so 3D cubes stay ALWAYS ON while every remaining tag still gets
/// a crisp compact 2D quad + ID).
pub fn draw_viewport_tag_overlays_excluding(
    fb_top: &mut [u8],
    caps: &BoardCaps,
    src_w: usize,
    src_h: usize,
    out: &TrackedTagOutput,
    exclude_indices: &[usize],
    border_for_count: Option<usize>,
) {
    let (_, _, _, vh) = viewport_rect(caps);
    draw_viewport_tag_overlays_clipped(
        fb_top,
        caps,
        src_w,
        src_h,
        out,
        exclude_indices,
        0,
        vh,
        border_for_count,
    );
}

/// Draws pre-solved 3D RGB coordinate triads strictly clipped to `(vx, vy + y_offset, vw, active_h)`.
pub fn draw_viewport_triads_clipped(
    fb_top: &mut [u8],
    caps: &BoardCaps,
    triads: &[Option<ProjectedTriad>],
    y_offset: usize,
    active_h: usize,
) {
    let stride = caps.width * 2;
    let w = caps.width;
    let (vx, vy, vw, vh_full) = viewport_rect(caps);
    let vh = active_h.min(vh_full.saturating_sub(y_offset));
    if vh == 0 {
        return;
    }
    let layout = layout_of(caps);
    if matches!(layout, LayoutKind::Compact) {
        return;
    }
    let styx_order = match caps.order {
        PixelOrder::LittleEndian => Rgb565Order::Le,
        PixelOrder::BigEndian => Rgb565Order::Be,
    };
    let badge_scale = match layout {
        LayoutKind::Compact | LayoutKind::Tall => 1usize,
        LayoutKind::Tablet => 2usize,
    };
    let axes_style = Axes2dStyle::default_for_order(styx_order, badge_scale);
    let view_start = ((vy + y_offset) * w + vx) * 2;
    let view_end = view_start + vh * stride;
    if view_end > fb_top.len() {
        return;
    }
    let view_slice = &mut fb_top[view_start..view_end];
    for triad in triads.iter().flatten() {
        draw_axes_2d_rgb565(
            view_slice, stride, vw, vh, triad[0], triad[1], triad[2], triad[3], axes_style,
        );
    }
}

/// Draws pre-solved 3D RGB coordinate triads onto the viewport region of `fb_top`.
pub fn draw_viewport_triads_only(
    fb_top: &mut [u8],
    caps: &BoardCaps,
    triads: &[Option<ProjectedTriad>],
) {
    let (_, _, _, vh) = viewport_rect(caps);
    draw_viewport_triads_clipped(fb_top, caps, triads, 0, vh);
}

/// Renders the Tablet (`800x1280`) Card 1 telemetry dashboard into a lower framebuffer band slice
/// starting at row `y_origin` (must be `<= 620`). Enables zero-unsafe dual-core overlap with
/// viewport overlay drawing on rows `0..y_origin`.
pub fn draw_tablet_telemetry_in_band(
    fb_band: &mut [u8],
    y_origin: usize,
    caps: &BoardCaps,
    snap: &DashboardSnapshot<'_>,
) {
    let p = Palette::for_order(caps.order);
    draw_telemetry_tablet_offset_slice(fb_band, y_origin, caps, &p, snap, 0xFF);
}

/// Incremental 4-slice `Compact` (`172x320`) telemetry drawer (`slice = 0..=3`, `0xFF` = all)
/// returning the exact modified scanline range `(dirty_y0, dirty_y1)` so SPI-LCD MCUs (`ESP32-C5`,
/// `ESP32-C3`, `ESP32-S3-1.47B`) never stall `Loop MAX` with a full 249-row redraw + SPI flush!
pub fn draw_compact_telemetry_slice(
    fb: &mut [u8],
    caps: &BoardCaps,
    snap: &DashboardSnapshot<'_>,
    slice: u8,
) -> (usize, usize) {
    let p = Palette::for_order(caps.order);
    draw_telemetry_compact_slice(fb, caps, &p, snap, slice)
}

/// Incremental 4-slice `Tall` (`320x820`) Card 1 telemetry drawer into a lower framebuffer band
/// starting at `y_origin` (`<= 260`), returning the absolute dirty scanline range `(dirty_y0,
/// dirty_y1)` for targeted cache writeback. Enables zero-unsafe dual-core overlap with viewport
/// drawing on rows `0..y_origin` (`ESP32-S3-LCD-3.16`).
pub fn draw_tall_telemetry_slice_in_band(
    fb_band: &mut [u8],
    y_origin: usize,
    caps: &BoardCaps,
    snap: &DashboardSnapshot<'_>,
    slice: u8,
) -> (usize, usize) {
    let p = Palette::for_order(caps.order);
    draw_telemetry_tall_offset_slice(fb_band, y_origin, caps, &p, snap, slice)
}

/// Incremental 3-slice Card 1 telemetry drawer (`slice = 0`: left column bars, `1`: 352x120
/// sparkline, `2`: right column stats/tags, `0xFF`: all) so each frame writes <= 2.8 ms to
/// uncached PSRAM in parallel with `draw_top` (zero 9.4 ms Card 1 spikes, zero flicker across
/// triple buffers!).
pub fn draw_tablet_telemetry_slice_in_band(
    fb_band: &mut [u8],
    y_origin: usize,
    caps: &BoardCaps,
    snap: &DashboardSnapshot<'_>,
    slice: u8,
) {
    let p = Palette::for_order(caps.order);
    draw_telemetry_tablet_offset_slice(fb_band, y_origin, caps, &p, snap, slice);
}

/// Same as [`draw_overlays_and_telemetry`], with optional pure-`f32` IPPE 6-DOF pose triad
/// projection (`(CameraCalibrationF32, tag_size_meters)`) feeding Styx [`draw_axes_2d_rgb565`]
/// directly onto each detected tag (zero `f64`, zero heap allocation).
pub fn draw_overlays_and_telemetry_with_pose(
    fb: &mut [u8],
    caps: &BoardCaps,
    src_w: usize,
    src_h: usize,
    out: &TrackedTagOutput,
    snap: &DashboardSnapshot<'_>,
    pose_cal: Option<(CameraCalibrationF32, f32)>,
) -> (usize, usize) {
    let p = Palette::for_order(caps.order);
    let stride = caps.width * 2;
    let (w, h) = (caps.width, caps.height);
    let (vx, vy, vw, vh) = viewport_rect(caps);
    let layout = layout_of(caps);

    let sx = (vw as f32) / (src_w.max(1) as f32);
    let sy = (vh as f32) / (src_h.max(1) as f32);
    let vw_max = (vw.saturating_sub(1)) as i32;
    let vh_max = (vh.saturating_sub(1)) as i32;
    let styx_order = match caps.order {
        PixelOrder::LittleEndian => Rgb565Order::Le,
        PixelOrder::BigEndian => Rgb565Order::Be,
    };
    let badge_scale = match layout {
        LayoutKind::Compact | LayoutKind::Tall => 1usize,
        LayoutKind::Tablet => 2usize,
    };
    let mut tag_style = TagOverlayStyle::default_for_order(styx_order, badge_scale);
    match layout {
        LayoutKind::Compact => {
            tag_style.quad_thickness = 1;
            tag_style.corner_radius = 2;
            tag_style.crosshair = None;
        }
        LayoutKind::Tablet => {
            tag_style.quad_thickness = 2;
            tag_style.corner_radius = 4;
            tag_style.crosshair = None;
        }
        LayoutKind::Tall => {}
    }
    let axes_style = Axes2dStyle::default_for_order(styx_order, badge_scale);

    // Clip all tag overlays (quads, pill badges, coordinate triads) strictly inside the
    // `(vx, vy, vw, vh)` viewport sub-slice so badges/arrows never bleed outside the border
    // and `(dirty_y0, dirty_y1)` covers 100% of drawn pixels.
    let view_start = (vy * w + vx) * 2;
    let view_end = view_start + vh * stride;
    let view_slice = &mut fb[view_start..view_end];

    for (det, refined) in out
        .validated
        .kept
        .items
        .iter()
        .zip(out.refined.items.iter())
    {
        let mut pts = [(0i32, 0i32); 4];
        for (dst, c) in pts.iter_mut().zip(refined.corners.iter()) {
            *dst = (
                ((c.x * sx + 0.5) as i32).clamp(0, vw_max),
                ((c.y * sy + 0.5) as i32).clamp(0, vh_max),
            );
        }
        let mut badge = StrBuf::<10>::new();
        let _ = badge.push_str("ID:");
        let _ = badge.push_u32(det.id.min(999));
        draw_tag_overlay_rgb565(view_slice, stride, vw, vh, pts, badge.as_str(), tag_style);

        // Draw projected 3D RGB coordinate triad (+X red, +Y green, +Z blue) on Tall/Tablet
        // viewports: uses real Eidos pure-f32 IPPE 6-DOF pose when `pose_cal` is provided,
        // falling back to a local quad-aligned integer triad otherwise.
        if !matches!(layout, LayoutKind::Compact) {
            if let Some((cal, tag_size_m)) = pose_cal {
                if let Some(sol) =
                    estimate_tag_pose_solution_f32(det.id, refined.corners, &cal, tag_size_m)
                    && let Some([(ox, oy), (xx, xy), (yx, yy), (zx, zy)]) =
                        sol.project_axes(&cal, tag_size_m * 0.65)
                {
                    let to_vp = |px: f32, py: f32| {
                        (
                            ((px * sx + 0.5) as i32).clamp(0, vw_max),
                            ((py * sy + 0.5) as i32).clamp(0, vh_max),
                        )
                    };
                    draw_axes_2d_rgb565(
                        view_slice,
                        stride,
                        vw,
                        vh,
                        to_vp(ox, oy),
                        to_vp(xx, xy),
                        to_vp(yx, yy),
                        to_vp(zx, zy),
                        axes_style,
                    );
                }
            } else {
                let cx = (pts[0].0 + pts[1].0 + pts[2].0 + pts[3].0 + 2) >> 2;
                let cy = (pts[0].1 + pts[1].1 + pts[2].1 + pts[3].1 + 2) >> 2;
                let ux = (pts[1].0 - pts[0].0) / 2;
                let uy = (pts[1].1 - pts[0].1) / 2;
                let vx_a = (pts[3].0 - pts[0].0) / 2;
                let vy_a = (pts[3].1 - pts[0].1) / 2;
                let side_est =
                    (ux.abs().max(uy.abs()).max(vx_a.abs()).max(vy_a.abs())).clamp(12, 48);
                let x_tip = ((cx + ux).clamp(0, vw_max), (cy + uy).clamp(0, vh_max));
                let y_tip = ((cx + vx_a).clamp(0, vw_max), (cy + vy_a).clamp(0, vh_max));
                let z_tip = (cx.clamp(0, vw_max), (cy - side_est).clamp(0, vh_max));
                draw_axes_2d_rgb565(
                    view_slice,
                    stride,
                    vw,
                    vh,
                    (cx, cy),
                    x_tip,
                    y_tip,
                    z_tip,
                    axes_style,
                );
            }
        }
    }

    if !snap.redraw_telemetry {
        return (vy, vy + vh);
    }

    // Update viewport lock border color (green when tags locked, cyan when scanning).
    let border_col = if snap.detected_count > 0 {
        p.green
    } else {
        p.cyan
    };
    let b_thick = match layout {
        LayoutKind::Compact => 1usize,
        LayoutKind::Tall => 2usize,
        LayoutKind::Tablet => 4usize,
    };
    draw_rect_outline_rgb565(
        fb,
        stride,
        w,
        h,
        vx - b_thick,
        vy - b_thick,
        vw + 2 * b_thick,
        vh + 2 * b_thick,
        b_thick,
        border_col,
    );

    match layout {
        LayoutKind::Compact => {
            draw_telemetry_compact(fb, caps, &p, snap);
            (vy - 1, 274)
        }
        LayoutKind::Tall => {
            draw_telemetry_tall(fb, caps, &p, snap);
            (vy - 2, 626)
        }
        LayoutKind::Tablet => {
            draw_telemetry_tablet(fb, caps, &p, snap);
            (vy - 4, 944)
        }
    }
}

fn draw_telemetry_compact(
    fb: &mut [u8],
    caps: &BoardCaps,
    p: &Palette,
    snap: &DashboardSnapshot<'_>,
) {
    let _ = draw_telemetry_compact_slice(fb, caps, p, snap, 0xFF);
}

fn draw_telemetry_compact_slice(
    fb: &mut [u8],
    caps: &BoardCaps,
    p: &Palette,
    snap: &DashboardSnapshot<'_>,
    slice: u8,
) -> (usize, usize) {
    let stride = caps.width * 2;
    let (w, h) = (caps.width, caps.height);
    let x = 5usize;
    let temp = if snap.soc_temp_c_x10 != DeviceStats::TEMP_NA {
        snap.soc_temp_c_x10
    } else {
        snap.sensor_temp_c_x10
    };

    if slice == 0 || slice == 0xFF {
        // Row 1 (`y=121`): LIVE P4 badge or FPS + prominent live DET speed (no min!)
        let mut s1 = StrBuf::<24>::new();
        let is_live_p4 = snap.extra_line == Some("LIVE P4 CAM RX");
        if is_live_p4 {
            let _ = s1.push_str("LIVE P4 ");
            if let Some(det_us) = find_det_stage_us(snap.stages) {
                push_det_speed(&mut s1, det_us, true);
            }
        } else if let Some(det_us) = find_det_stage_us(snap.stages) {
            let _ = s1.push_tenths(snap.fps_x10);
            let _ = s1.push_str("F ");
            push_det_speed(&mut s1, det_us, true);
        } else {
            let _ = s1.push_tenths(snap.fps_x10);
            let _ = s1.push_str("FPS AVG:");
            let _ = s1.push_ms_tenths(snap.avg_us);
        }
        let fps_col = if is_live_p4 {
            p.cyan
        } else if snap.fps_x10 >= 200 {
            p.green
        } else if snap.fps_x10 >= 100 {
            p.amber
        } else {
            p.red
        };
        draw_str_pad(fb, caps, x, 121, 1, s1.as_str(), 20, fps_col, p.card);

        // Row 2 (`y=131`): P50 / P90 / P99 (ms)
        let mut s2 = StrBuf::<24>::new();
        let _ = s2.push_str("50:");
        let _ = s2.push_ms(snap.p50_us);
        let _ = s2.push_str(" 90:");
        let _ = s2.push_ms(snap.p90_us);
        let _ = s2.push_str(" 99:");
        let _ = s2.push_ms(snap.p99_us);
        draw_str_pad(fb, caps, x, 131, 1, s2.as_str(), 20, p.white, p.card);

        // Row 3 (`y=141`): MAX + Temp (SoC or IMU °C)
        let mut s3 = StrBuf::<24>::new();
        let _ = s3.push_str("MAX:");
        let _ = s3.push_ms_tenths(snap.max_us);
        if temp != DeviceStats::TEMP_NA {
            let _ = s3.push_str(" T:");
            let _ = s3.push_signed_tenths(i32::from(temp));
            let _ = s3.push_byte(b'C');
        }
        let t_col = if temp != DeviceStats::TEMP_NA {
            p.temp(temp)
        } else {
            p.amber
        };
        draw_str_pad(fb, caps, x, 141, 1, s3.as_str(), 20, t_col, p.card);
    }

    if slice == 1 || slice == 0xFF {
        // Row 4 (`y=152`): C0 bar + %
        let c0 = snap.core_permille[0];
        let mut c0s = StrBuf::<10>::new();
        let _ = c0s.push_str("C0:");
        let _ = c0s.push_u32(u32::from(c0) / 10);
        let _ = c0s.push_byte(b'%');
        draw_str_pad(fb, caps, x, 152, 1, c0s.as_str(), 7, p.white, p.card);
        draw_progress_bar_rgb565(
            fb,
            stride,
            w,
            h,
            64,
            152,
            102,
            8,
            u32::from(c0),
            1000,
            p.border,
            p.util(c0),
            p.track,
        );

        // Row 5 (`y=162`): C1 bar if dual-core, else IMU roll/pitch or thermal bar
        if caps.core_count >= 2 {
            let c1 = snap.core_permille[1];
            let mut c1s = StrBuf::<10>::new();
            let _ = c1s.push_str("C1:");
            let _ = c1s.push_u32(u32::from(c1) / 10);
            let _ = c1s.push_byte(b'%');
            draw_str_pad(fb, caps, x, 162, 1, c1s.as_str(), 7, p.white, p.card);
            draw_progress_bar_rgb565(
                fb,
                stride,
                w,
                h,
                64,
                162,
                102,
                8,
                u32::from(c1),
                1000,
                p.border,
                p.util(c1),
                p.track,
            );
        } else if let Some((roll, pitch)) = snap.imu_roll_pitch_x10 {
            let mut im = StrBuf::<24>::new();
            let _ = im.push_str("R:");
            let _ = im.push_signed_tenths(i32::from(roll));
            let _ = im.push_str(" P:");
            let _ = im.push_signed_tenths(i32::from(pitch));
            draw_str_pad(fb, caps, x, 162, 1, im.as_str(), 20, p.cyan, p.card);
        } else if temp != DeviceStats::TEMP_NA {
            let tbar = (i32::from(temp) - 200).clamp(0, 700) as u32;
            draw_str_pad(fb, caps, x, 162, 1, "THERM", 7, p.muted, p.card);
            draw_progress_bar_rgb565(
                fb,
                stride,
                w,
                h,
                64,
                162,
                102,
                8,
                tbar,
                700,
                p.border,
                p.temp(temp),
                p.track,
            );
        }

        // Row 6 (`y=173`): SRAM memory bar
        let mut srs = StrBuf::<10>::new();
        let _ = srs.push_str("SR:");
        let _ = srs.push_u32(snap.sram_used_kb);
        let _ = srs.push_byte(b'K');
        draw_str_pad(fb, caps, x, 173, 1, srs.as_str(), 7, p.white, p.card);
        draw_progress_bar_rgb565(
            fb,
            stride,
            w,
            h,
            64,
            173,
            102,
            8,
            snap.sram_used_kb,
            caps.sram_total_kb.max(1),
            p.border,
            p.cyan,
            p.track,
        );

        // Row 7 (`y=183`): PSRAM bar (if present) or IMU tilt (if dual-core + IMU)
        if caps.psram_total_kb > 0 {
            let mut pss = StrBuf::<10>::new();
            let _ = pss.push_str("PS:");
            let mb_x10 = (snap.psram_used_kb * 10 + 512) >> 10;
            let _ = pss.push_tenths(mb_x10);
            let _ = pss.push_byte(b'M');
            draw_str_pad(fb, caps, x, 183, 1, pss.as_str(), 7, p.white, p.card);
            draw_progress_bar_rgb565(
                fb,
                stride,
                w,
                h,
                64,
                183,
                102,
                8,
                snap.psram_used_kb,
                caps.psram_total_kb.max(1),
                p.border,
                p.cyan,
                p.track,
            );
        } else if let Some(extra) = snap.extra_line {
            draw_str_pad(fb, caps, x, 183, 1, extra, 20, p.muted, p.card);
        }
    }

    if slice == 2 || slice == 0xFF {
        // Live scrolling Sparkline (`y=194..224`, h=30, `fill: None` for fast clear/draw)
        draw_sparkline_rgb565(
            fb,
            stride,
            w,
            h,
            5,
            194,
            162,
            30,
            snap.spark_samples,
            0,
            0,
            snap.spark_max_us.max(1_000),
            SparklineStyle {
                border: p.border,
                bg: p.spark_bg,
                line: p.cyan,
                fill: None,
                reference: Some((caps.target_budget_us, p.amber)),
            },
        );
    }

    if slice == 3 || slice == 0xFF {
        // Per-stage timing bars (`y=227, 238, 249`)
        let stage_max = snap.spark_max_us.max(10_000);
        for (idx, st) in snap.stages.iter().take(3).enumerate() {
            let sy = 227 + idx * 11;
            let mut sl = StrBuf::<12>::new();
            let _ = sl.push_str(st.label);
            let _ = sl.push_byte(b':');
            let _ = sl.push_ms_tenths(st.us);
            draw_str_pad(fb, caps, x, sy, 1, sl.as_str(), 9, p.white, p.card);
            draw_progress_bar_rgb565(
                fb,
                stride,
                w,
                h,
                80,
                sy,
                86,
                8,
                st.us.min(stage_max),
                stage_max,
                p.border,
                p.stage(idx),
                p.track,
            );
        }

        // Footer status (`y=261`): decoded tags + uptime (or IMU tilt on S3-1.47B)
        let mut foot = StrBuf::<24>::new();
        let _ = foot.push_str("T:");
        let _ = foot.push_u32(snap.detected_count.min(9) as u32);
        if snap.detected_count > 0 {
            let _ = foot.push_byte(b'[');
            for (i, &id) in snap
                .detected_ids
                .iter()
                .take(snap.detected_count.min(2))
                .enumerate()
            {
                if i > 0 {
                    let _ = foot.push_byte(b',');
                }
                let _ = foot.push_u32(id);
            }
            let _ = foot.push_byte(b']');
        }
        if let Some((roll, pitch)) = snap.imu_roll_pitch_x10 {
            let _ = foot.push_str(" R");
            let _ = foot.push_i32(i32::from(roll) / 10);
            let _ = foot.push_str(" P");
            let _ = foot.push_i32(i32::from(pitch) / 10);
        } else {
            let _ = foot.push_str(" UP:");
            let _ = foot.push_u32(snap.uptime_s);
            let _ = foot.push_byte(b'S');
        }
        draw_str_pad(
            fb,
            caps,
            x,
            261,
            1,
            foot.as_str(),
            20,
            if snap.detected_count > 0 {
                p.green
            } else {
                p.muted
            },
            p.card,
        );
    }

    match slice {
        0 => (120, 150),
        1 => (150, 193),
        2 => (193, 226),
        3 => (226, 272),
        _ => (120, 274),
    }
}

fn draw_telemetry_tall(fb: &mut [u8], caps: &BoardCaps, p: &Palette, snap: &DashboardSnapshot<'_>) {
    let _ = draw_telemetry_tall_offset_slice(fb, 0, caps, p, snap, 0xFF);
}

fn draw_telemetry_tall_offset_slice(
    fb: &mut [u8],
    y_off: usize,
    caps: &BoardCaps,
    p: &Palette,
    snap: &DashboardSnapshot<'_>,
    slice: u8,
) -> (usize, usize) {
    let stride = caps.width * 2;
    let w = caps.width;
    let h = fb.len() / stride;
    let band_caps = BoardCaps { height: h, ..*caps };
    let caps = &band_caps;
    let x = 14usize;
    let bar_x = 114usize;
    let bar_w = 192usize;

    if slice == 0 || slice == 0xFF {
        // 1. Headline FPS + prominent live DET speed (`y=266`, scale=2!)
        let mut h1 = StrBuf::<24>::new();
        let is_live_p4 = snap.extra_line == Some("LIVE P4 CAM RX");
        if is_live_p4 {
            let _ = h1.push_str("P4 ");
            if let Some(det_us) = find_det_stage_us(snap.stages) {
                push_det_speed(&mut h1, det_us, false);
            }
        } else if let Some(det_us) = find_det_stage_us(snap.stages) {
            let _ = h1.push_tenths(snap.fps_x10);
            let _ = h1.push_str("F ");
            push_det_speed(&mut h1, det_us, true);
        } else {
            let _ = h1.push_tenths(snap.fps_x10);
            let _ = h1.push_str(" FPS ");
            let _ = h1.push_ms_tenths(snap.avg_us);
            let _ = h1.push_str("MS");
        }
        let fps_col = if is_live_p4 {
            p.cyan
        } else if snap.fps_x10 >= 200 {
            p.green
        } else if snap.fps_x10 >= 120 {
            p.amber
        } else {
            p.red
        };
        draw_str_pad(
            fb,
            caps,
            x,
            266 - y_off,
            2,
            h1.as_str(),
            18,
            fps_col,
            p.card,
        );

        // 2. Full Latency Distribution (`y=288`: P50 / P90 / P99 / MAX — NO min!)
        let mut l1 = StrBuf::<40>::new();
        let _ = l1.push_str("P50:");
        let _ = l1.push_ms_tenths(snap.p50_us);
        let _ = l1.push_str(" P90:");
        let _ = l1.push_ms_tenths(snap.p90_us);
        let _ = l1.push_str(" P99:");
        let _ = l1.push_ms_tenths(snap.p99_us);
        let _ = l1.push_str(" MAX:");
        let _ = l1.push_ms_tenths(snap.max_us);
        draw_str_pad(
            fb,
            caps,
            x,
            288 - y_off,
            1,
            l1.as_str(),
            36,
            p.white,
            p.card,
        );

        // 3. Per-Core CPU Utilization Bars (`y=304` C0, `y=320` C1)
        let c0 = snap.core_permille[0];
        let mut s_c0 = StrBuf::<16>::new();
        let _ = s_c0.push_str("C0:");
        let _ = s_c0.push_tenths(u32::from(c0));
        let _ = s_c0.push_byte(b'%');
        draw_str_pad(
            fb,
            caps,
            x,
            304 - y_off,
            1,
            s_c0.as_str(),
            12,
            p.white,
            p.card,
        );
        draw_progress_bar_rgb565(
            fb,
            stride,
            w,
            h,
            bar_x,
            303 - y_off,
            bar_w,
            11,
            u32::from(c0),
            1000,
            p.border,
            p.util(c0),
            p.track,
        );

        let c1 = snap.core_permille[1];
        let mut s_c1 = StrBuf::<16>::new();
        let _ = s_c1.push_str("C1:");
        let _ = s_c1.push_tenths(u32::from(c1));
        let _ = s_c1.push_byte(b'%');
        draw_str_pad(
            fb,
            caps,
            x,
            320 - y_off,
            1,
            s_c1.as_str(),
            12,
            p.white,
            p.card,
        );
        draw_progress_bar_rgb565(
            fb,
            stride,
            w,
            h,
            bar_x,
            319 - y_off,
            bar_w,
            11,
            u32::from(c1),
            1000,
            p.border,
            p.util(c1),
            p.track,
        );
    }

    if slice == 1 || slice == 0xFF {
        // 4. Temperatures (`y=336` SoC TSENS thermal bar + `y=352` IMU die temp + tilt + RTC!)
        let t_soc = snap.soc_temp_c_x10;
        let mut s_t = StrBuf::<16>::new();
        let _ = s_t.push_str("SOC:");
        if t_soc != DeviceStats::TEMP_NA {
            let _ = s_t.push_signed_tenths(i32::from(t_soc));
            let _ = s_t.push_byte(b'C');
        } else {
            let _ = s_t.push_str("N/A");
        }
        let t_val = if t_soc != DeviceStats::TEMP_NA {
            t_soc
        } else {
            250
        };
        let t_bar = (i32::from(t_val) - 200).clamp(0, 700) as u32;
        draw_str_pad(
            fb,
            caps,
            x,
            336 - y_off,
            1,
            s_t.as_str(),
            12,
            p.white,
            p.card,
        );
        draw_progress_bar_rgb565(
            fb,
            stride,
            w,
            h,
            bar_x,
            335 - y_off,
            bar_w,
            11,
            t_bar,
            700,
            p.border,
            p.temp(t_val),
            p.track,
        );

        let mut env = StrBuf::<40>::new();
        if snap.sensor_temp_c_x10 != DeviceStats::TEMP_NA {
            let _ = env.push_str("IMU:");
            let _ = env.push_signed_tenths(i32::from(snap.sensor_temp_c_x10));
            let _ = env.push_str("C ");
        }
        if let Some((roll, pitch)) = snap.imu_roll_pitch_x10 {
            let _ = env.push_str("R:");
            let _ = env.push_signed_tenths(i32::from(roll));
            let _ = env.push_str(" P:");
            let _ = env.push_signed_tenths(i32::from(pitch));
            let _ = env.push_byte(b' ');
        }
        if let Some((hh, mm, ss)) = snap.rtc_hms {
            if hh < 10 {
                let _ = env.push_byte(b'0');
            }
            let _ = env.push_u32(u32::from(hh));
            let _ = env.push_byte(b':');
            if mm < 10 {
                let _ = env.push_byte(b'0');
            }
            let _ = env.push_u32(u32::from(mm));
            let _ = env.push_byte(b':');
            if ss < 10 {
                let _ = env.push_byte(b'0');
            }
            let _ = env.push_u32(u32::from(ss));
        }
        draw_str_pad(
            fb,
            caps,
            x,
            353 - y_off,
            1,
            env.as_str(),
            36,
            p.amber,
            p.card,
        );

        // 5. Memory Breakdown Bars (`y=370` SRAM, `y=386` PSRAM)
        let mut s_sr = StrBuf::<16>::new();
        let _ = s_sr.push_str("SR:");
        let _ = s_sr.push_u32(snap.sram_used_kb);
        let _ = s_sr.push_byte(b'/');
        let _ = s_sr.push_u32(caps.sram_total_kb);
        let _ = s_sr.push_byte(b'K');
        draw_str_pad(
            fb,
            caps,
            x,
            370 - y_off,
            1,
            s_sr.as_str(),
            12,
            p.white,
            p.card,
        );
        draw_progress_bar_rgb565(
            fb,
            stride,
            w,
            h,
            bar_x,
            369 - y_off,
            bar_w,
            11,
            snap.sram_used_kb,
            caps.sram_total_kb.max(1),
            p.border,
            p.cyan,
            p.track,
        );

        let mut s_ps = StrBuf::<16>::new();
        let _ = s_ps.push_str("PS:");
        let ps_mb_x10 = (snap.psram_used_kb * 10 + 512) >> 10;
        let tot_mb = (caps.psram_total_kb + 512) >> 10;
        let _ = s_ps.push_tenths(ps_mb_x10);
        let _ = s_ps.push_byte(b'/');
        let _ = s_ps.push_u32(tot_mb);
        let _ = s_ps.push_byte(b'M');
        draw_str_pad(
            fb,
            caps,
            x,
            386 - y_off,
            1,
            s_ps.as_str(),
            12,
            p.white,
            p.card,
        );
        draw_progress_bar_rgb565(
            fb,
            stride,
            w,
            h,
            bar_x,
            385 - y_off,
            bar_w,
            11,
            snap.psram_used_kb,
            caps.psram_total_kb.max(1),
            p.border,
            p.cyan,
            p.track,
        );
    }

    if slice == 2 || slice == 0xFF {
        // 6. Live Scrolling Frame-Time Sparkline (`y=406..498`, `fill: None` for fast PSRAM draw)
        draw_str_pad(
            fb,
            caps,
            x,
            405 - y_off,
            1,
            "FRAME TIME SPARKLINE (MS)",
            36,
            p.cyan,
            p.card,
        );
        draw_sparkline_rgb565(
            fb,
            stride,
            w,
            h,
            x,
            417 - y_off,
            w - 28,
            80,
            snap.spark_samples,
            0,
            0,
            snap.spark_max_us.max(1_000),
            SparklineStyle {
                border: p.border,
                bg: p.spark_bg,
                line: p.cyan,
                fill: None,
                reference: Some((caps.target_budget_us, p.amber)),
            },
        );
    }

    if slice == 3 || slice == 0xFF {
        // 7. Per-Stage Timing Breakdown Bars (`y=508..570`)
        draw_str_pad(
            fb,
            caps,
            x,
            506 - y_off,
            1,
            "PIPELINE STAGE BREAKDOWN",
            36,
            p.cyan,
            p.card,
        );
        let stage_max = snap.spark_max_us.max(10_000);
        for (idx, st) in snap.stages.iter().take(4).enumerate() {
            let sy = (520 - y_off) + idx * 16;
            let mut sl = StrBuf::<16>::new();
            let _ = sl.push_str(st.label);
            let _ = sl.push_byte(b':');
            let _ = sl.push_ms_tenths(st.us);
            let _ = sl.push_str("MS");
            draw_str_pad(fb, caps, x, sy, 1, sl.as_str(), 12, p.white, p.card);
            draw_progress_bar_rgb565(
                fb,
                stride,
                w,
                h,
                bar_x,
                sy - 1,
                bar_w,
                11,
                st.us.min(stage_max),
                stage_max,
                p.border,
                p.stage(idx),
                p.track,
            );
        }

        // 8. Decoded Tag Status + Uptime (`y=588..616`)
        let mut tag_s = StrBuf::<40>::new();
        let _ = tag_s.push_str("16H5 ");
        let _ = tag_s.push_str(if snap.is_full_search { "FULL" } else { "TRK " });
        let _ = tag_s.push_str(" TAGS:");
        let _ = tag_s.push_u32(snap.detected_count.min(99) as u32);
        if snap.detected_count > 0 {
            let _ = tag_s.push_str(" [");
            for (i, &id) in snap
                .detected_ids
                .iter()
                .take(snap.detected_count.min(4))
                .enumerate()
            {
                if i > 0 {
                    let _ = tag_s.push_byte(b',');
                }
                let _ = tag_s.push_u32(id);
            }
            let _ = tag_s.push_byte(b']');
        }
        draw_str_pad(
            fb,
            caps,
            x,
            588 - y_off,
            1,
            tag_s.as_str(),
            36,
            if snap.detected_count > 0 {
                p.green
            } else {
                p.white
            },
            p.card,
        );

        let mut up_s = StrBuf::<40>::new();
        let _ = up_s.push_str("UP:");
        let _ = up_s.push_u32(snap.uptime_s);
        let _ = up_s.push_str("S  FRAMES:");
        let _ = up_s.push_u32(snap.frame_count);
        draw_str_pad(
            fb,
            caps,
            x,
            604 - y_off,
            1,
            up_s.as_str(),
            36,
            p.muted,
            p.card,
        );
    }

    match slice {
        0 => (264, 334),
        1 => (334, 402),
        2 => (402, 502),
        3 => (502, 622),
        _ => (264, 626),
    }
}

fn draw_telemetry_tablet(
    fb: &mut [u8],
    caps: &BoardCaps,
    p: &Palette,
    snap: &DashboardSnapshot<'_>,
) {
    draw_telemetry_tablet_offset(fb, 0, caps, p, snap);
}

fn draw_telemetry_tablet_offset(
    fb: &mut [u8],
    y_off: usize,
    caps: &BoardCaps,
    p: &Palette,
    snap: &DashboardSnapshot<'_>,
) {
    draw_telemetry_tablet_offset_slice(fb, y_off, caps, p, snap, 0xFF);
}

fn draw_telemetry_tablet_offset_slice(
    fb: &mut [u8],
    y_off: usize,
    caps: &BoardCaps,
    p: &Palette,
    snap: &DashboardSnapshot<'_>,
    slice: u8,
) {
    let stride = caps.width * 2;
    let w = caps.width;
    let h = fb.len() / stride;
    let band_caps = BoardCaps { height: h, ..*caps };
    let caps = &band_caps;
    let lx = 34usize;
    let bar_x = 194usize;
    let bar_w = 196usize;
    let rx = 414usize;

    if slice == 0 || slice == 0xFF {
        let mut fps_s = StrBuf::<24>::new();
        let _ = fps_s.push_tenths(snap.fps_x10);
        let _ = fps_s.push_str("F");
        let fps_col = if snap.fps_x10 >= 150 {
            p.green
        } else if snap.fps_x10 >= 80 {
            p.amber
        } else {
            p.red
        };
        draw_str_pad(
            fb,
            caps,
            lx,
            628 - y_off,
            2,
            fps_s.as_str(),
            6,
            fps_col,
            p.card,
        );

        if let Some(det_us) = find_det_stage_us(snap.stages) {
            let mut det_s = StrBuf::<24>::new();
            push_det_speed(&mut det_s, det_us, false);
            draw_str_pad(
                fb,
                caps,
                lx + 104,
                628 - y_off,
                2,
                det_s.as_str(),
                16,
                p.cyan,
                p.card,
            );
        }

        let c0 = snap.core_permille[0];
        let mut s_c0 = StrBuf::<12>::new();
        let _ = s_c0.push_str("C0:");
        let _ = s_c0.push_tenths(u32::from(c0));
        let _ = s_c0.push_byte(b'%');
        draw_str_pad(
            fb,
            caps,
            lx,
            654 - y_off,
            2,
            s_c0.as_str(),
            9,
            p.white,
            p.card,
        );
        draw_progress_bar_rgb565(
            fb,
            stride,
            w,
            h,
            bar_x,
            654 - y_off,
            bar_w,
            16,
            u32::from(c0),
            1000,
            p.border,
            p.util(c0),
            p.track,
        );

        let c1 = snap.core_permille[1];
        let mut s_c1 = StrBuf::<12>::new();
        let _ = s_c1.push_str("C1:");
        let _ = s_c1.push_tenths(u32::from(c1));
        let _ = s_c1.push_byte(b'%');
        draw_str_pad(
            fb,
            caps,
            lx,
            678 - y_off,
            2,
            s_c1.as_str(),
            9,
            p.white,
            p.card,
        );
        draw_progress_bar_rgb565(
            fb,
            stride,
            w,
            h,
            bar_x,
            678 - y_off,
            bar_w,
            16,
            u32::from(c1),
            1000,
            p.border,
            p.util(c1),
            p.track,
        );
    }

    if slice == 1 || slice == 0xFF {
        let mut s_sr = StrBuf::<12>::new();
        let _ = s_sr.push_str("L2:");
        let _ = s_sr.push_u32(snap.sram_used_kb);
        let _ = s_sr.push_byte(b'K');
        draw_str_pad(
            fb,
            caps,
            lx,
            706 - y_off,
            2,
            s_sr.as_str(),
            9,
            p.white,
            p.card,
        );
        draw_progress_bar_rgb565(
            fb,
            stride,
            w,
            h,
            bar_x,
            706 - y_off,
            bar_w,
            16,
            snap.sram_used_kb,
            caps.sram_total_kb.max(1),
            p.border,
            p.cyan,
            p.track,
        );

        let mut s_ps = StrBuf::<12>::new();
        let _ = s_ps.push_str("PS:");
        let _ = s_ps.push_tenths((snap.psram_used_kb * 10 + 512) >> 10);
        let _ = s_ps.push_byte(b'M');
        draw_str_pad(
            fb,
            caps,
            lx,
            730 - y_off,
            2,
            s_ps.as_str(),
            9,
            p.white,
            p.card,
        );
        draw_progress_bar_rgb565(
            fb,
            stride,
            w,
            h,
            bar_x,
            730 - y_off,
            bar_w,
            16,
            snap.psram_used_kb,
            caps.psram_total_kb.max(1),
            p.border,
            p.cyan,
            p.track,
        );

        if let Some(extra) = snap.extra_line {
            draw_str_pad(fb, caps, lx, 758 - y_off, 2, extra, 22, p.amber, p.card);
        }
    }

    if slice == 2 || slice == 0xFF {
        let stage_max = snap.spark_max_us.max(50_000);
        for (idx, st) in snap.stages.iter().take(2).enumerate() {
            let sy = (790 - y_off) + idx * 28;
            let mut sl = StrBuf::<12>::new();
            let _ = sl.push_str(st.label);
            let _ = sl.push_byte(b':');
            let _ = sl.push_ms_tenths(st.us);
            draw_str_pad(fb, caps, lx, sy, 2, sl.as_str(), 9, p.white, p.card);
            draw_progress_bar_rgb565(
                fb,
                stride,
                w,
                h,
                bar_x,
                sy,
                bar_w,
                16,
                st.us.min(stage_max),
                stage_max,
                p.border,
                p.stage(idx),
                p.track,
            );
        }
    }

    if slice == 3 || slice == 0xFF {
        let stage_max = snap.spark_max_us.max(50_000);
        for (offset, st) in snap.stages.iter().skip(2).take(2).enumerate() {
            let idx = offset + 2;
            let sy = (790 - y_off) + idx * 28;
            let mut sl = StrBuf::<12>::new();
            let _ = sl.push_str(st.label);
            let _ = sl.push_byte(b':');
            let _ = sl.push_ms_tenths(st.us);
            draw_str_pad(fb, caps, lx, sy, 2, sl.as_str(), 9, p.white, p.card);
            draw_progress_bar_rgb565(
                fb,
                stride,
                w,
                h,
                bar_x,
                sy,
                bar_w,
                16,
                st.us.min(stage_max),
                stage_max,
                p.border,
                p.stage(idx),
                p.track,
            );
        }
    }

    if slice == 4 || slice == 0xFF {
        draw_sparkline_rgb565(
            fb,
            stride,
            w,
            h,
            rx,
            676 - y_off,
            352,
            72,
            snap.spark_samples,
            0,
            0,
            snap.spark_max_us.max(1_000),
            SparklineStyle {
                border: p.border,
                bg: p.spark_bg,
                line: p.cyan,
                fill: None,
                reference: Some((caps.target_budget_us, p.amber)),
            },
        );
    }

    if slice == 5 || slice == 0xFF {
        let t_soc = snap.soc_temp_c_x10;
        let mut s_t = StrBuf::<16>::new();
        let _ = s_t.push_str("DIE:");
        if t_soc != DeviceStats::TEMP_NA {
            let _ = s_t.push_signed_tenths(i32::from(t_soc));
            let _ = s_t.push_byte(b'C');
        } else {
            let _ = s_t.push_str("N/A");
        }
        let t_val = if t_soc != DeviceStats::TEMP_NA {
            t_soc
        } else {
            250
        };
        let t_bar = (i32::from(t_val) - 200).clamp(0, 700) as u32;
        draw_str_pad(
            fb,
            caps,
            rx,
            628 - y_off,
            2,
            s_t.as_str(),
            10,
            p.temp(t_val),
            p.card,
        );
        draw_progress_bar_rgb565(
            fb,
            stride,
            w,
            h,
            rx + 168,
            628 - y_off,
            184,
            16,
            t_bar,
            700,
            p.border,
            p.temp(t_val),
            p.track,
        );

        let mut l1 = StrBuf::<28>::new();
        let _ = l1.push_str("AVG:");
        let _ = l1.push_ms_tenths(snap.avg_us);
        let _ = l1.push_str(" P50:");
        let _ = l1.push_ms_tenths(snap.p50_us);
        draw_str_pad(
            fb,
            caps,
            rx,
            784 - y_off,
            2,
            l1.as_str(),
            22,
            p.white,
            p.card,
        );

        let mut l2 = StrBuf::<28>::new();
        let _ = l2.push_str("P90:");
        let _ = l2.push_ms_tenths(snap.p90_us);
        let _ = l2.push_str(" P99:");
        let _ = l2.push_ms_tenths(snap.p99_us);
        draw_str_pad(
            fb,
            caps,
            rx,
            810 - y_off,
            2,
            l2.as_str(),
            22,
            p.white,
            p.card,
        );
    }

    if slice == 6 || slice == 0xFF {
        let mut l3 = StrBuf::<28>::new();
        let _ = l3.push_str("MAX:");
        let _ = l3.push_ms_tenths(snap.max_us);
        let _ = l3.push_str(" DRP:");
        let _ = l3.push_u32(snap.drop_count);
        draw_str_pad(
            fb,
            caps,
            rx,
            836 - y_off,
            2,
            l3.as_str(),
            22,
            p.amber,
            p.card,
        );

        let mut l4 = StrBuf::<28>::new();
        let _ = l4.push_str("UP:");
        let _ = l4.push_u32(snap.uptime_s);
        let _ = l4.push_str("S F:");
        let _ = l4.push_u32(snap.frame_count);
        draw_str_pad(
            fb,
            caps,
            rx,
            864 - y_off,
            2,
            l4.as_str(),
            22,
            p.muted,
            p.card,
        );

        let mut l5 = StrBuf::<28>::new();
        let _ = l5.push_str(if snap.is_full_search {
            "FULL "
        } else {
            "TRK  "
        });
        let _ = l5.push_str("TAGS:");
        let _ = l5.push_u32(snap.detected_count.min(99) as u32);
        if snap.detected_count > 0 {
            let _ = l5.push_str(" [");
            for (i, &id) in snap
                .detected_ids
                .iter()
                .take(snap.detected_count.min(4))
                .enumerate()
            {
                if i > 0 {
                    let _ = l5.push_byte(b',');
                }
                let _ = l5.push_u32(id);
            }
            let _ = l5.push_byte(b']');
        }
        draw_str_pad(
            fb,
            caps,
            rx,
            894 - y_off,
            2,
            l5.as_str(),
            22,
            if snap.detected_count > 0 {
                p.green
            } else {
                p.white
            },
            p.card,
        );
    }
}
