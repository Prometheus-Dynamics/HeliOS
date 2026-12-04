//! Bare-metal 2-lane MIPI-CSI OV5647 live camera + Styx closed-loop AE/AWB & dual-core SWAR ISP +
//! Eidos `AprilTag16h5` `TrackedTagDetector` + IPPE 6-DOF pose triads + unified
//! `lab_demo_common::{dashboard, vision}` Device Stats & Stretch-Ladder Dashboard
//! on Waveshare ESP32-P4-WIFI6-POE-ETH-D (`10.1-DSI-TOUCH-A` 800x1280 JD9365DA).
//!
//! Sources (see `coord/boards.md`):
//! - Schematic: `ESP32-P4-WIFI6-POE-ETH-Schematic.pdf`
//!   - Shared MIPI-DSI (`J1`) / MIPI-CSI (`J3`) / `ES8311` (`U10`) I2C0 bus:
//!     `ESP_I2C_SCL = GPIO8`, `ESP_I2C_SDA = GPIO7` (2.2 kOhm pull-ups)
//!   - Type-C UART0 via CH343P: `TX = GPIO37`, `RX = GPIO38` (`esp-println` feature `"uart"`)
//!   - Stacked 32 MB 16-line DDR Hex PSRAM (`ESP32-P4NRW32`) @ 250 MHz (`MPLL 500 MHz / 2`)
//! - Display driver: `waveshare/esp_lcd_jd9365_10_1` v2.0.0 + `waveshare/esp32_p4_platform` v2.0.1
//! - Camera sensor driver: `lemnos-driver-ov5647` (`no_std`, SCCB over I2C0 `0x36`, ID `0x5647`).
//! - MIPI-CSI RX: `src/csi.rs` (upstream Espressif `esp-idf` v5.5 `mipi_csi_hal.c` +
//!   `esp_cam_ctlr_csi.c` + `dw_gdma_ll.h` over `esp32p4` 0.3.0 PAC + `VDMA_CH1`).
//! - Bayer8 SWAR ISP & AE/AWB: `styx_simd::isp::{ae_awb, bayer8}`.
//! - Fiducial tracking & pose: `eidos-aruco` + `eidos-detectors` (`TrackedTagDetector`,
//!   `AprilTag16h5`, `CameraCalibrationF32` IPPE 6-DOF).
//! - Telemetry & Dashboard: `daedalus_cpu::chip::{CoreLoadTracker, DeviceStats, FpsMeter,
//!   RollingLogLinearHist, SampleRing, StrBuf}` + `lab_demo_common::{dashboard, vision}`.

#![no_std]
#![no_main]

extern crate alloc;

mod csi;
mod dual_core;
mod eth_net;
#[cfg(any(feature = "hires-probe", feature = "clip-capture"))]
mod hires_and_clip;
mod jd9365;
mod mcu_host;
mod ppa_srm;

use alloc::{boxed::Box, vec, vec::Vec};

use daedalus_cpu::chip::{
    CoreLoadTracker, DeviceStats, FpsMeter, RollingLogLinearHist, SampleRing, StrBuf,
};
use eidos_aruco::{
    ArucoDictionary, CameraCalibrationF32, CornerRefinerConfig, MarkerValidationConfig,
    MarkerValidator, OnlineFocalEstimatorF32, QuadDecodePolicy, QuadDetectionDecoder,
    TagPoseSolutionF32,
    dictionaries::{DICT_4X4_50, DICT_APRILTAG_16H5, DICT_APRILTAG_36H11},
};
use eidos_detectors::aruco::{
    TrackedTagConfig, TrackedTagDetector, TrackedTagOutput, TrackedTagStages,
};
use eidos_core::BandExecutor;
use eidos_frame::{StaticMutMemory, frame_in_memory};
use embedded_hal::{delay::DelayNs, i2c::I2c as EhI2c};
use esp32p4::{LP_PERI, LP_TSENS, UART0};
use esp_alloc::{HeapRegion, MemoryCapability};
use esp_backtrace as _;
use esp_hal::{
    clock::CpuClock,
    delay::Delay,
    i2c::master::{Config as I2cConfig, I2c, SoftwareTimeout},
    mipi_dsi::{Config as MipiDsiConfig, DataLanes, MipiDsi},
    peripherals::{MIPI_DSI_BRIDGE, MIPI_DSI_HOST, VDMA},
    psram::{Psram, PsramConfig},
    time::{Duration, Instant, Rate},
};
use esp_println::println;
use helios_mcu::{
    engine::{CameraFault, LoopLatency, MAX_DETECTIONS, PipelineLatency, TagObservation},
    graph::{ActiveGraphPlan, SearchMode, VisionWorkload},
    node::SystemMetrics,
};
use lab_demo_common::{
    Clock,
    dashboard::{
        AR_POSE_SMOOTHER_CONFIG, ArCubeScratch, ArPoseSmoother, BoardCaps, CachedCard1, PixelOrder,
        ProjectedArCube, StageBar, blit_rgb565_rect_u32, draw_blob_overlays_clipped, draw_chrome,
        draw_r8_live_frame, draw_sobel_edges_in_viewport, draw_tablet_telemetry_slice_in_band,
        draw_viewport_ar_cube_lines_band_u16, draw_viewport_fault_banner,
        draw_viewport_tag_overlays_clipped, draw_viewport_triads_clipped,
        project_smoothed_ar_cubes_f32_with_scratch, render_det_speed_badge_rgb565,
        render_tag_card_to_l2, select_largest_tag_indices, solve_projected_triads_f32,
        solve_raw_tag_poses_indexed_f32, viewport_rect,
    },
    esp::EspClock,
    vision::{
        BTC4_WIRE_HDR_BYTES, BenchRow, BenchSuiteSpec, LiveTagRunner, hue_range_to_color_gate,
        run_bench_suite, run_bench_suite_coarse, write_btc4_wire_header,
    },
};
use lemnos_driver_gt911::Gt911;
use lemnos_driver_ov5647::{
    CHIP_ID as OV5647_CHIP_ID, Mode as Ov5647Mode, Ov5647, SensorConfig as Ov5647Config,
    TestPattern as Ov5647TestPattern, reg as ov5647_reg,
};
use styx_format::{FourCc, MediaFormat, Resolution, plane_sizes};
use styx_simd::{
    isp::{
        ae_awb::{
            AeConfig, BayerStats, FrameHealthVerdict, GammaCurve, GammaLut,
            compute_gray_world_gains_q8, uyvy_frame_health_band,
        },
        uyvy_to_btc4_5x_band,
    },
    mcu::{
        Blob, BlobConnectivity, Btc4x4, Rgb565Order, TabBarStyle, draw_tab_bar_rgb565,
        hit_test_tab_bar, r8_find_blobs, r8_sobel_mag_band, rgb565_color_mask_band,
    },
};

use crate::{
    csi::{MipiCsiRx, cache_invalidate_psram, cache_writeback_psram, with_cache_sync_lock},
    dual_core::{
        DualCoreExecutor, abort_uart0_tx, copy_btc4_staged_l2, enable_uart0_rx,
        encode_and_start_uart0_tx_l2, flush_uart0_rx_tail, is_uart0_tx_active,
        pause_uart0_rx_and_clear, pop_uart0_rx, stage_btc4_band_l2, start_uart0_tx_copy,
    },
    eth_net::{P4EthNet, P4EthPins},
    jd9365::{
        DSI_LANE_BIT_RATE_MBPS, FRAME_BYTES, LCD_HEIGHT, LCD_WIDTH, dpi_config_rgb565,
        init_10_1_dsi_touch_a_traced,
    },
    mcu_host::{HmcuRxSplitter, P4HeliosMcu},
    ppa_srm::PpaSrm,
};

esp_bootloader_esp_idf::esp_app_desc!();

#[cfg(feature = "clip-replay")]
const W_QVGA: usize = 320;
#[cfg(feature = "clip-replay")]
const H_QVGA: usize = 240;

/// Exact 5:2 SWAR downsample (`styx_simd::isp::rgb565_le_to_btc4_decimated_band`) of PPA's
/// `640x360` RGB565 viewport for the Proof 3 live USB `BTC4` stream: `256x144` (`64x36` blocks =
/// `9,216 B` payload / `9,232 B` wire frame) — 25% faster encode & relay while preserving exact
/// horizontal pixel density so `s3-316`, `c5`, and `c3` decode live wall AprilTags cleanly!
const W_BTC4_STREAM: usize = 256;
const H_BTC4_STREAM: usize = 144;

const W_480P: usize = 640;
const H_480P: usize = 480;
const BYTES_480P: usize = W_480P * H_480P;

const H_960P: usize = 960;

/// Live high-FPS HD camera geometry: `1280x720` packed `YUV422 UYVY` (`2 B/px` = `1,843,200 B`,
/// exact `3600 x 512 B` MIPI-CSI DMA bursts) scaled `0.5x` by PPA SRM to `640x360` centered
/// inside the `640x480` viewport at `CAM_Y_OFF = 64` (16-px aligned).
const W_CAM: usize = 1280;
const H_CAM: usize = 720;
const BYTES_CAM_UYVY: usize = W_CAM * H_CAM * 2;
const W_VP_CAM: usize = 640;
const H_VP_CAM: usize = 360; // Exact 0.5x vertical height of 1280x720 PPA SRM output
const CAM_Y_OFF: usize = 64; // (480 - 360) / 2 rounded to 16-px PPA alignment
/// Offscreen PSRAM buffer geometry for flicker-free atomic 3-FB Card 1 Hardware PPA 1x stamping
/// (`y = 624..912`, 16-px aligned height `288`, exact 64B-aligned size `460,800 B`), stamped as
/// 8 widget-aligned 16-px rects (`<= 61 KB`, `~0.45–0.60 ms` each — 100% hidden inside the `0.75 ms`
/// 2-core AR cube wireframe draw!) across 3 consecutive FBs each: ZERO graph/bar flicker AND
/// locked `63.6 FPS` (`15.87 ms` MAX, `0` SOF misses!).
const CARD1_BUF_Y: usize = 624;
const CARD1_BUF_H: usize = 288;
const CARD1_BUF_BYTES: usize = LCD_WIDTH * CARD1_BUF_H * 2;
/// `(src_x, src_y_rel, blk_w, blk_h)` — every widget (sparkline, DIE, latency stats, bars) sits
/// wholly inside one rect (`<= 61,440 B`, all multiples of 16 px).
const CARD1_WIDGET_RECTS: [(u32, u32, u32, u32); 8] = [
    (400, 48, 384, 80),  // 0: ENTIRE 352x72 Sparkline (`y=672..752`, 61 KB, ~0.60 ms)
    (400, 0, 384, 48),   // 1: DIE temp + bar (`y=624..672`, 37 KB, ~0.35 ms)
    (400, 144, 384, 64), // 2: AVG/P50 + P90/P99 (`y=768..832`, 49 KB, ~0.48 ms)
    (400, 208, 384, 80), // 3: MAX/DRP + UP/F + TAGS (`y=832..912`, 61 KB, ~0.60 ms)
    (32, 0, 368, 80),    // 4: FPS + DET + C0/C1 (`y=624..704`, 59 KB, ~0.57 ms)
    (32, 80, 368, 80),   // 5: L2/PS + AE extra (`y=704..784`, 59 KB, ~0.57 ms)
    (32, 160, 368, 64),  // 6: Stage bars 0..1 (`y=784..848`, 47 KB, ~0.46 ms)
    (32, 208, 368, 80),  // 7: Stage bars 2..3 (`y=832..912`, 59 KB, ~0.57 ms)
];

const W_720P: usize = 1280;
const H_720P: usize = 720;

const W_1080P: usize = 1920;
const H_1080P: usize = 1080;
const BYTES_1080P: usize = W_1080P * H_1080P;

const LCD_STRIDE: usize = LCD_WIDTH * 2;

const I2C_FREQ_KHZ: u32 = 100;
/// `216 KiB` primary L2MEM heap + `64 KiB` bootloader-reclaimed `dram2_seg` (`0x4ffa_dfc0..0x4ffb_efc0`)
/// = `280 KiB` internal 400 MHz L2MEM heap (leaving `48.7 KiB` internal L2MEM for `.rwtext.hot` +
/// `71.1 KiB` Core 0 `.stack` while keeping 100% of Eidos's ~254 KiB hot buffers on-chip!).
const L2_HEAP_BYTES: usize = (216 + 64) * 1024;
const PSRAM_HEAP_BYTES: usize = 12 * 1024 * 1024;
const PSRAM_STATIC_BYTES: usize = 3 * FRAME_BYTES + 2 * BYTES_CAM_UYVY + BYTES_1080P;
const PSRAM_TOTAL_KB: u32 = 32 * 1024;

const BOARD_CAPS: BoardCaps = BoardCaps {
    board_name: "ESP32-P4 10.1",
    chip_label: "400M 2C 32M PS",
    stream_label: "CAM 720P HW-ISP",
    width: LCD_WIDTH,
    height: LCD_HEIGHT,
    order: PixelOrder::LittleEndian,
    core_count: 2,
    sram_total_kb: (L2_HEAP_BYTES >> 10) as u32,
    psram_total_kb: PSRAM_TOTAL_KB,
    target_budget_us: 15_724,
};

/// Approximate pinhole intrinsics for shifted `1280x720` OV5647 (`2x2` binned 16:9 HD crop,
/// `X_START=0, ISP_X_OFF=20` [+12 px], `Y_START=404` [+80 px] -> optical center `(628, 280)`).
const OV5647_720P_CAL: CameraCalibrationF32 =
    CameraCalibrationF32::pinhole(1256.0, 1256.0, 628.0, 280.0);

/// OV5647 `Mode::Hd720pRaw8` (`BINNED_1296X972_10BPP` + `WINDOW_1280X720_60FPS_OVERRIDE` +
/// `PLL_CTRL0 = 0x18` RAW8) with `0x3036 = 0x57` (`87.0 MHz` SCLK on the Waveshare module's
/// 24 MHz crystal — strictly inside OV5647's Linux-verified `87.5 MHz` 5MP analog pixel-array/ADC
/// ceiling; `87 MHz * 8 / 2 = 348 Mbps` per MIPI lane -> `hs_freq_sel = 0x05`, `330..359 Mbps`!).
const OV5647_720P_RAW8_LANE_MBPS: u32 = 348;
/// OV5647 `PLL_CTRL2` (`0x3036`) multiplier = `87` (`87.0 MHz` pixel rate, `20.6897 us/line` @ `HTS=1800`).
const OV5647_720P_PLL_MULT: u8 = 0x57;
/// `VTS = 760` (`0x02F8`) @ `87.0 MHz` / `HTS = 1800` -> `15.724 ms` = **`63.60 Hz`** with `40`
/// lines (`828 us`) of VBLANK (>40x wider than `arm_capture`'s ~20 us re-arm window!).
const OV5647_720P_VTS: u16 = 760;
const BYTES_720P_RAW8: usize = W_CAM * H_CAM;

/// Closed-loop AE policy for live `1280x720@63.6` OV5647 through ESP32-P4 inline silicon
/// HW ISP (sRGB gamma already applied in silicon -> target `Y = 124` in `[0..255]`, `max_exposure_us`
/// capped at `14_800 us` (`671 lines = 13.88 ms` actual @ `87 MHz`, strictly `< VTS - 4 = 756`!),
/// with digital `disp_boost_q8` applied directly in `ISP::WBG` hardware at `0 us` CPU cost!).
const AE_CFG: AeConfig = AeConfig {
    max_exposure_us: 14_800,
    target_luma: 124,
    max_gain_q8: 8192,
    max_disp_boost_q8: 512,
    deadband: 12,
    step_shift: 1,
    ..AeConfig::low_noise_30fps()
};

const AWB_MIN_GAIN_Q8: u16 = 192; // 0.75x
const AWB_MAX_GAIN_Q8: u16 = 512; // 2.00x

fn heap_used_bytes() -> usize {
    esp_alloc::HEAP.used()
}

/// ESP32-P4 hardware non-cacheable PSRAM virtual-address offset (`0x4800_0000 -> 0x8800_0000`,
/// verified in `esp-hal-1.2.3/src/psram/esp32p4.rs:281`). Writing framebuffers through the
/// non-cacheable alias eliminates 64-byte Write-Allocate RFO reads and L1/L2 cache eviction
/// storms (cutting PSRAM traffic by >2x on streaming demosaic and >10x on sparse HUD overlays)
/// while keeping L1+L2 caches 100% hot for `csi_buf`, `luma_qvga`, and Eidos!
const PSRAM_NON_CACHEABLE_OFFSET: usize = 0x4000_0000;

/// Returns a mutable slice to the hardware non-cacheable alias (`0x88xx_xxxx`) of a PSRAM
/// framebuffer slice (`0x48xx_xxxx`).
///
/// # Safety
/// The caller must guarantee that no cached (`0x48xx_xxxx`) lines for `fb` remain dirty or resident
/// in L1/L2 cache (enforced once after startup `draw_chrome` via writeback + invalidate) and that
/// all subsequent CPU writes use only this alias.
#[inline]
unsafe fn psram_fb_uncached_mut(fb: &mut [u8]) -> &mut [u8] {
    let addr = fb.as_mut_ptr() as usize;
    debug_assert!((0x4800_0000..0x4C00_0000).contains(&addr));
    let nc_ptr = (addr | PSRAM_NON_CACHEABLE_OFFSET) as *mut u8;
    unsafe { core::slice::from_raw_parts_mut(nc_ptr, fb.len()) }
}

/// Non-blocking UART0 TX FIFO refill for on-demand live `BTC4` camera tap (`Proof 3`).
const UART0_FAST_BAUD_2M: u32 = 2_000_000;
const UART0_FAST_BAUD_3M: u32 = 3_000_000;
const UART0_FAST_WATCHDOG_US: u64 = 5_000_000;

/// Builds the 16 uniform sRGB gamma knee points (`x = 16, 32, ..., 240, 255`) for ESP32-P4's
/// hardware `ISP::GAMMA` piecewise-linear block directly from `styx_simd::isp::ae_awb::GammaLut`.
fn build_srgb_gamma_16() -> [u8; 16] {
    let lut = GammaLut::from_curve(GammaCurve::Srgb);
    let mut pts = [0u8; 16];
    for (i, dst) in pts.iter_mut().enumerate() {
        let x = ((i + 1) * 16).min(255);
        *dst = lut.table[x];
    }
    pts
}

/// Subsampled AE/AWB metering over `1280x960` packed `YUV422 UYVY` (`[U, Y0, V, Y1]`, full-range
/// BT.601) at stride `step` (~40 us for `step = 16`, 4,800 samples), producing a standard Styx
/// [`BayerStats`] so `AeConfig::step_from_stats` & `compute_gray_world_gains_q8` drive the OV5647
/// exposure/gain and ESP32-P4 hardware `ISP::WBG` cleanly in closed loop!
fn uyvy_stats_band(
    uyvy: &[u8],
    width: usize,
    height: usize,
    step: usize,
    clip_threshold: u8,
) -> BayerStats {
    let mut st = BayerStats::empty();
    let row_bytes = width * 2;
    let step_x = step.max(2) & !1; // even pixel offset so `x * 2` lands on `[U, Y0, V, Y1]`
    let mut y = 0usize;
    while y < height {
        let row = &uyvy[y * row_bytes..(y + 1) * row_bytes];
        let mut x = 0usize;
        while x + 1 < width {
            let o = x * 2;
            let u = i32::from(row[o]) - 128;
            let y0 = i32::from(row[o + 1]);
            let v = i32::from(row[o + 2]) - 128;
            let r = (y0 + ((359 * v) >> 8)).clamp(0, 255) as u8;
            let g = (y0 - ((88 * u + 183 * v) >> 8)).clamp(0, 255) as u8;
            let b = (y0 + ((454 * u) >> 8)).clamp(0, 255) as u8;
            let luma = y0 as u8;
            st.sum_r += u64::from(r);
            st.sum_g += u64::from(g);
            st.sum_b += u64::from(b);
            st.count_r += 1;
            st.count_g += 1;
            st.count_b += 1;
            st.clipped_high += u32::from(luma >= clip_threshold);
            st.min_luma = core::hint::select_unpredictable(luma < st.min_luma, luma, st.min_luma);
            st.max_luma = core::hint::select_unpredictable(luma > st.max_luma, luma, st.max_luma);
            x += step_x;
        }
        y += step.max(1);
    }
    st
}

#[inline]
fn uart0_read_clkdiv() -> (u16, u8) {
    let uart = unsafe { &*UART0::ptr() };
    let r = uart.clkdiv().read();
    (r.clkdiv().bits(), r.clkdiv_frag().bits())
}

#[inline]
fn uart0_clkdiv_for_baud(boot_clkdiv: u16, boot_frag: u8, target_baud: u32) -> (u16, u8) {
    let boot_x16 = u64::from(boot_clkdiv) * 16 + u64::from(boot_frag);
    let new_x16 = (boot_x16 * 115_200 + u64::from(target_baud / 2)) / u64::from(target_baud);
    let div = (new_x16 / 16).clamp(1, 0x0FFF) as u16;
    let frag = (new_x16 % 16) as u8;
    (div, frag)
}

fn uart0_wait_tx_idle(clock: &EspClock, guard_us: u64) {
    let uart = unsafe { &*UART0::ptr() };
    let t0 = clock.now_us();
    while uart.status().read().txfifo_cnt().bits() > 0
        && clock.now_us().saturating_sub(t0) < 50_000
    {}
    let t1 = clock.now_us();
    while clock.now_us().saturating_sub(t1) < guard_us {}
}

const FULL_SEARCH_EVERY: u32 = 50;

/// Builds the live zero-copy `1280x960 UYVY` `TrackedTagDetector` on the heap so neither
/// `main`'s prologue nor the caller keeps ~12 KiB of tracker state on Core 0's stack.
#[inline(never)]
fn build_live_tracker(dict: &'static ArucoDictionary) -> Box<TrackedTagDetector> {
    let mut stages = TrackedTagStages::fast(dict);
    stages.decoder = QuadDetectionDecoder::new_with_policy(
        dict,
        0,
        QuadDecodePolicy {
            validation: None,
            ..QuadDecodePolicy::ADAPTIVE
        },
    )
    .with_weak_decode_refine(Some(CornerRefinerConfig::FAST));
    stages.validator = MarkerValidator::new(
        dict,
        MarkerValidationConfig {
            min_perimeter_permille: 75,
            min_distance_to_border: 4,
            error_correction_percent: 0,
            max_border_error_percent: 10,
            min_contrast: 28,
            ..MarkerValidationConfig::DEFAULT
        },
    );
    let mut trk_cfg = TrackedTagConfig::FAST_TRACK;
    trk_cfg.tracking.max_tracks = 64;
    trk_cfg.tracking.full_search_every = FULL_SEARCH_EVERY;
    Box::new(
        TrackedTagDetector::new(stages, trk_cfg)
            .with_level_shift(2)
            .with_discovery_slices(16)
            .with_max_discovery_quads_per_slice(16),
    )
}

#[inline(never)]
fn alloc_pose_smoother() -> Box<ArPoseSmoother<64>> {
    Box::new(ArPoseSmoother::<64>::new(AR_POSE_SMOOTHER_CONFIG))
}

#[inline(never)]
fn alloc_focal_est() -> Box<OnlineFocalEstimatorF32<64>> {
    Box::new(OnlineFocalEstimatorF32::<64>::new(
        OV5647_720P_CAL.cx,
        OV5647_720P_CAL.cy,
    ))
}

#[inline(never)]
fn alloc_tag_out() -> Box<TrackedTagOutput> {
    Box::new(TrackedTagOutput::default())
}

#[inline(never)]
fn alloc_cached_card1() -> Box<CachedCard1> {
    Box::new(CachedCard1::empty(BOARD_CAPS.target_budget_us * 2))
}

fn uart0_set_clkdiv(clock: &EspClock, clkdiv: u16, frag: u8, guard_us: u64) {
    pause_uart0_rx_and_clear();
    uart0_wait_tx_idle(clock, guard_us);
    let uart = unsafe { &*UART0::ptr() };
    uart.clkdiv().write(|w| unsafe {
        w.clkdiv().bits(clkdiv);
        w.clkdiv_frag().bits(frag)
    });
    uart.reg_update().write(|w| w.reg_update().set_bit());
    let t0 = clock.now_us();
    while uart.reg_update().read().reg_update().bit_is_set()
        && clock.now_us().saturating_sub(t0) < 5_000
    {}
    while uart.status().read().rxfifo_cnt().bits() > 0 {
        let _ = uart.fifo().read().rxfifo_rd_byte().bits();
    }
    enable_uart0_rx();
}

/// Non-blocking `UART0` Proof 3 live `BTC4` streamer supporting legacy `115200` baud single-frame
/// taps (`b'F'`) AND dynamic `2,000,000` (`HI2M`->`OK2M`) / `4,000,000` (`HI4M`->`OK4M`) baud
/// continuous streaming (refreshed by `b'K'`, cleanly reverted on `b'Q'` or 5 s watchdog).
/// Actual TX FIFO draining runs lock-free in the background on HP Core 1!
struct Uart0StreamState {
    boot_clkdiv: u16,
    boot_frag: u8,
    fast2m_clkdiv: u16,
    fast2m_frag: u8,
    fast3m_clkdiv: u16,
    fast3m_frag: u8,
    fast_stream: bool,
    last_keepalive_us: u64,
    cmd_win: [u8; 4],
    seq: u32,
}

impl Uart0StreamState {
    fn new(boot_clkdiv: u16, boot_frag: u8) -> Self {
        let (fast2m_clkdiv, fast2m_frag) =
            uart0_clkdiv_for_baud(boot_clkdiv, boot_frag, UART0_FAST_BAUD_2M);
        let (fast3m_clkdiv, fast3m_frag) =
            uart0_clkdiv_for_baud(boot_clkdiv, boot_frag, UART0_FAST_BAUD_3M);
        Self {
            boot_clkdiv,
            boot_frag,
            fast2m_clkdiv,
            fast2m_frag,
            fast3m_clkdiv,
            fast3m_frag,
            fast_stream: false,
            last_keepalive_us: 0,
            cmd_win: [0; 4],
            seq: 0,
        }
    }

    #[inline]
    fn tx_idle(&self) -> bool {
        !is_uart0_tx_active()
    }

    #[inline]
    fn can_print_text(&self) -> bool {
        !self.fast_stream && self.tx_idle()
    }

    fn revert_to_boot_baud(&mut self, clock: &EspClock, reason: &str) {
        abort_uart0_tx();
        self.fast_stream = false;
        self.cmd_win = [0; 4];
        uart0_set_clkdiv(clock, self.boot_clkdiv, self.boot_frag, 300);
        println!(
            "UART0 BTC4 fast-stream stopped ({}) -> reverted to 115200 baud (div={}/{})",
            reason, self.boot_clkdiv, self.boot_frag
        );
    }

    /// Polls lock-free Core 1 `UART0` RX ring buffer + watchdog, separating `HMCU` v1 binary
    /// frames cleanly from `BTC4` control commands (`HI2M`/`HI3M`/`K`/`Q`/`F`). Returns `true`
    /// if a new `BTC4` frame should be encoded.
    fn poll_rx_and_watchdog(&mut self, clock: &EspClock, hmcu_rx: &mut HmcuRxSplitter) -> bool {
        let now = clock.now_us();
        let uart = unsafe { &*UART0::ptr() };
        let mut legacy_trigger = false;
        let mut enter_mode: u8 = 0; // 0=none, 2=2Mbps, 3=3Mbps
        let mut quit_fast = false;

        flush_uart0_rx_tail();
        hmcu_rx.expire_stale_partial(now, 200_000);
        while let Some(b) = pop_uart0_rx() {
            if hmcu_rx.push_byte(b, now) {
                if self.fast_stream {
                    self.last_keepalive_us = now;
                }
                continue;
            }
            if self.fast_stream {
                if b == b'K' {
                    self.last_keepalive_us = now;
                }
                self.cmd_win[0] = self.cmd_win[1];
                self.cmd_win[1] = self.cmd_win[2];
                self.cmd_win[2] = self.cmd_win[3];
                self.cmd_win[3] = b;
                if &self.cmd_win == b"BYE!" {
                    quit_fast = true;
                    self.cmd_win = [0; 4];
                }
            } else {
                self.cmd_win[0] = self.cmd_win[1];
                self.cmd_win[1] = self.cmd_win[2];
                self.cmd_win[2] = self.cmd_win[3];
                self.cmd_win[3] = b;
                if &self.cmd_win == b"HI3M" {
                    enter_mode = 3;
                    self.cmd_win = [0; 4];
                } else if &self.cmd_win == b"HI2M" {
                    enter_mode = 2;
                    self.cmd_win = [0; 4];
                } else if b == b'F' {
                    legacy_trigger = true;
                }
            }
        }

        if quit_fast && self.fast_stream {
            self.revert_to_boot_baud(clock, "host Q");
            return false;
        }

        if self.fast_stream && now.saturating_sub(self.last_keepalive_us) > UART0_FAST_WATCHDOG_US {
            self.revert_to_boot_baud(clock, "5s keepalive watchdog");
            return false;
        }

        if enter_mode != 0 && !self.fast_stream {
            abort_uart0_tx();
            // Discard any stale 115200-baud boot log bytes still sitting in UART0 TX FIFO instead
            // of spinning up to ~11.1 ms draining them before switching to 2 Mbps (`HI2M`->`OK2M`).
            // On ESP32-P4, `UART_CONF0` is in the `reg_update` shadow domain, so pulse
            // `reg_update` after setting and clearing `txfifo_rst` so the FIFO actually flushes!
            uart.conf0().modify(|_, w| w.txfifo_rst().set_bit());
            uart.reg_update().write(|w| w.reg_update().set_bit());
            let t_rst0 = clock.now_us();
            while uart.reg_update().read().reg_update().bit_is_set()
                && clock.now_us().saturating_sub(t_rst0) < 1_000
            {}
            uart.conf0().modify(|_, w| w.txfifo_rst().clear_bit());
            uart.reg_update().write(|w| w.reg_update().set_bit());
            let t_rst1 = clock.now_us();
            while uart.reg_update().read().reg_update().bit_is_set()
                && clock.now_us().saturating_sub(t_rst1) < 1_000
            {}
            let (ack, div, frag) = if enter_mode == 3 {
                (b"\nOK3M\n", self.fast3m_clkdiv, self.fast3m_frag)
            } else {
                (b"\nOK2M\n", self.fast2m_clkdiv, self.fast2m_frag)
            };
            for &b in ack {
                uart.fifo().write(|w| unsafe { w.rxfifo_rd_byte().bits(b) });
            }
            uart0_set_clkdiv(clock, div, frag, 400);
            self.fast_stream = true;
            self.last_keepalive_us = clock.now_us();
        }

        self.tx_idle() && (self.fast_stream || legacy_trigger)
    }
}

fn read_reg8<I: EhI2c>(i2c: &mut I, addr: u8, reg: u8) -> Option<u8> {
    let mut b = [0u8; 1];
    i2c.write_read(addr, &[reg], &mut b).ok().map(|()| b[0])
}

fn read_reg16_be<I: EhI2c>(i2c: &mut I, addr: u8, reg: u16) -> Option<[u8; 2]> {
    let mut b = [0u8; 2];
    i2c.write_read(addr, &reg.to_be_bytes(), &mut b)
        .ok()
        .map(|()| b)
}

fn read_reg16_n<I: EhI2c, const N: usize>(i2c: &mut I, addr: u8, reg: u16) -> Option<[u8; N]> {
    let mut b = [0u8; N];
    i2c.write_read(addr, &reg.to_be_bytes(), &mut b)
        .ok()
        .map(|()| b)
}

fn probe_i2c_device<I: EhI2c>(i2c: &mut I, addr: u8) {
    match addr {
        0x18 => {
            let id1 = read_reg8(i2c, addr, 0xFD);
            let id2 = read_reg8(i2c, addr, 0xFE);
            let ver = read_reg8(i2c, addr, 0xFF);
            println!(
                "    -> ES8311 audio codec: ID1={:?} ID2={:?} VER={:?}",
                id1, id2, ver
            );
        }
        0x36 => {
            if let Some([hi, lo]) = read_reg16_be(i2c, addr, 0x300A) {
                println!(
                    "    -> OV5647 camera sensor: reg 0x300A..0B = 0x{:02x}{:02x}",
                    hi, lo
                );
            }
        }
        0x45 => {
            let r80 = read_reg8(i2c, addr, 0x80);
            let r81 = read_reg8(i2c, addr, 0x81);
            let r82 = read_reg8(i2c, addr, 0x82);
            let r85 = read_reg8(i2c, addr, 0x85);
            println!(
                "    -> Waveshare DSI MCU: reg80={:?} reg81={:?} reg82={:?} reg85={:?}",
                r80, r81, r82, r85
            );
        }
        0x14 | 0x5D => {
            if let Some(hdr) = read_reg16_n::<_, 10>(i2c, addr, 0x8140) {
                let s = core::str::from_utf8(&hdr[..4]).unwrap_or("?");
                let fw = u16::from_le_bytes([hdr[4], hdr[5]]);
                println!("    -> GT9xx touch: product={:?} fw={:#06x}", s, fw);
            }
        }
        _ => {
            let r00 = read_reg8(i2c, addr, 0x00);
            println!("    -> generic I2C device: reg8(0x00)={:?}", r00);
        }
    }
}

fn scan_i2c_bus<I: EhI2c>(i2c: &mut I, delay: &mut Delay, label: &str) -> Vec<u8> {
    println!(
        "I2C0 scan [{}] (SCL=GPIO8, SDA=GPIO7, {} kHz, 0x08..=0x77):",
        label, I2C_FREQ_KHZ
    );
    let mut found_addrs = Vec::<u8>::new();
    for addr in 0x08u8..=0x77 {
        let mut dummy = [0u8; 1];
        let ack = i2c.write(addr, &[]).is_ok() || i2c.read(addr, &mut dummy).is_ok();
        if ack {
            found_addrs.push(addr);
            println!("  I2C ACK at 0x{:02x}", addr);
            probe_i2c_device(i2c, addr);
            delay.delay_ms(2);
        }
    }
    println!(
        "I2C0 scan [{}] complete: {} device(s) found: {:02x?}",
        label,
        found_addrs.len(),
        found_addrs
    );
    found_addrs
}

/// Initializes an `Ov5647` driver instance in `Hd720pRaw8` (`1280x720` 2x2 binned, `HTS=1800`,
/// `PLL_CTRL2=0x60` -> `96.0 MHz` SCLK / `384 Mbps` 2-lane RAW8, `VTS=888` -> `60.06 Hz` with
/// `3.15 ms` VBLANK, bench vertical crop `Y=404..=1859` preserving `BGGR` phase), leaving MIPI
/// lanes cleanly in LP-11 `stream_off` idle.
fn init_ov5647_live<I: EhI2c>(cam: &mut Ov5647<I>, delay: &mut Delay) -> bool {
    println!("--- Lemnos `lemnos-driver-ov5647` live silicon init (I2C0 0x36) ---");
    let id = match cam.chip_id() {
        Ok(id) => id,
        Err(st) => {
            println!("OV5647 chip_id() failed: {:?}", st);
            return false;
        }
    };
    if id != OV5647_CHIP_ID || cam.probe().is_err() {
        println!("OV5647 probe mismatch: id={:#06x}", id);
        return false;
    }
    if let Err(st) = cam.configure_mode(Ov5647Mode::Hd720pRaw8, delay) {
        println!("OV5647 configure_mode(Hd720pRaw8) failed: {:?}", st);
        return false;
    }
    // Cap PLL multiplier to `0x60` (96 -> `96.0 MHz` SCLK, `384 Mbps` 2-lane RAW8) strictly inside
    // OV5647 datasheet Section 5.1 `96 MHz` SCLK / `800 MHz` VCO limits, shift vertical crop to
    // `Y=404..=1859` (even..odd -> BGGR preserved) for the bench wall AprilTags, and lock `VTS`.
    let _ = cam.write_reg(0x3036, OV5647_720P_PLL_MULT);
    let _ = cam.write_reg(0x3802, 0x01); // TIMING_Y_START = 404 (even -> BGGR preserved)
    let _ = cam.write_reg(0x3803, 0x94);
    let _ = cam.write_reg(0x3806, 0x07); // TIMING_Y_END = 1859 (1456 raw rows -> 728 binned rows)
    let _ = cam.write_reg(0x3807, 0x43);
    let _ = cam.set_vts(OV5647_720P_VTS);

    let pll0 = cam.read_reg(ov5647_reg::PLL_CTRL0).unwrap_or(0);
    let pll1 = cam.read_reg(0x3035).unwrap_or(0);
    let pll2 = cam.read_reg(0x3036).unwrap_or(0);
    let pll3 = cam.read_reg(0x3037).unwrap_or(0);
    let sclk = cam.read_reg(0x3106).unwrap_or(0);
    let vts_hi = cam.read_reg(ov5647_reg::VTS_HI).unwrap_or(0);
    let vts_lo = cam.read_reg(ov5647_reg::VTS_LO).unwrap_or(0);
    let vts = u16::from_be_bytes([vts_hi, vts_lo]);
    let ok = pll0 == 0x18 && pll2 == OV5647_720P_PLL_MULT && vts == OV5647_720P_VTS;
    println!(
        "OV5647 ready [{}]: id={:#06x} Hd720pRaw8 PLL[3034..3037]=[{:02x},{:02x},{:02x},{:02x}] 3106={:02x} VTS={:#06x}",
        if ok { "PASS" } else { "FAIL" },
        id,
        pll0,
        pll1,
        pll2,
        pll3,
        sclk,
        vts
    );
    ok
}

/// Computes `(min, max, mean, changed_from_sentinel)` over a `640x480` raw Bayer frame.
fn raw8_stats(buf: &[u8], sentinel: u8) -> (u8, u8, u32, usize) {
    let mut min_v = 255u8;
    let mut max_v = 0u8;
    let mut sum = 0u64;
    let mut changed = 0usize;
    for &b in buf {
        if b < min_v {
            min_v = b;
        }
        if b > max_v {
            max_v = b;
        }
        sum += u64::from(b);
        if b != sentinel {
            changed += 1;
        }
    }
    let mean = (sum / (buf.len().max(1) as u64)) as u32;
    (min_v, max_v, mean, changed)
}

/// Timeout-bounded MIPI-DSI DCS BTA read (assumes `MipiDsi::dbi(0)` has set LP command mode).
fn dcs_read_bounded(cmd: u8, out: &mut [u8], timeout_us: u64) -> Result<usize, (u32, u32, u32)> {
    const DT_SET_MAX_RETURN_PKT: u8 = 0x37;
    const DT_DCS_READ_0: u8 = 0x06;

    let h = MIPI_DSI_HOST::regs();
    let max_ret = out.len() as u16;
    let t0 = Instant::now().duration_since_epoch().as_micros();

    let _ = h.int_st0().read().bits();
    let _ = h.int_st1().read().bits();

    while h.cmd_pkt_status().read().gen_cmd_full().bit_is_set() {
        if Instant::now().duration_since_epoch().as_micros().saturating_sub(t0) > timeout_us {
            return Err((
                h.cmd_pkt_status().read().bits(),
                h.int_st0().read().bits(),
                h.int_st1().read().bits(),
            ));
        }
    }
    h.gen_hdr().write(|w| unsafe {
        w.gen_vc().bits(0);
        w.gen_dt().bits(DT_SET_MAX_RETURN_PKT);
        w.gen_wc_lsbyte().bits((max_ret & 0xFF) as u8);
        w.gen_wc_msbyte().bits((max_ret >> 8) as u8)
    });

    h.mode_cfg().modify(|_, w| w.cmd_video_mode().set_bit());
    h.pckhdl_cfg().modify(|_, w| w.bta_en().set_bit());
    h.gen_vcid().modify(|_, w| unsafe { w.rx().bits(0) });

    while h.cmd_pkt_status().read().gen_cmd_full().bit_is_set() {
        if Instant::now().duration_since_epoch().as_micros().saturating_sub(t0) > timeout_us {
            return Err((
                h.cmd_pkt_status().read().bits(),
                h.int_st0().read().bits(),
                h.int_st1().read().bits(),
            ));
        }
    }
    h.gen_hdr().write(|w| unsafe {
        w.gen_vc().bits(0);
        w.gen_dt().bits(DT_DCS_READ_0);
        w.gen_wc_lsbyte().bits(cmd);
        w.gen_wc_msbyte().bits(0)
    });

    while h.cmd_pkt_status().read().gen_rd_cmd_busy().bit_is_set() {
        if Instant::now().duration_since_epoch().as_micros().saturating_sub(t0) > timeout_us {
            return Err((
                h.cmd_pkt_status().read().bits(),
                h.int_st0().read().bits(),
                h.int_st1().read().bits(),
            ));
        }
    }
    while h.cmd_pkt_status().read().gen_pld_r_empty().bit_is_set() {
        if Instant::now().duration_since_epoch().as_micros().saturating_sub(t0) > timeout_us {
            return Err((
                h.cmd_pkt_status().read().bits(),
                h.int_st0().read().bits(),
                h.int_st1().read().bits(),
            ));
        }
    }

    let mut count = 0usize;
    while !h.cmd_pkt_status().read().gen_pld_r_empty().bit_is_set() {
        let word = h.gen_pld_data().read().bits();
        for i in 0..4 {
            if count < out.len() {
                out[count] = ((word >> (8 * i)) & 0xFF) as u8;
                count += 1;
            }
        }
    }
    Ok(count)
}

/// Powers up ESP32-P4's onboard `LP_TSENS` (`0x5012_F000`, `clk_div = 6`, `-10..80 C` default
/// range per `esp-idf` v5.5 `components/hal/esp32p4/include/hal/temperature_sensor_ll.h`).
fn init_p4_tsens() {
    // SAFETY: `LP_PERI` and `LP_TSENS` are exclusively configured here for die temp readback.
    unsafe {
        let lp_peri = &*LP_PERI::ptr();
        lp_peri.clk_en().modify(|_, w| w.ck_en_lp_tsens().set_bit());
        let tsens = &*LP_TSENS::ptr();
        tsens.clk_conf().modify(|_, w| w.clk_en().set_bit());
        tsens.ctrl().modify(|_, w| {
            w.clk_div().bits(6);
            w.power_up_force().set_bit();
            w.power_up().set_bit()
        });
    }
}

/// Reads ESP32-P4 die temperature in tenths of degrees Celsius (`temp_c_x10`, e.g. `435` = `43.5 C`)
/// from `LP_TSENS.CTRL.OUT` using Espressif's integer transfer function (`offset = -1`,
/// `C = 0.4386 * raw - (-1) * 27.88 - 20.52 = 0.4386 * raw + 7.36`).
fn read_p4_temp_c_x10() -> i16 {
    // SAFETY: read-only access to `LP_TSENS.CTRL`.
    let ctrl = unsafe { (&*LP_TSENS::ptr()).ctrl().read() };
    let raw = i32::from(ctrl.out().bits());
    if raw == 0 && !ctrl.ready().bit_is_set() {
        return DeviceStats::TEMP_NA;
    }
    // `raw * 4386 + 73600` in 1/10_000 C -> divide by 1000 for 1/10 C.
    let c_x10 = (raw * 4386 + 73_600 + 500) / 1000;
    c_x10.clamp(-400, 1250) as i16
}

/// Drains any stale pending VSYNC flag that fired while the CPU was rendering, then waits for
/// one FRESH VSYNC edge with a hard timeout so a stalled `VDMA_CH0` / DSI bridge can NEVER hang
/// the firmware indefinitely. Returns `true` if VSYNC fired within `timeout_us`.
#[inline]
fn wait_fresh_vsync_bounded(clock: &EspClock, timeout_us: u64) -> bool {
    wait_fresh_vsync_with_poll(clock, timeout_us, || {})
}

#[inline]
fn wait_fresh_vsync_with_poll<F: FnMut()>(
    clock: &EspClock,
    timeout_us: u64,
    mut on_idle: F,
) -> bool {
    let brg = MIPI_DSI_BRIDGE::regs();
    brg.int_clr().write(|w| w.vsync().clear_bit_by_one());
    let t0 = clock.now_us();
    while !brg.int_raw().read().vsync().bit_is_set() {
        on_idle();
        if clock.now_us().saturating_sub(t0) >= timeout_us {
            return false;
        }
    }
    brg.int_clr().write(|w| w.vsync().clear_bit_by_one());
    true
}

/// Logs live MIPI-DSI Bridge, Host, and VDMA_CH0 health registers (checking for FIFO underrun
/// or channel stall). Clears `underrun` after reading so subsequent calls detect fresh underruns.
fn log_dsi_diag(tag: &str) {
    let brg = MIPI_DSI_BRIDGE::regs();
    let host = MIPI_DSI_HOST::regs();
    let dma = VDMA::regs();
    let raw = brg.int_raw().read();
    let underrun = raw.underrun().bit_is_set();
    let vsync = raw.vsync().bit_is_set();
    let st0 = host.int_st0().read().bits();
    let st1 = host.int_st1().read().bits();
    let chen0 = dma.chen0().read().bits();
    let ch0_st = dma.ch(0).status0().read().bits();
    if underrun {
        brg.int_clr().write(|w| w.underrun().clear_bit_by_one());
    }
    println!(
        "DSI DIAG [{}]: underrun={} vsync={} host_st=({:#x},{:#x}) vdma_chen0={:#x} ch0_st={:#x}",
        tag, underrun, vsync, st0, st1, chen0, ch0_st
    );
}

#[esp_hal::main]
fn main() -> ! {
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);
    let (boot_uart_clkdiv, boot_uart_frag) = uart0_read_clkdiv();

    // 216 KiB primary L2MEM heap + 64 KiB bootloader-reclaimed `dram2_seg` (`280 KiB` total
    // internal 400 MHz L2MEM heap, leaving `48.7 KiB` for `.rwtext.hot` + `71.1 KiB` stack).
    esp_alloc::heap_allocator!(size: 216 * 1024);
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 64 * 1024);

    let clock = EspClock;
    let boot_us = clock.now_us();
    let mut delay = Delay::new();
    let dual_exec = DualCoreExecutor::start(peripherals.CPU_CTRL);

    println!("================================================================");
    println!("esp32-p4-wifi6-poe-eth UNIFIED VISION NODE: OV5647 + STYX ISP + 16H5 + IPPE 6-DOF");
    println!("================================================================");

    // 1. Map 32 MB 16-line DDR Hex PSRAM via `PsramConfig::default()` (`MHZ_250` = MPLL 500/2).
    let psram = Psram::new(peripherals.PSRAM, PsramConfig::default());
    let (psram_ptr, psram_len) = psram.raw_parts();
    println!(
        "Hex PSRAM mapped: ptr={:p} size={} B ({} MB) @ 250 MHz",
        psram_ptr,
        psram_len,
        psram_len / (1024 * 1024)
    );

    let min_needed = 3 * FRAME_BYTES + 2 * BYTES_CAM_UYVY + BYTES_1080P + PSRAM_HEAP_BYTES;
    assert!(
        psram_len >= min_needed,
        "32 MB Hex PSRAM required (got {} B, need {} B)",
        psram_len,
        min_needed
    );

    // SAFETY: `psram` lives for the rest of `main` (which never returns), and every slice is
    // 64-byte-aligned and disjoint inside `psram_ptr..psram_ptr + psram_len`.
    let psram_buf: &'static mut [u8] =
        unsafe { core::slice::from_raw_parts_mut(psram_ptr, psram_len) };

    // Allocate 64B-aligned L2MEM HUD scratch buffers BEFORE registering external PSRAM heap so
    // DMA2D+PPA always reads from fast 400 MHz internal SRAM:
    // - Header DET speed badge (`384x32` cleanly in Header Bar `x=400, y=46`, zero video overlap!)
    // - 6 non-overlapping AR tag cards (`6 x 96x32`) for Hardware PPA 1x DMA HUD blitting!
    // (Inline silicon HW ISP + Hardware `PPA SRM 0.5x` scales `1280x960 UYVY -> 640x480 RGB565`
    // directly from PSRAM CSI buffers to PSRAM FB, freeing 153.6 KiB of fast L2MEM!)
    const BADGE_W: usize = 384;
    const BADGE_H: usize = 32;
    const BADGE_X: usize = 400;
    const BADGE_Y: usize = 46;
    const CARD_W: usize = 96;
    const CARD_H: usize = 32;
    const MAX_PPA_CARDS: usize = 4;
    let alloc_l2_aligned64 = |bytes: usize| -> &'static mut [u8] {
        let raw = Box::leak(vec![0u8; bytes + 64].into_boxed_slice());
        let addr = raw.as_ptr() as usize;
        let off = (64 - (addr & 63)) & 63;
        &mut raw[off..off + bytes]
    };
    let badge_l2_bytes: &'static mut [u8] = alloc_l2_aligned64(BADGE_W * BADGE_H * 2);
    let mut cards_l2: [&'static mut [u8]; MAX_PPA_CARDS] = [
        alloc_l2_aligned64(CARD_W * CARD_H * 2),
        alloc_l2_aligned64(CARD_W * CARD_H * 2),
        alloc_l2_aligned64(CARD_W * CARD_H * 2),
        alloc_l2_aligned64(CARD_W * CARD_H * 2),
    ];

    // Triple-buffered 800x1280 RGB565 framebuffers (`fb_a`, `fb_b`, `fb_c`) + double-buffered
    // `1280x720` HD `YUV422 UYVY` inline HW-ISP buffers (`1,843,200 B` = exact 3600 x 512 B
    // MIPI-CSI DMA bursts!).
    let (fb_a, rest) = psram_buf.split_at_mut(FRAME_BYTES);
    let (fb_b, rest) = rest.split_at_mut(FRAME_BYTES);
    let (fb_c, rest) = rest.split_at_mut(FRAME_BYTES);
    let (csi_buf_a, rest) = rest.split_at_mut(BYTES_CAM_UYVY);
    let (csi_buf_b, rest) = rest.split_at_mut(BYTES_CAM_UYVY);
    let (mut bench_buf, rest) = rest.split_at_mut(BYTES_1080P);
    let (psram_heap, psram_tail) = rest.split_at_mut(PSRAM_HEAP_BYTES);
    // Live `BTC4` USB camera stream size (`16 B header + 9,216 B 256x144 BTC4 payload`, encoded
    // directly into 400 MHz internal L2MEM `UART0_TX_L2_BUF` via `encode_and_start_uart0_tx_l2`).
    const BTC4_STREAM_PAYLOAD: usize = (W_BTC4_STREAM / 4) * (H_BTC4_STREAM / 4) * 4; // 9,216 B
    const BTC4_STREAM_FRAME_WIRE: usize = BTC4_WIRE_HDR_BYTES + BTC4_STREAM_PAYLOAD; // 9,232 B
    let psram_hires = psram_tail;
    #[cfg(not(feature = "hires-probe"))]
    let _ = psram_hires;

    // SAFETY: `psram_heap` is a disjoint `'static` slice in mapped external PSRAM.
    unsafe {
        esp_alloc::HEAP.add_region(HeapRegion::new(
            psram_heap.as_mut_ptr(),
            psram_heap.len(),
            MemoryCapability::External.into(),
        ));
    }
    println!(
        "Heap ready: 280 KiB L2MEM (216K + 64K dram2) + 12 MiB Hex PSRAM (free={} B) | Dual-core BandExecutor ONLINE (Core 0 + Core 1 @ 400 MHz)",
        esp_alloc::HEAP.free()
    );

    // 2. Scan shared I2C0 bus (SCL=GPIO8, SDA=GPIO7, 100 kHz, 20 ms transaction timeout so an I2C
    //    bus glitch can never hang the live camera loop).
    let mut i2c = I2c::new(
        peripherals.I2C0,
        I2cConfig::default()
            .with_frequency(Rate::from_khz(I2C_FREQ_KHZ))
            .with_software_timeout(SoftwareTimeout::Transaction(Duration::from_millis(20))),
    )
    .expect("I2C0 config valid")
    .with_scl(peripherals.GPIO8)
    .with_sda(peripherals.GPIO7);

    let initial_addrs = scan_i2c_bus(&mut i2c, &mut delay, "boot");
    let dsi_mcu_present = initial_addrs.contains(&0x45);
    let ov5647_present = initial_addrs.contains(&0x36);
    if dsi_mcu_present {
        // Log pre-reset 0x45 regs (`0x94..=0x97`), then run Waveshare 10.1-DSI-TOUCH-A
        // power-on / reset sequence (`0x96=0x00`, `0x95=0x11 -> 20ms -> 0x17 -> 120ms`).
        // Cold-boot dump verified `0x95=0x00` holds JD9365 powered off (`RDDID`/`RDDPM` dead).
        let r94 = read_reg8(&mut i2c, 0x45, 0x94);
        let r95 = read_reg8(&mut i2c, 0x45, 0x95);
        let r96 = read_reg8(&mut i2c, 0x45, 0x96);
        let r97 = read_reg8(&mut i2c, 0x45, 0x97);
        println!(
            "0x45 pre-init: 94={:02x?} 95={:02x?} 96={:02x?} 97={:02x?}",
            r94, r95, r96, r97
        );
        let _ = i2c.write(0x45, &[0x96, 0x00]);
        delay.delay_ms(10);
        let rst_lo = i2c.write(0x45, &[0x95, 0x11]).is_ok();
        delay.delay_ms(20);
        let rst_hi = i2c.write(0x45, &[0x95, 0x17]).is_ok();
        delay.delay_ms(120);
        println!(
            "10.1-DSI-TOUCH-A 0x45 HW reset (0x95: 0x11->0x17) ack=({},{})",
            rst_lo, rst_hi
        );
    }

    // Probe Goodix GT911 / GT9271 capacitive touch controller on shared I2C0 (0x5D / 0x14) after
    // `0x45` releases the panel/touch reset line!
    let gt911_info: Option<(u8, u16, u16)> = match Gt911::probe(&mut i2c) {
        Ok(mut gt) => {
            let addr = gt.address();
            let info = gt.read_info().ok();
            let (xmax, ymax) = info
                .map(|i| (i.x_max.max(1), i.y_max.max(1)))
                .unwrap_or((LCD_WIDTH as u16, LCD_HEIGHT as u16));
            println!(
                "GT911 touch ONLINE [PASS]: addr=0x{:02x} id={:?} fw={:#06x} res={}x{}",
                addr,
                info.as_ref().and_then(|i| i.product_id_str()),
                info.map(|i| i.firmware_version).unwrap_or(0),
                xmax,
                ymax
            );
            Some((addr, xmax, ymax))
        }
        Err(st) => {
            println!("GT911 touch not detected on I2C0 (0x5D/0x14): {:?}", st);
            None
        }
    };

    // 3. Styx display format check + unified Eidos 480p / 720p / 1080p Stretch-Ladder benchmarks!
    let disp_res =
        Resolution::new(LCD_WIDTH as u32, LCD_HEIGHT as u32).expect("non-zero 800x1280");
    let disp_fmt = MediaFormat::with_defaults(FourCc::RGBP, disp_res);
    let disp_planes = plane_sizes(
        FourCc::RGBP,
        LCD_WIDTH as u32,
        LCD_HEIGHT as u32,
        None,
        None,
    )
    .expect("RGBP plane geometry valid");
    println!(
        "Styx display fmt: {:?} ({} B/frame)",
        disp_fmt, disp_planes[0].len
    );

    let bench_suites: [(BenchSuiteSpec, bool); 7] = [
        (
            BenchSuiteSpec {
                label: "480P 16H5",
                dict: &DICT_APRILTAG_16H5,
                ids: [0, 7],
                width: W_480P,
                height: H_480P,
                cell_px: 13,
            },
            false,
        ),
        (
            BenchSuiteSpec {
                label: "480P AR4",
                dict: &DICT_4X4_50,
                ids: [7, 22],
                width: W_480P,
                height: H_480P,
                cell_px: 13,
            },
            false,
        ),
        (
            BenchSuiteSpec {
                label: "480P 36H11",
                dict: &DICT_APRILTAG_36H11,
                ids: [3, 11],
                width: W_480P,
                height: H_480P,
                cell_px: 11,
            },
            false,
        ),
        (
            BenchSuiteSpec {
                label: "720P AR4",
                dict: &DICT_4X4_50,
                ids: [7, 22],
                width: W_720P,
                height: H_720P,
                cell_px: 20,
            },
            true,
        ),
        (
            BenchSuiteSpec {
                label: "720P 36H11",
                dict: &DICT_APRILTAG_36H11,
                ids: [3, 11],
                width: W_720P,
                height: H_720P,
                cell_px: 18,
            },
            true,
        ),
        (
            BenchSuiteSpec {
                label: "1080P AR4",
                dict: &DICT_4X4_50,
                ids: [7, 22],
                width: W_1080P,
                height: H_1080P,
                cell_px: 30,
            },
            true,
        ),
        (
            BenchSuiteSpec {
                label: "1080P 36H11",
                dict: &DICT_APRILTAG_36H11,
                ids: [3, 11],
                width: W_1080P,
                height: H_1080P,
                cell_px: 26,
            },
            true,
        ),
    ];

    let mut bench_rows = [BenchRow::EMPTY; 7];
    println!("--- Eidos Stretch-Ladder (Dual-Core 400 MHz + 32 MB 250 MHz Hex PSRAM) ---");
    for (slot, (spec, coarse)) in bench_rows.iter_mut().zip(bench_suites) {
        let (buf_back, row) = if coarse {
            run_bench_suite_coarse(&clock, &dual_exec, spec, bench_buf, heap_used_bytes)
        } else {
            run_bench_suite(&clock, &dual_exec, spec, bench_buf, heap_used_bytes)
        };
        bench_buf = buf_back;
        println!(
            "BENCH {:<12} {}x{} [{}]: full={}us ({}.{} FPS) | trk AVG={}us ({}.{} FPS) P50={}us P90={}us P99={}us MAX={}us | err={}.{:02}px heap={}B",
            row.label,
            row.width,
            row.height,
            if row.ok { "PASS" } else { "FAIL" },
            row.full_us,
            row.full_fps_x10 / 10,
            row.full_fps_x10 % 10,
            row.trk_avg_us,
            row.trk_fps_x10 / 10,
            row.trk_fps_x10 % 10,
            row.trk_p50_us,
            row.trk_p90_us,
            row.trk_p99_us,
            row.trk_max_us,
            row.err_x100 / 100,
            row.err_x100 % 100,
            row.heap_bytes,
        );
        *slot = row;
    }
    let _ = dual_exec.take_core1_busy_us();

    // Proof 2 (opt-in `--features clip-replay`): unthrottled real OV5647 BTC4X4 clip replay
    // (ZERO synthetic pixels!) verified against the CRC-32C fixtures packaged by Gaia.
    #[cfg(feature = "clip-replay")]
    {
        use lab_demo_common::vision::run_btc4_clip_replay;
        const CLIP_QVGA: &[u8] =
            include_bytes!("../../../fixtures/clips/ov5647_wall_qvga_btc4/frames.bin");
        const CLIP_480P: &[u8] =
            include_bytes!("../../../fixtures/clips/ov5647_wall_480p_btc4/frames.bin");
        println!("=== PROOF 2: REAL OV5647 WALL-TAG BTC4 CLIP REPLAY (ZERO SYNTHETIC PIXELS) ===");
        let (b1, r_qvga) = run_btc4_clip_replay(
            &clock,
            &dual_exec,
            &DICT_APRILTAG_16H5,
            CLIP_QVGA,
            W_QVGA,
            H_QVGA,
            8,
            8,
            false,
            bench_buf,
        );
        bench_buf = b1;
        println!(
            "PROOF2 OV5647_WALL_QVGA 320x240 (8 real frames x8): full={}us dec={}us | det AVG={}us ({}.{} FPS) P50={}us P90={}us P99={}us MAX={}us | hits={}/{} relock_hits={} tags={} {:?}",
            r_qvga.full_us,
            r_qvga.decode_avg_us,
            r_qvga.det_avg_us,
            r_qvga.det_fps_x10 / 10,
            r_qvga.det_fps_x10 % 10,
            r_qvga.det_p50_us,
            r_qvga.det_p90_us,
            r_qvga.det_p99_us,
            r_qvga.det_max_us,
            r_qvga.hit_frames,
            r_qvga.total_frames,
            r_qvga.relock_hits_total,
            r_qvga.last_tag_count,
            &r_qvga.last_tag_ids[..r_qvga.last_tag_count.min(6)],
        );
        let (b2, r_480) = run_btc4_clip_replay(
            &clock,
            &dual_exec,
            &DICT_APRILTAG_16H5,
            CLIP_480P,
            W_480P,
            H_480P,
            4,
            12,
            false,
            bench_buf,
        );
        bench_buf = b2;
        println!(
            "PROOF2 OV5647_WALL_480P 640x480 (4 real frames x12): full={}us dec={}us | det AVG={}us ({}.{} FPS) P50={}us P90={}us P99={}us MAX={}us | hits={}/{} relock_hits={} tags={} {:?}",
            r_480.full_us,
            r_480.decode_avg_us,
            r_480.det_avg_us,
            r_480.det_fps_x10 / 10,
            r_480.det_fps_x10 % 10,
            r_480.det_p50_us,
            r_480.det_p90_us,
            r_480.det_p99_us,
            r_480.det_max_us,
            r_480.hit_frames,
            r_480.total_frames,
            r_480.relock_hits_total,
            r_480.last_tag_count,
            &r_480.last_tag_ids[..r_480.last_tag_count.min(6)],
        );
    }

    // 4. Paint unified Tablet Device Stats & Stretch-Ladder dashboard chrome + bottom interactive
    //    GT911 touch tab bar on all 3 framebuffers and bring up 2-lane MIPI-DSI FIRST so `LDO_VO3`
    //    (shared 2.5V MIPI D-PHY rail) and `VDMA` (`VDMA_CH0`) are active!
    const TAB_X: usize = 20;
    const TAB_Y: usize = 1220;
    const TAB_W: usize = 760;
    const TAB_H: usize = 48;
    const TAB_LABELS: [&str; 4] = ["3D AR CUBE", "POSE+TAG", "CLEAN CAM", "RE-LOCK"];
    let tab_style = TabBarStyle::default_for_order(Rgb565Order::Le).with_scale(2);
    for fb in [&mut *fb_a, &mut *fb_b, &mut *fb_c] {
        draw_chrome(fb, &BOARD_CAPS, &bench_rows);
        draw_tab_bar_rgb565(
            fb,
            LCD_STRIDE,
            LCD_WIDTH,
            LCD_HEIGHT,
            TAB_X,
            TAB_Y,
            TAB_W,
            TAB_H,
            &TAB_LABELS,
            0,
            tab_style,
        );
    }

    // Seed the offscreen PSRAM Card 1 staging buffer (`y = 624..928`, reusing idle `bench_buf`)
    // with the exact static Card 1 dark-slate background & borders so atomic 3-FB Hardware PPA 1x
    // blits preserve chrome pixel-for-pixel with zero triple-buffer flicker! Kept CACHED for
    // fast Core 0 slice draws, with a single `cache_writeback_psram` after slice 6 before PPA 1x.
    {
        let card1_seed = &mut bench_buf[..CARD1_BUF_BYTES];
        card1_seed.copy_from_slice(
            &fb_a[CARD1_BUF_Y * LCD_STRIDE..(CARD1_BUF_Y + CARD1_BUF_H) * LCD_STRIDE],
        );
        cache_writeback_psram(card1_seed);
    }

    // Use `MipiDsiConfig::default()` (`force_clock_lane_hs = false` = MIPI_DSI_CLOCK_NON_CONTINUOUS)
    // and default `vid_mode_cfg` (do NOT clear `lp_hbp_en` / `lp_hfp_en`), proven rock-solid on
    // Waveshare `10.1-DSI-TOUCH-A` (JD9365DA) via the 4s VPG/PSRAM hardware isolation test!
    let mut dsi = MipiDsi::new(
        peripherals.MIPI_DSI,
        peripherals.VDMA_CH0,
        MipiDsiConfig::default()
            .with_num_data_lanes(DataLanes::_2)
            .with_lane_bit_rate_mbps(DSI_LANE_BIT_RATE_MBPS),
    )
    .expect("MIPI-DSI 2-lane 1200 Mbps init failed");

    {
        let mut dbi = dsi.dbi(0);
        let log_pm = |stage: &str| {
            let mut pm = [0u8; 1];
            let mut sm = [0u8; 1];
            let r_pm = dcs_read_bounded(0x0A, &mut pm, 50_000).ok().map(|_| pm[0]);
            let r_sm = dcs_read_bounded(0x0E, &mut sm, 50_000).ok().map(|_| sm[0]);
            println!(
                "JD9365 [{}]: RDDPM(0x0A)={:02x?} RDDSM(0x0E)={:02x?}",
                stage, r_pm, r_sm
            );
        };
        let mut id = [0u8; 3];
        if let Ok(n) = dcs_read_bounded(0x04, &mut id, 50_000) {
            println!("JD9365 DCS RDDID(0x04): {:02x?} ({} B)", &id[..n], n);
        }
        log_pm("pre-init");
        init_10_1_dsi_touch_a_traced(&mut dbi, &mut delay, log_pm);
    }

    // Phase 1 of MIPI-CSI (clocks + D-PHY + ISP RAW8 bypass + Bridge) AND Hardware `DMA2D + PPA`
    // SRM engine run BEFORE `dsi.dpi()` starts HS video scanout so zero clock/reset pulses ever
    // disturb active MIPI-DSI video!
    let mut ppa = PpaSrm::init();
    let csi_fe = if ov5647_present {
        Some(MipiCsiRx::init_front_end(
            2,
            W_CAM as u32,
            H_CAM as u32,
            OV5647_720P_RAW8_LANE_MBPS,
        ))
    } else {
        None
    };

    cache_writeback_psram(fb_a);
    cache_writeback_psram(fb_b);
    cache_writeback_psram(fb_c);
    // Evict all static-chrome lines of `fb_a/fb_b/fb_c` from L1+L2 cache so all live rendering can
    // write directly through the hardware non-cacheable PSRAM alias (`0x88xx_xxxx`) with zero
    // cached-alias coherency hazard and zero Write-Allocate RFO traffic!
    cache_invalidate_psram(fb_a);
    cache_invalidate_psram(fb_b);
    cache_invalidate_psram(fb_c);
    let fb_addrs: [u32; 3] = [
        fb_a.as_ptr() as u32,
        fb_b.as_ptr() as u32,
        fb_c.as_ptr() as u32,
    ];
    let mut dpi = dsi
        .dpi(dpi_config_rgb565(), &[fb_a, fb_b, fb_c])
        .expect("MIPI-DSI DPI VDMA start failed");
    let _ = wait_fresh_vsync_bounded(&clock, 100_000);
    let _ = wait_fresh_vsync_bounded(&clock, 100_000);
    log_dsi_diag("post-dpi");
    if dsi_mcu_present {
        let bl_ok = i2c.write(0x45, &[0x96, 0xD0]).is_ok();
        println!("10.1-DSI-TOUCH-A backlight ON @ 0xD0 (~80%, ack={}).", bl_ok);
    }

    // 5. Power up ESP32-P4 LP_TSENS die temperature sensor & attach `VDMA_CH1` for live OV5647!
    init_p4_tsens();
    let mut tag_out = alloc_tag_out();
    let mut fps_meter = FpsMeter::with_ema_shift(2);
    let mut lat_hist = RollingLogLinearHist::<16>::with_base_shift(30, 4);
    let mut core_load = CoreLoadTracker::<2>::with_ema_shift(2);
    let mut spark_ring = SampleRing::<u32, 64>::new();

    if let Some((csi_frame_bytes, csi_hs_freq_sel)) = csi_fe {
        let mut cam = Ov5647::new(&mut i2c, Ov5647Config::default()).expect("OV5647 cfg");
        if init_ov5647_live(&mut cam, &mut delay) {
            println!(
                "--- Bare-metal 2-lane MIPI-CSI RAW8 (1280x720 @ {} Mbps) attaching VDMA_CH1 ---",
                OV5647_720P_RAW8_LANE_MBPS
            );
            let mut csi =
                MipiCsiRx::attach_vdma(peripherals.VDMA_CH1, csi_frame_bytes, csi_hs_freq_sel);
            println!(
                "CSI init complete: hs_freq_sel={:#04x}, pre-stream diag={:x?}",
                csi.hs_freq_sel(),
                csi.diag()
            );
            log_dsi_diag("post-csi-init");

            const SENTINEL: u8 = 0x5A;
            csi_buf_a.fill(SENTINEL);
            csi_buf_b.fill(SENTINEL);
            cache_writeback_psram(csi_buf_a);
            cache_writeback_psram(csi_buf_b);

            // Quick 1280x720@60 RAW8 ColorBars pipeline self-check (zero D-PHY reset needed
            // afterwards when switching straight into inline silicon HW-ISP!).
            let _ = cam.set_test_pattern(Ov5647TestPattern::ColorBars);
            let _ = cam.stream_on();
            let csi_raw = &mut csi_buf_a[..BYTES_720P_RAW8];
            csi_raw.fill(SENTINEL);
            cache_writeback_psram(csi_raw);
            csi.arm_capture(csi_raw);
            let t_cap0 = clock.now_us();
            let cap_res = csi.finish_full_frame(&clock, csi_raw, 600_000);
            csi.stop();
            let cap_us = clock.now_us().saturating_sub(t_cap0);

            match cap_res {
                Ok((dma_st, qwords)) => {
                    cache_invalidate_psram(csi_raw);
                    let (min_v, max_v, mean_v, changed) = raw8_stats(csi_raw, SENTINEL);
                    let r0 = &csi_raw[360 * W_CAM..361 * W_CAM];
                    let r1 = &csi_raw[361 * W_CAM..362 * W_CAM];
                    let mut bars_rgb = [(0u8, 0u8, 0u8); 8];
                    for (i, slot) in bars_rgb.iter_mut().enumerate() {
                        let x = 80 + i * 160;
                        let b = r0[x];
                        let g = ((u16::from(r0[x + 1]) + u16::from(r1[x])) / 2) as u8;
                        let r = r1[x + 1];
                        *slot = (r, g, b);
                    }
                    println!(
                        "CSI 720P ColorBars SELF-CHECK PASS! us={} dma_st={:#x} qwords={}/{} changed={}/{} min={} max={} mean={} bars_rgb={:?}",
                        cap_us,
                        dma_st,
                        qwords,
                        (BYTES_720P_RAW8 / 8) - 1,
                        changed,
                        csi_raw.len(),
                        min_v,
                        max_v,
                        mean_v,
                        bars_rgb
                    );

                    // Switch OV5647 + MIPI-CSI to LIVE `1280x720@60.0` through inline silicon HW-ISP!
                    // Zero D-PHY reset needed — already locked at `384 Mbps` (`hs_freq_sel=0x15`)!
                    let _ = cam.set_test_pattern(Ov5647TestPattern::Disabled);

                    #[cfg(feature = "hires-probe")]
                    hires_and_clip::run_hires_live_probe(
                        &mut cam,
                        &mut csi,
                        &mut delay,
                        &clock,
                        &dual_exec,
                        psram_hires,
                    );

                    #[cfg(feature = "clip-capture")]
                    hires_and_clip::run_ov5647_clip_capture(
                        &mut cam,
                        &mut csi,
                        &clock,
                        &dual_exec,
                        &mut csi_buf_a[..BYTES_480P],
                    );

                    let _ = cam.stream_off();
                    csi.stop();
                    let vts_res = cam.set_vts(OV5647_720P_VTS);

                    // Start OV5647 cleanly with `0x4800 = 0x24` (`CLOCK_LANE_GATE | BUS_IDLE`, no
                    // line-sync short packets) and `0x300D = 0x00` (`PAD_OUT`), and settle 60 ms
                    // BEFORE resetting/enabling the inline ISP!
                    let _ = cam.write_reg(0x0100, 0x01);
                    let _ = cam.write_reg(0x4800, 0x24);
                    let _ = cam.write_reg(0x4202, 0x00);
                    let _ = cam.write_reg(ov5647_reg::PAD_OUT, 0x00);
                    delay.delay_ms(60);

                    let srgb_gamma_16 = build_srgb_gamma_16();
                    let mut wb_gains_q8 = [256u16, 256u16, 256u16];
                    let mut hw_isp_wbg_gamma = true;

                    // Quick 4-step startup verification (only ~120 ms total when green):
                    // U0: bare HW-ISP (T2b exact) -> U1: +manual/exp/gain -> U2: +WBG/Gamma
                    let man_res = cam.set_manual_controls(true, true);
                    let mut ae_dec = AE_CFG.split_ev(16_000 * 4);
                    let exp_res = cam.set_exposure_us(ae_dec.exposure_us);
                    let gain_res = cam.set_gain_q8(ae_dec.gain_q8);
                    delay.delay_ms(40);

                    csi.reset_isp_yuv422_only(
                        W_CAM as u32,
                        H_CAM as u32,
                        2,
                        &srgb_gamma_16,
                        wb_gains_q8,
                        hw_isp_wbg_gamma,
                    );
                    println!(
                        "OV5647 LIVE 1280x720@60.0 INLINE HW-ISP (YUV422 UYVY) armed: vts={:#06x}({:?}) hs_sel={:#04x} manual={:?} exp_us={}({:?}) gain_q8={}({:?}) isp_regs={:x?}",
                        cam.vts(),
                        vts_res,
                        csi.hs_freq_sel(),
                        man_res,
                        ae_dec.exposure_us,
                        exp_res,
                        ae_dec.gain_q8,
                        gain_res,
                        csi.isp_reg_snapshot()
                    );

                    // Warm up 6 frames with closed-loop Styx AE over hardware-ISP UYVY so 1280x720
                    // indoor exposure converges cleanly and confirm zero ISP error bits!
                    let mut first_warmup_logged = false;
                    for wi in 0..6u32 {
                        csi.arm_capture(csi_buf_a);
                        let cap_w = csi.finish_full_frame(&clock, csi_buf_a, 300_000);
                        csi.stop();
                        match cap_w {
                            Ok((_, qw)) => {
                                cache_invalidate_psram(csi_buf_a);
                                let st = uyvy_stats_band(csi_buf_a, W_CAM, H_CAM, 32, 250);
                                if !first_warmup_logged {
                                    first_warmup_logged = true;
                                    let isp_raw = csi.take_isp_int_raw();
                                    println!(
                                        "HW-ISP 1280x720 UYVY FIRST FRAME [PASS]: wi={} qwords={}/230399 isp_int={:#x} wbg_gamma={} y_mean={} min={} max={}",
                                        wi,
                                        qw,
                                        isp_raw,
                                        hw_isp_wbg_gamma,
                                        st.mean_luma(),
                                        st.min_luma,
                                        st.max_luma
                                    );
                                }
                                let next = AE_CFG.step_from_stats(ae_dec.ev_units, &st);
                                if next.exposure_us != ae_dec.exposure_us {
                                    let _ = cam.set_exposure_us(next.exposure_us);
                                }
                                if next.gain_q8 != ae_dec.gain_q8 {
                                    let _ = cam.set_gain_q8(next.gain_q8);
                                }
                                ae_dec = next;
                            }
                            Err(d) => {
                                let raw = csi.take_isp_int_raw();
                                println!(
                                    "FAULT warmup wi={} isp_int={:#x} wbg_gamma={} diag={:x?}",
                                    wi, raw, hw_isp_wbg_gamma, d
                                );
                                if wi >= 2 && hw_isp_wbg_gamma {
                                    hw_isp_wbg_gamma = false;
                                    println!("HW-ISP fallback: retrying without WBG/Gamma (exact T2b config 0x20000443)");
                                }
                                csi.reset_isp_yuv422_only(
                                    W_CAM as u32,
                                    H_CAM as u32,
                                    2,
                                    &srgb_gamma_16,
                                    wb_gains_q8,
                                    hw_isp_wbg_gamma,
                                );
                            }
                        }
                    }

                    let init_combined = [
                        ((u32::from(wb_gains_q8[0]) * u32::from(ae_dec.disp_boost_q8) + 128) >> 8)
                            .min(0x0FFF) as u16,
                        ((u32::from(wb_gains_q8[1]) * u32::from(ae_dec.disp_boost_q8) + 128) >> 8)
                            .min(0x0FFF) as u16,
                        ((u32::from(wb_gains_q8[2]) * u32::from(ae_dec.disp_boost_q8) + 128) >> 8)
                            .min(0x0FFF) as u16,
                    ];
                    csi.set_isp_wb_gains_q8(init_combined);
                    let mut mean_luma: u8 = 0;

                    // Live detector: AprilTag16h5 ZERO-COPY on Full-FOV 1280x960 YUV422 UYVY!
                    // Supports dense 30+ tag calibration boards (`max_tracks=64`,
                    // `min_perimeter_permille=32`) while keeping strict 0-bit Hamming decode and
                    // staggered `full_search_every=50` to eliminate periodic >33ms frame spikes!
                    println!(
                        "Live Eidos TrackedTagDetector: AprilTag16h5 ({}x{}, {} tags, max_tracks=64, fs_every={}) + IPPE 6-DOF + Coplanar Consensus ZERO-COPY on 1280x720 UYVY + Inline Silicon HW-ISP + PPA SRM 0.5x",
                        DICT_APRILTAG_16H5.marker_size,
                        DICT_APRILTAG_16H5.marker_size,
                        DICT_APRILTAG_16H5.marker_count,
                        FULL_SEARCH_EVERY,
                    );
                    const MAX_AR_CUBES: usize = 64;
                    const MAX_TRIADS: usize = 16;
                    let mut tracker = build_live_tracker(&DICT_APRILTAG_16H5);
                    let mut pose_smoother = alloc_pose_smoother();
                    let mut ar_scratch = Box::new(ArCubeScratch::new());
                    let mut last_badge_det_n: usize = usize::MAX;
                    let mut last_cards_ids: [u16; MAX_PPA_CARDS] = [u16::MAX; MAX_PPA_CARDS];
                    let mut last_cards_n: usize = 0;
                    let mut mcu_raw_sols: Vec<Option<TagPoseSolutionF32>> =
                        vec![None; MAX_AR_CUBES];
                    let mut ar_cubes: Vec<Option<ProjectedArCube>> = vec![None; MAX_AR_CUBES];
                    let mut mcu_obs: Vec<TagObservation> =
                        vec![TagObservation::default(); MAX_DETECTIONS];
                    let mut focal_est = alloc_focal_est();
                    let mut prior_board_normal: Option<[f32; 3]> = None;
                    let mut zero_tag_streak: u8 = 0;
                    let mut manual_cal_override = false;
                    let mut last_auto_fx_px: u32 = 0;
                    let mut last_auto_fx_n: u16 = 0;
                    let mut last_cubes_n: usize = 0;
                    let mut last_sel_n: usize = 0;
                    let mut active_cal = OV5647_720P_CAL;
                    let mut active_tag_size_m: f32 = 0.10;
                    let mut pipeline_enabled = true;
                    let mut ae_enabled = true;
                    let mut frames_since_jpeg: u8 = 0;
                    let mut det_hist = RollingLogLinearHist::<16>::with_base_shift(30, 4);

                    // Prime frame 0 into `csi_buf_a` and pre-warm `TrackedTagDetector` + `tag_out`
                    // (1 full-search + 1 tracking pass) BEFORE `P4HeliosMcu` / `P4EthNet` so all
                    // hot Eidos working buffers allocate inside 400 MHz Internal L2MEM (`0x4ff...`)
                    // instead of spilling into external Hex PSRAM (`0x48...`)!
                    csi.arm_capture(csi_buf_a);
                    let _ = csi.finish_full_frame(&clock, csi_buf_a, 500_000);
                    csi.stop();
                    // Clear any one-time PHY transition status latched during OV5647 mode switch.
                    let _ = csi.diag();
                    cache_invalidate_psram(csi_buf_a);

                    let l2_free_before_warm =
                        esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into());
                    let (warm_fs_us, warm_trk_us, warm_tags) = {
                        let uyvy_slice = unsafe {
                            core::slice::from_raw_parts_mut(csi_buf_a.as_mut_ptr(), csi_buf_a.len())
                        };
                        let frame0 = frame_in_memory(
                            FourCc::UYVY,
                            W_CAM as u32,
                            H_CAM as u32,
                            StaticMutMemory::new(uyvy_slice),
                        )
                        .expect("warm 1280x720 UYVY frame");
                        let t0 = clock.now_us();
                        let _ = tracker.apply_frame_into_with_executor(
                            &frame0,
                            &mut tag_out,
                            &dual_exec,
                        );
                        let fs_us = clock.now_us().saturating_sub(t0) as u32;
                        let t1 = clock.now_us();
                        let _ = tracker.apply_frame_into_with_executor(
                            &frame0,
                            &mut tag_out,
                            &dual_exec,
                        );
                        let trk_us = clock.now_us().saturating_sub(t1) as u32;
                        (fs_us, trk_us, tag_out.validated.kept.items.len())
                    };
                    let l2_free_after_warm =
                        esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into());

                    // Temporarily pin remaining Internal L2MEM so cold `P4HeliosMcu` (~210 KiB)
                    // and `P4EthNet` (~180 KiB) buffers spill cleanly into 12 MiB Hex PSRAM
                    // (`0x48...`), leaving free Internal L2MEM headroom for dense multi-tag frames!
                    let mut l2_guards: Vec<Vec<u8>> = Vec::new();
                    for _ in 0..48 {
                        let rem = esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into());
                        if rem < 2048 {
                            break;
                        }
                        let chunk = (rem - 1024).min(8 * 1024);
                        l2_guards.push(Vec::with_capacity(chunk));
                    }

                    // 100% On-Chip `#![no_std]` HeliOS MCU server (`helios-mcu` + `bundled-ui-full`
                    // + `HMCU` v1 USB-UART tunnel + Styx JPEG preview), allocated in 32 MB Hex PSRAM!
                    let mut mcu = P4HeliosMcu::new(
                        "5CF7193675",
                        W_CAM as u16,
                        H_CAM as u16,
                        12560,
                        12560,
                    );
                    let (ui_files, ui_bytes) = P4HeliosMcu::ui_bundle_info();
                    println!(
                        "HeliOS-MCU ON-CHIP ONLINE [PASS]: bundled-ui-full={} files ({} B in Flash), HMCU v1 UART0 tunnel + Styx JPEG preview ready",
                        ui_files, ui_bytes
                    );
                    #[inline(never)]
                    fn alloc_hmcu_rx() -> Box<HmcuRxSplitter> {
                        Box::new(HmcuRxSplitter::new())
                    }
                    let mut hmcu_rx = alloc_hmcu_rx();

                    // Native 100 Mbps RMII Ethernet (`IP101GRI` PHY) + `lemnos-contract-net-link`
                    // `AutoIpManager` (DHCPv4 -> RFC 3927 Link-Local + `.local` mDNS) + `smoltcp`
                    // TCP port 80 `helios-mcu` server (coexists cleanly with `HMCU` v1 USB-UART!).
                    let mut eth_net = P4EthNet::init(
                        P4EthPins {
                            eth: peripherals.ETH,
                            rmii_clk: peripherals.GPIO50,
                            rxd0: peripherals.GPIO29,
                            rxd1: peripherals.GPIO30,
                            crs_dv: peripherals.GPIO28,
                            txd0: peripherals.GPIO34,
                            txd1: peripherals.GPIO35,
                            tx_en: peripherals.GPIO49,
                            mdc: peripherals.GPIO31,
                            mdio: peripherals.GPIO52,
                            phy_rst: peripherals.GPIO51,
                        },
                        &mut delay,
                        &clock,
                    );
                    // Pre-allocate zero-drift dynamic vision graph scratch buffers in 32 MB Hex
                    // PSRAM BEFORE dropping `l2_guards` (`0 B` L2MEM, `0 B` runtime heap delta!)
                    // for live `VisionWorkload::{ColorBlobs, SobelEdges}` hot-swaps (`160x90`,
                    // exact 8x of `1280x720` and exact 4x of `640x360`, 100% L2-cache resident!).
                    const GRAPH_W: usize = 160;
                    const GRAPH_H: usize = 90;
                    let mut graph_r8: Vec<u8> = alloc::vec![0u8; GRAPH_W * GRAPH_H];
                    let mut graph_out_u32: Vec<u32> = alloc::vec![0u32; (GRAPH_W / 4) * GRAPH_H];
                    let mut graph_rgb565: Vec<u8> = alloc::vec![0u8; GRAPH_W * GRAPH_H * 2];
                    let mut active_plan: ActiveGraphPlan = mcu.engine.active_graph_plan();
                    let mut active_dict_tag: u8 = 0; // 0=16h5, 1=36h11, 2=4x4_50
                    let mut active_blobs: [Blob; 16] = [Blob::default(); 16];
                    let mut active_blob_count: usize = 0;
                    drop(l2_guards);
                    let l2_free_after_mcu_eth =
                        esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into());
                    println!(
                        "L2MEM AUDIT: total={}B free_pre_warm={}B free_post_warm={}B free_post_mcu_eth={}B | warm_fs={}us warm_trk={}us tags={} | ptrs: tag_out={:p} refined={:p} ar_cubes={:p} mcu_box={:p}",
                        L2_HEAP_BYTES,
                        l2_free_before_warm,
                        l2_free_after_warm,
                        l2_free_after_mcu_eth,
                        warm_fs_us,
                        warm_trk_us,
                        warm_tags,
                        &*tag_out as *const TrackedTagOutput,
                        tag_out.refined.items.as_ptr(),
                        ar_cubes.as_ptr(),
                        &*mcu as *const P4HeliosMcu,
                    );

                    let csi_bufs: [&mut [u8]; 2] = [csi_buf_a, csi_buf_b];
                    let mut ready_idx = 0usize;
                    let mut use_ppa_srm = true;
                    let mut ppa_logged = false;
                    let mut ui_mode: usize = 0; // 0=3D AR CUBE, 1=POSE+TAG, 2=CLEAN CAM
                    let mut tab_dirty_mask: u8 = 0;
                    let mut touch_was_down = false;
                    let mut uart_stream = Uart0StreamState::new(boot_uart_clkdiv, boot_uart_frag);
                    enable_uart0_rx();
                    println!(
                        "UART0 BTC4+HMCU dynamic fast-stream ready: boot 115200 (div={}/{}) <-> 2M (div={}/{}) / 3M (div={}/{}) (Core 1 4KiB RX ring)",
                        uart_stream.boot_clkdiv,
                        uart_stream.boot_frag,
                        uart_stream.fast2m_clkdiv,
                        uart_stream.fast2m_frag,
                        uart_stream.fast3m_clkdiv,
                        uart_stream.fast3m_frag
                    );

                    // Arm `csi_bufs[1]` immediately so frame 1 captures in hardware while CPU
                    // processes primed frame 0 (`csi_bufs[0]`)!
                    csi.arm_capture(csi_bufs[1]);

                    let mut frame_idx = 0u32;
                    let mut prev_t0 = clock.now_us();
                    let mut last_draw_us = 0u32;
                    let mut last_csi_us = 0u32;
                    let mut last_qwords = 307_199u32;
                    let mut drop_count = 0u32;
                    let mut csi_consec_errs = 0u32;
                    let mut frame_health = FrameHealthVerdict::Healthy;
                    let mut vsync_timeouts = 0u32;
                    let mut commits_since_vsync: u8 = 0;
                    let mut sticky_underrun_count = 0u32;
                    let mut full_search_window = 0u32;
                    let mut card1_next_slice: u8 = 7; // 0..=6 building offscreen `card1_buf`, 7 = idle
                    let mut card1_rect_masks: [u8; CARD1_WIDGET_RECTS.len()] =
                        [0; CARD1_WIDGET_RECTS.len()];
                    let card1_buf_phys: u32 = bench_buf.as_ptr() as u32;
                    let mut frames_since_card1: u32 = 45;
                    let mut frames_since_card1_slice: u8 = 2;
                    let mut badge_dirty_mask: u8 = 0b111;
                    let mut frames_since_btc4: u32 = 0;
                    let mut btc4_step: u8 = 0;
                    let mut hmcu_rx_wait: u8 = 0;
                    let mut cached_pipe_lat = PipelineLatency::default();
                    let mut cached_loop_lat = LoopLatency::default();
                    let mut cached_l2_free: usize = 0;
                    let mut cached_ps_heap_free: usize = 0;
                    let mut cached_soc_temp_c_x10: i16 = DeviceStats::TEMP_NA;
                    let mut live_cached = alloc_cached_card1();
                    let (vx, vy, _vw, _vh) = viewport_rect(&BOARD_CAPS);
                    let vy_cam = vy + CAM_Y_OFF;
                    // Steady-state 100-frame (`f = 200..300`) architectural profiler & zero-alloc
                    // heap delta audit (`ARCH_PROF`).
                    let mut prof_heap_f200: usize = 0;
                    let mut prof_det_sum: u64 = 0;
                    let mut prof_ppa_sum: u64 = 0;
                    let mut prof_inv_sum: u64 = 0;
                    let mut prof_com_sum: u64 = 0;
                    let mut prof_com_cnt: u32 = 0;
                    let mut prof_ip_sum: u64 = 0;
                    let mut prof_ips_sum: u64 = 0;
                    let mut prof_ipp_sum: u64 = 0;
                    let mut prof_c1_sum: u64 = 0;
                    let mut prof_c1_cnt: u32 = 0;
                    let mut prof_c1_wb_last: u32 = 0;
                    let mut csi_needs_invalidate = false;
                    MIPI_DSI_BRIDGE::regs()
                        .int_clr()
                        .write(|w| w.vsync().clear_bit_by_one());

                    loop {
                        let now = clock.now_us();
                        let frame_period_us = now.saturating_sub(prev_t0) as u32;
                        prev_t0 = now;
                        frame_idx = frame_idx.wrapping_add(1);
                        {
                            let brg_top = MIPI_DSI_BRIDGE::regs();
                            if brg_top.int_raw().read().vsync().bit_is_set() {
                                brg_top.int_clr().write(|w| w.vsync().clear_bit_by_one());
                                commits_since_vsync = 0;
                            }
                        }
                        let fb_cur_phys = dpi.framebuffer_mut().as_ptr() as u32;
                        let fb_cur_bit: u8 = if fb_cur_phys == fb_addrs[0] {
                            0b001
                        } else if fb_cur_phys == fb_addrs[1] {
                            0b010
                        } else {
                            0b100
                        };

                        let cap_idx = 1 - ready_idx;

                        // 0a. EARLY-KICK Hardware `PPA SRM 0.5x` (`1280x720 UYVY` PSRAM ->
                        //     `640x360 RGB565` backbuffer centered at `(vx, vy + 64)`) at the
                        //     VERY TOP of the loop so DMA runs 100% in parallel with Eidos+IPPE!
                        let t_ppa_kick0 = clock.now_us();
                        // Skip redundant Hardware PPA SRM 0.5x color blit during `SobelEdges`
                        // since `draw_sobel_edges_in_viewport` overwrites the entire `640x360`
                        // viewport, freeing ~11 ms of Hex PSRAM DMA bandwidth for 63.6 FPS Sobel!
                        let is_sobel_mode = pipeline_enabled
                            && active_plan.enabled
                            && active_plan.workload == VisionWorkload::SobelEdges;
                        let ppa_kicked = use_ppa_srm && !is_sobel_mode;
                        if ppa_kicked {
                            ppa.start_scale_half_yuv422_to_rgb565(
                                csi_bufs[ready_idx].as_ptr() as u32,
                                W_CAM as u32,
                                H_CAM as u32,
                                fb_cur_phys,
                                LCD_WIDTH as u32,
                                LCD_HEIGHT as u32,
                                vx as u32,
                                vy_cam as u32,
                            );
                        }
                        let mut ppa_us = clock.now_us().saturating_sub(t_ppa_kick0) as u32;

                        // 0a-bis. Invalidate the CPU L1/L2 cache lines for the freshly captured
                        //         `1.84 MB` CSI UYVY buffer RIGHT AFTER kicking Hardware
                        //         `PPA SRM 0.5x`! PPA DMA reads physical PSRAM directly (never CPU
                        //         cache), so overlapping `Cache_Invalidate_Addr` (`~505 us`) with
                        //         PPA hides 100% of its latency off the frame critical path!
                        let mut inv_us = 0u32;
                        if csi_needs_invalidate {
                            let t_inv0 = clock.now_us();
                            cache_invalidate_psram(csi_bufs[ready_idx]);
                            inv_us = clock.now_us().saturating_sub(t_inv0) as u32;
                            csi_needs_invalidate = false;
                        }

                        // 0b. Fast lock-free UART0 RX ring drain (`HMCU` v1 splitter + `BTC4`
                        //     control/keepalive watchdog). Heavy `HMCU` HTTP/asset dispatch runs
                        //     in step 4b-bis overlapped with the Hardware PPA `0.5x` tail so
                        //     multi-asset browser bursts NEVER collide with slow `det` frames!
                        let t_hmcu0 = clock.now_us();
                        let btc4_trigger = uart_stream.poll_rx_and_watchdog(&clock, &mut hmcu_rx);
                        let mut hmcu_us = clock.now_us().saturating_sub(t_hmcu0) as u32;

                        let mut btc4_us = 0u32;
                        if uart_stream.tx_idle()
                            && let Some((ptr, len)) = mcu.stage_next_tx_chunk()
                        {
                            // Copy staged HMCU chunk into internal L2MEM so Core 1 UART0 TX never
                            // reads PSRAM during Core 0 `Cache_Invalidate_Addr`!
                            let slice = unsafe { core::slice::from_raw_parts(ptr, len) };
                            start_uart0_tx_copy(slice);
                        }

                        // 1. Styx AE + Gray-World AWB (`step=64`, ~0.5 ms on `f&31 == 7`, strictly
                        //    off `sl=0` at `f%16 == 1`!), UYVY frame-health watchdog (`step=64`,
                        //    ~0.3 ms on `f&31 == 23`), and GT911 touch poll (`f&7 == 5`, ~5 Hz).
                        let t_isp0 = clock.now_us();
                        if frame_idx == 1 || (frame_idx & 31) == 7 {
                            let uyvy_stats =
                                uyvy_stats_band(csi_bufs[ready_idx], W_CAM, H_CAM, 64, 250);
                            mean_luma = uyvy_stats.mean_luma();
                            if ae_enabled {
                                let next_dec = AE_CFG.step_from_stats(ae_dec.ev_units, &uyvy_stats);
                                let mut wbg_dirty = next_dec.disp_boost_q8 != ae_dec.disp_boost_q8;
                                if next_dec.exposure_us != ae_dec.exposure_us {
                                    let _ = cam.set_exposure_us(next_dec.exposure_us);
                                }
                                if next_dec.gain_q8 != ae_dec.gain_q8 {
                                    let _ = cam.set_gain_q8(next_dec.gain_q8);
                                }
                                ae_dec = next_dec;

                                // Since `ISP::WBG` already scales sensor RGB before `UYVY` output,
                                // `compute_gray_world_gains_q8` measures the residual color error;
                                // apply a damped multiplicative update to `wb_gains_q8`.
                                let residual_wb = compute_gray_world_gains_q8(
                                    &uyvy_stats,
                                    192,
                                    340,
                                );
                                for (gain, &res) in wb_gains_q8.iter_mut().zip(&residual_wb) {
                                    let target = ((u32::from(*gain) * u32::from(res) + 128) >> 8)
                                        .clamp(u32::from(AWB_MIN_GAIN_Q8), u32::from(AWB_MAX_GAIN_Q8));
                                    let smoothed = ((u32::from(*gain) * 3 + target + 2) >> 2) as u16;
                                    if smoothed != *gain {
                                        *gain = smoothed;
                                        wbg_dirty = true;
                                    }
                                }
                                if wbg_dirty {
                                    let boost = u32::from(ae_dec.disp_boost_q8);
                                    let combined = [
                                        ((u32::from(wb_gains_q8[0]) * boost + 128) >> 8)
                                            .min(0x0FFF) as u16,
                                        ((u32::from(wb_gains_q8[1]) * boost + 128) >> 8)
                                            .min(0x0FFF) as u16,
                                        ((u32::from(wb_gains_q8[2]) * boost + 128) >> 8)
                                            .min(0x0FFF) as u16,
                                    ];
                                    csi.set_isp_wb_gains_q8(combined);
                                }
                            }
                        } else if (frame_idx & 31) == 23 {
                            // Styx `be586ef9` UYVY frame-health watchdog: catches BlankZero,
                            // GreenStall, FlatConstant (incl. 0x5A sentinel), and
                            // VerticalBarsStatic before silent green/bars can ever reach display!
                            let uyvy_u32 = unsafe {
                                core::slice::from_raw_parts(
                                    csi_bufs[ready_idx].as_ptr() as *const u32,
                                    csi_bufs[ready_idx].len() / 4,
                                )
                            };
                            let fh_stats = uyvy_frame_health_band(
                                uyvy_u32,
                                W_CAM / 2,
                                W_CAM,
                                H_CAM,
                                0..H_CAM,
                                64,
                                16,
                            );
                            let next_fh = fh_stats.classify();
                            if next_fh != FrameHealthVerdict::Healthy
                                && (next_fh != frame_health || (frame_idx & 63) == 23)
                                && uart_stream.can_print_text()
                            {
                                println!(
                                    "FAULT frame_health={:?} span={} mean_y={} zero_pm={} green_pm={}",
                                    next_fh,
                                    fh_stats.luma_span(),
                                    fh_stats.mean_luma(),
                                    fh_stats.zero_word_permille(),
                                    fh_stats.green_uv_permille(),
                                );
                            }
                            frame_health = next_fh;
                        } else if (frame_idx & 15) == 6
                            && let Some((gt_addr, gt_xmax, gt_ymax)) = gt911_info
                            && let Ok(mut gt) = Gt911::new(cam.bus_mut(), gt_addr)
                            && let Ok(Some(rep)) = gt.poll()
                        {
                            if rep.is_empty() {
                                touch_was_down = false;
                            } else if !touch_was_down {
                                touch_was_down = true;
                                let pt = rep.points()[0];
                                let tx = (u32::from(pt.x) * LCD_WIDTH as u32 / u32::from(gt_xmax))
                                    as i32;
                                let ty = (u32::from(pt.y) * LCD_HEIGHT as u32 / u32::from(gt_ymax))
                                    as i32;
                                if let Some(tab) =
                                    hit_test_tab_bar(TAB_X, TAB_Y, TAB_W, TAB_H, 4, tx, ty)
                                {
                                    if tab == 3 {
                                        tracker.request_full_search();
                                        if uart_stream.can_print_text() {
                                            println!("GT911 tap ({},{}) -> RE-LOCK full search", tx, ty);
                                        }
                                    } else if tab != ui_mode {
                                        ui_mode = tab;
                                        tab_dirty_mask = 0b111;
                                        if uart_stream.can_print_text() {
                                            println!(
                                                "GT911 tap ({},{}) -> mode {} ({})",
                                                tx, ty, ui_mode, TAB_LABELS[ui_mode]
                                            );
                                        }
                                    }
                                }
                            }
                        }

                        // 2. Dual-core ZERO-COPY `1280x960 UYVY` Eidos detection (running in
                        //    parallel with early-kicked Hardware `PPA SRM 0.5x` DMA!), then
                        //    wait for PPA completion strictly before drawing HUD overlays!
                        let (
                            mut isp_cpu_us,
                            det_us,
                            is_full_search,
                            rep_relock,
                            rep_rois,
                            rep_rec_rois,
                            rep_lpx,
                            rep_cands,
                            rep_slice,
                        ) = {
                            let t_det0 = clock.now_us();
                            let isp_cpu = t_det0.saturating_sub(t_isp0) as u32;

                            let (d_us, fs, r_rel, r_rois, r_rec, r_lpx, r_cands, r_slice) =
                                if pipeline_enabled && active_plan.enabled {
                                    match active_plan.workload {
                                        VisionWorkload::AprilTag | VisionWorkload::Aruco => {
                                            if active_plan.search_mode == SearchMode::Full {
                                                tracker.request_full_search();
                                            }
                                            let csi_ptr = csi_bufs[ready_idx].as_mut_ptr();
                                            let csi_len = csi_bufs[ready_idx].len();
                                            let uyvy_slice = unsafe {
                                                core::slice::from_raw_parts_mut(csi_ptr, csi_len)
                                            };
                                            let frame = frame_in_memory(
                                                FourCc::UYVY,
                                                W_CAM as u32,
                                                H_CAM as u32,
                                                StaticMutMemory::new(uyvy_slice),
                                            )
                                            .expect("1280x960 UYVY frame");
                                            let rep = tracker
                                                .apply_frame_into_with_executor(
                                                    &frame, &mut tag_out, &dual_exec,
                                                )
                                                .expect("live 1280x960 UYVY TrackedTagDetector");
                                            (
                                                clock.now_us().saturating_sub(t_det0) as u32,
                                                rep.plan.full_search.is_some(),
                                                rep.direct_relock_hits,
                                                rep.rois,
                                                rep.recovery_rois,
                                                rep.level_pixels as u32,
                                                rep.candidate_quads,
                                                rep.discovery_slice.map_or(-1i8, |s| s as i8),
                                            )
                                        }
                                        VisionWorkload::SobelEdges => {
                                            tag_out.validated.kept.items.clear();
                                            tag_out.refined.items.clear();
                                            let uyvy = &csi_bufs[ready_idx];
                                            let uyvy_stride = W_CAM * 2;
                                            // 2-core exact 8x luma extract `1280x720 UYVY -> 160x90 R8`
                                            // (packed u32 bursts, 14.4 KiB L2-resident!) + 2-core Sobel!
                                            dual_exec.run_bands_mut(
                                                GRAPH_H,
                                                GRAPH_W,
                                                &mut graph_r8,
                                                |_b, yr, dst_band| {
                                                    for (ry, gy) in yr.enumerate() {
                                                        let sy = gy << 3;
                                                        let srow =
                                                            &uyvy[sy * uyvy_stride..(sy + 1) * uyvy_stride];
                                                        let drow = &mut dst_band
                                                            [ry * GRAPH_W..(ry + 1) * GRAPH_W];
                                                        let drow_u32 = unsafe {
                                                            core::slice::from_raw_parts_mut(
                                                                drow.as_mut_ptr().cast::<u32>(),
                                                                GRAPH_W >> 2,
                                                            )
                                                        };
                                                        for w in 0..(GRAPH_W >> 2) {
                                                            let base = (w << 6) + 1;
                                                            let y0 = srow[base];
                                                            let y1 = srow[base + 16];
                                                            let y2 = srow[base + 32];
                                                            let y3 = srow[base + 48];
                                                            drow_u32[w] = u32::from_le_bytes([
                                                                y0, y1, y2, y3,
                                                            ]);
                                                        }
                                                    }
                                                },
                                            );
                                            let r8_ref: &[u8] = &graph_r8;
                                            let dst_stride_u32 = GRAPH_W / 4;
                                            let graph_out_bytes: &mut [u8] = unsafe {
                                                core::slice::from_raw_parts_mut(
                                                    graph_out_u32.as_mut_ptr().cast::<u8>(),
                                                    graph_out_u32.len() * 4,
                                                )
                                            };
                                            dual_exec.run_bands_mut(
                                                GRAPH_H,
                                                GRAPH_W,
                                                graph_out_bytes,
                                                |_b, yr, dst_band| {
                                                    let dst_u32: &mut [u32] = unsafe {
                                                        core::slice::from_raw_parts_mut(
                                                            dst_band.as_mut_ptr().cast::<u32>(),
                                                            dst_band.len() >> 2,
                                                        )
                                                    };
                                                    r8_sobel_mag_band(
                                                        r8_ref,
                                                        GRAPH_W,
                                                        dst_u32,
                                                        dst_stride_u32,
                                                        GRAPH_W,
                                                        GRAPH_H,
                                                        yr,
                                                    );
                                                },
                                            );
                                            (
                                                clock.now_us().saturating_sub(t_det0) as u32,
                                                false,
                                                0,
                                                0,
                                                0,
                                                (GRAPH_W * GRAPH_H) as u32,
                                                0,
                                                -1i8,
                                            )
                                        }
                                        VisionWorkload::ColorBlobs => {
                                            tag_out.validated.kept.items.clear();
                                            tag_out.refined.items.clear();
                                            // Run 2-core exact 4x UYVY -> 320x180 RGB565 + Styx
                                            // `rgb565_color_mask_band` + `r8_find_blobs` 100% IN
                                            // PARALLEL with Hardware PPA SRM 0.5x color DMA so
                                            // ColorBlobs locks cleanly at 63.6 FPS!
                                            let uyvy = &csi_bufs[ready_idx];
                                            let uyvy_stride = W_CAM * 2;
                                            dual_exec.run_bands_mut(
                                                GRAPH_H,
                                                GRAPH_W * 2,
                                                &mut graph_rgb565,
                                                |_b, yr, dst_band| {
                                                    let mut line_u32 = [0u32; GRAPH_W / 2];
                                                    for (ry, gy) in yr.enumerate() {
                                                        let sy = gy << 3;
                                                        let srow =
                                                            &uyvy[sy * uyvy_stride..(sy + 1) * uyvy_stride];
                                                        for p in 0..(GRAPH_W / 2) {
                                                            let b0 = p << 5; // 16 pixels = 32 B UYVY
                                                            let u0 = i32::from(srow[b0]) - 128;
                                                            let y0 = i32::from(srow[b0 + 1]);
                                                            let v0 = i32::from(srow[b0 + 2]) - 128;
                                                            let r0 = (y0 + ((359 * v0) >> 8)).clamp(0, 255) as u16;
                                                            let g0 = (y0 - ((88 * u0 + 183 * v0) >> 8)).clamp(0, 255) as u16;
                                                            let bl0 = (y0 + ((454 * u0) >> 8)).clamp(0, 255) as u16;
                                                            let px0 = ((r0 & 0xF8) << 8) | ((g0 & 0xFC) << 3) | (bl0 >> 3);

                                                            let b1 = b0 + 16;
                                                            let u1 = i32::from(srow[b1]) - 128;
                                                            let y1 = i32::from(srow[b1 + 1]);
                                                            let v1 = i32::from(srow[b1 + 2]) - 128;
                                                            let r1 = (y1 + ((359 * v1) >> 8)).clamp(0, 255) as u16;
                                                            let g1 = (y1 - ((88 * u1 + 183 * v1) >> 8)).clamp(0, 255) as u16;
                                                            let bl1 = (y1 + ((454 * u1) >> 8)).clamp(0, 255) as u16;
                                                            let px1 = ((r1 & 0xF8) << 8) | ((g1 & 0xFC) << 3) | (bl1 >> 3);

                                                            line_u32[p] = u32::from(px0) | (u32::from(px1) << 16);
                                                        }
                                                        let src_b = unsafe {
                                                            core::slice::from_raw_parts(
                                                                line_u32.as_ptr().cast::<u8>(),
                                                                GRAPH_W * 2,
                                                            )
                                                        };
                                                        dst_band[ry * GRAPH_W * 2..(ry + 1) * GRAPH_W * 2]
                                                            .copy_from_slice(src_b);
                                                    }
                                                },
                                            );
                                            let gate = hue_range_to_color_gate(
                                                active_plan.hue_min,
                                                active_plan.hue_max,
                                                active_plan.sat_min,
                                            );
                                            let rgb_ref: &[u8] = &graph_rgb565;
                                            dual_exec.run_bands_mut(
                                                GRAPH_H,
                                                GRAPH_W,
                                                &mut graph_r8,
                                                |_b, yr, dst_band| {
                                                    rgb565_color_mask_band(
                                                        rgb_ref,
                                                        GRAPH_W * 2,
                                                        dst_band,
                                                        GRAPH_W,
                                                        GRAPH_W,
                                                        Rgb565Order::Le,
                                                        gate,
                                                        yr,
                                                    );
                                                },
                                            );
                                            active_blob_count = r8_find_blobs(
                                                &graph_r8,
                                                GRAPH_W,
                                                GRAPH_W,
                                                GRAPH_H,
                                                128,
                                                8,
                                                BlobConnectivity::Four,
                                                &mut active_blobs,
                                            );
                                            (
                                                clock.now_us().saturating_sub(t_det0) as u32,
                                                false,
                                                0,
                                                0,
                                                0,
                                                (GRAPH_W * GRAPH_H) as u32,
                                                active_blob_count,
                                                -1i8,
                                            )
                                        }
                                        VisionWorkload::Passthrough => {
                                            tag_out.validated.kept.items.clear();
                                            tag_out.refined.items.clear();
                                            active_blob_count = 0;
                                            (0u32, false, 0, 0, 0, 0, 0, -1i8)
                                        }
                                    }
                                } else {
                                    tag_out.validated.kept.items.clear();
                                    tag_out.refined.items.clear();
                                    (0u32, false, 0, 0, 0, 0, 0, -1i8)
                                };

                            // NOTE: `ppa.wait_done()` is deferred until AFTER IPPE + Coplanar +
                            // L2MEM HUD card staging + `helios-mcu` telemetry/JPEG so those
                            // `3-8 ms` of CPU work overlap 100% with Hardware PPA SRM DMA!
                            (
                                isp_cpu, d_us, fs, r_rel, r_rois, r_rec, r_lpx, r_cands, r_slice,
                            )
                        };

                        // 3. Collect decoded tag IDs + Daedalus telemetry!
                        if is_full_search {
                            full_search_window = full_search_window.saturating_add(1);
                        }
                        let mut det_ids = [0u32; 4];
                        let det_n = tag_out.validated.kept.items.len();
                        for (i, d) in tag_out.validated.kept.items.iter().take(4).enumerate() {
                            det_ids[i] = d.id;
                        }

                        let c1_busy_us = dual_exec.take_core1_busy_us();
                        if frame_idx > 1 {
                            let _ = fps_meter.tick_period(frame_period_us);
                            lat_hist.record(frame_period_us);
                            det_hist.record(det_us);
                            spark_ring.push(frame_period_us);
                            let c0_active_us = inv_us
                                .saturating_add(isp_cpu_us)
                                .saturating_add(det_us)
                                .saturating_add(last_draw_us);
                            let _ = core_load.record_core(0, c0_active_us, frame_period_us);
                            let _ = core_load.record_core(1, c1_busy_us, frame_period_us);
                        }

                        if frame_idx == 1 || (frame_idx & 15) == 3 {
                            cached_l2_free =
                                esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into());
                            cached_ps_heap_free =
                                esp_alloc::HEAP.free_caps(MemoryCapability::External.into());
                            cached_soc_temp_c_x10 = read_p4_temp_c_x10();
                        }
                        let l2_free = cached_l2_free;
                        let ps_heap_free = cached_ps_heap_free;
                        let l2_used_kb = (L2_HEAP_BYTES.saturating_sub(l2_free) >> 10) as u32;
                        let ps_total_used = PSRAM_STATIC_BYTES
                            .saturating_add(PSRAM_HEAP_BYTES.saturating_sub(ps_heap_free));
                        let psram_used_kb = (ps_total_used >> 10) as u32;
                        let soc_temp_c_x10 = cached_soc_temp_c_x10;

                        let brg_dsi = MIPI_DSI_BRIDGE::regs();
                        if brg_dsi.int_raw().read().underrun().bit_is_set() {
                            sticky_underrun_count = sticky_underrun_count.saturating_add(1);
                            brg_dsi.int_clr().write(|w| w.underrun().clear_bit_by_one());
                        }

                        // Flicker-free 2-phase Card 1 sync across all 3 triple-buffered FBs:
                        //   Phase 1: Build slices 0..=6 incrementally into offscreen PSRAM
                        //            `card1_buf` (NEVER visible half-drawn; NEVER mutated while
                        //            `card1_blit_mask != 0`!).
                        //   Phase 2: Once slice 6 finishes (`card1_next_slice == 7`), set
                        //            `card1_blit_mask = 0b111` and stamp the complete `800x304`
                        //            `card1_buf` into all 3 FBs via Hardware PPA 1x across 3
                        //            consecutive frames (zero CPU copy, zero triple-buffer strobe!).
                        frames_since_card1 = frames_since_card1.saturating_add(1);
                        let card1_blit_pending = card1_rect_masks.iter().any(|&m| m != 0);
                        let card1_idle = card1_next_slice >= 7 && !card1_blit_pending;
                        let snapshot_now = (frame_idx <= 1
                            || (frames_since_card1 >= 36 && card1_idle))
                            && !is_full_search;
                        if snapshot_now {
                            card1_next_slice = 0;
                            frames_since_card1 = 0;
                        }
                        frames_since_card1_slice = frames_since_card1_slice.saturating_add(1);
                        let mut card1_slice_now: Option<u8> = None;
                        if frame_idx == 1 && card1_next_slice < 7 && !card1_blit_pending {
                            card1_slice_now = Some(0xFF);
                            card1_next_slice = 7;
                            card1_rect_masks = [0b111; CARD1_WIDGET_RECTS.len()];
                            frames_since_card1_slice = 0;
                        } else if card1_next_slice < 7
                            && !card1_blit_pending
                            && !is_full_search
                            && det_us <= 9_200
                            && frames_since_card1_slice >= 2
                            && !hmcu_rx.has_complete_frame()
                            && (frame_idx & 3) != 1
                            && (badge_dirty_mask & fb_cur_bit) == 0
                            && (frame_idx & 7) != 0
                            && (frame_idx & 7) != 3
                            && (frame_idx & 15) != 6
                            && (frame_idx & 31) != 7
                        {
                            card1_slice_now = Some(card1_next_slice);
                            card1_next_slice = card1_next_slice.saturating_add(1);
                            if card1_next_slice >= 7 {
                                card1_rect_masks = [0b111; CARD1_WIDGET_RECTS.len()];
                                frames_since_card1 = 0;
                            }
                            frames_since_card1_slice = 0;
                        }
                        let redraw_card1 = card1_slice_now.is_some();
                        if snapshot_now {
                            let mut extra = StrBuf::<32>::new();
                            if let Some(ip) = eth_net.as_ref().and_then(|e| e.active_ip()) {
                                let _ = extra.push_str("IP:");
                                let _ = extra.push_u32(u32::from(ip[0]));
                                let _ = extra.push_byte(b'.');
                                let _ = extra.push_u32(u32::from(ip[1]));
                                let _ = extra.push_byte(b'.');
                                let _ = extra.push_u32(u32::from(ip[2]));
                                let _ = extra.push_byte(b'.');
                                let _ = extra.push_u32(u32::from(ip[3]));
                            } else {
                                let _ = extra.push_str("AE:");
                                let _ = extra.push_ms(ae_dec.exposure_us);
                                let _ = extra.push_str("MS G:");
                                let gain_x = (u32::from(ae_dec.gain_q8) + 128) >> 8;
                                let _ = extra.push_u32(gain_x);
                                let _ = extra.push_str("X Y:");
                                let _ = extra.push_u32(u32::from(mean_luma));
                            }

                            live_cached.fps_x10 = fps_meter.fps_x10();
                            live_cached.avg_us = lat_hist.avg_us();
                            live_cached.p50_us = lat_hist.p50_us();
                            live_cached.p90_us = lat_hist.p90_us();
                            live_cached.p99_us = lat_hist.p99_us();
                            live_cached.max_us = lat_hist.max_us();
                            live_cached.core_permille = [
                                core_load.core_permille(0).unwrap_or(0),
                                core_load.core_permille(1).unwrap_or(0),
                            ];
                            live_cached.soc_temp_c_x10 = soc_temp_c_x10;
                            live_cached.sram_used_kb = l2_used_kb;
                            live_cached.psram_used_kb = psram_used_kb;
                            live_cached.stages = [
                                StageBar {
                                    label: "WAIT",
                                    us: last_csi_us,
                                },
                                StageBar {
                                    label: "PPA",
                                    us: ppa_us,
                                },
                                StageBar {
                                    label: "DET",
                                    us: det_us,
                                },
                                StageBar {
                                    label: "HUD",
                                    us: last_draw_us,
                                },
                            ];
                            live_cached.stage_count = 4;
                            live_cached.spark_n =
                                spark_ring.copy_ordered_into(&mut live_cached.spark_buf);
                            live_cached.spark_max_us = spark_ring
                                .min_max()
                                .map(|(_, hi)| hi)
                                .unwrap_or(0)
                                .max(BOARD_CAPS.target_budget_us * 2);
                            live_cached.detected_count = det_n;
                            live_cached.detected_ids = det_ids;
                            live_cached.is_full_search = is_full_search;
                            live_cached.uptime_s = (now.saturating_sub(boot_us) / 1_000_000) as u32;
                            live_cached.frame_count = frame_idx;
                            live_cached.drop_count = drop_count;
                            live_cached.extra = extra;
                        }

                        // 4. Online focal-length self-calibration (`OnlineFocalEstimatorF32<64>`)
                        //    + persistent board-normal tracking + 2-core parallel IPPE & zero-lag
                        //    0.0px-pinned 3D AR cubes for ALL detected tags up to 64 (top 4 cards)!
                        let mut focal_sampled = false;
                        if det_n == 0 {
                            zero_tag_streak = zero_tag_streak.saturating_add(1);
                            if zero_tag_streak >= 3 {
                                prior_board_normal = None;
                            }
                        } else {
                            zero_tag_streak = 0;
                            // Sample focal length during initial 30-frame warmup, then throttle to
                            // once every 60 frames (`~0.8 Hz`) on fast frames so near-frontal walls
                            // (where `valid_quads` may stay `< 16`) NEVER run 4x homography/SVD on
                            // every single frame or collide with BTC4/JPEG/Card1!
                            let sample_focal_now = !manual_cal_override
                                && !redraw_card1
                                && (frame_idx <= 30
                                    || (frame_idx.is_multiple_of(60) && det_us <= 11_500));
                            if sample_focal_now {
                                focal_sampled = true;
                                let n_ref = tag_out.refined.items.len().min(det_n);
                                for r in tag_out.refined.items.iter().take(n_ref) {
                                    let sq = [
                                        [r.corners[0].x, r.corners[0].y],
                                        [r.corners[1].x, r.corners[1].y],
                                        [r.corners[2].x, r.corners[2].y],
                                        [r.corners[3].x, r.corners[3].y],
                                    ];
                                    let _ = focal_est.push_square(&sq);
                                }
                                if frame_idx.is_multiple_of(15) || focal_est.sample_count() == 12 {
                                    if let Some(est) = focal_est.estimate() {
                                        last_auto_fx_px =
                                            (est.focal_px + 0.5).clamp(0.0, 9999.0) as u32;
                                        last_auto_fx_n = est.valid_quads;
                                        if est.valid_quads >= 12
                                            && est.confident
                                            && (350.0..=2200.0).contains(&est.focal_px)
                                        {
                                            active_cal = CameraCalibrationF32::pinhole(
                                                est.focal_px,
                                                est.focal_px,
                                                OV5647_720P_CAL.cx,
                                                OV5647_720P_CAL.cy,
                                            );
                                            let fx_x10 = (est.focal_px * 10.0 + 0.5) as u32;
                                            mcu.engine.calibration.fx_x10 = fx_x10;
                                            mcu.engine.calibration.fy_x10 = fx_x10;
                                        }
                                    }
                                }
                            }
                        }

                        let ovl_ip_us: u32;
                        let mut ovl_dr_us: u32;
                        let ovl_bl_us: u32;
                        let dt_s = (frame_period_us.clamp(1_000, 250_000) as f32) * 1e-6;
                        if last_sel_n > 0 {
                            mcu_raw_sols[..last_sel_n].fill(None);
                        }
                        if last_cubes_n > 0 {
                            ar_cubes[..last_cubes_n].fill(None);
                        }
                        let mut mcu_sel_idx: [usize; MAX_AR_CUBES] = [0; MAX_AR_CUBES];
                        let mut mcu_sel_n: usize = 0;
                        last_cubes_n = 0;
                        last_sel_n = 0;

                        let is_tag_workload = pipeline_enabled
                            && active_plan.enabled
                            && matches!(
                                active_plan.workload,
                                VisionWorkload::AprilTag | VisionWorkload::Aruco
                            );
                        let draw_ar_cubes = is_tag_workload
                            && ui_mode == 0
                            && active_plan.solve_pose
                            && active_plan.overlay_ar_cube;
                        let draw_pose_tags = is_tag_workload && ui_mode == 1 && active_plan.solve_pose;
                        let draw_tag_2d_only = is_tag_workload
                            && !draw_ar_cubes
                            && !draw_pose_tags
                            && active_plan.overlay_hud;
                        let hud_staged: bool;
                        let mut ppa_card_coords = [(0usize, 0usize); MAX_PPA_CARDS];
                        let mut ppa_card_count = 0usize;
                        let mut solved_triads = ([None; MAX_TRIADS], 0usize);

                        // Non-overlapping AABB helper for tag cards (prevents stacked/cluttered cards).
                        let place_non_overlapping =
                            |placed: &[(usize, usize)], n: usize, x: usize, y: usize| -> bool {
                                for &(px, py) in &placed[..n] {
                                    let ox = x < px + CARD_W + 4 && px < x + CARD_W + 4;
                                    let oy = y < py + CARD_H + 4 && py < y + CARD_H + 4;
                                    if ox && oy {
                                        return false;
                                    }
                                }
                                true
                            };

                        // 4a. Overlap 2-core IPPE + Coplanar + zero-alloc `ArCubeScratch` +
                        //     L2MEM HUD card/badge staging WHILE Hardware PPA SRM 0.5x converts
                        //     `1280x960 UYVY -> 640x480 RGB565` in PSRAM!
                        let mut ip_solve_us = 0u32;
                        let mut ip_proj_us = 0u32;
                        let mut ip_cards_us = 0u32;
                        let mut ip_badge_us = 0u32;
                        {
                            let t_ip0 = clock.now_us();
                            let out_ref: &TrackedTagOutput = &tag_out;
                            if draw_ar_cubes {
                                let (sel_idx, sel_n) =
                                    select_largest_tag_indices::<MAX_AR_CUBES>(out_ref);
                                mcu_sel_idx = sel_idx;
                                mcu_sel_n = sel_n;
                                last_sel_n = sel_n;
                                if sel_n > 0 {
                                    let t_s0 = clock.now_us();
                                    let mid = sel_n / 2;
                                    let (s_left, s_right) = mcu_raw_sols[..sel_n].split_at_mut(mid);
                                    let idx_left = &sel_idx[..mid];
                                    let idx_right = &sel_idx[mid..sel_n];
                                    dual_exec.join(
                                        || {
                                            let _ = solve_raw_tag_poses_indexed_f32(
                                                out_ref,
                                                idx_left,
                                                active_cal,
                                                active_tag_size_m,
                                                s_left,
                                            );
                                        },
                                        || {
                                            let _ = solve_raw_tag_poses_indexed_f32(
                                                out_ref,
                                                idx_right,
                                                active_cal,
                                                active_tag_size_m,
                                                s_right,
                                            );
                                        },
                                    );
                                    let t_p0 = clock.now_us();
                                    ip_solve_us = t_p0.saturating_sub(t_s0) as u32;
                                    let mut badge_done = false;
                                    let want_badge = frame_idx <= 2
                                        || (badge_dirty_mask == 0
                                            && (((frame_idx & 15) == 0 && det_us <= 9_200)
                                                || (det_n != last_badge_det_n
                                                    && det_us <= 10_500)));
                                    let mut n_cubes = 0usize;
                                    if want_badge {
                                        let sols_ref = &mcu_raw_sols[..sel_n];
                                        let smoother_ref = &mut *pose_smoother;
                                        let prior_ref = &mut prior_board_normal;
                                        let scratch_ref = &mut ar_scratch;
                                        let cubes_dst = &mut ar_cubes[..];
                                        dual_exec.join(
                                            || {
                                                n_cubes =
                                                    project_smoothed_ar_cubes_f32_with_scratch(
                                                        &BOARD_CAPS,
                                                        W_CAM,
                                                        H_960P, // 480/960 = 0.5x exact PPA SRM scale!
                                                        sols_ref,
                                                        active_cal,
                                                        active_tag_size_m,
                                                        smoother_ref,
                                                        dt_s,
                                                        prior_ref,
                                                        scratch_ref,
                                                        cubes_dst,
                                                    );
                                            },
                                            || {
                                                render_det_speed_badge_rgb565(
                                                    badge_l2_bytes,
                                                    BADGE_W,
                                                    BADGE_H,
                                                    BOARD_CAPS.order,
                                                    "720P",
                                                    det_us,
                                                    det_n,
                                                );
                                            },
                                        );
                                        last_badge_det_n = det_n;
                                        badge_done = true;
                                    } else {
                                        n_cubes = project_smoothed_ar_cubes_f32_with_scratch(
                                            &BOARD_CAPS,
                                            W_CAM,
                                            H_960P, // 480/960 = 0.5x exact PPA SRM scale!
                                            &mcu_raw_sols[..sel_n],
                                            active_cal,
                                            active_tag_size_m,
                                            &mut *pose_smoother,
                                            dt_s,
                                            &mut prior_board_normal,
                                            &mut ar_scratch,
                                            &mut ar_cubes[..],
                                        );
                                    }
                                    let t_c0 = clock.now_us();
                                    ip_proj_us = t_c0.saturating_sub(t_p0) as u32;
                                    last_cubes_n = n_cubes;
                                    // Offset projected `0.5x` 720p AR cubes down by `+CAM_Y_OFF`
                                    // (`+64 px`) to match the centered `640x360` PPA viewport!
                                    let mut card_cubes: [Option<&ProjectedArCube>; MAX_PPA_CARDS] =
                                        [None; MAX_PPA_CARDS];
                                    let mut cur_card_ids: [u16; MAX_PPA_CARDS] =
                                        [u16::MAX; MAX_PPA_CARDS];
                                    for cube in ar_cubes[..n_cubes].iter_mut().flatten() {
                                        for v in &mut cube.verts {
                                            v.1 = v.1.saturating_add(CAM_Y_OFF as i32);
                                        }
                                        // Clamp floating HUD cards strictly inside the PPA-refreshed
                                        // `640x360` camera rect (`y = CAM_Y_OFF .. CAM_Y_OFF + H_VP_CAM`)
                                        // so cards NEVER land in the unrefreshed black letterbox bars!
                                        cube.card_y = (cube.card_y + CAM_Y_OFF)
                                            .clamp(CAM_Y_OFF, CAM_Y_OFF + H_VP_CAM - CARD_H);
                                        if ppa_card_count < MAX_PPA_CARDS {
                                            let cx = vx + cube.card_x.min(W_VP_CAM - CARD_W);
                                            let cy = vy + cube.card_y;
                                            if place_non_overlapping(
                                                &ppa_card_coords,
                                                ppa_card_count,
                                                cx,
                                                cy,
                                            ) {
                                                ppa_card_coords[ppa_card_count] = (cx, cy);
                                                cur_card_ids[ppa_card_count] = cube.tag_id;
                                                ppa_card_count += 1;
                                            }
                                        }
                                    }
                                    let cards_changed = ppa_card_count != last_cards_n
                                        || cur_card_ids[..ppa_card_count]
                                            != last_cards_ids[..ppa_card_count];
                                    if ppa_card_count > 0
                                        && (frame_idx <= 2
                                            || ((frame_idx & 15) == 3 && det_us <= 9_200)
                                            || cards_changed)
                                    {
                                        // Collect references for 2-core parallel L2MEM card render.
                                        let mut ci_fill = 0usize;
                                        for cube in ar_cubes[..n_cubes].iter().flatten() {
                                            if ci_fill >= ppa_card_count {
                                                break;
                                            }
                                            if cube.tag_id == cur_card_ids[ci_fill] {
                                                card_cubes[ci_fill] = Some(cube);
                                                ci_fill += 1;
                                            }
                                        }
                                        let mid_c = ppa_card_count.div_ceil(2);
                                        let (c_left, c_right) =
                                            cards_l2[..ppa_card_count].split_at_mut(mid_c);
                                        let ref_left = &card_cubes[..mid_c];
                                        let ref_right = &card_cubes[mid_c..ppa_card_count];
                                        dual_exec.join(
                                            || {
                                                for (buf, cb) in c_left.iter_mut().zip(ref_left) {
                                                    if let Some(cube) = cb {
                                                        render_tag_card_to_l2(
                                                            buf,
                                                            CARD_W,
                                                            CARD_H,
                                                            BOARD_CAPS.order,
                                                            cube,
                                                        );
                                                    }
                                                }
                                            },
                                            || {
                                                for (buf, cb) in c_right.iter_mut().zip(ref_right) {
                                                    if let Some(cube) = cb {
                                                        render_tag_card_to_l2(
                                                            buf,
                                                            CARD_W,
                                                            CARD_H,
                                                            BOARD_CAPS.order,
                                                            cube,
                                                        );
                                                    }
                                                }
                                            },
                                        );
                                        last_cards_n = ppa_card_count;
                                        last_cards_ids = cur_card_ids;
                                        ip_cards_us = clock.now_us().saturating_sub(t_c0) as u32;
                                    }
                                    if badge_done {
                                        // Rendered on Core 1 in parallel with `ip_proj`: 0 us serial cost!
                                        ip_badge_us = 0;
                                        badge_dirty_mask = 0b111;
                                    }
                                } else {
                                    pose_smoother.begin_frame();
                                }
                            } else if draw_pose_tags {
                                solved_triads = solve_projected_triads_f32::<MAX_TRIADS>(
                                    &BOARD_CAPS,
                                    W_CAM,
                                    H_960P,
                                    out_ref,
                                    active_cal,
                                    active_tag_size_m,
                                );
                            }
                            if (frame_idx <= 2
                                || (badge_dirty_mask == 0
                                    && (((frame_idx & 15) == 0 && det_us <= 9_200)
                                        || (det_n != last_badge_det_n && det_us <= 10_500))))
                                && !(draw_ar_cubes && mcu_sel_n > 0)
                            {
                                let t_b0 = clock.now_us();
                                render_det_speed_badge_rgb565(
                                    badge_l2_bytes,
                                    BADGE_W,
                                    BADGE_H,
                                    BOARD_CAPS.order,
                                    "720P",
                                    det_us,
                                    det_n,
                                );
                                last_badge_det_n = det_n;
                                badge_dirty_mask = 0b111;
                                ip_badge_us = clock.now_us().saturating_sub(t_b0) as u32;
                            }
                            hud_staged = true;
                            ovl_ip_us = clock.now_us().saturating_sub(t_ip0) as u32;
                        }

                        const CARD1_SPLIT_Y: usize = 600;
                        let live_tick_now = (frame_idx & 3) == 3
                            && det_us <= 9_200
                            && !redraw_card1
                            && !focal_sampled;
                        let live_tick_ran = live_tick_now;

                        // 4a-bis. Run `eth.poll` + ONE of (`HMCU` rx / `JPEG` band / `BTC4` band /
                        //         `Card 1` slice on disjoint `fb_bot` y>=600) STRICTLY BEFORE
                        //         `ppa.wait_done()` so all four hide 100% inside the ~4.0 ms
                        //         Hardware `PPA 0.5x` tail (0 us net wall-clock cost)!
                        let t_eth0 = clock.now_us();
                        let eth_link_polled = if let Some(ref mut eth) = eth_net {
                            eth.poll(&clock, &mut mcu, uart_stream.can_print_text())
                        } else {
                            false
                        };
                        let eth_us = clock.now_us().saturating_sub(t_eth0) as u32;
                        if uart_stream.tx_idle()
                            && mcu.has_pending_tx()
                            && let Some((ptr, len)) = mcu.stage_next_tx_chunk()
                        {
                            let slice = unsafe { core::slice::from_raw_parts(ptr, len) };
                            start_uart0_tx_copy(slice);
                        }
                        let mut jpeg_us = 0u32;
                        let has_hmcu_frame = hmcu_rx.has_complete_frame();
                        if has_hmcu_frame {
                            hmcu_rx_wait = hmcu_rx_wait.saturating_add(1);
                        } else {
                            hmcu_rx_wait = 0;
                        }
                        let eth_want_jpeg = eth_net
                            .as_ref()
                            .is_some_and(|e| e.has_streaming_clients());
                        let jpeg_demanded = mcu.wants_preview_jpeg(eth_want_jpeg);
                        if jpeg_demanded {
                            frames_since_jpeg = frames_since_jpeg.saturating_add(1);
                        } else {
                            frames_since_jpeg = 4;
                        }
                        let btc4_ready = if btc4_step < 3 {
                            uart_stream.fast_stream || btc4_trigger
                        } else {
                            btc4_trigger && uart_stream.tx_idle() && !mcu.has_pending_tx()
                        };
                        if btc4_ready {
                            frames_since_btc4 = frames_since_btc4.saturating_add(1);
                        } else if btc4_step == 0 {
                            frames_since_btc4 = 0;
                        }
                        let phase_ok = (frame_idx & 7) != 0
                            && (frame_idx & 7) != 3
                            && (frame_idx & 7) != 5
                            && (frame_idx & 15) != 6
                            && (frame_idx & 31) != 7
                            && (frame_idx & 31) != 23;
                        let det_jpeg_ok = det_us <= 9_200
                            && (frame_idx & 3) != 1
                            && (badge_dirty_mask & fb_cur_bit) == 0;
                        let det_btc4_ok = det_us <= 9_200
                            && (frame_idx & 3) != 1
                            && (badge_dirty_mask & fb_cur_bit) == 0;
                        let want_hmcu_rx_now = has_hmcu_frame
                            && !is_full_search
                            && ((det_us <= 9_200 && !redraw_card1 && !live_tick_ran)
                                || hmcu_rx_wait >= 8);
                        let jpeg_min_gap = if uart_stream.fast_stream { 8 } else { 2 };
                        let want_jpeg_now = use_ppa_srm
                            && !want_hmcu_rx_now
                            && !live_tick_ran
                            && !focal_sampled
                            && phase_ok
                            && jpeg_demanded
                            && ((mcu.jpeg_in_progress() && det_jpeg_ok)
                                || (frames_since_jpeg >= jpeg_min_gap && det_jpeg_ok)
                                || (frames_since_jpeg >= 60 && det_us <= 9_800))
                            && !redraw_card1
                            && !is_full_search
                            && csi_consec_errs == 0
                            && frame_health == FrameHealthVerdict::Healthy;
                        let want_btc4_now = use_ppa_srm
                            && !want_hmcu_rx_now
                            && !live_tick_ran
                            && !focal_sampled
                            && phase_ok
                            && !want_jpeg_now
                            && !redraw_card1
                            && btc4_ready
                            && (det_btc4_ok || (frames_since_btc4 >= 80 && det_us <= 9_800))
                            && !is_full_search;
                        let mut card1_pre_us = 0u32;
                        let mut card1_wb_us = 0u32;
                        if want_hmcu_rx_now {
                            let t_hrx0 = clock.now_us();
                            if mcu.process_rx_budget(&mut hmcu_rx, 1, 1_000, || clock.now_us()) > 0
                            {
                                hmcu_rx_wait = 0;
                            }
                            if let Some(patch) = mcu.take_control_patch() {
                                if let Some(ae) = patch.ae_enable {
                                    ae_enabled = ae;
                                }
                                if let Some(exp) = patch.exposure_us {
                                    ae_enabled = false;
                                    ae_dec.exposure_us = exp.clamp(100, AE_CFG.max_exposure_us);
                                    let _ = cam.set_exposure_us(ae_dec.exposure_us);
                                }
                                if let Some(gain) = patch.gain_q8 {
                                    ae_enabled = false;
                                    ae_dec.gain_q8 = gain.clamp(256, 8192);
                                    let _ = cam.set_gain_q8(ae_dec.gain_q8);
                                }
                            }
                            if let Some(cal) = mcu.take_calibration_dirty() {
                                manual_cal_override = true;
                                active_cal = CameraCalibrationF32::pinhole(
                                    (cal.fx_x10 as f32 * 0.1).max(10.0),
                                    (cal.fy_x10 as f32 * 0.1).max(10.0),
                                    cal.cx_x10 as f32 * 0.1,
                                    cal.cy_x10 as f32 * 0.1,
                                );
                            }
                            if let Some(pp) = mcu.take_pipeline_patch() {
                                if let Some(en) = pp.enabled {
                                    pipeline_enabled = en;
                                }
                                if let Some(sz_mm) = pp.tag_size_mm {
                                    active_tag_size_m = f32::from(sz_mm.clamp(10, 2000)) * 0.001;
                                }
                                if let Some(dict_str) = pp.dictionary {
                                    let new_dict = match dict_str.as_str() {
                                        "aruco_4x4_50" | "4x4_50" => Some(&DICT_4X4_50),
                                        "apriltag_36h11" | "36h11" => Some(&DICT_APRILTAG_36H11),
                                        "apriltag_16h5" | "16h5" => Some(&DICT_APRILTAG_16H5),
                                        _ => None,
                                    };
                                    if let Some(d) = new_dict {
                                        tracker = build_live_tracker(d);
                                        pose_smoother = alloc_pose_smoother();
                                        prior_board_normal = None;
                                    }
                                }
                            }
                            if uart_stream.tx_idle()
                                && mcu.has_pending_tx()
                                && let Some((ptr, len)) = mcu.stage_next_tx_chunk()
                            {
                                let slice = unsafe { core::slice::from_raw_parts(ptr, len) };
                                start_uart0_tx_copy(slice);
                            }
                            hmcu_us = hmcu_us
                                .saturating_add(clock.now_us().saturating_sub(t_hrx0) as u32);
                        } else if want_jpeg_now {
                            let uyvy_u32: &[u32] = unsafe {
                                core::slice::from_raw_parts(
                                    csi_bufs[ready_idx].as_ptr() as *const u32,
                                    csi_bufs[ready_idx].len() / 4,
                                )
                            };
                            let tj0 = clock.now_us();
                            let ts_ns = now.saturating_mul(1000);
                            let (jpeg_done, eth_jpeg) = mcu.maybe_step_preview_jpeg_uyvy_8x(
                                &dual_exec,
                                uyvy_u32,
                                W_CAM / 2,
                                W_CAM,
                                H_CAM,
                                ts_ns,
                                eth_want_jpeg,
                                || clock.now_us(),
                            );
                            if let Some(jpeg_bytes) = eth_jpeg
                                && let Some(ref mut eth) = eth_net
                            {
                                eth.maybe_push_preview_jpeg(
                                    jpeg_bytes,
                                    (W_CAM >> 3) as u16,
                                    (H_CAM >> 3) as u16,
                                    ts_ns,
                                );
                            }
                            jpeg_us = clock.now_us().saturating_sub(tj0) as u32;
                            if jpeg_done {
                                frames_since_jpeg = 0;
                                if uart_stream.tx_idle()
                                    && mcu.has_pending_tx()
                                    && let Some((ptr, len)) = mcu.stage_next_tx_chunk()
                                {
                                    let slice = unsafe { core::slice::from_raw_parts(ptr, len) };
                                    start_uart0_tx_copy(slice);
                                }
                            }
                        } else if want_btc4_now {
                            let t_b4 = clock.now_us();
                            let uyvy_u32: &[u32] = unsafe {
                                core::slice::from_raw_parts(
                                    csi_bufs[ready_idx].as_ptr() as *const u32,
                                    csi_bufs[ready_idx].len() / 4,
                                )
                            };
                            // 4-frame symmetric `BTC4` (`9` block-rows/frame = `4 || 5` rows/core,
                            // ~2.1 ms/frame) so PSRAM reads stay well inside Hardware PPA `0.5x`'s
                            // tail at 65+ Hz with zero PSRAM contention spikes!
                            let blk_rows = Btc4x4::blocks_y(H_BTC4_STREAM); // 36
                            let blk_words_per_row = W_BTC4_STREAM / 4; // 64
                            let step_rows = blk_rows / 4; // 9 block-rows per frame
                            let c0_rows = step_rows / 2; // 4 rows Core 0, 5 rows Core 1
                            let step_bytes = step_rows * blk_words_per_row * 4; // 2,304 B
                            let step_idx = usize::from(btc4_step);
                            let row_start = step_idx * step_rows;
                            let row_mid = row_start + c0_rows;
                            let row_end = row_start + step_rows;
                            if btc4_step < 3 {
                                stage_btc4_band_l2(step_idx * step_bytes, step_bytes, |band_l2| {
                                    debug_assert_eq!((band_l2.as_ptr() as usize) & 3, 0);
                                    let band_u32: &mut [u32] = unsafe {
                                        core::slice::from_raw_parts_mut(
                                            band_l2.as_mut_ptr() as *mut u32,
                                            band_l2.len() / 4,
                                        )
                                    };
                                    let (p0, p1) = band_u32.split_at_mut(c0_rows * blk_words_per_row);
                                    dual_exec.join(
                                        || {
                                            let _ = uyvy_to_btc4_5x_band(
                                                uyvy_u32,
                                                W_CAM / 2,
                                                W_CAM,
                                                H_CAM,
                                                row_start..row_mid,
                                                p0,
                                            );
                                        },
                                        || {
                                            let _ = uyvy_to_btc4_5x_band(
                                                uyvy_u32,
                                                W_CAM / 2,
                                                W_CAM,
                                                H_CAM,
                                                row_mid..row_end,
                                                p1,
                                            );
                                        },
                                    );
                                });
                                btc4_step += 1;
                            } else {
                                uart_stream.seq = uart_stream.seq.wrapping_add(1);
                                let seq = uart_stream.seq;
                                let staged_bytes = 3 * step_bytes;
                                encode_and_start_uart0_tx_l2(
                                    BTC4_STREAM_FRAME_WIRE,
                                    |tx_l2| {
                                        let (hdr_slice, payload_slice) =
                                            tx_l2.split_at_mut(BTC4_WIRE_HDR_BYTES);
                                        debug_assert_eq!(
                                            (payload_slice.as_ptr() as usize) & 3,
                                            0
                                        );
                                        copy_btc4_staged_l2(&mut payload_slice[..staged_bytes]);
                                        let payload_u32: &mut [u32] = unsafe {
                                            core::slice::from_raw_parts_mut(
                                                payload_slice.as_mut_ptr() as *mut u32,
                                                payload_slice.len() / 4,
                                            )
                                        };
                                        let (_, bot_u32) =
                                            payload_u32.split_at_mut(3 * step_rows * blk_words_per_row);
                                        let (p0, p1) =
                                            bot_u32.split_at_mut(c0_rows * blk_words_per_row);
                                        dual_exec.join(
                                            || {
                                                let _ = uyvy_to_btc4_5x_band(
                                                    uyvy_u32,
                                                    W_CAM / 2,
                                                    W_CAM,
                                                    H_CAM,
                                                    row_start..row_mid,
                                                    p0,
                                                );
                                            },
                                            || {
                                                let _ = uyvy_to_btc4_5x_band(
                                                    uyvy_u32,
                                                    W_CAM / 2,
                                                    W_CAM,
                                                    H_CAM,
                                                    row_mid..row_end,
                                                    p1,
                                                );
                                            },
                                        );
                                        let hdr_arr: &mut [u8; BTC4_WIRE_HDR_BYTES] =
                                            hdr_slice.try_into().expect("16B hdr");
                                        let _ = write_btc4_wire_header(
                                            hdr_arr,
                                            W_BTC4_STREAM as u16,
                                            H_BTC4_STREAM as u16,
                                            seq,
                                            payload_slice,
                                        );
                                    },
                                );
                                btc4_step = 0;
                                frames_since_btc4 = 0;
                            }
                            btc4_us = clock.now_us().saturating_sub(t_b4) as u32;
                        } else if let Some(c1_slice) = card1_slice_now {
                            // Phase 1: Render Card 1 slice `0..=6` CACHED into the offscreen PSRAM
                            // `card1_buf` (y = 624..928, NEVER visible half-drawn!) while
                            // Hardware PPA `0.5x` scales the camera frame in parallel, then issue
                            // ONE `cache_writeback_psram` once slice 6 (or boot `0xFF`) completes!
                            let t_c10 = clock.now_us();
                            let card1_cached = &mut bench_buf[..CARD1_BUF_BYTES];
                            let snap_pre = live_cached.as_snapshot(true);
                            draw_tablet_telemetry_slice_in_band(
                                card1_cached,
                                CARD1_BUF_Y,
                                &BOARD_CAPS,
                                &snap_pre,
                                c1_slice,
                            );
                            let t_c1_done = clock.now_us();
                            card1_pre_us = t_c1_done.saturating_sub(t_c10) as u32;
                            if card1_next_slice >= 7 {
                                cache_writeback_psram(card1_cached);
                                card1_wb_us = clock.now_us().saturating_sub(t_c1_done) as u32;
                                prof_c1_wb_last = card1_wb_us;
                                card1_pre_us = card1_pre_us.saturating_add(card1_wb_us);
                            }
                        }

                        // 4a-ter. Universal zero-alloc Dynamic Vision Graph hot-swap hook
                        //         (applies changes from BOTH Ethernet HTTP :80 AND `:5810` HMCU
                        //         tunnel on the very next frame with zero reboot!).
                        if mcu.engine.take_graph_dirty() {
                            let plan = mcu.engine.active_graph_plan();
                            active_plan = plan;
                            pipeline_enabled = plan.enabled;
                            active_tag_size_m = f32::from(plan.tag_size_mm.clamp(10, 2000)) * 0.001;
                            active_blob_count = 0;
                            if matches!(
                                plan.workload,
                                VisionWorkload::AprilTag | VisionWorkload::Aruco
                            ) {
                                let (new_tag, new_dict): (u8, &'static ArucoDictionary) =
                                    match plan.dictionary.as_str() {
                                        "aruco_4x4_50" | "4x4_50" => (2, &DICT_4X4_50),
                                        "apriltag_36h11" | "36h11" => (1, &DICT_APRILTAG_36H11),
                                        _ => {
                                            if plan.workload == VisionWorkload::Aruco {
                                                (2, &DICT_4X4_50)
                                            } else {
                                                (0, &DICT_APRILTAG_16H5)
                                            }
                                        }
                                    };
                                if new_tag != active_dict_tag {
                                    active_dict_tag = new_tag;
                                    tracker = build_live_tracker(new_dict);
                                    pose_smoother = alloc_pose_smoother();
                                    prior_board_normal = None;
                                }
                            } else {
                                tag_out.validated.kept.items.clear();
                                tag_out.refined.items.clear();
                            }
                            let mut gmsg = StrBuf::<96>::new();
                            let _ = gmsg.push_str("hot-swap rev=");
                            let _ = gmsg.push_u32(plan.revision);
                            let _ = gmsg.push_str(" wl=");
                            let _ = gmsg.push_str(plan.workload.as_str());
                            let _ = gmsg.push_str(" dict=");
                            let _ = gmsg.push_str(plan.dictionary.as_str());
                            let _ = gmsg.push_str(" en=");
                            let _ = gmsg.push_u32(u32::from(plan.enabled));
                            mcu.node.push_log(now / 1000, "info", "graph", gmsg.as_str());
                            if uart_stream.can_print_text() {
                                println!("GRAPH {}", gmsg.as_str());
                            }
                        }

                        // 4b. Wait for Hardware `PPA SRM 0.5x` (2x-stride decimation, ~10.5 ms),
                        //     then:
                        //     (1) Kick Hardware `PPA 1x` `badge` blit (`y=46..78`, disjoint from
                        //         viewport) overlapped with 2-core aligned `u16` (`sh`) 3D cube
                        //         wireframe drawing (`r ~ 0.65 ms`).
                        //     (2) Overlap `4x Hardware PPA 1x` HUD card blits on Core 0 (`l ~ 370 us`)
                        //         WITH `mcu_obs` + `mcu.update_telemetry` on Core 1 (`m ~ 85 us`).
                        if ppa_kicked {
                            let tw0 = clock.now_us();
                            if let Err(err) = ppa.wait_done(&clock, 25_000) {
                                println!(
                                    "PPA 0.5x YUV422->RGB565 error={:x?}; disabling PPA",
                                    err
                                );
                                use_ppa_srm = false;
                            } else {
                                let tail_w = clock.now_us().saturating_sub(tw0) as u32;
                                ppa_us = ppa_us.saturating_add(tail_w);
                                isp_cpu_us = isp_cpu_us.saturating_add(tail_w);
                                if !ppa_logged {
                                    println!(
                                        "1280x720 INLINE HW-ISP (UYVY) + 2X-STRIDE PPA 0.5x || EIDOS+IPPE+MCU OVERLAP [PASS]: ppa={}us (incl_ae={}us ppa_tail={}us) det={}us ippe={}us isp_int={:#x}",
                                        ppa_us,
                                        isp_cpu_us,
                                        tail_w,
                                        det_us,
                                        ovl_ip_us,
                                        csi.take_isp_int_raw()
                                    );
                                    ppa_logged = true;
                                }
                            }
                        }
                        let isp_fused_us = ppa_us;

                        let sys_metrics = SystemMetrics {
                            at_ms: now / 1000,
                            uptime_s: (now.saturating_sub(boot_us) / 1_000_000) as u32,
                            core_permille: [
                                core_load.core_permille(0).unwrap_or(0),
                                core_load.core_permille(1).unwrap_or(0),
                            ],
                            core_count: 2,
                            sram_total_bytes: L2_HEAP_BYTES as u32,
                            sram_used_bytes: L2_HEAP_BYTES.saturating_sub(l2_free) as u32,
                            psram_total_bytes: PSRAM_TOTAL_KB * 1024,
                            psram_used_bytes: ps_total_used as u32,
                            temp_c_x10: (soc_temp_c_x10 != DeviceStats::TEMP_NA)
                                .then_some(soc_temp_c_x10),
                            orion_peers_ready: 1,
                            orion_revision: 1,
                        };
                        if frame_idx <= 2 || (frame_idx & 3) == 1 {
                            cached_pipe_lat = PipelineLatency {
                                fps_x10: fps_meter.fps_x10(),
                                det_avg_us: det_hist.avg_us(),
                                det_p50_us: det_hist.p50_us(),
                                det_p90_us: det_hist.p90_us(),
                                det_p99_us: det_hist.p99_us(),
                                det_max_us: det_hist.max_us(),
                                loop_avg_us: lat_hist.avg_us(),
                                isp_us: ppa_us,
                                ticks_processed: frame_idx,
                                ticks_failed: drop_count,
                            };
                            cached_loop_lat = LoopLatency {
                                avg_us: lat_hist.avg_us(),
                                p50_us: lat_hist.p50_us(),
                                p90_us: lat_hist.p90_us(),
                                p99_us: lat_hist.p99_us(),
                                max_us: lat_hist.max_us(),
                            };
                        } else {
                            cached_pipe_lat.ticks_processed = frame_idx;
                            cached_pipe_lat.ticks_failed = drop_count;
                            cached_pipe_lat.isp_us = ppa_us;
                        }
                        let pipe_lat = cached_pipe_lat;
                        let loop_lat = cached_loop_lat;
                        let active_fault = if csi_consec_errs >= 2 {
                            Some((CameraFault::CsiTimeout, "MIPI-CSI/HW-ISP capture timed out"))
                        } else if frame_health != FrameHealthVerdict::Healthy {
                            let msg = match frame_health {
                                FrameHealthVerdict::BlankZero => "Blank zero UYVY capture buffer",
                                FrameHealthVerdict::GreenStall => "Green UYVY stall (ISP FIFO)",
                                FrameHealthVerdict::FlatConstant => "Flat constant UYVY capture buffer",
                                FrameHealthVerdict::VerticalBarsStatic => "Static vertical bars buffer",
                                FrameHealthVerdict::Healthy => "",
                            };
                            Some((CameraFault::BlankFrame, msg))
                        } else {
                            None
                        };

                        let mcu_upd_us: u32;
                        {
                            let fb_phys = dpi.framebuffer_mut().as_ptr() as u32;
                            let back = unsafe { psram_fb_uncached_mut(dpi.framebuffer_mut()) };
                            let (fb_top, fb_bot) = back.split_at_mut(CARD1_SPLIT_Y * LCD_STRIDE);
                            let redraw_tab = (tab_dirty_mask & fb_cur_bit) != 0;

                            let t_dr0 = clock.now_us();
                            let out_ref: &TrackedTagOutput = &tag_out;
                            let cubes_slice = &ar_cubes[..last_cubes_n];
                            let sel_slice = &mcu_sel_idx[..mcu_sel_n];
                            let mut badge_ppa_kicked = false;
                            let mut card1_rect_kicked: Option<usize> = None;
                            // Select the first unfinished widget rect (finish each widget across
                            // all 3 FBs in 3 consecutive frames before advancing to the next!).
                            // Each rect is `<= 61 KB` (`~0.45–0.60 ms` Hardware PPA 1x), hiding
                            // 100% inside the `0.75 ms` 2-core AR cube draw (`0` SOF misses!).
                            let active_card1_rect: Option<usize> = if !redraw_card1 {
                                let mut chosen = None;
                                for (ri, &m) in card1_rect_masks.iter().enumerate() {
                                    if m != 0 {
                                        if (m & fb_cur_bit) != 0 {
                                            chosen = Some(ri);
                                        }
                                        break;
                                    }
                                }
                                chosen
                            } else {
                                None
                            };
                            if hud_staged && use_ppa_srm && (badge_dirty_mask & fb_cur_bit) != 0 {
                                ppa.start_blit1x_rgb565(
                                    badge_l2_bytes,
                                    BADGE_W as u32,
                                    BADGE_H as u32,
                                    fb_phys,
                                    LCD_WIDTH as u32,
                                    LCD_HEIGHT as u32,
                                    BADGE_X as u32,
                                    BADGE_Y as u32,
                                );
                                badge_ppa_kicked = true;
                            } else if use_ppa_srm
                                && let Some(ri) = active_card1_rect
                            {
                                let (rx, ry_rel, rw, rh) = CARD1_WIDGET_RECTS[ri];
                                ppa.start_blit1x_rgb565_psram_rect(
                                    card1_buf_phys,
                                    LCD_WIDTH as u32,
                                    CARD1_BUF_H as u32,
                                    rx,
                                    ry_rel,
                                    rw,
                                    rh,
                                    fb_phys,
                                    LCD_WIDTH as u32,
                                    LCD_HEIGHT as u32,
                                    rx,
                                    CARD1_BUF_Y as u32 + ry_rel,
                                );
                                card1_rect_kicked = Some(ri);
                            }
                            if draw_ar_cubes {
                                if det_n > mcu_sel_n {
                                    draw_viewport_tag_overlays_clipped(
                                        fb_top,
                                        &BOARD_CAPS,
                                        W_CAM,
                                        H_CAM,
                                        out_ref,
                                        sel_slice,
                                        CAM_Y_OFF,
                                        H_VP_CAM,
                                        None,
                                    );
                                }
                                // Strictly clip 3D AR cube wireframe lines to the EXACT
                                // PPA-refreshed `640x360` camera rect (`y = CAM_Y_OFF..CAM_Y_OFF+360`)
                                // so ZERO cube lines ever bleed into the unrefreshed black bars!
                                let cam_bytes_start = (vy + CAM_Y_OFF) * LCD_STRIDE;
                                let cam_bytes_end = (vy + CAM_Y_OFF + H_VP_CAM) * LCD_STRIDE;
                                let half_h = H_VP_CAM / 2;
                                let mid_y = CAM_Y_OFF + half_h;
                                let (band_hi, band_lo) = fb_top[cam_bytes_start..cam_bytes_end]
                                    .split_at_mut(half_h * LCD_STRIDE);
                                dual_exec.join(
                                    || {
                                        draw_viewport_ar_cube_lines_band_u16(
                                            band_hi,
                                            &BOARD_CAPS,
                                            CAM_Y_OFF,
                                            mid_y,
                                            cubes_slice,
                                        );
                                    },
                                    || {
                                        draw_viewport_ar_cube_lines_band_u16(
                                            band_lo,
                                            &BOARD_CAPS,
                                            mid_y,
                                            CAM_Y_OFF + H_VP_CAM,
                                            cubes_slice,
                                        );
                                    },
                                );
                            } else if draw_pose_tags {
                                draw_viewport_tag_overlays_clipped(
                                    fb_top,
                                    &BOARD_CAPS,
                                    W_CAM,
                                    H_CAM,
                                    out_ref,
                                    &[],
                                    CAM_Y_OFF,
                                    H_VP_CAM,
                                    None,
                                );
                                draw_viewport_triads_clipped(
                                    fb_top,
                                    &BOARD_CAPS,
                                    &solved_triads.0[..solved_triads.1],
                                    CAM_Y_OFF,
                                    H_VP_CAM,
                                );
                            } else if draw_tag_2d_only {
                                draw_viewport_tag_overlays_clipped(
                                    fb_top,
                                    &BOARD_CAPS,
                                    W_CAM,
                                    H_CAM,
                                    out_ref,
                                    &[],
                                    CAM_Y_OFF,
                                    H_VP_CAM,
                                    None,
                                );
                            } else if pipeline_enabled
                                && active_plan.enabled
                                && active_plan.workload == VisionWorkload::SobelEdges
                            {
                                let _ = draw_sobel_edges_in_viewport(
                                    &dual_exec,
                                    fb_top,
                                    &BOARD_CAPS,
                                    &graph_out_u32,
                                    GRAPH_W,
                                    GRAPH_H,
                                    active_plan.edge_thresh,
                                    CAM_Y_OFF,
                                    H_VP_CAM,
                                );
                            } else if pipeline_enabled
                                && active_plan.enabled
                                && active_plan.workload == VisionWorkload::ColorBlobs
                            {
                                // Blobs were already extracted on Core 0 + Core 1 in parallel with
                                // Hardware PPA SRM 0.5x DMA; just paint bounding boxes (< 0.1 ms)!
                                if active_plan.overlay_hud && active_blob_count > 0 {
                                    let _ = draw_blob_overlays_clipped(
                                        fb_top,
                                        &BOARD_CAPS,
                                        &active_blobs[..active_blob_count],
                                        GRAPH_W,
                                        GRAPH_H,
                                        CAM_Y_OFF,
                                        H_VP_CAM,
                                    );
                                }
                            }
                            if redraw_tab {
                                draw_tab_bar_rgb565(
                                    fb_bot,
                                    LCD_STRIDE,
                                    LCD_WIDTH,
                                    LCD_HEIGHT - CARD1_SPLIT_Y,
                                    TAB_X,
                                    TAB_Y - CARD1_SPLIT_Y,
                                    TAB_W,
                                    TAB_H,
                                    &TAB_LABELS,
                                    ui_mode,
                                    tab_style,
                                );
                                tab_dirty_mask &= !fb_cur_bit;
                            }
                            if badge_ppa_kicked {
                                if ppa.wait_done(&clock, 5_000).is_ok() {
                                    badge_dirty_mask &= !fb_cur_bit;
                                } else {
                                    blit_rgb565_rect_u32(
                                        fb_top,
                                        LCD_STRIDE,
                                        LCD_WIDTH,
                                        CARD1_SPLIT_Y,
                                        BADGE_X,
                                        BADGE_Y,
                                        badge_l2_bytes,
                                        BADGE_W,
                                        BADGE_H,
                                    );
                                    badge_dirty_mask &= !fb_cur_bit;
                                }
                            } else if let Some(ri) = card1_rect_kicked {
                                if ppa.wait_done(&clock, 5_000).is_ok() {
                                    card1_rect_masks[ri] &= !fb_cur_bit;
                                }
                            } else if hud_staged && (badge_dirty_mask & fb_cur_bit) != 0 {
                                blit_rgb565_rect_u32(
                                    fb_top,
                                    LCD_STRIDE,
                                    LCD_WIDTH,
                                    CARD1_SPLIT_Y,
                                    BADGE_X,
                                    BADGE_Y,
                                    badge_l2_bytes,
                                    BADGE_W,
                                    BADGE_H,
                                );
                                badge_dirty_mask &= !fb_cur_bit;
                            }
                            ovl_dr_us = clock.now_us().saturating_sub(t_dr0) as u32;

                            // Overlap Core 0 (`4x Hardware PPA 1x` HUD card blits + deferred Card 1
                            // widget PPA stamp if `badge` ran above) WITH Core 1 (`mcu_obs` +
                            // `mcu.update_telemetry` + `live_tick`)!
                            let t_bl0 = clock.now_us();
                            let obs = &mut *mcu_obs;
                            let raw_sols_ref = &mcu_raw_sols[..mcu_sel_n];
                            let mut bl_c0_us = 0u32;
                            let mut mcu_c1_us = 0u32;
                            let mcu_ref = &mut mcu;
                            let eth_ref = &mut eth_net;
                            let ppa_ref = &mut ppa;
                            let clock_ref = &clock;
                            // Never defer a Card 1 widget PPA 1x blit into `l` on `badge` frames:
                            // deferring adds ~750 us onto the post-PPA critical path (`l: 350 ->
                            // 1100 us`), risking a 63.6 Hz SOF miss. Waiting 1-3 frames for the
                            // next non-badge frame hides 100% of the PPA 1x blit inside `r`!
                            let deferred_card1_rect =
                                if !use_ppa_srm && card1_rect_kicked.is_none() {
                                    active_card1_rect
                                } else {
                                    None
                                };
                            let mut card1_blitted_in_join = false;
                            dual_exec.join(
                                || {
                                    let t0 = clock_ref.now_us();
                                    if let Some(ri) = deferred_card1_rect
                                        && use_ppa_srm
                                    {
                                        let (rx, ry_rel, rw, rh) = CARD1_WIDGET_RECTS[ri];
                                        ppa_ref.start_blit1x_rgb565_psram_rect(
                                            card1_buf_phys,
                                            LCD_WIDTH as u32,
                                            CARD1_BUF_H as u32,
                                            rx,
                                            ry_rel,
                                            rw,
                                            rh,
                                            fb_phys,
                                            LCD_WIDTH as u32,
                                            LCD_HEIGHT as u32,
                                            rx,
                                            CARD1_BUF_Y as u32 + ry_rel,
                                        );
                                        if ppa_ref.wait_done(clock_ref, 5_000).is_ok() {
                                            card1_blitted_in_join = true;
                                        }
                                    }
                                    if hud_staged {
                                        let mut all_ok = use_ppa_srm;
                                        if all_ok {
                                            for ci in 0..ppa_card_count {
                                                let (cx, cy) = ppa_card_coords[ci];
                                                ppa_ref.start_blit1x_rgb565(
                                                    cards_l2[ci],
                                                    CARD_W as u32,
                                                    CARD_H as u32,
                                                    fb_phys,
                                                    LCD_WIDTH as u32,
                                                    LCD_HEIGHT as u32,
                                                    cx as u32,
                                                    cy as u32,
                                                );
                                                if ppa_ref.wait_done(clock_ref, 5_000).is_err() {
                                                    all_ok = false;
                                                    break;
                                                }
                                            }
                                        }
                                        if !all_ok {
                                            for ci in 0..ppa_card_count {
                                                let (cx, cy) = ppa_card_coords[ci];
                                                blit_rgb565_rect_u32(
                                                    fb_top,
                                                    LCD_STRIDE,
                                                    LCD_WIDTH,
                                                    CARD1_SPLIT_Y,
                                                    cx,
                                                    cy,
                                                    cards_l2[ci],
                                                    CARD_W,
                                                    CARD_H,
                                                );
                                            }
                                        }
                                    }
                                    bl_c0_us = clock_ref.now_us().saturating_sub(t0) as u32;
                                },
                                || {
                                    let t0 = clock_ref.now_us();
                                    let obs_n = if active_plan.enabled
                                        && active_plan.workload == VisionWorkload::ColorBlobs
                                    {
                                        let bn = active_blob_count.min(MAX_DETECTIONS);
                                        for (i, b) in active_blobs[..bn].iter().enumerate() {
                                            let x0 = (i32::from(b.x0) * (W_CAM as i32) * 10)
                                                / (GRAPH_W as i32);
                                            let x1 = ((i32::from(b.x1) + 1) * (W_CAM as i32) * 10)
                                                / (GRAPH_W as i32);
                                            let y0 = (i32::from(b.y0) * (H_CAM as i32) * 10)
                                                / (GRAPH_H as i32);
                                            let y1 = ((i32::from(b.y1) + 1) * (H_CAM as i32) * 10)
                                                / (GRAPH_H as i32);
                                            obs[i] = TagObservation {
                                                id: (i as u32) + 1,
                                                hamming: 0,
                                                rotation: 0,
                                                corners_x10: [(x0, y0), (x1, y0), (x1, y1), (x0, y1)],
                                                translation_mm: None,
                                                quat_x1000: None,
                                            };
                                        }
                                        bn
                                    } else {
                                        let n = out_ref
                                            .validated
                                            .kept
                                            .items
                                            .len()
                                            .min(out_ref.refined.items.len())
                                            .min(MAX_DETECTIONS);
                                        for i in 0..n {
                                            let d = &out_ref.validated.kept.items[i];
                                            let r = &out_ref.refined.items[i];
                                            let mut corners_x10 = [(0i32, 0i32); 4];
                                            for ci in 0..4 {
                                                corners_x10[ci] = (
                                                    (r.corners[ci].x * 10.0) as i32,
                                                    (r.corners[ci].y * 10.0) as i32,
                                                );
                                            }
                                            let mut translation_mm = None;
                                            let mut quat_x1000 = None;
                                            for cube in cubes_slice.iter().flatten() {
                                                if u32::from(cube.tag_id) == d.id {
                                                    let t = cube.translation_m;
                                                    let q = cube.rotation_xyzw;
                                                    translation_mm = Some((
                                                        (t[0] * 1000.0) as i32,
                                                        (t[1] * 1000.0) as i32,
                                                        (t[2] * 1000.0) as i32,
                                                    ));
                                                    quat_x1000 = Some((
                                                        (q[3] * 1000.0).clamp(-1000.0, 1000.0) as i16,
                                                        (q[0] * 1000.0).clamp(-1000.0, 1000.0) as i16,
                                                        (q[1] * 1000.0).clamp(-1000.0, 1000.0) as i16,
                                                        (q[2] * 1000.0).clamp(-1000.0, 1000.0) as i16,
                                                    ));
                                                    break;
                                                }
                                            }
                                            if translation_mm.is_none() {
                                                for si in 0..mcu_sel_n {
                                                    if sel_slice[si] == i
                                                        && let Some(sol) = &raw_sols_ref[si]
                                                    {
                                                        let pose = sol.best_tag_pose();
                                                        let t = pose.translation;
                                                        let q = pose.rotation;
                                                        translation_mm = Some((
                                                            (t[0] * 1000.0) as i32,
                                                            (t[1] * 1000.0) as i32,
                                                            (t[2] * 1000.0) as i32,
                                                        ));
                                                        quat_x1000 = Some((
                                                            (q[3] * 1000.0).clamp(-1000.0, 1000.0)
                                                                as i16,
                                                            (q[0] * 1000.0).clamp(-1000.0, 1000.0)
                                                                as i16,
                                                            (q[1] * 1000.0).clamp(-1000.0, 1000.0)
                                                                as i16,
                                                            (q[2] * 1000.0).clamp(-1000.0, 1000.0)
                                                                as i16,
                                                        ));
                                                        break;
                                                    }
                                                }
                                            }
                                            obs[i] = TagObservation {
                                                id: d.id,
                                                hamming: d.hamming_distance,
                                                rotation: d.rotation,
                                                corners_x10,
                                                translation_mm,
                                                quat_x1000,
                                            };
                                        }
                                        n
                                    };
                                    mcu_ref.update_telemetry(
                                        sys_metrics,
                                        now.saturating_mul(1000),
                                        pipe_lat,
                                        loop_lat,
                                        &obs[..obs_n],
                                        active_fault,
                                        ae_enabled,
                                        ae_dec.exposure_us,
                                        ae_dec.gain_q8,
                                    );
                                    if live_tick_now {
                                        mcu_ref.maybe_push_live_tick();
                                        if let Some(eth) = eth_ref.as_mut() {
                                            eth.maybe_push_live_tick(mcu_ref);
                                        }
                                    }
                                    if det_us <= 12_000 && !live_tick_now && !focal_sampled {
                                        let _ = mcu_ref.pump_static_assets();
                                    }
                                    mcu_c1_us = clock_ref.now_us().saturating_sub(t0) as u32;
                                },
                            );
                            if let Some(ri) = deferred_card1_rect {
                                if card1_blitted_in_join {
                                    card1_rect_masks[ri] &= !fb_cur_bit;
                                } else if !use_ppa_srm {
                                    let card1_cached = &bench_buf[..CARD1_BUF_BYTES];
                                    blit_rgb565_rect_u32(
                                        fb_bot,
                                        LCD_STRIDE,
                                        LCD_WIDTH,
                                        LCD_HEIGHT - CARD1_SPLIT_Y,
                                        0,
                                        CARD1_BUF_Y - CARD1_SPLIT_Y,
                                        card1_cached,
                                        LCD_WIDTH,
                                        CARD1_BUF_H,
                                    );
                                    for m in &mut card1_rect_masks {
                                        *m &= !fb_cur_bit;
                                    }
                                }
                            }
                            ovl_bl_us = clock.now_us().saturating_sub(t_bl0) as u32;
                            mcu_upd_us = mcu_c1_us;
                            let _ = bl_c0_us;

                            if csi_consec_errs >= 2 || frame_health != FrameHealthVerdict::Healthy {
                                let title = if csi_consec_errs >= 2 {
                                    "CSI / ISP FAULT: NO CAMERA FRAME"
                                } else {
                                    match frame_health {
                                        FrameHealthVerdict::BlankZero => "CAM FAULT: BLANK ZERO FRAME",
                                        FrameHealthVerdict::GreenStall => "CAM FAULT: GREEN UYVY STALL",
                                        FrameHealthVerdict::FlatConstant => "CAM FAULT: FLAT CONSTANT BUF",
                                        FrameHealthVerdict::VerticalBarsStatic => "CAM FAULT: STATIC TEST BARS",
                                        FrameHealthVerdict::Healthy => "CAM FAULT",
                                    }
                                };
                                let mut detail = StrBuf::<48>::new();
                                let _ = detail.push_str("CSI ");
                                let _ = detail.push_u32(last_csi_us / 1000);
                                let _ = detail.push_str("MS ERR=");
                                let _ = detail.push_u32(csi_consec_errs.min(9999));
                                let _ = detail.push_str(" DRP=");
                                let _ = detail.push_u32(drop_count.min(9999));
                                draw_viewport_fault_banner(
                                    fb_top,
                                    &BOARD_CAPS,
                                    title,
                                    detail.as_str(),
                                );
                            }
                        }

                        let cubes_dr_us = ovl_dr_us;
                        ovl_dr_us = ovl_dr_us.saturating_add(card1_pre_us);
                        let overlay_us = ovl_ip_us
                            .saturating_add(ovl_dr_us)
                            .saturating_add(ovl_bl_us);

                        // 5. Decoupled non-blocking triple-buffer `dpi.commit()` BEFORE waiting on
                        //    CSI EOF! With 3 framebuffers: if DSI VSYNC has fired since our last
                        //    commit (`commits_since_vsync == 0`), commit the freshly rendered frame
                        //    (`LLI -> fb_cur`, advancing `framebuffer_mut()` to the free 3rd buffer
                        //    with 0 us VSYNC wait!). If DSI is still scanning the previous frame
                        //    (e.g. camera > display Hz), skip `dpi.commit()` cleanly (0 us wait,
                        //    zero tearing, zero 1.28 ms writeback!) and reuse the same free 3rd
                        //    buffer on the next frame!
                        let brg_vs = MIPI_DSI_BRIDGE::regs();
                        if brg_vs.int_raw().read().vsync().bit_is_set() {
                            brg_vs.int_clr().write(|w| w.vsync().clear_bit_by_one());
                            commits_since_vsync = 0;
                        }
                        let commit_us = if commits_since_vsync == 0 {
                            let t_com0 = clock.now_us();
                            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
                            with_cache_sync_lock(|| dpi.commit());
                            commits_since_vsync = 1;
                            clock.now_us().saturating_sub(t_com0) as u32
                        } else {
                            vsync_timeouts = vsync_timeouts.saturating_add(1);
                            0
                        };
                        last_draw_us = overlay_us.saturating_add(commit_us);
                        let last_vsync_us: u32 = 0;

                        // 6. Finish the overlapped frame N+1 capture, IMMEDIATELY re-arm `VDMA_CH1`
                        //    into the disjoint finished buffer (`csi_bufs[ready_idx]`) right inside
                        //    OV5647's VBLANK (BEFORE `cache_invalidate_psram`!) so we catch every
                        //    single 60+ Hz sensor frame without skipping a SOF!
                        let t_csi0 = clock.now_us();
                        let cap_res = csi.finish_full_frame(&clock, csi_bufs[cap_idx], 250_000);
                        csi.stop();
                        let mut next_ready_idx = ready_idx;
                        let mut rearmed_early = false;
                        match cap_res {
                            Ok((_, qw)) => {
                                last_qwords = qw;
                                csi_consec_errs = 0;
                                next_ready_idx = cap_idx;
                                // Arm capture into `csi_bufs[1 - next_ready_idx]` (`ready_idx`,
                                // completely disjoint from `cap_idx` & `dpi`!) immediately, and
                                // defer `cache_invalidate_psram` (`~505 us`) to step 0a-bis right
                                // after kicking Hardware `PPA SRM 0.5x` on the next frame!
                                csi.arm_capture(csi_bufs[1 - next_ready_idx]);
                                rearmed_early = true;
                                csi_needs_invalidate = true;
                            }
                            Err(d) => {
                                drop_count = drop_count.saturating_add(1);
                                csi_consec_errs = csi_consec_errs.saturating_add(1);
                                let isp_err_int = csi.take_isp_int_raw();
                                if uart_stream.can_print_text()
                                    && (csi_consec_errs <= 3 || csi_consec_errs.is_multiple_of(10))
                                {
                                    println!(
                                        "FAULT csi_timeout={}us consec={} drp={} isp_int={:#x} diag={:x?}",
                                        clock.now_us().saturating_sub(t_csi0),
                                        csi_consec_errs,
                                        drop_count,
                                        isp_err_int,
                                        d
                                    );
                                }
                                let boost = u32::from(ae_dec.disp_boost_q8);
                                let combined = [
                                    ((u32::from(wb_gains_q8[0]) * boost + 128) >> 8).min(0x0FFF)
                                        as u16,
                                    ((u32::from(wb_gains_q8[1]) * boost + 128) >> 8).min(0x0FFF)
                                        as u16,
                                    ((u32::from(wb_gains_q8[2]) * boost + 128) >> 8).min(0x0FFF)
                                        as u16,
                                ];
                                csi.reset_isp_yuv422_only(
                                    W_CAM as u32,
                                    H_CAM as u32,
                                    2,
                                    &srgb_gamma_16,
                                    combined,
                                    hw_isp_wbg_gamma,
                                );
                            }
                        }
                        last_csi_us = clock.now_us().saturating_sub(t_csi0) as u32;

                        ready_idx = next_ready_idx;
                        if !rearmed_early {
                            csi.arm_capture(csi_bufs[1 - ready_idx]);
                        }

                        // 7. Compact (<92 char, never clipped by `FixedStr<96>`) per-stage
                        //    `LOOP_SPIKE` telemetry whenever `loop_us > 16_250` (pushed to
                        //    `mcu.node` `/v1/logs` + printed to UART0 standalone) + 60f `dash:`.
                        let loop_us = clock.now_us().saturating_sub(now) as u32;
                        if frame_idx > 2 && loop_us > 16_250 {
                            let mut sb = StrBuf::<96>::new();
                            let _ = sb.push_str("f=");
                            let _ = sb.push_u32(frame_idx);
                            let _ = sb.push_str(" t=");
                            let _ = sb.push_u32(loop_us);
                            let _ = sb.push_str(" d=");
                            let _ = sb.push_u32(det_us);
                            let _ = sb.push_str(" i=");
                            let _ = sb.push_u32(ovl_ip_us);
                            let _ = sb.push_str(" j=");
                            let _ = sb.push_u32(jpeg_us);
                            let _ = sb.push_str(" b=");
                            let _ = sb.push_u32(btc4_us);
                            let _ = sb.push_str(" r=");
                            let _ = sb.push_u32(cubes_dr_us);
                            let _ = sb.push_str(" l=");
                            let _ = sb.push_u32(ovl_bl_us);
                            let _ = sb.push_str(" m=");
                            let _ = sb.push_u32(mcu_upd_us);
                            let _ = sb.push_str(" p=");
                            let _ = sb.push_u32(ppa_us);
                            let _ = sb.push_str(" c=");
                            let _ = sb.push_u32(last_csi_us);
                            let _ = sb.push_str(" h=");
                            let _ = sb.push_u32(hmcu_us);
                            if eth_link_polled {
                                let _ = sb.push_str("L");
                            }
                            mcu.node.push_log(now / 1000, "warn", "loop_spike", sb.as_str());
                            if uart_stream.can_print_text() {
                                println!(
                                    "LOOP_SPIKE {} (hm={} mu={} com={} bl={} rc1={} fs={})",
                                    sb.as_str(),
                                    hmcu_us,
                                    mcu_upd_us,
                                    commit_us,
                                    ovl_bl_us,
                                    u8::from(redraw_card1),
                                    u8::from(is_full_search),
                                );
                            }
                        }
                        if det_us > 25_000 && uart_stream.can_print_text() {
                            println!(
                                "SPIKE f={} det={} ovl={}({}+{}+{}) jpeg={} csi={} btc4={} hmcu={} eth={} | relock={} rois={} rec={} lpx={} slice={} cands={} tags={}",
                                frame_idx,
                                det_us,
                                overlay_us,
                                ovl_ip_us,
                                ovl_dr_us,
                                ovl_bl_us,
                                jpeg_us,
                                last_csi_us,
                                btc4_us,
                                hmcu_us,
                                eth_us,
                                rep_relock,
                                rep_rois,
                                rep_rec_rois,
                                rep_lpx,
                                rep_slice,
                                rep_cands,
                                det_n,
                            );
                        }
                        if frame_idx == 200 {
                            prof_heap_f200 = esp_alloc::HEAP.used();
                        } else if (201..=300).contains(&frame_idx) {
                            prof_det_sum += u64::from(det_us);
                            prof_ppa_sum += u64::from(ppa_us);
                            prof_inv_sum += u64::from(inv_us);
                            if commit_us > 0 {
                                prof_com_sum += u64::from(commit_us);
                                prof_com_cnt += 1;
                            }
                            prof_ip_sum += u64::from(ovl_ip_us);
                            prof_ips_sum += u64::from(ip_solve_us);
                            prof_ipp_sum += u64::from(ip_proj_us);
                            if redraw_card1 {
                                prof_c1_sum += u64::from(card1_pre_us.saturating_sub(card1_wb_us));
                                prof_c1_cnt += 1;
                            }
                            if frame_idx == 300 {
                                let heap_f300 = esp_alloc::HEAP.used();
                                let heap_delta = heap_f300 as isize - prof_heap_f200 as isize;
                                let d_avg = (prof_det_sum / 100) as u32;
                                let p_avg = (prof_ppa_sum / 100) as u32;
                                let inv_avg = (prof_inv_sum / 100) as u32;
                                let com_avg = if prof_com_cnt > 0 {
                                    (prof_com_sum / u64::from(prof_com_cnt)) as u32
                                } else {
                                    0
                                };
                                let ip_avg = (prof_ip_sum / 100) as u32;
                                let ips_avg = (prof_ips_sum / 100) as u32;
                                let ipp_avg = (prof_ipp_sum / 100) as u32;
                                let c1_avg = if prof_c1_cnt > 0 {
                                    (prof_c1_sum / u64::from(prof_c1_cnt)) as u32
                                } else {
                                    0
                                };
                                let c0_pm = core_load.core_permille(0).unwrap_or(0);
                                let c1_pm = core_load.core_permille(1).unwrap_or(0);
                                let l2_f = esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into());
                                if uart_stream.can_print_text() {
                                    println!(
                                        "ARCH_PROF f200..300: det={}us ppa={}us inv={}us com={}us(n={}) ip={}us(s={}+p={}) c1_draw={}us(n={}) c1_wb={}us | c0={}.{}% c1={}.{}% l2_free={}B heap_f200={}B heap_f300={}B heap_delta={}B",
                                        d_avg,
                                        p_avg,
                                        inv_avg,
                                        com_avg,
                                        prof_com_cnt,
                                        ip_avg,
                                        ips_avg,
                                        ipp_avg,
                                        c1_avg,
                                        prof_c1_cnt,
                                        prof_c1_wb_last,
                                        c0_pm / 10,
                                        c0_pm % 10,
                                        c1_pm / 10,
                                        c1_pm % 10,
                                        l2_f,
                                        prof_heap_f200,
                                        heap_f300,
                                        heap_delta,
                                    );
                                }
                                let mut ab = StrBuf::<96>::new();
                                let _ = ab.push_str("d=");
                                let _ = ab.push_u32(d_avg);
                                let _ = ab.push_str(" p=");
                                let _ = ab.push_u32(p_avg);
                                let _ = ab.push_str(" inv=");
                                let _ = ab.push_u32(inv_avg);
                                let _ = ab.push_str(" com=");
                                let _ = ab.push_u32(com_avg);
                                let _ = ab.push_str(" ip=");
                                let _ = ab.push_u32(ip_avg);
                                let _ = ab.push_str(" c1=");
                                let _ = ab.push_u32(c1_avg);
                                let _ = ab.push_str("+");
                                let _ = ab.push_u32(prof_c1_wb_last);
                                let _ = ab.push_str(" l2f=");
                                let _ = ab.push_u32((l2_f >> 10) as u32);
                                let _ = ab.push_str("K hd=");
                                if heap_delta < 0 {
                                    let _ = ab.push_str("-");
                                    let _ = ab.push_u32((-heap_delta) as u32);
                                } else {
                                    let _ = ab.push_u32(heap_delta as u32);
                                }
                                mcu.node.push_log(now / 1000, "info", "arch_prof", ab.as_str());
                            }
                        }
                        if frame_idx == 350 {
                            let mut pb = StrBuf::<96>::new();
                            let _ = pb.push_str("n=");
                            let _ = pb.push_u32(det_n as u32);
                            let _ = pb.push_str(" d=");
                            let _ = pb.push_u32(det_us);
                            let _ = pb.push_str(" i=");
                            let _ = pb.push_u32(ovl_ip_us);
                            let _ = pb.push_str(" p=");
                            let _ = pb.push_u32(ppa_us);
                            let _ = pb.push_str(" r=");
                            let _ = pb.push_u32(cubes_dr_us);
                            let _ = pb.push_str(" c1=");
                            let _ = pb.push_u32(card1_pre_us);
                            let _ = pb.push_str(" l=");
                            let _ = pb.push_u32(ovl_bl_us);
                            let _ = pb.push_str(" m=");
                            let _ = pb.push_u32(mcu_upd_us);
                            let _ = pb.push_str(" com=");
                            let _ = pb.push_u32(commit_us);
                            let _ = pb.push_str(" c=");
                            let _ = pb.push_u32(last_csi_us);
                            let _ = pb.push_str(" ur=");
                            let _ = pb.push_u32(sticky_underrun_count);
                            mcu.node.push_log(now / 1000, "info", "stage_prof", pb.as_str());
                        }
                        if frame_idx >= 360 && frame_idx.is_multiple_of(60) {
                            let fs_cnt = full_search_window;
                            full_search_window = 0;
                            if uart_stream.can_print_text() {
                                let diag = csi.diag();
                                let fps_x10 = fps_meter.fps_x10();
                                let c0_pm = core_load.core_permille(0).unwrap_or(0);
                                let c1_pm = core_load.core_permille(1).unwrap_or(0);
                                println!(
                                    "dash: f={} fps={}.{} avg={} p50={} p90={} p99={} max={} | wait={} ppa={} det={} ovl={}({}[{}+{}+{}+{}]+{}+{}) hmcu={} eth={} jpeg={} btc4={} com={} vs={} fs={} | relock={} rois={} rec={} lpx={} sl={} cq={} | ur={} vt={} drp={} err=({:#x},{:#x}) die={}.{}C c0={}% c1={}% l2={}K | ae={}us/{}x/b{} y={} | t={} cubes={}/{} auto_fx={}({}) {:?}",
                                    frame_idx,
                                    fps_x10 / 10,
                                    fps_x10 % 10,
                                    lat_hist.avg_us(),
                                    lat_hist.p50_us(),
                                    lat_hist.p90_us(),
                                    lat_hist.p99_us(),
                                    lat_hist.max_us(),
                                    last_csi_us,
                                    isp_fused_us,
                                    det_us,
                                    overlay_us,
                                    ovl_ip_us,
                                    ip_solve_us,
                                    ip_proj_us,
                                    ip_cards_us,
                                    ip_badge_us,
                                    ovl_dr_us,
                                    ovl_bl_us,
                                    hmcu_us,
                                    eth_us,
                                    jpeg_us,
                                    btc4_us,
                                    commit_us,
                                    last_vsync_us,
                                    fs_cnt,
                                    rep_relock,
                                    rep_rois,
                                    rep_rec_rois,
                                    rep_lpx,
                                    rep_slice,
                                    rep_cands,
                                    sticky_underrun_count,
                                    vsync_timeouts,
                                    drop_count,
                                    diag.int_st_phy_fatal,
                                    diag.int_st_pkt_fatal,
                                    soc_temp_c_x10 / 10,
                                    soc_temp_c_x10.unsigned_abs() % 10,
                                    c0_pm / 10,
                                    c1_pm / 10,
                                    l2_used_kb,
                                    ae_dec.exposure_us,
                                    (u32::from(ae_dec.gain_q8) + 128) >> 8,
                                    ae_dec.disp_boost_q8,
                                    mean_luma,
                                    det_n,
                                    last_cubes_n,
                                    det_n,
                                    last_auto_fx_px,
                                    last_auto_fx_n,
                                    &det_ids[..det_n.min(4)],
                                );
                                let _ = last_qwords;
                            }
                        }
                    }
                }
                Err(diag_final) => {
                    println!(
                        "CSI ColorBars FAILED (diag={:x?}). Falling back to synthetic dashboard.",
                        diag_final
                    );
                    csi.stop();
                    let _ = cam.stream_off();
                }
            }
        }
    }

    // Fallback: synthetic moving AprilTag16h5 dashboard via `LiveTagRunner` if OV5647 is absent
    // or failed, keeping the exact same frozen double-buffer Card 1 sync.
    let mut live_runner = LiveTagRunner::new(&DICT_APRILTAG_16H5, W_480P, H_480P, 14, [0, 7], true);
    let mut scene_buf = bench_buf;
    let mut frame_idx = 0u32;
    let mut prev_t0 = clock.now_us();
    let mut last_draw_us = 0u32;
    let mut fallback_cached = CachedCard1::empty(BOARD_CAPS.target_budget_us * 2);

    loop {
        let now = clock.now_us();
        let period_us = now.saturating_sub(prev_t0) as u32;
        prev_t0 = now;
        frame_idx = frame_idx.wrapping_add(1);

        let (buf_back, step_rep) = live_runner.step(&clock, &dual_exec, scene_buf, &mut tag_out);
        scene_buf = buf_back;

        let c1_busy_us = dual_exec.take_core1_busy_us();
        if frame_idx > 1 {
            let _ = fps_meter.tick_period(period_us);
            lat_hist.record(period_us);
            spark_ring.push(period_us);
            let c0_active_us = step_rep
                .render_us
                .saturating_add(step_rep.detect_us)
                .saturating_add(last_draw_us);
            let _ = core_load.record_core(0, c0_active_us, period_us);
            let _ = core_load.record_core(1, c1_busy_us, period_us);
        }

        let l2_free = esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into());
        let ps_heap_free = esp_alloc::HEAP.free_caps(MemoryCapability::External.into());
        let l2_used_kb = (L2_HEAP_BYTES.saturating_sub(l2_free) >> 10) as u32;
        let psram_used_kb = (PSRAM_STATIC_BYTES
            .saturating_add(PSRAM_HEAP_BYTES.saturating_sub(ps_heap_free))
            >> 10) as u32;
        let soc_temp_c_x10 = read_p4_temp_c_x10();

        // Triple-buffer Card 1 sync: snapshot once every 24 frames and paint the EXACT SAME
        // snapshot onto ALL THREE framebuffers (`fb_a`, `fb_b`, `fb_c`)!
        let slot = frame_idx % 24;
        let snapshot_now = frame_idx <= 1 || slot == 0;
        let redraw_card1 = frame_idx <= 3 || slot < 3;
        if snapshot_now {
            let mut extra = StrBuf::<32>::new();
            let _ = extra.push_str("MODE: SYNTHETIC 16H5");

            fallback_cached.fps_x10 = fps_meter.fps_x10();
            fallback_cached.avg_us = lat_hist.avg_us();
            fallback_cached.p50_us = lat_hist.p50_us();
            fallback_cached.p90_us = lat_hist.p90_us();
            fallback_cached.p99_us = lat_hist.p99_us();
            fallback_cached.max_us = lat_hist.max_us();
            fallback_cached.core_permille = [
                core_load.core_permille(0).unwrap_or(0),
                core_load.core_permille(1).unwrap_or(0),
            ];
            fallback_cached.soc_temp_c_x10 = soc_temp_c_x10;
            fallback_cached.sram_used_kb = l2_used_kb;
            fallback_cached.psram_used_kb = psram_used_kb;
            fallback_cached.stages = [
                StageBar {
                    label: "RND",
                    us: step_rep.render_us,
                },
                StageBar {
                    label: "DET",
                    us: step_rep.detect_us,
                },
                StageBar {
                    label: "HUD",
                    us: last_draw_us,
                },
                StageBar { label: "", us: 0 },
            ];
            fallback_cached.stage_count = 3;
            fallback_cached.spark_n = spark_ring.copy_ordered_into(&mut fallback_cached.spark_buf);
            fallback_cached.spark_max_us = spark_ring
                .min_max()
                .map(|(_, hi)| hi)
                .unwrap_or(0)
                .max(BOARD_CAPS.target_budget_us * 2);
            fallback_cached.detected_count = step_rep.detected_count;
            fallback_cached.detected_ids = step_rep.detected_ids;
            fallback_cached.is_full_search = step_rep.is_full_search;
            fallback_cached.uptime_s = (now.saturating_sub(boot_us) / 1_000_000) as u32;
            fallback_cached.frame_count = frame_idx;
            fallback_cached.drop_count = 0;
            fallback_cached.extra = extra;
        }

        let t_draw0 = clock.now_us();
        let back = dpi.framebuffer_mut();
        let snap = fallback_cached.as_snapshot(redraw_card1);
        let _ = draw_r8_live_frame(
            back,
            &BOARD_CAPS,
            &scene_buf[..BYTES_480P],
            W_480P,
            H_480P,
            &tag_out,
            &snap,
        );
        cache_writeback_psram(dpi.framebuffer_mut());
        with_cache_sync_lock(|| dpi.commit());
        last_draw_us = clock.now_us().saturating_sub(t_draw0) as u32;
        let _ = wait_fresh_vsync_bounded(&clock, 50_000);

        if frame_idx.is_multiple_of(60) {
            let fps_x10 = fps_meter.fps_x10();
            let c0_pm = core_load.core_permille(0).unwrap_or(0);
            let c1_pm = core_load.core_permille(1).unwrap_or(0);
            println!(
                "dash[synth]: f={} fps={}.{} avg={}us p50={}us p90={}us p99={}us max={}us | c0={}.{}% c1={}.{}% die={}.{}C l2={}/{}K ps={}K | rnd={}us det={}us hud={}us | 16h5 n={} ids={:?}",
                frame_idx,
                fps_x10 / 10,
                fps_x10 % 10,
                lat_hist.avg_us(),
                lat_hist.p50_us(),
                lat_hist.p90_us(),
                lat_hist.p99_us(),
                lat_hist.max_us(),
                c0_pm / 10,
                c0_pm % 10,
                c1_pm / 10,
                c1_pm % 10,
                soc_temp_c_x10 / 10,
                soc_temp_c_x10.unsigned_abs() % 10,
                l2_used_kb,
                BOARD_CAPS.sram_total_kb,
                psram_used_kb,
                step_rep.render_us,
                step_rep.detect_us,
                last_draw_us,
                step_rep.detected_count,
                &step_rep.detected_ids[..step_rep.detected_count.min(4)],
            );
        }
    }
}
