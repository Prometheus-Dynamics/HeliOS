//! Opt-in live OV5647 high-resolution mode verification (`1296x972@30` and `1920x1080@30`) and
//! real multi-frame wall-tag `Btc4x4` clip capture over UART0.
//!
//! Compiled ONLY when `--features hires-probe` or `--features clip-capture` is enabled so the
//! default live 480p@60 production firmware carries zero extra flash footprint.

#[cfg(feature = "clip-capture")]
use alloc::vec;
use core::ops::Range;

use daedalus_cpu::chip::LatencyHist;
use eidos_aruco::{
    CameraCalibrationF32, CornerRefiner, CornerRefinerConfig, MarkerValidationConfig,
    QuadDetectionDecoder, RelockCandidate,
    dictionaries::{DICT_4X4_50, DICT_APRILTAG_16H5},
    estimate_tag_pose_solution_f32,
};
use eidos_core::{BandExecutor, InlineExecutor};
use eidos_detectors::aruco::{
    TrackedTagConfig, TrackedTagDetector, TrackedTagOutput, TrackedTagStages,
};
use eidos_frame::{FourCc, StaticMutMemory, frame_in_memory};
use embedded_hal::{delay::DelayNs, i2c::I2c as EhI2c};
use esp_hal::peripherals::MIPI_DSI_BRIDGE;
use esp_println::println;
use helios_mcu::{
    Clock,
    vision::{MarkerPlacement, render_tag_scene},
};
use lemnos_driver_ov5647::{Mode as Ov5647Mode, Ov5647};
use styx_format::CfaOrder;
use styx_simd::isp::{
    ae_awb::{AeConfig, bayer8_stats_band},
    bayer8_to_r8_half_band,
};
#[cfg(feature = "clip-capture")]
use styx_simd::{
    isp::{bayer8_full_luma_band, bayer8_to_btc4x4_half_band},
    mcu::{Btc4x4, decode_r8_btc4x4_band, encode_r8_btc4x4_band},
};

use crate::{
    csi::{MipiCsiRx, cache_invalidate_psram, cache_writeback_psram},
    dual_core::DualCoreExecutor,
};

#[inline(always)]
fn mcycle() -> u32 {
    let lo: u32;
    unsafe {
        core::arch::asm!("csrr {}, mcycle", out(reg) lo, options(nomem, nostack));
    }
    lo
}

/// Profiles a single 720p and 1080p `direct_relock` frame on real ESP32-P4 silicon using `mcycle`
/// CSRs (400 MHz -> 1 us = 400 cycles), breaking down `apply_frame` (2C vs 1C), `direct_relock_hits`,
/// `rois`, `level_pixels`, standalone `relock_subpixel_into`, `CornerRefiner`, IPPE 6-DOF pose, and
/// `DualCoreExecutor::join` barrier latency.
#[cfg(feature = "hires-probe")]
fn profile_direct_relock_mcycle(dual_exec: &DualCoreExecutor<'_>, scratch_psram: &mut [u8]) {
    println!("=== P4 MCYCLE DIRECT_RELOCK MICRO-PROFILE (720p & 1080p, 400 MHz) ===");

    // Measure bare DualCoreExecutor::join round-trip overhead (100 iterations).
    let c_mb0 = mcycle();
    for _ in 0..100 {
        dual_exec.join(|| {}, || {});
    }
    let mb_cyc = mcycle().wrapping_sub(c_mb0) / 100;
    println!(
        "PROF mailbox_join: {} cyc ({}.{:02} us)",
        mb_cyc,
        mb_cyc / 400,
        (mb_cyc % 400) * 100 / 400
    );

    let dict = &DICT_4X4_50;
    let lookup = dict.compact_lookup_table();
    let cal_720 = CameraCalibrationF32::pinhole(900.0, 900.0, 640.0, 360.0);

    for &(label, w, h, cell_px, step_dx, step_dy) in &[
        ("480p_AR4", 640usize, 480usize, 12usize, 3usize, 2usize),
        ("720p_AR4", 1280usize, 720usize, 18usize, 4usize, 3usize),
        ("1080p_AR4", 1920usize, 1080usize, 24usize, 4usize, 3usize),
    ] {
        let frame_bytes = w * h;
        let ptr = scratch_psram.as_mut_ptr();
        let slice_init = unsafe { core::slice::from_raw_parts_mut(ptr, frame_bytes) };
        let m0 = [
            MarkerPlacement {
                id: 0,
                x0: w / 10,
                y0: h / 10,
                cell_px,
            },
            MarkerPlacement {
                id: 1,
                x0: w - w / 10 - 6 * cell_px - 32,
                y0: h - h / 10 - 6 * cell_px - 32,
                cell_px,
            },
        ];
        render_tag_scene(slice_init, w, h, &lookup, 4, &m0);

        // Compare default (change_threshold > 0) vs no-change-cue (change_threshold = 0.0).
        let shift = if w >= 1280 { 2 } else { 1 };
        let mut tracker = TrackedTagDetector::new_fast(dict).with_level_shift(shift);
        let mut cfg_nocue = TrackedTagConfig::FAST_TRACK;
        cfg_nocue.tracking.change_threshold = 0.0;
        let mut tracker_nocue = TrackedTagDetector::new(TrackedTagStages::fast(dict), cfg_nocue)
            .with_level_shift(shift);
        let mut out = TrackedTagOutput::default();
        let f0 = frame_in_memory(
            FourCc::R8,
            w as u32,
            h as u32,
            StaticMutMemory::new(slice_init),
        )
        .expect("f0");
        let c_full0 = mcycle();
        let rep0 = tracker
            .apply_frame_into_with_executor(&f0, &mut out, dual_exec)
            .expect("full");
        let full_cyc = mcycle().wrapping_sub(c_full0);
        let _ = tracker_nocue
            .apply_frame_into_with_executor(&f0, &mut out, dual_exec)
            .expect("full nocue");
        println!(
            "PROF {} f0(FULL): {} us ({} cyc) kept={} level_px={}",
            label,
            full_cyc / 400,
            full_cyc,
            out.validated.kept.items.len(),
            rep0.level_pixels
        );

        // Run 4 tracked steps (step 1..=4) to see both step 1 (zero velocity) and steady velocity!
        for step in 1..=4usize {
            let m_s = [
                MarkerPlacement {
                    id: 0,
                    x0: m0[0].x0 + step * step_dx,
                    y0: m0[0].y0 + step * step_dy,
                    cell_px,
                },
                MarkerPlacement {
                    id: 1,
                    x0: m0[1].x0 + step * step_dx,
                    y0: m0[1].y0 + step * step_dy,
                    cell_px,
                },
            ];
            let sl = unsafe { core::slice::from_raw_parts_mut(ptr, frame_bytes) };
            render_tag_scene(sl, w, h, &lookup, 4, &m_s);
            let f = frame_in_memory(FourCc::R8, w as u32, h as u32, StaticMutMemory::new(sl))
                .expect("fs");
            // Run `tracker_nocue` FIRST on the cold frame (no prior cache warming from `tracker`),
            // then run default `tracker`!
            let cn0 = mcycle();
            let rep_nc = tracker_nocue
                .apply_frame_into_with_executor(&f, &mut out, dual_exec)
                .expect("trk nocue");
            let cyc_nc = mcycle().wrapping_sub(cn0);
            let kept_nc = out.validated.kept.items.len();

            let c0 = mcycle();
            let rep = tracker
                .apply_frame_into_with_executor(&f, &mut out, dual_exec)
                .expect("trk");
            let cyc = mcycle().wrapping_sub(c0);
            println!(
                "PROF {} f{}(2C): nocue={}us(hits={} rois={} kept={}) | default={}us(hits={} rois={} level_px={} full={} kept={})",
                label,
                step,
                cyc_nc / 400,
                rep_nc.direct_relock_hits,
                rep_nc.rois,
                kept_nc,
                cyc / 400,
                rep.direct_relock_hits,
                rep.rois,
                rep.level_pixels,
                rep.plan.full_search.is_some(),
                out.validated.kept.items.len()
            );

            // On step 4 (warm velocity, hot tracks), profile the isolated sub-components on the
            // exact same frame!
            if step == 4 {
                let mut dec = QuadDetectionDecoder::new(dict, 1);
                let refiner = CornerRefiner::new(CornerRefinerConfig::FAST);
                let val_cfg = MarkerValidationConfig::default();
                let mut cands = alloc::vec::Vec::new();
                for (det, refq) in out
                    .validated
                    .kept
                    .items
                    .iter()
                    .zip(out.refined.items.iter())
                {
                    cands.push(RelockCandidate {
                        expected_id: det.id,
                        corners: refq.corners,
                        max_corner_jump: 12.0,
                    });
                }
                let mut dets = eidos_aruco::ArucoDetections::default();
                let mut corners = eidos_aruco::RefinedCorners::default();
                let mut matched = alloc::vec::Vec::new();

                // Cold vs warm isolated relock_subpixel (1C and 2C):
                let cr0 = mcycle();
                let _ = dec.relock_subpixel_into_with_executor(
                    &f,
                    &cands,
                    refiner.config(),
                    refiner.marker_cells(),
                    val_cfg,
                    &mut dets,
                    &mut corners,
                    &mut matched,
                    &InlineExecutor,
                );
                let cyc_relock_1c_cold = mcycle().wrapping_sub(cr0);

                let cr1 = mcycle();
                let _ = dec.relock_subpixel_into_with_executor(
                    &f,
                    &cands,
                    refiner.config(),
                    refiner.marker_cells(),
                    val_cfg,
                    &mut dets,
                    &mut corners,
                    &mut matched,
                    &InlineExecutor,
                );
                let cyc_relock_1c_warm = mcycle().wrapping_sub(cr1);

                let cr2 = mcycle();
                let _ = dec.relock_subpixel_into_with_executor(
                    &f,
                    &cands,
                    refiner.config(),
                    refiner.marker_cells(),
                    val_cfg,
                    &mut dets,
                    &mut corners,
                    &mut matched,
                    dual_exec,
                );
                let cyc_relock_2c_warm = mcycle().wrapping_sub(cr2);

                // Isolated IPPE 6-DOF pose solve for all detected tags:
                let cp0 = mcycle();
                let mut poses_ok = 0usize;
                for (det, refq) in out
                    .validated
                    .kept
                    .items
                    .iter()
                    .zip(out.refined.items.iter())
                {
                    if let Some(sol) =
                        estimate_tag_pose_solution_f32(det.id, refq.corners, &cal_720, 0.10)
                        && sol.project_axes(&cal_720, 0.065).is_some()
                    {
                        poses_ok += 1;
                    }
                }
                let cyc_pose = mcycle().wrapping_sub(cp0);

                // Also measure 1C apply_frame_into on the exact same frame (no movement, cache warm):
                let ca1 = mcycle();
                let rep_1c = tracker.apply_frame_into(&f, &mut out).expect("trk 1c");
                let cyc_apply_1c = mcycle().wrapping_sub(ca1);

                println!(
                    "PROF {} BREAKDOWN: relock_1c_cold={}us relock_1c_warm={}us relock_2c_warm={}us | apply_1c_warm={}us (hits={} rois={}) | ippe_pose({}tags)={}us",
                    label,
                    cyc_relock_1c_cold / 400,
                    cyc_relock_1c_warm / 400,
                    cyc_relock_2c_warm / 400,
                    cyc_apply_1c / 400,
                    rep_1c.direct_relock_hits,
                    rep_1c.rois,
                    poses_ok,
                    cyc_pose / 400,
                );
            }
        }
    }
    println!("=== P4 MCYCLE DIRECT_RELOCK MICRO-PROFILE COMPLETE ===");
}

#[cfg(feature = "hires-probe")]
#[allow(clippy::too_many_arguments)]
fn probe_one_hires_mode<I: EhI2c, D: DelayNs, C: Clock>(
    label: &str,
    mode: Ov5647Mode,
    width: usize,
    height: usize,
    lane_mbps: u32,
    cam: &mut Ov5647<I>,
    csi: &mut MipiCsiRx<'_>,
    delay: &mut D,
    clock: &C,
    dual_exec: &DualCoreExecutor<'_>,
    raw_buf: &mut [u8],
    luma_full: &mut [u8],
    luma_half: &mut [u8],
) {
    let frame_bytes = width * height;
    let raw = &mut raw_buf[..frame_bytes];
    let _ = luma_full;
    let half_w = width / 2;
    let half_h = height / 2;
    let luma_h = &mut luma_half[..half_w * half_h];
    let expected_qw = ((frame_bytes / 8) - 1) as u32;

    let _ = cam.stream_off();
    csi.stop();
    csi.reconfigure_mode(width as u32, height as u32, lane_mbps, 2);

    if let Err(e) = cam.configure_mode(mode, delay) {
        println!("HIRES {} [FAIL]: configure_mode err={:?}", label, e);
        return;
    }
    if matches!(mode, Ov5647Mode::Binned1296x972Raw8) {
        // Test matching 1080p PCLK_PERIOD (`0x4837 = 0x19`) on 2x2 binned mode.
        let _ = cam.write_reg(0x4837, 0x19);
    }
    let _ = cam.stream_on();
    let _ = cam.set_manual_controls(true, true);
    let ae_cfg = AeConfig::low_noise_30fps();
    let mut ae_dec = ae_cfg.split_ev(16_000 * 4);
    let exp_r = cam.set_exposure_us(ae_dec.exposure_us);
    let gain_r = cam.set_gain_q8(ae_dec.gain_q8);
    println!(
        "HIRES {} armed: {}x{} @ {} Mbps (hs_freq_sel={:#04x}) exp={:?} gain={:?}",
        label,
        width,
        height,
        lane_mbps,
        csi.hs_freq_sel(),
        exp_r,
        gain_r
    );

    // Warm up 10 frames with closed-loop Styx AE so high-res indoor exposure converges cleanly
    // instead of saturating to luma=255.
    raw.fill(0xA5);
    cache_writeback_psram(raw);
    for wi in 0..10u32 {
        let cap = csi.capture_full_frame(clock, raw, 500_000);
        csi.stop();
        if cap.is_ok() {
            cache_invalidate_psram(raw);
            let st = bayer8_stats_band(
                raw,
                width,
                width,
                height,
                CfaOrder::Bggr,
                0..height,
                16,
                250,
            );
            let next = ae_cfg.step_from_stats(ae_dec.ev_units, &st);
            if next.exposure_us != ae_dec.exposure_us {
                let _ = cam.set_exposure_us(next.exposure_us);
            }
            if next.gain_q8 != ae_dec.gain_q8 {
                let _ = cam.set_gain_q8(next.gain_q8);
            }
            ae_dec = next;
        } else if wi == 3 {
            let d = csi.diag();
            println!(
                "HIRES {} warmup_err phy_rx={:#x} stop={:#x} main={:#x} phy_fat={:#x} pkt_fat={:#x} brg_int={:#x} dma_st={:#x} status0={:#x}",
                label,
                d.phy_rx,
                d.phy_stopstate,
                d.int_st_main,
                d.int_st_phy_fatal,
                d.int_st_pkt_fatal,
                d.brg_int_raw,
                d.dma_intstat,
                d.dma_status0
            );
            break;
        }
    }
    let _ = csi.diag();
    let brg_dsi = MIPI_DSI_BRIDGE::regs();
    brg_dsi.int_clr().write(|w| w.underrun().clear_bit_by_one());

    // Pass A: Full-resolution live capture + ZERO-COPY `FourCc::BGGR` directly into 2C Eidos
    // `TrackedTagDetector::new_fast_coarse` (`isp = 0 us`!!).
    let mut tracker_full = TrackedTagDetector::new_fast_coarse(&DICT_APRILTAG_16H5);
    let mut tag_out = TrackedTagOutput::default();
    let mut det_hist = LatencyHist::<64>::new();
    let mut csi_sum = 0u64;
    let isp_sum = 0u64;
    let mut ok_frames = 0u32;
    let mut drops = 0u32;
    let mut ur = 0u32;
    let mut last_qw = 0u32;
    let mut last_ids = [0u32; 6];
    let mut last_n = 0usize;
    let mut tag_hits = 0u32;
    let mut last_luma_mean = 0u32;

    const N_FRAMES: u32 = 30;
    let t_run0 = clock.now_us();
    for _ in 0..N_FRAMES {
        let tc0 = clock.now_us();
        let cap = csi.capture_full_frame(clock, raw, 300_000);
        csi.stop();
        let tc = clock.now_us().saturating_sub(tc0);
        if brg_dsi.int_raw().read().underrun().bit_is_set() {
            ur += 1;
            brg_dsi.int_clr().write(|w| w.underrun().clear_bit_by_one());
        }
        match cap {
            Ok((_, qw)) => {
                last_qw = qw;
                cache_invalidate_psram(raw);
                csi_sum += tc;
                ok_frames += 1;
            }
            Err(_) => {
                drops += 1;
                csi.recover_bridge();
                continue;
            }
        }

        // Quick 16x16 mean luma sample directly from raw Bayer8.
        let mut lsum = 0u32;
        for gy in 0..16usize {
            let y = (gy * height) / 16 + height / 32;
            let row = &raw[y * width..(y + 1) * width];
            for gx in 0..16usize {
                let x = (gx * width) / 16 + width / 32;
                lsum += u32::from(row[x]);
            }
        }
        last_luma_mean = lsum / 256;

        let td0 = clock.now_us();
        let raw_ptr = raw.as_mut_ptr();
        let raw_len = raw.len();
        let frame = frame_in_memory(
            FourCc::BGGR,
            width as u32,
            height as u32,
            StaticMutMemory::new(unsafe { core::slice::from_raw_parts_mut(raw_ptr, raw_len) }),
        )
        .expect("hires R8 frame");
        let _ = tracker_full
            .apply_frame_into_with_executor(&frame, &mut tag_out, dual_exec)
            .expect("hires Eidos detect");
        let td = clock.now_us().saturating_sub(td0) as u32;
        det_hist.record(td);

        last_n = tag_out.validated.kept.items.len();
        if last_n > 0 {
            tag_hits += 1;
        }
        for (i, d) in tag_out.validated.kept.items.iter().take(6).enumerate() {
            last_ids[i] = d.id;
        }
    }
    let total_us = clock.now_us().saturating_sub(t_run0).max(1);
    let fps_x10 = ((u64::from(ok_frames) * 10_000_000) / total_us) as u32;
    let diag = csi.diag();
    let csi_avg = if ok_frames > 0 {
        csi_sum / u64::from(ok_frames)
    } else {
        0
    };
    let isp_avg = if ok_frames > 0 {
        isp_sum / u64::from(ok_frames)
    } else {
        0
    };
    let det_fps_x10 = if det_hist.avg_us() > 0 {
        10_000_000u32 / det_hist.avg_us()
    } else {
        0
    };
    println!(
        "HIRES {} FULL {}x{} [{}]: ok={}/{} drp={} fps={}.{} luma={} | csi={}us isp={}us | det AVG={}us ({}.{} FPS) P50={}us P90={}us P99={}us MAX={}us | qw={}/{} ur={} err=({:#x},{:#x}) | hits={}/{} t={} {:?}",
        label,
        width,
        height,
        if ok_frames == N_FRAMES
            && ur == 0
            && diag.int_st_phy_fatal == 0
            && diag.int_st_pkt_fatal == 0
        {
            "PASS"
        } else {
            "WARN"
        },
        ok_frames,
        N_FRAMES,
        drops,
        fps_x10 / 10,
        fps_x10 % 10,
        last_luma_mean,
        csi_avg,
        isp_avg,
        det_hist.avg_us(),
        det_fps_x10 / 10,
        det_fps_x10 % 10,
        det_hist.p50_us(),
        det_hist.p90_us(),
        det_hist.p99_us(),
        det_hist.max_us(),
        last_qw,
        expected_qw,
        ur,
        diag.int_st_phy_fatal,
        diag.int_st_pkt_fatal,
        tag_hits,
        ok_frames,
        last_n,
        &last_ids[..last_n.min(6)],
    );

    // Pass A2 (diagnostic): on the last captured full-res frame, also check `new_fast`
    // (`level_shift = 1`) zero-copy `FourCc::BGGR` and report luma min..max.
    if ok_frames > 0 {
        let mut lmin = 255u8;
        let mut lmax = 0u8;
        for &px in raw.iter().step_by(64) {
            lmin = lmin.min(px);
            lmax = lmax.max(px);
        }
        let mut t_s1 = TrackedTagDetector::new_fast(&DICT_APRILTAG_16H5);
        let raw_ptr = raw.as_mut_ptr();
        let raw_len = raw.len();
        let f_s1 = frame_in_memory(
            FourCc::BGGR,
            width as u32,
            height as u32,
            StaticMutMemory::new(unsafe { core::slice::from_raw_parts_mut(raw_ptr, raw_len) }),
        )
        .expect("hires s1 BGGR");
        let ts1 = clock.now_us();
        let _ = t_s1.apply_frame_into_with_executor(&f_s1, &mut tag_out, dual_exec);
        let ds1 = clock.now_us().saturating_sub(ts1) as u32;
        let n_s1 = tag_out.validated.kept.items.len();
        let mut ids_s1 = [0u32; 6];
        for (i, d) in tag_out.validated.kept.items.iter().take(6).enumerate() {
            ids_s1[i] = d.id;
        }
        println!(
            "HIRES {} SHIFT1 {}x{} BGGR: det={}us luma={}..{} t={} {:?}",
            label,
            width,
            height,
            ds1,
            lmin,
            lmax,
            n_s1,
            &ids_s1[..n_s1.min(6)],
        );
    }

    // Pass B: Half-res quad-luma from the SAME live high-res stream (`648x486` or `960x540`).
    let mut tracker_half = TrackedTagDetector::new_fast(&DICT_APRILTAG_16H5);
    let mut det_hist_h = LatencyHist::<64>::new();
    let mut isp_sum_h = 0u64;
    let mut csi_sum_h = 0u64;
    let mut ok_h = 0u32;
    let mut hits_h = 0u32;
    let mut ur_h = 0u32;
    let t_h0 = clock.now_us();
    for _ in 0..N_FRAMES {
        let tc0 = clock.now_us();
        let cap = csi.capture_full_frame(clock, raw, 300_000);
        csi.stop();
        let tc = clock.now_us().saturating_sub(tc0);
        if brg_dsi.int_raw().read().underrun().bit_is_set() {
            ur_h += 1;
            brg_dsi.int_clr().write(|w| w.underrun().clear_bit_by_one());
        }
        if cap.is_err() {
            csi.recover_bridge();
            continue;
        }
        cache_invalidate_psram(raw);
        csi_sum_h += tc;
        ok_h += 1;

        let ti0 = clock.now_us();
        let raw_ref: &[u8] = raw;
        dual_exec.run_bands_mut(
            half_h,
            half_w,
            luma_h,
            |_w, rows: Range<usize>, dst_band| {
                bayer8_to_r8_half_band(raw_ref, width, dst_band, half_w, half_w, rows);
            },
        );
        isp_sum_h += clock.now_us().saturating_sub(ti0);

        let td0 = clock.now_us();
        let lh_ptr = luma_h.as_mut_ptr();
        let lh_len = luma_h.len();
        let frame = frame_in_memory(
            FourCc::R8,
            half_w as u32,
            half_h as u32,
            StaticMutMemory::new(unsafe { core::slice::from_raw_parts_mut(lh_ptr, lh_len) }),
        )
        .expect("half hires R8 frame");
        let _ = tracker_half
            .apply_frame_into_with_executor(&frame, &mut tag_out, dual_exec)
            .expect("half hires Eidos detect");
        det_hist_h.record(clock.now_us().saturating_sub(td0) as u32);
        last_n = tag_out.validated.kept.items.len();
        if last_n > 0 {
            hits_h += 1;
        }
        for (i, d) in tag_out.validated.kept.items.iter().take(6).enumerate() {
            last_ids[i] = d.id;
        }
    }
    let total_h_us = clock.now_us().saturating_sub(t_h0).max(1);
    let fps_h_x10 = ((u64::from(ok_h) * 10_000_000) / total_h_us) as u32;
    let diag_h = csi.diag();
    let det_h_fps = if det_hist_h.avg_us() > 0 {
        10_000_000u32 / det_hist_h.avg_us()
    } else {
        0
    };
    println!(
        "HIRES {} HALF {}x{} [{}]: ok={}/{} fps={}.{} | csi={}us isp={}us | det AVG={}us ({}.{} FPS) P50={}us P90={}us P99={}us MAX={}us | ur={} err=({:#x},{:#x}) | hits={}/{} t={} {:?}",
        label,
        half_w,
        half_h,
        if ok_h == N_FRAMES
            && ur_h == 0
            && diag_h.int_st_phy_fatal == 0
            && diag_h.int_st_pkt_fatal == 0
        {
            "PASS"
        } else {
            "WARN"
        },
        ok_h,
        N_FRAMES,
        fps_h_x10 / 10,
        fps_h_x10 % 10,
        if ok_h > 0 {
            csi_sum_h / u64::from(ok_h)
        } else {
            0
        },
        if ok_h > 0 {
            isp_sum_h / u64::from(ok_h)
        } else {
            0
        },
        det_hist_h.avg_us(),
        det_h_fps / 10,
        det_h_fps % 10,
        det_hist_h.p50_us(),
        det_hist_h.p90_us(),
        det_hist_h.p99_us(),
        det_hist_h.max_us(),
        ur_h,
        diag_h.int_st_phy_fatal,
        diag_h.int_st_pkt_fatal,
        hits_h,
        ok_h,
        last_n,
        &last_ids[..last_n.min(6)],
    );
}

/// Verifies live OV5647 `1296x972@30` and `1920x1080@30` on ESP32-P4 while MIPI-DSI 51.5 Hz
/// scanout is active, then restores `640x480@60` cleanly.
#[cfg(feature = "hires-probe")]
pub fn run_hires_live_probe<I: EhI2c, D: DelayNs, C: Clock>(
    cam: &mut Ov5647<I>,
    csi: &mut MipiCsiRx<'_>,
    delay: &mut D,
    clock: &C,
    dual_exec: &DualCoreExecutor<'_>,
    scratch_psram: &mut [u8],
) {
    println!("=== OV5647 LIVE HIGH-RES PROBE (1296x972@30 & 1920x1080@30) ===");
    profile_direct_relock_mcycle(dual_exec, scratch_psram);
    const MAX_BYTES: usize = 1920 * 1080;
    const HALF_MAX: usize = 960 * 540;
    // Align each PSRAM slice to 64 B boundaries.
    let align_up = |v: usize| (v + 63) & !63;
    let raw_sz = align_up(MAX_BYTES);
    let full_sz = align_up(MAX_BYTES);
    let half_sz = align_up(HALF_MAX);
    assert!(scratch_psram.len() >= raw_sz + full_sz + half_sz);
    let (raw_buf, rest) = scratch_psram.split_at_mut(raw_sz);
    let (luma_full, rest) = rest.split_at_mut(full_sz);
    let (luma_half, _) = rest.split_at_mut(half_sz);

    // Baseline 640x480 FOV check: log each detected physical wall tag's center `(cx, cy)` and
    // whether it falls inside OV5647's 1080p 1:1 center crop (`x in 84..564, y in 108..378`).
    {
        let vga = &mut raw_buf[..640 * 480];
        let vga_ae = AeConfig::low_noise_30fps();
        let mut vga_dec = vga_ae.split_ev(15_500 * 4);
        for _ in 0..8 {
            if csi.capture_full_frame(clock, vga, 200_000).is_ok() {
                csi.stop();
                cache_invalidate_psram(vga);
                let st = bayer8_stats_band(vga, 640, 640, 480, CfaOrder::Bggr, 0..480, 8, 250);
                let next = vga_ae.step_from_stats(vga_dec.ev_units, &st);
                let _ = cam.set_exposure_us(next.exposure_us);
                let _ = cam.set_gain_q8(next.gain_q8);
                vga_dec = next;
            }
        }
        let mut t_vga = TrackedTagDetector::new_fast(&DICT_APRILTAG_16H5);
        let mut out_vga = TrackedTagOutput::default();
        let vga_ptr = vga.as_mut_ptr();
        let f_vga = frame_in_memory(
            FourCc::BGGR,
            640,
            480,
            StaticMutMemory::new(unsafe { core::slice::from_raw_parts_mut(vga_ptr, 640 * 480) }),
        )
        .expect("vga fov BGGR");
        let _ = t_vga.apply_frame_into_with_executor(&f_vga, &mut out_vga, dual_exec);
        println!(
            "HIRES 640x480 FOV BASELINE: tags={} (1080p center crop is VGA x=84..564, y=108..378)",
            out_vga.validated.kept.items.len()
        );
        for (det, refq) in out_vga
            .validated
            .kept
            .items
            .iter()
            .zip(out_vga.refined.items.iter())
        {
            let cx = 0.25
                * (refq.corners[0].x + refq.corners[1].x + refq.corners[2].x + refq.corners[3].x);
            let cy = 0.25
                * (refq.corners[0].y + refq.corners[1].y + refq.corners[2].y + refq.corners[3].y);
            let in_crop = (84.0..=564.0).contains(&cx) && (108.0..=378.0).contains(&cy);
            println!(
                "  VGA tag id={} center=({},{}) in_1080p_crop={}",
                det.id, cx as i32, cy as i32, in_crop
            );
        }
    }

    probe_one_hires_mode(
        "1296x972@30",
        Ov5647Mode::Binned1296x972Raw8,
        1296,
        972,
        330,
        cam,
        csi,
        delay,
        clock,
        dual_exec,
        raw_buf,
        luma_full,
        luma_half,
    );
    probe_one_hires_mode(
        "1920x1080@30",
        Ov5647Mode::Hd1080pRaw8,
        1920,
        1080,
        408,
        cam,
        csi,
        delay,
        clock,
        dual_exec,
        raw_buf,
        luma_full,
        luma_half,
    );

    // Restore 640x480@60 RAW8 cleanly before entering the live 480p@60 loop.
    let _ = cam.stream_off();
    csi.stop();
    csi.reconfigure_mode(640, 480, 290, 2);
    let _ = cam.configure_mode(Ov5647Mode::Vga640x480Raw8, delay);
    let _ = cam.stream_on();
    println!("=== OV5647 HIGH-RES PROBE COMPLETE (restored 640x480 RAW8) ===");
}

#[cfg(feature = "clip-capture")]
fn dump_base64_frame(tag: &str, idx: usize, data: &[u8], ids: &[u32]) {
    const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let crc = helios_mcu::vision::crc32c(data);
    println!(
        "CLIP_FRAME_BEGIN tag={} idx={} bytes={} crc32c={:08x} tags={:?}",
        tag,
        idx,
        data.len(),
        crc,
        ids
    );
    let mut line = [0u8; 128];
    let mut pos = 0usize;
    let mut i = 0usize;
    while i < data.len() {
        let b0 = data[i];
        let b1 = if i + 1 < data.len() { data[i + 1] } else { 0 };
        let b2 = if i + 2 < data.len() { data[i + 2] } else { 0 };
        let rem = data.len() - i;
        line[pos] = B64[(b0 >> 2) as usize];
        line[pos + 1] = B64[(((b0 & 3) << 4) | (b1 >> 4)) as usize];
        line[pos + 2] = if rem > 1 {
            B64[(((b1 & 0xF) << 2) | (b2 >> 6)) as usize]
        } else {
            b'='
        };
        line[pos + 3] = if rem > 2 {
            B64[(b2 & 0x3F) as usize]
        } else {
            b'='
        };
        pos += 4;
        if pos == 120 {
            let s = core::str::from_utf8(&line[..pos]).unwrap_or("");
            println!("D:{}", s);
            pos = 0;
        }
        i += 3;
    }
    if pos > 0 {
        let s = core::str::from_utf8(&line[..pos]).unwrap_or("");
        println!("D:{}", s);
    }
    println!("CLIP_FRAME_END tag={} idx={} crc32c={:08x}", tag, idx, crc);
}

/// Captures REAL live OV5647 multi-frame wall-tag clips (`8 x 320x240 BTC4` AND `4 x 640x480 BTC4`,
/// zero synthetic pixels!), verifies Eidos `AprilTag16h5` detections on the decoded `BTC4` frames
/// right on the P4, and dumps CRC-32C-checked base64 payloads over UART0.
#[cfg(feature = "clip-capture")]
pub fn run_ov5647_clip_capture<I: EhI2c, C: Clock>(
    cam: &mut Ov5647<I>,
    csi: &mut MipiCsiRx<'_>,
    clock: &C,
    dual_exec: &DualCoreExecutor<'_>,
    csi_buf: &mut [u8],
) {
    println!("=== OV5647 REAL MULTI-FRAME WALL-TAG CLIP CAPTURE (ZERO SYNTHETIC PIXELS) ===");
    let _ = cam.set_frame_rate_hz_x10(300);
    let _ = cam.set_manual_controls(true, true);
    let _ = cam.set_exposure_us(31_000);
    let _ = cam.set_gain_q8(8192);

    // Warm up 6 frames so 30 FPS / 31 ms exposure stabilizes cleanly.
    for _ in 0..6 {
        let _ = csi.capture_full_frame(clock, csi_buf, 400_000);
        csi.stop();
    }

    const W_480P: usize = 640;
    const H_480P: usize = 480;
    const W_QVGA: usize = 320;
    const H_QVGA: usize = 240;
    const QVGA_BTC_BYTES: usize = Btc4x4::encoded_size(W_QVGA, H_QVGA); // 19,200 B
    const VGA_BTC_BYTES: usize = Btc4x4::encoded_size(W_480P, H_480P); // 76,800 B
    const QVGA_FRAMES: usize = 8;
    const VGA_FRAMES: usize = 4;

    let mut qvga_clip = vec![0u8; QVGA_BTC_BYTES * QVGA_FRAMES];
    let mut vga_clip = vec![0u8; VGA_BTC_BYTES * VGA_FRAMES];
    let mut luma_480p = vec![0u8; W_480P * H_480P];
    let mut dec_qvga = vec![0u8; W_QVGA * H_QVGA];
    let mut dec_vga = vec![0u8; W_480P * H_480P];

    // Capture 8 consecutive real live frames back-to-back (~267 ms real time).
    for fi in 0..QVGA_FRAMES {
        let _ = csi.capture_full_frame(clock, csi_buf, 400_000);
        csi.stop();
        cache_invalidate_psram(csi_buf);

        let dst_q = &mut qvga_clip[fi * QVGA_BTC_BYTES..(fi + 1) * QVGA_BTC_BYTES];
        bayer8_to_btc4x4_half_band(
            csi_buf,
            W_480P,
            W_QVGA,
            H_QVGA,
            dst_q,
            Btc4x4::row_bytes(W_QVGA),
            0..Btc4x4::blocks_y(H_QVGA),
        );

        if fi < VGA_FRAMES {
            let raw_ref: &[u8] = csi_buf;
            dual_exec.run_bands_mut(H_480P, W_480P, &mut luma_480p, |_w, rows, dst_band| {
                bayer8_full_luma_band(raw_ref, W_480P, dst_band, W_480P, W_480P, H_480P, rows);
            });
            let dst_v = &mut vga_clip[fi * VGA_BTC_BYTES..(fi + 1) * VGA_BTC_BYTES];
            encode_r8_btc4x4_band(
                &luma_480p,
                W_480P,
                W_480P,
                H_480P,
                dst_v,
                Btc4x4::row_bytes(W_480P),
                0..Btc4x4::blocks_y(H_480P),
            );
        }
    }

    // Verify Eidos AprilTag16h5 on the decoded BTC4 frames and dump over UART0.
    let mut tracker_q = TrackedTagDetector::new_fast(&DICT_APRILTAG_16H5);
    let mut tag_out = TrackedTagOutput::default();
    println!(
        "CLIP_SET_BEGIN name=ov5647_wall_qvga_btc4 width={} height={} fourcc=BTC4 frames={} fps_x10=300 frame_bytes={}",
        W_QVGA, H_QVGA, QVGA_FRAMES, QVGA_BTC_BYTES
    );
    for fi in 0..QVGA_FRAMES {
        let blk = &qvga_clip[fi * QVGA_BTC_BYTES..(fi + 1) * QVGA_BTC_BYTES];
        decode_r8_btc4x4_band(
            blk,
            Btc4x4::row_bytes(W_QVGA),
            W_QVGA,
            H_QVGA,
            &mut dec_qvga,
            W_QVGA,
            0..Btc4x4::blocks_y(H_QVGA),
        );
        let q_ptr = dec_qvga.as_mut_ptr();
        let q_len = dec_qvga.len();
        let frame = frame_in_memory(
            FourCc::R8,
            W_QVGA as u32,
            H_QVGA as u32,
            StaticMutMemory::new(unsafe { core::slice::from_raw_parts_mut(q_ptr, q_len) }),
        )
        .expect("qvga frame");
        let _ = tracker_q.apply_frame_into_with_executor(&frame, &mut tag_out, dual_exec);
        let mut ids = [0u32; 6];
        let n = tag_out.validated.kept.items.len().min(6);
        for (i, d) in tag_out.validated.kept.items.iter().take(n).enumerate() {
            ids[i] = d.id;
        }
        dump_base64_frame("qvga", fi, blk, &ids[..n]);
    }
    println!("CLIP_SET_END name=ov5647_wall_qvga_btc4");

    let mut tracker_v = TrackedTagDetector::new_fast(&DICT_APRILTAG_16H5);
    println!(
        "CLIP_SET_BEGIN name=ov5647_wall_480p_btc4 width={} height={} fourcc=BTC4 frames={} fps_x10=300 frame_bytes={}",
        W_480P, H_480P, VGA_FRAMES, VGA_BTC_BYTES
    );
    for fi in 0..VGA_FRAMES {
        let blk = &vga_clip[fi * VGA_BTC_BYTES..(fi + 1) * VGA_BTC_BYTES];
        decode_r8_btc4x4_band(
            blk,
            Btc4x4::row_bytes(W_480P),
            W_480P,
            H_480P,
            &mut dec_vga,
            W_480P,
            0..Btc4x4::blocks_y(H_480P),
        );
        let v_ptr = dec_vga.as_mut_ptr();
        let v_len = dec_vga.len();
        let frame = frame_in_memory(
            FourCc::R8,
            W_480P as u32,
            H_480P as u32,
            StaticMutMemory::new(unsafe { core::slice::from_raw_parts_mut(v_ptr, v_len) }),
        )
        .expect("vga frame");
        let _ = tracker_v.apply_frame_into_with_executor(&frame, &mut tag_out, dual_exec);
        let mut ids = [0u32; 6];
        let n = tag_out.validated.kept.items.len().min(6);
        for (i, d) in tag_out.validated.kept.items.iter().take(n).enumerate() {
            ids[i] = d.id;
        }
        dump_base64_frame("480p", fi, blk, &ids[..n]);
    }
    println!("CLIP_SET_END name=ov5647_wall_480p_btc4");
    println!("=== OV5647 CLIP CAPTURE COMPLETE ===");
}
