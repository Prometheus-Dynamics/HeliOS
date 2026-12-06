//! The OV5647 on the board's 2-lane MIPI-CSI port as helios-mcu's camera ([`helios_mcu::Camera`]):
//! `1280x720` packed UYVY at 63.6 Hz through the chip's inline ISP (sRGB gamma and white-balance gains in
//! silicon), into two PSRAM buffers. Styx's auto exposure and grey-world white balance run on every 32nd frame,
//! its frame-health check on another, and a capture that stalls is recovered here, so the loop only takes
//! frames.
//!
//! Bring-up ([`Ov5647Camera::bring_up`]): the sensor's 720p mode, the CSI receiver on `VDMA_CH1`, a colour-bar
//! self-check, then live through the ISP with a few frames of exposure warm-up. A sensor that does not answer or
//! a check that fails leaves the board on the rendered scene.

use alloc::boxed::Box;
use core::cell::RefCell;

use eidos_aruco::{
    ArucoDictionary, CornerRefinerConfig, MarkerValidationConfig, MarkerValidator,
    QuadDecodePolicy, QuadDetectionDecoder,
};
use eidos_detectors::aruco::{TrackedTagConfig, TrackedTagDetector, TrackedTagStages};
use embedded_hal::{delay::DelayNs, i2c::I2c as EhI2c};
use embedded_hal_bus::i2c::RefCellDevice;
use esp_hal::{Blocking, i2c::master::I2c, peripherals::VDMA_CH1};
use helios_mcu::{Camera, Clock, FrameShape, OrionLink, Pixels, esp::EspClock};
use lemnos_driver_ov5647::{
    CHIP_ID as OV5647_CHIP_ID, Mode as Ov5647Mode, Ov5647, SensorConfig as Ov5647Config,
    TestPattern as Ov5647TestPattern, reg as ov5647_reg,
};
use styx_simd::isp::ae_awb::{
    AeConfig, AeDecision, BayerStats, FrameHealthVerdict, GammaCurve, GammaLut,
    compute_gray_world_gains_q8, uyvy_frame_health_band,
};

use crate::board::{LinkDelay, serve_link};
use crate::csi::{MipiCsiRx, cache_invalidate_psram, cache_writeback_psram};

/// The frames: `1280x720` packed UYVY (`1,843,200 B`, exactly 3600 MIPI-CSI DMA bursts of 512 B).
pub const W_CAM: usize = 1280;
pub const H_CAM: usize = 720;
pub const BYTES_CAM_UYVY: usize = W_CAM * H_CAM * 2;
const BYTES_720P_RAW8: usize = W_CAM * H_CAM;

/// OV5647 `Mode::Hd720pRaw8` with `0x3036 = 0x57` (`87.0 MHz` SCLK on the module's 24 MHz crystal, inside the
/// sensor's `87.5 MHz` pixel-array ceiling): `87 MHz * 8 / 2 = 348 Mbps` a lane.
pub const OV5647_720P_RAW8_LANE_MBPS: u32 = 348;
const OV5647_720P_PLL_MULT: u8 = 0x57;
/// `VTS = 760` at `87.0 MHz` and `HTS = 1800`: `15.724 ms`, 63.60 Hz, with 40 lines (`828 us`) of blanking.
const OV5647_720P_VTS: u16 = 760;

/// Auto exposure through the inline ISP (sRGB gamma already applied: target `Y = 124`), the exposure capped at
/// `14_800 us` (inside `VTS - 4` lines), the display boost applied in the ISP's white-balance gains.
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

/// A capture that has not finished in this long has stalled: the ISP is reset and the capture armed again.
const CAPTURE_TIMEOUT_US: u64 = 250_000;
/// The DMA's last block index of a whole frame.
const FRAME_QWORDS: u32 = (BYTES_CAM_UYVY / 8 - 1) as u32;
/// How often the tracker searches the whole frame, in frames.
const FULL_SEARCH_EVERY: u32 = 50;

/// The OV5647's bus: the board's I2C0, which the panel's controller shares.
pub type CamBus = RefCellDevice<'static, I2c<'static, Blocking>>;

/// The camera, live.
pub struct Ov5647Camera {
    cam: Ov5647<CamBus>,
    csi: MipiCsiRx<'static>,
    /// The buffer the DMA writes into now.
    capturing: Option<&'static mut [u8]>,
    /// The second buffer before the loop first holds one.
    spare: Option<&'static mut [u8]>,
    armed_us: u64,
    ae: AeDecision,
    wb_gains_q8: [u16; 3],
    gamma: [u8; 16],
    /// The ISP's white balance and gamma are on (off after a fault in the warm-up, the plain T2b setup).
    wbg_gamma: bool,
    frames: u32,
    health: FrameHealthVerdict,
    consec_errs: u32,
    drops: u32,
}

impl Ov5647Camera {
    /// Brings the camera up on `bus` and the CSI front end `front_end` (`(frame bytes, hs_freq_sel)`, from
    /// `MipiCsiRx::init_front_end`), with `bufs` (each [`BYTES_CAM_UYVY`], 64-byte aligned, in PSRAM), serving
    /// `link` between its steps. `before_live` runs with the sensor and receiver after the self-check and before
    /// the live mode (a bench build's probes; nothing in a shipping one). None when the sensor does not answer or
    /// a check fails.
    pub fn bring_up(
        bus: &'static RefCell<I2c<'static, Blocking>>,
        vdma_ch1: VDMA_CH1<'static>,
        front_end: (usize, u8),
        bufs: [&'static mut [u8]; 2],
        link: &mut OrionLink,
        before_live: impl FnOnce(&mut Ov5647<CamBus>, &mut MipiCsiRx<'static>, &mut [u8]),
    ) -> Option<Self> {
        let clock = EspClock;
        let [buf_a, buf_b] = bufs;
        let mut cam = Ov5647::new(RefCellDevice::new(bus), Ov5647Config::default()).ok()?;
        let cam_ok = init_ov5647_live(&mut cam, &mut LinkDelay::new(link));
        serve_link(link);
        if !cam_ok {
            return None;
        }
        helios_mcu::log!(
            "--- 2-lane MIPI-CSI RAW8 (1280x720 @ {} Mbps) attaching VDMA_CH1 ---",
            OV5647_720P_RAW8_LANE_MBPS
        );
        let (frame_bytes, hs_freq_sel) = front_end;
        let mut csi = MipiCsiRx::attach_vdma(vdma_ch1, frame_bytes, hs_freq_sel);
        helios_mcu::log!(
            "CSI init complete: hs_freq_sel={:#04x}, pre-stream diag={:x?}",
            csi.hs_freq_sel(),
            csi.diag()
        );
        serve_link(link);

        const SENTINEL: u8 = 0x5A;
        for buf in [&mut *buf_a, &mut *buf_b] {
            buf.fill(SENTINEL);
            cache_writeback_psram(buf);
            serve_link(link);
        }

        // The 1280x720@60 RAW8 colour-bar self-check (no D-PHY reset needed after it for the live ISP mode).
        let _ = cam.set_test_pattern(Ov5647TestPattern::ColorBars);
        let _ = cam.stream_on();
        let raw = &mut buf_a[..BYTES_720P_RAW8];
        raw.fill(SENTINEL);
        cache_writeback_psram(raw);
        csi.arm_capture(raw);
        let t_cap0 = clock.now_us();
        let cap = csi.finish_full_frame(&clock, raw, 600_000);
        csi.stop();
        let cap_us = clock.now_us().saturating_sub(t_cap0);
        serve_link(link);
        let (dma_st, qwords) = match cap {
            Ok(done) => done,
            Err(diag) => {
                helios_mcu::log!(
                    "CSI 720P ColorBars SELF-CHECK FAILED after {}us: {:x?}",
                    cap_us,
                    diag
                );
                let _ = cam.stream_off();
                return None;
            }
        };
        cache_invalidate_psram(raw);
        let (min_v, max_v, mean_v, changed) = raw8_stats(raw, SENTINEL);
        let r0 = &raw[360 * W_CAM..361 * W_CAM];
        let r1 = &raw[361 * W_CAM..362 * W_CAM];
        let mut bars_rgb = [(0u8, 0u8, 0u8); 8];
        for (i, slot) in bars_rgb.iter_mut().enumerate() {
            let x = 80 + i * 160;
            let g = ((u16::from(r0[x + 1]) + u16::from(r1[x])) / 2) as u8;
            *slot = (r1[x + 1], g, r0[x]);
        }
        helios_mcu::log!(
            "CSI 720P ColorBars SELF-CHECK PASS! us={} dma_st={:#x} qwords={}/{} changed={}/{} min={} max={} mean={} bars_rgb={:?}",
            cap_us,
            dma_st,
            qwords,
            (BYTES_720P_RAW8 / 8) - 1,
            changed,
            raw.len(),
            min_v,
            max_v,
            mean_v,
            bars_rgb
        );

        let _ = cam.set_test_pattern(Ov5647TestPattern::Disabled);
        before_live(&mut cam, &mut csi, buf_a);
        let _ = cam.stream_off();
        csi.stop();
        let vts_res = cam.set_vts(OV5647_720P_VTS);

        // Start the sensor with `0x4800 = 0x24` (clock lane gate, bus idle, no line-sync short packets) and
        // `PAD_OUT = 0`, and settle 60 ms before the inline ISP is reset and enabled.
        let _ = cam.write_reg(0x0100, 0x01);
        let _ = cam.write_reg(0x4800, 0x24);
        let _ = cam.write_reg(0x4202, 0x00);
        let _ = cam.write_reg(ov5647_reg::PAD_OUT, 0x00);
        LinkDelay::new(link).delay_ms(60);

        let gamma = build_srgb_gamma_16();
        let wb_gains_q8 = [256u16, 256u16, 256u16];
        let mut wbg_gamma = true;
        let man_res = cam.set_manual_controls(true, true);
        let mut ae = AE_CFG.split_ev(16_000 * 4);
        let exp_res = cam.set_exposure_us(ae.exposure_us);
        let gain_res = cam.set_gain_q8(ae.gain_q8);
        LinkDelay::new(link).delay_ms(40);
        csi.reset_isp_yuv422_only(
            W_CAM as u32,
            H_CAM as u32,
            2,
            &gamma,
            wb_gains_q8,
            wbg_gamma,
        );
        helios_mcu::log!(
            "OV5647 LIVE 1280x720@63.6 INLINE HW-ISP (YUV422 UYVY) armed: vts={:#06x}({:?}) hs_sel={:#04x} manual={:?} exp_us={}({:?}) gain_q8={}({:?}) isp_regs={:x?}",
            cam.vts(),
            vts_res,
            csi.hs_freq_sel(),
            man_res,
            ae.exposure_us,
            exp_res,
            ae.gain_q8,
            gain_res,
            csi.isp_reg_snapshot()
        );

        // Six frames of closed-loop exposure so the first frames the loop sees are exposed, with the ISP's error
        // bits checked; a fault turns the ISP's white balance and gamma off.
        let mut first_logged = false;
        for wi in 0..6u32 {
            serve_link(link);
            csi.arm_capture(buf_a);
            let warm = csi.finish_full_frame(&clock, buf_a, 300_000);
            csi.stop();
            match warm {
                Ok((_, qw)) => {
                    cache_invalidate_psram(buf_a);
                    let st = uyvy_stats_band(buf_a, W_CAM, H_CAM, 32, 250);
                    if !first_logged {
                        first_logged = true;
                        helios_mcu::log!(
                            "HW-ISP 1280x720 UYVY FIRST FRAME [PASS]: wi={} qwords={}/{} isp_int={:#x} wbg_gamma={} y_mean={} min={} max={}",
                            wi,
                            qw,
                            FRAME_QWORDS,
                            csi.take_isp_int_raw(),
                            wbg_gamma,
                            st.mean_luma(),
                            st.min_luma,
                            st.max_luma
                        );
                    }
                    let next = AE_CFG.step_from_stats(ae.ev_units, &st);
                    if next.exposure_us != ae.exposure_us {
                        let _ = cam.set_exposure_us(next.exposure_us);
                    }
                    if next.gain_q8 != ae.gain_q8 {
                        let _ = cam.set_gain_q8(next.gain_q8);
                    }
                    ae = next;
                }
                Err(d) => {
                    helios_mcu::log!(
                        "FAULT warmup wi={} isp_int={:#x} wbg_gamma={} diag={:x?}",
                        wi,
                        csi.take_isp_int_raw(),
                        wbg_gamma,
                        d
                    );
                    if wi >= 2 && wbg_gamma {
                        wbg_gamma = false;
                        helios_mcu::log!(
                            "HW-ISP fallback: without white balance and gamma (T2b, 0x20000443)"
                        );
                    }
                    csi.reset_isp_yuv422_only(
                        W_CAM as u32,
                        H_CAM as u32,
                        2,
                        &gamma,
                        wb_gains_q8,
                        wbg_gamma,
                    );
                }
            }
        }
        let mut camera = Self {
            cam,
            csi,
            capturing: None,
            spare: Some(buf_b),
            armed_us: 0,
            ae,
            wb_gains_q8,
            gamma,
            wbg_gamma,
            frames: 0,
            health: FrameHealthVerdict::Healthy,
            consec_errs: 0,
            drops: 0,
        };
        camera.csi.set_isp_wb_gains_q8(camera.combined_gains());
        camera.csi.arm_capture(buf_a);
        camera.capturing = Some(buf_a);
        camera.armed_us = clock.now_us();
        serve_link(link);
        Some(camera)
    }

    /// The ISP's white-balance gains: the grey-world gains times the exposure's display boost.
    fn combined_gains(&self) -> [u16; 3] {
        let boost = u32::from(self.ae.disp_boost_q8);
        self.wb_gains_q8
            .map(|gain| ((u32::from(gain) * boost + 128) >> 8).min(0x0FFF) as u16)
    }

    /// Exposure and white balance on frame 1 and every 32nd after, the frame-health check on another.
    fn meter(&mut self, frame: &[u8]) {
        if self.frames == 1 || (self.frames & 31) == 7 {
            let stats = uyvy_stats_band(frame, W_CAM, H_CAM, 64, 250);
            let next = AE_CFG.step_from_stats(self.ae.ev_units, &stats);
            let mut gains_changed = next.disp_boost_q8 != self.ae.disp_boost_q8;
            if next.exposure_us != self.ae.exposure_us {
                let _ = self.cam.set_exposure_us(next.exposure_us);
            }
            if next.gain_q8 != self.ae.gain_q8 {
                let _ = self.cam.set_gain_q8(next.gain_q8);
            }
            self.ae = next;
            let residual = compute_gray_world_gains_q8(&stats, 192, 340);
            for (gain, &res) in self.wb_gains_q8.iter_mut().zip(&residual) {
                let target = ((u32::from(*gain) * u32::from(res) + 128) >> 8)
                    .clamp(u32::from(AWB_MIN_GAIN_Q8), u32::from(AWB_MAX_GAIN_Q8));
                let smoothed = ((u32::from(*gain) * 3 + target + 2) >> 2) as u16;
                if smoothed != *gain {
                    *gain = smoothed;
                    gains_changed = true;
                }
            }
            if gains_changed {
                self.csi.set_isp_wb_gains_q8(self.combined_gains());
            }
        } else if (self.frames & 31) == 23 {
            // SAFETY: the frame is a 64-byte-aligned PSRAM buffer of whole 4-byte UYVY pairs.
            let words = unsafe {
                core::slice::from_raw_parts(frame.as_ptr().cast::<u32>(), frame.len() / 4)
            };
            let stats = uyvy_frame_health_band(words, W_CAM / 2, W_CAM, H_CAM, 0..H_CAM, 64, 16);
            let next = stats.classify();
            if next != FrameHealthVerdict::Healthy
                && (next != self.health || (self.frames & 63) == 23)
            {
                helios_mcu::log!(
                    "CAM_HEALTH state={:?} span={} mean_y={} zero_pm={} green_pm={}",
                    next,
                    stats.luma_span(),
                    stats.mean_luma(),
                    stats.zero_word_permille(),
                    stats.green_uv_permille(),
                );
            }
            self.health = next;
        }
    }

    /// A capture that stalled: the ISP reset with the current gains and the same buffer armed again.
    fn recover(&mut self, now_us: u64) {
        self.drops = self.drops.saturating_add(1);
        self.consec_errs = self.consec_errs.saturating_add(1);
        let isp_int = self.csi.take_isp_int_raw();
        if self.consec_errs <= 3 || self.consec_errs.is_multiple_of(10) {
            helios_mcu::log!(
                "CAM_TIMEOUT wait={}us consec={} drp={} isp_int={:#x} diag={:x?}",
                now_us.saturating_sub(self.armed_us),
                self.consec_errs,
                self.drops,
                isp_int,
                self.csi.diag()
            );
        }
        self.csi.stop();
        let gains = self.combined_gains();
        self.csi.reset_isp_yuv422_only(
            W_CAM as u32,
            H_CAM as u32,
            2,
            &self.gamma,
            gains,
            self.wbg_gamma,
        );
        if let Some(buf) = self.capturing.as_deref_mut() {
            self.csi.arm_capture(buf);
        }
        self.armed_us = now_us;
    }
}

impl Camera for Ov5647Camera {
    fn name(&self) -> &'static str {
        "ov5647"
    }

    fn label(&self) -> &'static str {
        "CAM 1280X720 UYVY"
    }

    fn shape(&self) -> FrameShape {
        FrameShape {
            pixels: Pixels::Uyvy,
            width: W_CAM,
            height: H_CAM,
        }
    }

    fn poll(&mut self, held: &mut Option<&'static mut [u8]>) -> bool {
        let now_us = EspClock.now_us();
        let Some((_, qwords)) = self.csi.poll_done() else {
            if now_us.saturating_sub(self.armed_us) > CAPTURE_TIMEOUT_US {
                self.recover(now_us);
            }
            return false;
        };
        self.csi.stop();
        if qwords < FRAME_QWORDS {
            // A short frame (the capture started mid-frame): the same buffer again.
            if let Some(buf) = self.capturing.as_deref_mut() {
                self.csi.arm_capture(buf);
            }
            self.armed_us = now_us;
            return false;
        }
        // The next capture goes into the frame the loop gives back, armed at once, inside the sensor's blanking.
        let done = self.capturing.take().expect("a buffer being captured into");
        let next = held
            .take()
            .or_else(|| self.spare.take())
            .expect("a buffer to capture into");
        self.csi.arm_capture(next);
        self.capturing = Some(next);
        self.armed_us = now_us;
        self.consec_errs = 0;
        self.frames = self.frames.wrapping_add(1);
        *held = Some(done);
        true
    }

    fn prepare_cpu(&mut self, frame: &[u8]) {
        // Runs AFTER `start_hw_blit_viewport` kicks DMA2D+PPA SRM so this 1.84 MB L1+L2 cache
        // invalidation (~1.2-1.5 ms) overlaps completely with hardware scaling in PSRAM.
        cache_invalidate_psram(frame);
        self.meter(frame);
    }
}

/// The tag detector for the camera's `1280x720` UYVY frames, read in place: AprilTag 16h5 with up to 64 tracks
/// (a calibration board), strict decoding, the full search every [`FULL_SEARCH_EVERY`] frames spread over 16
/// slices so no frame takes it whole. Built on the heap, off the boot stack.
#[inline(never)]
pub fn camera_tracker(dict: &'static ArucoDictionary) -> Box<TrackedTagDetector> {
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
    let mut cfg = TrackedTagConfig::FAST_TRACK;
    cfg.tracking.max_tracks = 64;
    cfg.tracking.full_search_every = FULL_SEARCH_EVERY;
    Box::new(
        TrackedTagDetector::new(stages, cfg)
            .with_level_shift(2)
            .with_discovery_slices(16)
            .with_max_discovery_quads_per_slice(16),
    )
}

/// The sensor in its 720p mode with the PLL, the crop (rows `404..=1859`, the bench wall's tags, Bayer order
/// kept) and the frame length this board runs; true when it reads back as set.
fn init_ov5647_live<I: EhI2c>(cam: &mut Ov5647<I>, delay: &mut impl DelayNs) -> bool {
    helios_mcu::log!("--- Lemnos `lemnos-driver-ov5647` live silicon init (I2C0 0x36) ---");
    let id = match cam.chip_id() {
        Ok(id) => id,
        Err(st) => {
            helios_mcu::log!("OV5647 chip_id() failed: {:?}", st);
            return false;
        }
    };
    if id != OV5647_CHIP_ID || cam.probe().is_err() {
        helios_mcu::log!("OV5647 probe mismatch: id={:#06x}", id);
        return false;
    }
    if let Err(st) = cam.configure_mode(Ov5647Mode::Hd720pRaw8, delay) {
        helios_mcu::log!("OV5647 configure_mode(Hd720pRaw8) failed: {:?}", st);
        return false;
    }
    let _ = cam.write_reg(0x3036, OV5647_720P_PLL_MULT);
    let _ = cam.write_reg(0x3802, 0x01); // TIMING_Y_START = 404 (even: BGGR kept)
    let _ = cam.write_reg(0x3803, 0x94);
    let _ = cam.write_reg(0x3806, 0x07); // TIMING_Y_END = 1859 (1456 raw rows, 728 binned)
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
    helios_mcu::log!(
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

/// `(min, max, mean, bytes changed from the sentinel)` over a raw frame.
fn raw8_stats(buf: &[u8], sentinel: u8) -> (u8, u8, u32, usize) {
    let (mut min_v, mut max_v, mut sum, mut changed) = (255u8, 0u8, 0u64, 0usize);
    for &b in buf {
        min_v = min_v.min(b);
        max_v = max_v.max(b);
        sum += u64::from(b);
        changed += usize::from(b != sentinel);
    }
    (
        min_v,
        max_v,
        (sum / (buf.len().max(1) as u64)) as u32,
        changed,
    )
}

/// The 16 sRGB gamma knee points (`x = 16, 32, ..., 240, 255`) for the ISP's piecewise-linear gamma block.
fn build_srgb_gamma_16() -> [u8; 16] {
    let lut = GammaLut::from_curve(GammaCurve::Srgb);
    core::array::from_fn(|i| lut.table[((i + 1) * 16).min(255)])
}

/// Exposure and white-balance metering over packed UYVY (`[U, Y0, V, Y1]`, full-range BT.601) every `step`
/// pixels and rows, as Styx's [`BayerStats`] for `AeConfig::step_from_stats` and `compute_gray_world_gains_q8`.
pub fn uyvy_stats_band(
    uyvy: &[u8],
    width: usize,
    height: usize,
    step: usize,
    clip_threshold: u8,
) -> BayerStats {
    let mut st = BayerStats::empty();
    let row_bytes = width * 2;
    let step_x = step.max(2) & !1; // an even pixel, so `x * 2` lands on `[U, Y0, V, Y1]`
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
