//! Real-Silicon ESP32-P4 CV Benchmark Suite:
//! - Part 2A: Stereo Disparity / Depth Mapping (`eidos-depth::{StereoBm, StereoSgbm}` +
//!            L2-tiled 5x5 SAD across `1C/2C` x `Scalar/PIE-128`).
//! - Part 2B: Feature Detection, Tracking & 3D Sparse/Dense Mapping (`eidos-features::{FastDetector,
//!            GoodFeatures, Orb, BruteForceMatcher}`, `eidos-motion::SparseLucasKanade`,
//!            Linear DLT 3D Triangulation, `eidos-reconstruction::{TsdfVolume, TsdfIntegrator}`).
//! - Part 3:  Multi-Camera Concurrent ArUco / AprilTag Capacity (`N = 1, 2, 3, 4` independent
//!            `TrackedTagDetector` instances at `320x240`, `640x480`, `1280x720`, `16h5` & `36h11`,
//!            `1C`, `2C-BandPar`, and `2C-CamPar`).
//!
//! All latency tables report `AVG / P50 / P90 / P99 / MAX` (strictly omitting `min`).

use alloc::{boxed::Box, vec, vec::Vec};
use core::cell::UnsafeCell;

use eidos_aruco::{
    ArucoDictionary,
    dictionaries::{DICT_APRILTAG_16H5, DICT_APRILTAG_36H11},
};
use eidos_calibration::{
    CameraCalibration, CameraIntrinsics, DistortionCoefficients, LensModel, RotationMatrix3,
    Se3Transform, Translation3,
};
use eidos_depth::{BmPreFilter, SgbmMode, StereoBm, StereoBmConfig, StereoSgbm, StereoSgbmConfig};
use eidos_detectors::aruco::{
    TrackedTagConfig, TrackedTagDetector, TrackedTagOutput, TrackedTagStages,
};
use eidos_features::{
    BinaryDescriptors, BruteForceMatcher, FastConfig, FastDetector, FastType, GoodFeatures,
    GoodFeaturesConfig, KnnMatches, Orb, OrbConfig, ratio_test,
};
use eidos_frame::{BorrowedLuma, StaticMutMemory, frame_in_memory};
use eidos_motion::{
    MotionPoint, SparseFlowObservation, SparseFlowStatus, SparseLucasKanade, SparseLucasKanadeArgs,
    SparseLucasKanadeConfig,
};
use eidos_reconstruction::{
    CloudConfig, DepthImage, ExtractionConfig, IntegrationConfig, MeshExtractor, PointCloud,
    TriangleMesh, TsdfConfig, TsdfIntegrator, TsdfVolume, extract_surface_points,
};
use esp_alloc::MemoryCapability;
use esp_println::println;
use helios_mcu::{Clock, esp::EspClock};
use styx_format::FourCc;

use crate::{dual_core::BenchDualCore, pie_stereo::stereo_sad_5x5};

/// Returns `(internal_l2_free_bytes, external_psram_free_bytes)` for exact L2MEM vs PSRAM
/// allocation accounting on ESP32-P4.
#[inline]
fn heap_caps_free() -> (usize, usize) {
    (
        esp_alloc::HEAP.free_caps(MemoryCapability::Internal.into()),
        esp_alloc::HEAP.free_caps(MemoryCapability::External.into()),
    )
}

/// Helper to compute `AVG / P50 / P90 / P99 / MAX` in microseconds (strictly omitting `min`).
pub struct LatencyStats {
    pub avg_us: u64,
    pub p50_us: u64,
    pub p90_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
    pub fps_x100: u64,
}

pub fn summarize_us(samples: &mut [u64]) -> LatencyStats {
    assert!(!samples.is_empty());
    samples.sort_unstable();
    let n = samples.len();
    let sum: u64 = samples.iter().copied().sum();
    let avg_us = sum / n as u64;
    let p50_us = samples[(n * 50) / 100];
    let p90_us = samples[((n - 1) * 90) / 100];
    let p99_us = samples[((n - 1) * 99) / 100];
    let max_us = samples[n - 1];
    let fps_x100 = if avg_us > 0 { 100_000_000 / avg_us } else { 0 };
    LatencyStats {
        avg_us,
        p50_us,
        p90_us,
        p99_us,
        max_us,
        fps_x100,
    }
}

pub fn print_stat_line(label: &str, st: &LatencyStats, extra: &str) {
    println!(
        "[BENCH] {:<42} | FPS={:>3}.{:02} | AVG={:>3}.{:02}ms P50={:>3}.{:02}ms P90={:>3}.{:02}ms P99={:>3}.{:02}ms MAX={:>3}.{:02}ms | {}",
        label,
        st.fps_x100 / 100,
        st.fps_x100 % 100,
        st.avg_us / 1000,
        (st.avg_us % 1000) / 10,
        st.p50_us / 1000,
        (st.p50_us % 1000) / 10,
        st.p90_us / 1000,
        (st.p90_us % 1000) / 10,
        st.p99_us / 1000,
        (st.p99_us % 1000) / 10,
        st.max_us / 1000,
        (st.max_us % 1000) / 10,
        extra
    );
}

#[inline]
fn luma_view(data: &[u8], w: usize, h: usize) -> BorrowedLuma<'_> {
    BorrowedLuma::new(FourCc::R8, data, w as u32, h as u32, w).unwrap()
}

/// Splits a side-by-side `YUY2` stereo frame (`(2*w) x h`, 2 bytes/px) into separate `w x h`
/// Gray8 `left` and `right` images (extracting the `Y` byte at even offsets).
pub fn split_sbs_yuy2_to_lr(yuy2: &[u8], w: usize, h: usize, left: &mut [u8], right: &mut [u8]) {
    let sbs_row_bytes = (w * 2) * 2;
    for y in 0..h {
        let src = &yuy2[y * sbs_row_bytes..(y + 1) * sbs_row_bytes];
        let l_dst = &mut left[y * w..(y + 1) * w];
        let r_dst = &mut right[y * w..(y + 1) * w];
        let right_off = w * 2;
        for x in 0..w {
            l_dst[x] = src[x * 2];
            r_dst[x] = src[right_off + x * 2];
        }
    }
}

/// 2x2 box downsample of a Gray8 image (`w x h` -> `(w/2) x (h/2)`).
pub fn downsample_2x2_gray(src: &[u8], w: usize, h: usize, dst: &mut [u8]) {
    let dw = w / 2;
    let dh = h / 2;
    for y in 0..dh {
        let r0 = &src[(y * 2) * w..(y * 2 + 1) * w];
        let r1 = &src[(y * 2 + 1) * w..(y * 2 + 2) * w];
        let out = &mut dst[y * dw..(y + 1) * dw];
        for x in 0..dw {
            let s = u16::from(r0[x * 2])
                + u16::from(r0[x * 2 + 1])
                + u16::from(r1[x * 2])
                + u16::from(r1[x * 2 + 1]);
            out[x] = ((s + 2) >> 2) as u8;
        }
    }
}

fn disp_valid_pct(disp_q4: &[i16]) -> (u32, i32) {
    let mut valid = 0u64;
    let mut sum_d = 0i64;
    for &v in disp_q4 {
        if v >= 0 {
            valid += 1;
            sum_d += i64::from(v);
        }
    }
    let pct_x10 = if !disp_q4.is_empty() {
        ((valid * 1000) / disp_q4.len() as u64) as u32
    } else {
        0
    };
    let mean_d_q4 = if valid > 0 {
        (sum_d / valid as i64) as i32
    } else {
        0
    };
    (pct_x10, mean_d_q4)
}

/// Part 2A: Stereo Disparity / Depth Mapping benchmark on real LIVE USB stereo frames.
pub fn run_stereo_benchmarks(
    left_320: &[u8],
    right_320: &[u8],
    left_640: &[u8],
    right_640: &[u8],
    dual: &BenchDualCore,
    pie_ok: bool,
) {
    println!("================================================================");
    println!("PART 2A: STEREO DISPARITY / DEPTH MAPPING ON ESP32-P4 (400 MHz)");
    println!("================================================================");

    let mut left_160 = vec![0u8; 160 * 120];
    let mut right_160 = vec![0u8; 160 * 120];
    downsample_2x2_gray(left_320, 320, 240, &mut left_160);
    downsample_2x2_gray(right_320, 320, 240, &mut right_160);

    let clk = EspClock;

    // 1. Upstream eidos-depth::StereoBm at 160x120 (D=32), 320x240 (D=32 & D=64), 640x480 (D=64)
    for &(label, w, h, ndisp, iters, left, right) in &[
        (
            "eidos StereoBm 160x120 D=32 (1C)",
            160usize,
            120usize,
            32usize,
            15usize,
            left_160.as_slice(),
            right_160.as_slice(),
        ),
        (
            "eidos StereoBm 320x240 D=32 (1C)",
            320,
            240,
            32,
            10,
            left_320,
            right_320,
        ),
        (
            "eidos StereoBm 320x240 D=64 (1C)",
            320,
            240,
            64,
            6,
            left_320,
            right_320,
        ),
        (
            "eidos StereoBm 640x480 D=64 (1C)",
            640,
            480,
            64,
            3,
            left_640,
            right_640,
        ),
    ] {
        let cfg = StereoBmConfig {
            min_disparity: 0,
            num_disparities: ndisp,
            block_size: 9,
            pre_filter: BmPreFilter::XSobel,
            texture_threshold: 10,
            uniqueness_ratio: 10,
            ..StereoBmConfig::default()
        };
        let heap_before = esp_alloc::HEAP.used();
        let mut bm = StereoBm::new(cfg);
        let mut out: Vec<i16> = Vec::new();
        bm.compute(luma_view(left, w, h), luma_view(right, w, h), &mut out)
            .unwrap();
        let heap_delta = esp_alloc::HEAP.used().saturating_sub(heap_before);
        let mut times = Vec::with_capacity(iters);
        for _ in 0..iters {
            let t0 = clk.now_us();
            bm.compute(luma_view(left, w, h), luma_view(right, w, h), &mut out)
                .unwrap();
            times.push(clk.now_us().wrapping_sub(t0));
        }
        let st = summarize_us(&mut times);
        let (vpct, md) = disp_valid_pct(&out);
        let extra = alloc::format!(
            "valid={}.{}% mean_d={}.{:02} heap=+{}KiB",
            vpct / 10,
            vpct % 10,
            md >> 4,
            ((md & 15) * 100) >> 4,
            heap_delta / 1024
        );
        print_stat_line(label, &st, &extra);
    }

    // 2. Upstream eidos-depth::StereoSgbm (5-path SGBM) at 160x120 (D=32) and 320x240 (D=32)
    for &(label, w, h, ndisp, iters, left, right) in &[
        (
            "eidos StereoSgbm 160x120 D=32 (1C)",
            160usize,
            120usize,
            32usize,
            5usize,
            left_160.as_slice(),
            right_160.as_slice(),
        ),
        (
            "eidos StereoSgbm 320x240 D=32 (1C)",
            320,
            240,
            32,
            3,
            left_320,
            right_320,
        ),
    ] {
        let cfg = StereoSgbmConfig {
            min_disparity: 0,
            num_disparities: ndisp,
            block_size: 5,
            mode: SgbmMode::Sgbm,
            ..StereoSgbmConfig::default()
        };
        let heap_before = esp_alloc::HEAP.used();
        let mut sgbm = StereoSgbm::new(cfg);
        let mut out: Vec<i16> = Vec::new();
        sgbm.compute(luma_view(left, w, h), luma_view(right, w, h), &mut out)
            .unwrap();
        let heap_delta = esp_alloc::HEAP.used().saturating_sub(heap_before);
        let mut times = Vec::with_capacity(iters);
        for _ in 0..iters {
            let t0 = clk.now_us();
            sgbm.compute(luma_view(left, w, h), luma_view(right, w, h), &mut out)
                .unwrap();
            times.push(clk.now_us().wrapping_sub(t0));
        }
        let st = summarize_us(&mut times);
        let (vpct, md) = disp_valid_pct(&out);
        let extra = alloc::format!(
            "valid={}.{}% mean_d={}.{:02} heap=+{}KiB",
            vpct / 10,
            vpct % 10,
            md >> 4,
            ((md & 15) * 100) >> 4,
            heap_delta / 1024
        );
        print_stat_line(label, &st, &extra);
    }

    // 3. P4 L2-Tiled Separable 5x5 SAD: 1C Scalar vs 2C Scalar vs 1C PIE-128 vs 2C PIE-128
    let configs: &[(&str, usize, usize, usize, usize, &[u8], &[u8])] = &[
        ("160x120 D=32", 160, 120, 32, 15, &left_160, &right_160),
        ("320x240 D=32", 320, 240, 32, 10, left_320, right_320),
        ("320x240 D=64", 320, 240, 64, 6, left_320, right_320),
        ("640x480 D=64", 640, 480, 64, 3, left_640, right_640),
    ];
    for &(res_tag, w, h, ndisp, iters, left, right) in configs {
        let mut disp = vec![0i16; w * h];
        let mut ref_disp: Vec<i16> = Vec::new();
        let modes: &[(&str, bool, bool)] = if pie_ok {
            &[
                ("1C-Scalar", false, false),
                ("2C-Scalar", true, false),
                ("1C-PIE128", false, true),
                ("2C-PIE128", true, true),
            ]
        } else {
            &[("1C-Scalar", false, false), ("2C-Scalar", true, false)]
        };
        for &(mtag, use_2c, use_pie) in modes {
            let exec = if use_2c { Some(dual) } else { None };
            stereo_sad_5x5(left, right, w, h, ndisp, use_pie, exec, &mut disp);
            let mut times = Vec::with_capacity(iters);
            for _ in 0..iters {
                let t0 = clk.now_us();
                stereo_sad_5x5(left, right, w, h, ndisp, use_pie, exec, &mut disp);
                times.push(clk.now_us().wrapping_sub(t0));
            }
            let st = summarize_us(&mut times);
            let (vpct, md) = disp_valid_pct(&disp);
            let parity_str = if !use_2c && !use_pie {
                ref_disp = disp.clone();
                alloc::string::String::from("ref")
            } else if ref_disp.len() == disp.len() {
                let mut diff_sum = 0u64;
                let mut valid_n = 0u64;
                let mut within_1px = 0u64;
                for (&a, &b) in ref_disp.iter().zip(disp.iter()) {
                    if a >= 0 && b >= 0 {
                        let d = (i32::from(a) - i32::from(b)).unsigned_abs() as u64;
                        diff_sum += d;
                        valid_n += 1;
                        if d <= 16 {
                            within_1px += 1;
                        }
                    }
                }
                let mad_x100 = if valid_n > 0 {
                    (diff_sum * 100) / (valid_n * 16)
                } else {
                    0
                };
                let agree_x10 = if valid_n > 0 {
                    (within_1px * 1000) / valid_n
                } else {
                    0
                };
                alloc::format!(
                    "MAD={}.{:02}px <=1px={}.{}%",
                    mad_x100 / 100,
                    mad_x100 % 100,
                    agree_x10 / 10,
                    agree_x10 % 10
                )
            } else {
                alloc::string::String::new()
            };
            let label = alloc::format!("P4 SAD5x5 {} ({})", res_tag, mtag);
            let extra = alloc::format!(
                "valid={}.{}% mean_d={}.{:02} {}",
                vpct / 10,
                vpct % 10,
                md >> 4,
                ((md & 15) * 100) >> 4,
                parity_str
            );
            print_stat_line(&label, &st, &extra);
        }
    }
}

/// Camera pose (`R`: row-major 3x3 camera-to-world, `t`: world position `[x, y, z]`).
#[derive(Clone, Copy)]
pub struct CamPoseF32 {
    pub r: [[f32; 3]; 3],
    pub t: [f32; 3],
}

#[allow(clippy::too_many_arguments)]
fn triangulate_midpoint(
    u0: f32,
    v0: f32,
    p0: &CamPoseF32,
    u1: f32,
    v1: f32,
    p1: &CamPoseF32,
    fx: f32,
    fy: f32,
    cx: f32,
    cy: f32,
) -> Option<([f32; 3], f32)> {
    let r0c = [(u0 - cx) / fx, (v0 - cy) / fy, 1.0f32];
    let r1c = [(u1 - cx) / fx, (v1 - cy) / fy, 1.0f32];

    let rot = |r: &[[f32; 3]; 3], v: [f32; 3]| -> [f32; 3] {
        [
            r[0][0] * v[0] + r[0][1] * v[1] + r[0][2] * v[2],
            r[1][0] * v[0] + r[1][1] * v[1] + r[1][2] * v[2],
            r[2][0] * v[0] + r[2][1] * v[1] + r[2][2] * v[2],
        ]
    };
    let norm = |v: [f32; 3]| -> [f32; 3] {
        let len2 = v[0] * v[0] + v[1] * v[1] + v[2] * v[2];
        let inv = 1.0 / sqrt_f32(len2.max(1e-12));
        [v[0] * inv, v[1] * inv, v[2] * inv]
    };

    let d0 = norm(rot(&p0.r, r0c));
    let d1 = norm(rot(&p1.r, r1c));
    let w0 = [p0.t[0] - p1.t[0], p0.t[1] - p1.t[1], p0.t[2] - p1.t[2]];

    let b = d0[0] * d1[0] + d0[1] * d1[1] + d0[2] * d1[2];
    let denom = 1.0 - b * b;
    if denom < 1e-5 {
        return None;
    }
    let d0w = d0[0] * w0[0] + d0[1] * w0[1] + d0[2] * w0[2];
    let d1w = d1[0] * w0[0] + d1[1] * w0[1] + d1[2] * w0[2];

    let s0 = (b * d1w - d0w) / denom;
    let s1 = (d1w - b * d0w) / denom;
    if s0 <= 0.1 || s1 <= 0.1 || s0 > 30.0 || s1 > 30.0 {
        return None;
    }

    let xw = [
        0.5 * ((p0.t[0] + s0 * d0[0]) + (p1.t[0] + s1 * d1[0])),
        0.5 * ((p0.t[1] + s0 * d0[1]) + (p1.t[1] + s1 * d1[1])),
        0.5 * ((p0.t[2] + s0 * d0[2]) + (p1.t[2] + s1 * d1[2])),
    ];

    let diff = [xw[0] - p1.t[0], xw[1] - p1.t[1], xw[2] - p1.t[2]];
    let xc = p1.r[0][0] * diff[0] + p1.r[1][0] * diff[1] + p1.r[2][0] * diff[2];
    let yc = p1.r[0][1] * diff[0] + p1.r[1][1] * diff[1] + p1.r[2][1] * diff[2];
    let zc = p1.r[0][2] * diff[0] + p1.r[1][2] * diff[1] + p1.r[2][2] * diff[2];
    if zc <= 0.05 {
        return None;
    }
    let pu = fx * (xc / zc) + cx;
    let pv = fy * (yc / zc) + cy;
    let err = sqrt_f32((pu - u1) * (pu - u1) + (pv - v1) * (pv - v1));
    Some((xw, err))
}

#[inline]
fn sqrt_f32(x: f32) -> f32 {
    if x <= 0.0 {
        return 0.0;
    }
    let out: f32;
    unsafe {
        core::arch::asm!(
            "fsqrt.s {out}, {inp}",
            out = out(freg) out,
            inp = in(freg) x,
            options(pure, nomem, nostack)
        );
    }
    out
}

/// Part 2B: Feature Detection, Optical Flow Tracking, Sparse 3D Triangulation & Dense TSDF Mapping
/// on real consecutive `synth-room` frames (with exact `gt_poses` & `gt_depth`)!
#[allow(clippy::too_many_arguments)]
pub fn run_feature_and_3d_benchmarks(
    frames_320: &[&[u8]],
    frames_640: &[&[u8]],
    poses: &[CamPoseF32],
    depths_160: &[&[f32]],
    fx_320: f32,
    fy_320: f32,
    cx_320: f32,
    cy_320: f32,
    dual: &BenchDualCore,
) {
    println!("================================================================");
    println!("PART 2B: FEATURE DETECTION, TRACKING & 3D MAPPING ON ESP32-P4");
    println!("================================================================");
    let clk = EspClock;

    // --- 1. FAST 9/16 (1C & 2C BandExecutor) at 320x240 and 640x480 ---
    for &(res_tag, w, h, f_slice, iters) in &[
        ("320x240", 320usize, 240usize, frames_320, 30usize),
        ("640x480", 640, 480, frames_640, 15),
    ] {
        if f_slice.is_empty() {
            continue;
        }
        let img = luma_view(f_slice[0], w, h);
        let heap0 = esp_alloc::HEAP.used();
        let mut fast = FastDetector::new(FastConfig {
            threshold: 20,
            nonmax_suppression: true,
            kind: FastType::Type9_16,
        });
        let mut kps = Vec::new();
        fast.detect(img, &mut kps).unwrap();
        let heap_d = esp_alloc::HEAP.used().saturating_sub(heap0);

        let mut t1 = Vec::with_capacity(iters);
        for i in 0..iters {
            let im = luma_view(f_slice[i % f_slice.len()], w, h);
            let t0 = clk.now_us();
            fast.detect(im, &mut kps).unwrap();
            t1.push(clk.now_us().wrapping_sub(t0));
        }
        let st1 = summarize_us(&mut t1);
        print_stat_line(
            &alloc::format!("eidos FAST-9/16 {} (1C)", res_tag),
            &st1,
            &alloc::format!("kps={} heap=+{}KiB", kps.len(), heap_d / 1024),
        );

        let mut t2 = Vec::with_capacity(iters);
        for i in 0..iters {
            let im = luma_view(f_slice[i % f_slice.len()], w, h);
            let t0 = clk.now_us();
            fast.detect_with_executor(&im, dual, &mut kps).unwrap();
            t2.push(clk.now_us().wrapping_sub(t0));
        }
        let st2 = summarize_us(&mut t2);
        print_stat_line(
            &alloc::format!("eidos FAST-9/16 {} (2C BandExec)", res_tag),
            &st2,
            &alloc::format!("kps={}", kps.len()),
        );
    }

    // --- 2. GoodFeatures (Shi-Tomasi & Harris) at 320x240 and 640x480 (1C + 2C stereo) ---
    for &(res_tag, w, h, f_slice, iters) in &[
        ("320x240", 320usize, 240usize, frames_320, 15usize),
        ("640x480", 640, 480, frames_640, 6),
    ] {
        if f_slice.is_empty() {
            continue;
        }
        for &(use_harris, name) in &[(false, "Shi-Tomasi"), (true, "Harris")] {
            let (l2_0, ps_0) = heap_caps_free();
            let mut gftt = GoodFeatures::new(GoodFeaturesConfig {
                max_corners: 200,
                quality_level: 0.01,
                min_distance: 8.0,
                block_size: 3,
                use_harris,
                harris_k: 0.04,
            });
            let mut kps = Vec::new();
            let im0 = luma_view(f_slice[0], w, h);
            gftt.detect(im0, &mut kps).unwrap();
            let (l2_1, ps_1) = heap_caps_free();
            let l2_d = l2_0.saturating_sub(l2_1);
            let ps_d = ps_0.saturating_sub(ps_1);
            let mut times = Vec::with_capacity(iters);
            for i in 0..iters {
                let im = luma_view(f_slice[i % f_slice.len()], w, h);
                let t0 = clk.now_us();
                gftt.detect(im, &mut kps).unwrap();
                times.push(clk.now_us().wrapping_sub(t0));
            }
            let st = summarize_us(&mut times);
            print_stat_line(
                &alloc::format!("eidos GFTT {} {} (1C)", name, res_tag),
                &st,
                &alloc::format!(
                    "kps={} L2=+{}KiB PSRAM=+{}KiB",
                    kps.len(),
                    l2_d / 1024,
                    ps_d / 1024
                ),
            );

            // Dual-core stereo GFTT Shi-Tomasi at 320x240 (2 frames in parallel!)
            if !use_harris && res_tag == "320x240" && f_slice.len() >= 2 {
                let mut gftt_r = GoodFeatures::new(GoodFeaturesConfig {
                    max_corners: 200,
                    quality_level: 0.01,
                    min_distance: 8.0,
                    block_size: 3,
                    use_harris: false,
                    harris_k: 0.04,
                });
                let mut kps_l = Vec::new();
                let mut kps_r = Vec::new();
                let f0 = f_slice[0];
                let f1 = f_slice[1];
                gftt.detect(luma_view(f0, w, h), &mut kps_l).unwrap();
                gftt_r.detect(luma_view(f1, w, h), &mut kps_r).unwrap();
                let gftt_r_p = SyncPtr(&mut gftt_r as *mut GoodFeatures);
                let kps_r_p = SyncPtr(&mut kps_r as *mut Vec<_>);
                let mut t2 = Vec::with_capacity(iters);
                for _ in 0..iters {
                    let t0 = clk.now_us();
                    dual.run_both_cores(
                        || {
                            gftt.detect(luma_view(f0, w, h), &mut kps_l).unwrap();
                        },
                        || {
                            let g = unsafe { gftt_r_p.as_mut() };
                            let k = unsafe { kps_r_p.as_mut() };
                            g.detect(luma_view(f1, w, h), k).unwrap();
                        },
                    );
                    t2.push(clk.now_us().wrapping_sub(t0));
                }
                let st2 = summarize_us(&mut t2);
                let agg_fps = st2.fps_x100 * 2;
                print_stat_line(
                    "eidos GFTT Shi-Tomasi 320x240 2cam (2C)",
                    &st2,
                    &alloc::format!(
                        "agg={}.{:02}fps kps={}+{}",
                        agg_fps / 100,
                        agg_fps % 100,
                        kps_l.len(),
                        kps_r.len()
                    ),
                );
            }
        }
    }

    // --- 3. ORB (Pyramid + Oriented FAST + 256-bit BRIEF) + BruteForceMatcher + Ratio Test ---
    for &(res_tag, w, h, f_slice, n_feat, iters) in &[
        ("320x240", 320usize, 240usize, frames_320, 250u32, 10usize),
        ("640x480", 640, 480, frames_640, 250, 5),
        ("640x480", 640, 480, frames_640, 500, 5),
    ] {
        if f_slice.len() < 2 {
            continue;
        }
        let heap0 = esp_alloc::HEAP.used();
        let mut orb = Orb::new(OrbConfig {
            n_features: n_feat,
            n_levels: 4,
            fast_threshold: 18,
            ..OrbConfig::default()
        });
        let mut kps0 = Vec::new();
        let mut desc0 = BinaryDescriptors::default();
        let mut kps1 = Vec::new();
        let mut desc1 = BinaryDescriptors::default();
        let im0 = luma_view(f_slice[0], w, h);
        orb.detect_and_compute(im0, &mut kps0, &mut desc0).unwrap();
        let heap_d = esp_alloc::HEAP.used().saturating_sub(heap0);
        orb.detect_and_compute(luma_view(f_slice[1], w, h), &mut kps1, &mut desc1)
            .unwrap();

        let mut times = Vec::with_capacity(iters);
        for i in 0..iters {
            let im = luma_view(f_slice[i % f_slice.len()], w, h);
            let t0 = clk.now_us();
            orb.detect_and_compute(im, &mut kps1, &mut desc1).unwrap();
            times.push(clk.now_us().wrapping_sub(t0));
        }
        let st = summarize_us(&mut times);
        print_stat_line(
            &alloc::format!("eidos ORB(n={},4lv) {} (1C)", n_feat, res_tag),
            &st,
            &alloc::format!("kps={} heap=+{}KiB", kps1.len(), heap_d / 1024),
        );

        // Dual-core stereo pair ORB (2 frames in parallel across Core 0 & Core 1!)
        if res_tag == "320x240" && n_feat == 250 {
            let mut orb_r = Orb::new(OrbConfig {
                n_features: n_feat,
                n_levels: 4,
                fast_threshold: 18,
                ..OrbConfig::default()
            });
            let mut kps_l = Vec::new();
            let mut desc_l = BinaryDescriptors::default();
            let mut kps_r = Vec::new();
            let mut desc_r = BinaryDescriptors::default();
            let f0_slice = f_slice[0];
            let f1_slice = f_slice[1];
            orb.detect_and_compute(luma_view(f0_slice, w, h), &mut kps_l, &mut desc_l)
                .unwrap();
            orb_r
                .detect_and_compute(luma_view(f1_slice, w, h), &mut kps_r, &mut desc_r)
                .unwrap();
            let orb_r_ptr = SyncPtr(&mut orb_r as *mut Orb);
            let kps_r_ptr = SyncPtr(&mut kps_r as *mut Vec<_>);
            let desc_r_ptr = SyncPtr(&mut desc_r as *mut BinaryDescriptors);
            let mut t2 = Vec::with_capacity(iters);
            for _ in 0..iters {
                let t0 = clk.now_us();
                dual.run_both_cores(
                    || {
                        orb.detect_and_compute(luma_view(f0_slice, w, h), &mut kps_l, &mut desc_l)
                            .unwrap();
                    },
                    || {
                        let o = unsafe { orb_r_ptr.as_mut() };
                        let k = unsafe { kps_r_ptr.as_mut() };
                        let d = unsafe { desc_r_ptr.as_mut() };
                        o.detect_and_compute(luma_view(f1_slice, w, h), k, d)
                            .unwrap();
                    },
                );
                t2.push(clk.now_us().wrapping_sub(t0));
            }
            let st2 = summarize_us(&mut t2);
            let agg_fps = st2.fps_x100 * 2;
            print_stat_line(
                "eidos ORB(n=250,4lv) 320x240 2cam (2C)",
                &st2,
                &alloc::format!(
                    "agg={}.{:02}fps kps={}+{}",
                    agg_fps / 100,
                    agg_fps % 100,
                    kps_l.len(),
                    kps_r.len()
                ),
            );
        }

        orb.detect_and_compute(luma_view(f_slice[1], w, h), &mut kps1, &mut desc1)
            .unwrap();
        let mut matcher = BruteForceMatcher::new(false);
        let mut knn = KnnMatches::default();
        let mut good = Vec::new();
        let mut m_times = Vec::with_capacity(15);
        for _ in 0..15 {
            let t0 = clk.now_us();
            matcher
                .knn_match_hamming(&desc0, &desc1, 2, &mut knn)
                .unwrap();
            ratio_test(&knn, 0.75, &mut good);
            m_times.push(clk.now_us().wrapping_sub(t0));
        }
        let stm = summarize_us(&mut m_times);
        print_stat_line(
            &alloc::format!("eidos BF-Hamming+Ratio {} n={}", res_tag, n_feat),
            &stm,
            &alloc::format!("q={} t={} good={}", kps0.len(), kps1.len(), good.len()),
        );
    }

    // --- 4. Pyramidal Sparse Lucas-Kanade Optical Flow + 3D Sparse DLT Triangulation ---
    for &(res_tag, w, h, f_slice, n_pts, iters, scale) in &[
        (
            "320x240", 320usize, 240usize, frames_320, 100u32, 15usize, 1.0f32,
        ),
        ("320x240", 320, 240, frames_320, 200, 10, 1.0),
        ("640x480", 640, 480, frames_640, 100, 8, 2.0),
    ] {
        if f_slice.len() < 2 {
            continue;
        }
        let mut gftt = GoodFeatures::new(GoodFeaturesConfig {
            max_corners: n_pts,
            quality_level: 0.01,
            min_distance: 8.0,
            block_size: 3,
            use_harris: false,
            harris_k: 0.04,
        });
        let mut kps = Vec::new();
        gftt.detect(luma_view(f_slice[0], w, h), &mut kps).unwrap();
        let pts: Vec<MotionPoint> = kps.iter().map(|k| MotionPoint { x: k.x, y: k.y }).collect();

        let mut buf0 = f_slice[0].to_vec();
        let mut buf1 = f_slice[1].to_vec();
        let s0: &'static mut [u8] =
            unsafe { core::slice::from_raw_parts_mut(buf0.as_mut_ptr(), buf0.len()) };
        let s1: &'static mut [u8] =
            unsafe { core::slice::from_raw_parts_mut(buf1.as_mut_ptr(), buf1.len()) };
        let fr0 =
            frame_in_memory(FourCc::R8, w as u32, h as u32, StaticMutMemory::new(s0)).unwrap();
        let fr1 =
            frame_in_memory(FourCc::R8, w as u32, h as u32, StaticMutMemory::new(s1)).unwrap();

        let heap0 = esp_alloc::HEAP.used();
        let mut lk = SparseLucasKanade::new(SparseLucasKanadeConfig::opencv(15, 3, 20, 0.03, 1e-4));
        let mut obs: Vec<SparseFlowObservation> = Vec::with_capacity(pts.len());
        lk.track_into(
            SparseLucasKanadeArgs {
                prev: (&fr0).into(),
                current: (&fr1).into(),
                points: &pts,
            },
            &mut obs,
        )
        .unwrap();
        let heap_d = esp_alloc::HEAP.used().saturating_sub(heap0);
        let tracked = obs
            .iter()
            .filter(|o| o.status == SparseFlowStatus::Tracked)
            .count();

        let mut times = Vec::with_capacity(iters);
        for _ in 0..iters {
            let t0 = clk.now_us();
            lk.track_into(
                SparseLucasKanadeArgs {
                    prev: (&fr0).into(),
                    current: (&fr1).into(),
                    points: &pts,
                },
                &mut obs,
            )
            .unwrap();
            times.push(clk.now_us().wrapping_sub(t0));
        }
        let st = summarize_us(&mut times);
        print_stat_line(
            &alloc::format!("eidos PyrLK(w15,3lv,{}pt) {} (1C)", pts.len(), res_tag),
            &st,
            &alloc::format!(
                "tracked={}/{} heap=+{}KiB",
                tracked,
                pts.len(),
                heap_d / 1024
            ),
        );

        // Dual-core point-split PyrLK (split feature list across Core 0 & Core 1!)
        let mid_pt = pts.len() / 2;
        if mid_pt > 0 {
            let mut lk1 =
                SparseLucasKanade::new(SparseLucasKanadeConfig::opencv(15, 3, 20, 0.03, 1e-4));
            let mut obs0: Vec<SparseFlowObservation> = Vec::with_capacity(mid_pt);
            let mut obs1: Vec<SparseFlowObservation> = Vec::with_capacity(pts.len() - mid_pt);
            let pts0 = &pts[..mid_pt];
            let pts1 = &pts[mid_pt..];
            lk.track_into(
                SparseLucasKanadeArgs {
                    prev: (&fr0).into(),
                    current: (&fr1).into(),
                    points: pts0,
                },
                &mut obs0,
            )
            .unwrap();
            lk1.track_into(
                SparseLucasKanadeArgs {
                    prev: (&fr0).into(),
                    current: (&fr1).into(),
                    points: pts1,
                },
                &mut obs1,
            )
            .unwrap();
            let lk1_p = SyncPtr(&mut lk1 as *mut SparseLucasKanade);
            let obs1_p = SyncPtr(&mut obs1 as *mut Vec<SparseFlowObservation>);
            let mut t2 = Vec::with_capacity(iters);
            for _ in 0..iters {
                let t0 = clk.now_us();
                dual.run_both_cores(
                    || {
                        lk.track_into(
                            SparseLucasKanadeArgs {
                                prev: (&fr0).into(),
                                current: (&fr1).into(),
                                points: pts0,
                            },
                            &mut obs0,
                        )
                        .unwrap();
                    },
                    || {
                        let l = unsafe { lk1_p.as_mut() };
                        let o = unsafe { obs1_p.as_mut() };
                        l.track_into(
                            SparseLucasKanadeArgs {
                                prev: (&fr0).into(),
                                current: (&fr1).into(),
                                points: pts1,
                            },
                            o,
                        )
                        .unwrap();
                    },
                );
                t2.push(clk.now_us().wrapping_sub(t0));
            }
            let st2 = summarize_us(&mut t2);
            let trk2 = obs0
                .iter()
                .chain(obs1.iter())
                .filter(|o| o.status == SparseFlowStatus::Tracked)
                .count();
            print_stat_line(
                &alloc::format!("eidos PyrLK(w15,3lv,{}pt) {} (2C)", pts.len(), res_tag),
                &st2,
                &alloc::format!("tracked={}/{}", trk2, pts.len()),
            );
        }

        // Triangulate tracked correspondences using real gt_poses[0] & gt_poses[1]!
        if poses.len() >= 2 && res_tag == "320x240" && n_pts == 200 {
            let mut tri_times = Vec::with_capacity(30);
            let mut valid_3d = 0usize;
            let mut sum_err = 0.0f32;
            for _ in 0..30 {
                let t0 = clk.now_us();
                valid_3d = 0;
                sum_err = 0.0;
                for (p, o) in pts.iter().zip(obs.iter()) {
                    if o.status != SparseFlowStatus::Tracked {
                        continue;
                    }
                    let u1 = p.x + o.flow.dx;
                    let v1 = p.y + o.flow.dy;
                    if let Some((_xw, err)) = triangulate_midpoint(
                        p.x,
                        p.y,
                        &poses[0],
                        u1,
                        v1,
                        &poses[1],
                        fx_320 * scale,
                        fy_320 * scale,
                        cx_320 * scale,
                        cy_320 * scale,
                    ) {
                        valid_3d += 1;
                        sum_err += err;
                    }
                }
                tri_times.push(clk.now_us().wrapping_sub(t0));
            }
            let stt = summarize_us(&mut tri_times);
            let mean_err_x100 = if valid_3d > 0 {
                ((sum_err / valid_3d as f32) * 100.0) as u32
            } else {
                0
            };
            print_stat_line(
                "Sparse 3D Triangulation (KLT pairs)",
                &stt,
                &alloc::format!(
                    "3d_pts={}/{} mean_reproj={}.{:02}px",
                    valid_3d,
                    tracked,
                    mean_err_x100 / 100,
                    mean_err_x100 % 100
                ),
            );
        }
    }

    // --- 5. Dense 3D TSDF Mapping (`eidos-reconstruction::TsdfVolume` + `TsdfIntegrator` + `MeshExtractor`) ---
    if !depths_160.is_empty() && poses.len() >= depths_160.len() {
        run_tsdf_benchmarks(poses, depths_160, fx_320, fy_320, cx_320, cy_320);
    }
}

#[inline(never)]
fn run_tsdf_benchmarks(
    poses: &[CamPoseF32],
    depths_160: &[&[f32]],
    fx_320: f32,
    fy_320: f32,
    cx_320: f32,
    cy_320: f32,
) {
    let clk = EspClock;
    let cal_160 = CameraCalibration {
        intrinsics: CameraIntrinsics::new(
            f64::from(fx_320) * 0.5,
            f64::from(fy_320) * 0.5,
            f64::from(cx_320) * 0.5,
            f64::from(cy_320) * 0.5,
        ),
        distortion: DistortionCoefficients::default(),
        undistort_iters: 0,
        lens_model: LensModel::Pinhole,
    };
    for &(voxel_m, trunc_m, res_tag) in &[
        (0.10f32, 0.30f32, "10cm"),
        (0.05f32, 0.15f32, "5cm"),
        (0.025f32, 0.075f32, "2.5cm"),
    ] {
        for &(compact, mode_tag) in &[(false, "Standard"), (true, "Compact8")] {
            let (l2_0, ps_0) = heap_caps_free();
            let cfg = TsdfConfig {
                voxel_size: voxel_m,
                truncation: trunc_m,
                max_weight: 64.0,
                store_grey: false,
                max_blocks: 8192,
            };
            let mut vol = if compact {
                TsdfVolume::new_compact(cfg).unwrap()
            } else {
                TsdfVolume::new(cfg).unwrap()
            };
            let mut integ = Box::new(
                TsdfIntegrator::new(IntegrationConfig {
                    min_depth: 0.2,
                    max_depth: 8.0,
                    ..IntegrationConfig::default()
                })
                .unwrap(),
            );

            let mut times = Vec::new();
            let mut total_blocks = 0usize;
            let mut peak_l2 = 0usize;
            let mut peak_ps = 0usize;
            for (fi, &d_slice) in depths_160.iter().enumerate() {
                let dimg = DepthImage::new(d_slice, 160, 120, 160).unwrap();
                let p = &poses[fi];
                let se3 = Se3Transform {
                    rotation: RotationMatrix3 {
                        m: [
                            [
                                f64::from(p.r[0][0]),
                                f64::from(p.r[0][1]),
                                f64::from(p.r[0][2]),
                            ],
                            [
                                f64::from(p.r[1][0]),
                                f64::from(p.r[1][1]),
                                f64::from(p.r[1][2]),
                            ],
                            [
                                f64::from(p.r[2][0]),
                                f64::from(p.r[2][1]),
                                f64::from(p.r[2][2]),
                            ],
                        ],
                    },
                    translation: Translation3 {
                        x: f64::from(p.t[0]),
                        y: f64::from(p.t[1]),
                        z: f64::from(p.t[2]),
                    },
                };
                let t0 = clk.now_us();
                let _rep = integ.integrate(&mut vol, &dimg, &cal_160, &se3).unwrap();
                times.push(clk.now_us().wrapping_sub(t0));
                total_blocks = vol.block_count();
                let (l2_now, ps_now) = heap_caps_free();
                peak_l2 = peak_l2.max(l2_0.saturating_sub(l2_now));
                peak_ps = peak_ps.max(ps_0.saturating_sub(ps_now));
            }
            let (l2_end, ps_end) = heap_caps_free();
            let vol_l2 = l2_0.saturating_sub(l2_end);
            let vol_ps = ps_0.saturating_sub(ps_end);
            let total_heap_b = vol_l2 + vol_ps;
            let vol_mem = vol.memory_bytes();
            let total_vox = total_blocks * 512;
            let vol_bvox_x100 = if total_vox > 0 {
                (vol_mem * 100) / total_vox
            } else {
                0
            };
            let heap_bvox_x100 = if total_vox > 0 {
                (total_heap_b * 100) / total_vox
            } else {
                0
            };
            // Projected capacity inside a 12 MiB voxel budget (16 MB PSRAM headless ESP32-P4)
            let b_per_blk = if total_blocks > 0 {
                vol_mem / total_blocks
            } else {
                4096
            }
            .max(1);
            let cap_12m_blks = (12 * 1024 * 1024) / b_per_blk;
            let cap_12m_kvox = (cap_12m_blks * 512) / 1000;
            let blk_edge_m = voxel_m * 8.0;
            let cap_m3_x10 =
                ((cap_12m_blks as f32) * blk_edge_m * blk_edge_m * blk_edge_m * 10.0) as u32;
            let st = summarize_us(&mut times);
            print_stat_line(
                &alloc::format!("eidos TSDF-Int {} {} 160x120", mode_tag, res_tag),
                &st,
                &alloc::format!(
                    "blk={} ({}k vox) vol={}B ({}.{:02}B/v) heap={}B ({}.{:02}B/v L2=+{}K PS=+{}K pkL2=+{}K pkPS=+{}K) | 12MiB~{}blk/{}kV/{}.{}m3",
                    total_blocks,
                    total_vox / 1000,
                    vol_mem,
                    vol_bvox_x100 / 100,
                    vol_bvox_x100 % 100,
                    total_heap_b,
                    heap_bvox_x100 / 100,
                    heap_bvox_x100 % 100,
                    vol_l2 / 1024,
                    vol_ps / 1024,
                    peak_l2 / 1024,
                    peak_ps / 1024,
                    cap_12m_blks,
                    cap_12m_kvox,
                    cap_m3_x10 / 10,
                    cap_m3_x10 % 10
                ),
            );

            // Drop integrator scratch before surface/mesh extraction so peak extraction RAM stays clean
            drop(integ);

            // 1. Lightweight surface point extraction (`extract_surface_points`) — fits even at 2.5cm Standard!
            let cloud_cfg = CloudConfig::default();
            let mut c_times = Vec::with_capacity(3);
            let mut pts_n = 0usize;
            let mut cloud_peak_ps = 0usize;
            for _ in 0..3 {
                let mut cloud = PointCloud::default();
                let t0 = clk.now_us();
                extract_surface_points(&vol, &cloud_cfg, &mut cloud);
                c_times.push(clk.now_us().wrapping_sub(t0));
                pts_n = cloud.len();
                let (_l2_c, ps_c) = heap_caps_free();
                cloud_peak_ps = cloud_peak_ps.max(ps_0.saturating_sub(ps_c));
            }
            let stc = summarize_us(&mut c_times);
            print_stat_line(
                &alloc::format!("eidos TSDF-Surf {} {} 160x120", mode_tag, res_tag),
                &stc,
                &alloc::format!("pts={} vol+surf_PS=+{}KiB", pts_n, cloud_peak_ps / 1024),
            );

            // 2. Full-volume Marching Cubes mesh extraction (`MeshExtractor::extract`, 3 cold runs).
            // At 2.5cm Standard (3969 blocks, 8.86 MB vol), cached BlockMesh + flat TriangleMesh
            // exceeds 23 MB PSRAM heap (OOM at 2.9 MB); Compact8 (4.8 MB vol) fits cleanly!
            let (_, free_ps_now) = heap_caps_free();
            if !(res_tag == "2.5cm" && !compact && free_ps_now < 16 * 1024 * 1024) {
                let ext_cfg = ExtractionConfig::default();
                let mut m_times = Vec::with_capacity(3);
                let mut verts = 0usize;
                let mut tris = 0usize;
                let mut mesh_peak_ps = 0usize;
                for _ in 0..3 {
                    let mut extractor = Box::new(MeshExtractor::new());
                    let mut mesh = Box::new(TriangleMesh::default());
                    let t0 = clk.now_us();
                    extractor.extract(&vol, &ext_cfg, &mut mesh);
                    m_times.push(clk.now_us().wrapping_sub(t0));
                    verts = mesh.vertex_count();
                    tris = mesh.triangle_count();
                    let (_l2_m, ps_m) = heap_caps_free();
                    mesh_peak_ps = mesh_peak_ps.max(ps_0.saturating_sub(ps_m));
                }
                let stm = summarize_us(&mut m_times);
                print_stat_line(
                    &alloc::format!("eidos TSDF-Mesh {} {} 160x120", mode_tag, res_tag),
                    &stm,
                    &alloc::format!(
                        "verts={} tris={} vol+mesh_PS=+{}KiB",
                        verts,
                        tris,
                        mesh_peak_ps / 1024
                    ),
                );
            } else {
                println!(
                    "[BENCH] {:<42} | SKIP (vol={}KiB leaves {}KiB PSRAM < 16MiB needed for 2.5cm MeshExtractor; Compact8 fits!)",
                    alloc::format!("eidos TSDF-Mesh {} {} 160x120", mode_tag, res_tag),
                    vol_mem / 1024,
                    free_ps_now / 1024
                );
            }
        }
    }
}

struct SyncPtr<T>(*mut T);
unsafe impl<T> Send for SyncPtr<T> {}
unsafe impl<T> Sync for SyncPtr<T> {}
impl<T> SyncPtr<T> {
    #[inline(always)]
    unsafe fn as_mut<'a>(&self) -> &'a mut T {
        unsafe { &mut *self.0 }
    }
}

/// Part 3: Multi-Camera Concurrent ArUco / AprilTag Capacity Benchmark (`N = 1, 2, 3, 4` cams)
/// at `320x240`, `640x480`, and `1280x720`, testing `AprilTag16h5` & `AprilTag36h11`,
/// Cold Full-Search vs Steady-State Tracked, across `1C`, `2C-BandPar`, and `2C-CamPar`!
pub fn run_multicam_apriltag_benchmarks(
    cams_320: &[&'static [u8]],
    cams_640: &[&'static [u8]],
    cams_720: &[&'static [u8]],
    dual: &BenchDualCore,
) {
    println!("================================================================");
    println!("PART 3: MULTI-CAMERA CONCURRENT APRILTAG CAPACITY ON ESP32-P4");
    println!("================================================================");
    let clk = EspClock;

    let dicts: &[(&str, &'static ArucoDictionary)] = &[
        ("16h5", &DICT_APRILTAG_16H5),
        ("36h11", &DICT_APRILTAG_36H11),
    ];

    let resolutions: &[(&str, usize, usize, &[&'static [u8]], usize)] = &[
        ("320x240", 320, 240, cams_320, 12),
        ("640x480", 640, 480, cams_640, 8),
        ("1280x720", 1280, 720, cams_720, 4),
    ];

    for &(dict_name, dict) in dicts {
        for &(res_tag, w, h, cam_frames, iters) in resolutions {
            if cam_frames.len() < 4 {
                continue;
            }
            // Zero-copy view directly over PSRAM-resident camera frames so 100% of the 512 KiB
            // internal L2MEM heap stays available for hot `TrackedTagDetector` scratch buffers!
            let mk_frame = |src: &'static [u8]| {
                // SAFETY: `TrackedTagDetector::apply_frame_into` only reads the luma plane.
                let s: &'static mut [u8] =
                    unsafe { core::slice::from_raw_parts_mut(src.as_ptr() as *mut u8, src.len()) };
                frame_in_memory(FourCc::R8, w as u32, h as u32, StaticMutMemory::new(s)).unwrap()
            };
            let f0 = mk_frame(cam_frames[0]);
            let f1 = mk_frame(cam_frames[1]);
            let f2 = mk_frame(cam_frames[2]);
            let f3 = mk_frame(cam_frames[3]);
            let frames = [&f0, &f1, &f2, &f3];

            let heap_before = esp_alloc::HEAP.used();
            let mut dets: Vec<UnsafeCell<TrackedTagDetector>> = (0..4)
                .map(|_| {
                    let mut cfg = TrackedTagConfig::default();
                    cfg.tracking.full_search_every = 30;
                    UnsafeCell::new(TrackedTagDetector::new(TrackedTagStages::fast(dict), cfg))
                })
                .collect();
            let mut outs: Vec<UnsafeCell<TrackedTagOutput>> = (0..4)
                .map(|_| UnsafeCell::new(TrackedTagOutput::default()))
                .collect();

            let mut tag_counts = [0usize; 4];
            for c in 0..4 {
                dets[c]
                    .get_mut()
                    .apply_frame_into(frames[c], outs[c].get_mut())
                    .unwrap();
                tag_counts[c] = outs[c].get_mut().validated.kept.items.len();
            }
            let per_cam_heap_kib =
                (esp_alloc::HEAP.used().saturating_sub(heap_before)) / (4 * 1024);

            println!(
                "--- Dict={} Res={} | per-cam detector heap=~{}KiB | tags/cam={:?} ---",
                dict_name, res_tag, per_cam_heap_kib, tag_counts
            );

            for &num_cams in &[1usize, 2, 3, 4] {
                // Mode A: Steady-state Tracked (1C)
                let mut t_1c = Vec::with_capacity(iters);
                let mut total_tags = 0usize;
                for _ in 0..iters {
                    let t0 = clk.now_us();
                    total_tags = 0;
                    for c in 0..num_cams {
                        dets[c]
                            .get_mut()
                            .apply_frame_into(frames[c], outs[c].get_mut())
                            .unwrap();
                        total_tags += outs[c].get_mut().validated.kept.items.len();
                    }
                    t_1c.push(clk.now_us().wrapping_sub(t0));
                }
                let st1 = summarize_us(&mut t_1c);
                let agg_fps_1c = st1.fps_x100 * num_cams as u64;
                print_stat_line(
                    &alloc::format!("{} {} Tracked {}cam (1C)", dict_name, res_tag, num_cams),
                    &st1,
                    &alloc::format!(
                        "per_cam={}.{:02}fps agg={}.{:02}fps tags={}",
                        st1.fps_x100 / 100,
                        st1.fps_x100 % 100,
                        agg_fps_1c / 100,
                        agg_fps_1c % 100,
                        total_tags
                    ),
                );

                // Mode B: Steady-state Tracked (2C-BandPar for 1 cam, 2C-CamPar for 2..4 cams)
                let mut t_2c = Vec::with_capacity(iters);
                if num_cams == 1 {
                    for _ in 0..iters {
                        let t0 = clk.now_us();
                        dets[0]
                            .get_mut()
                            .apply_frame_into_with_executor(frames[0], outs[0].get_mut(), dual)
                            .unwrap();
                        total_tags = outs[0].get_mut().validated.kept.items.len();
                        t_2c.push(clk.now_us().wrapping_sub(t0));
                    }
                    let st2 = summarize_us(&mut t_2c);
                    print_stat_line(
                        &alloc::format!("{} {} Tracked 1cam (2C-Band)", dict_name, res_tag),
                        &st2,
                        &alloc::format!(
                            "per_cam={}.{:02}fps agg={}.{:02}fps tags={}",
                            st2.fps_x100 / 100,
                            st2.fps_x100 % 100,
                            st2.fps_x100 / 100,
                            st2.fps_x100 % 100,
                            total_tags
                        ),
                    );
                } else {
                    let p0 = SyncPtr(dets[0].get());
                    let p1 = SyncPtr(dets[1].get());
                    let p2 = SyncPtr(dets[2].get());
                    let p3 = SyncPtr(dets[3].get());
                    let o0 = SyncPtr(outs[0].get());
                    let o1 = SyncPtr(outs[1].get());
                    let o2 = SyncPtr(outs[2].get());
                    let o3 = SyncPtr(outs[3].get());
                    let fr0 = frames[0];
                    let fr1 = frames[1];
                    let fr2 = frames[2];
                    let fr3 = frames[3];
                    for _ in 0..iters {
                        let mut c0_tags = 0usize;
                        let mut c1_tags = 0usize;
                        let t0 = clk.now_us();
                        dual.run_both_cores(
                            || {
                                let d0 = unsafe { &mut *p0.0 };
                                let out0 = unsafe { &mut *o0.0 };
                                d0.apply_frame_into(fr0, out0).unwrap();
                                c0_tags += out0.validated.kept.items.len();
                                if num_cams >= 3 {
                                    let d2 = unsafe { &mut *p2.0 };
                                    let out2 = unsafe { &mut *o2.0 };
                                    d2.apply_frame_into(fr2, out2).unwrap();
                                    c0_tags += out2.validated.kept.items.len();
                                }
                            },
                            || {
                                let d1 = unsafe { p1.as_mut() };
                                let out1 = unsafe { o1.as_mut() };
                                d1.apply_frame_into(fr1, out1).unwrap();
                                c1_tags += out1.validated.kept.items.len();
                                if num_cams >= 4 {
                                    let d3 = unsafe { p3.as_mut() };
                                    let out3 = unsafe { o3.as_mut() };
                                    d3.apply_frame_into(fr3, out3).unwrap();
                                    c1_tags += out3.validated.kept.items.len();
                                }
                            },
                        );
                        t_2c.push(clk.now_us().wrapping_sub(t0));
                        total_tags = c0_tags + c1_tags;
                    }
                    let st2 = summarize_us(&mut t_2c);
                    let agg_fps_2c = st2.fps_x100 * num_cams as u64;
                    print_stat_line(
                        &alloc::format!(
                            "{} {} Tracked {}cam (2C-CamPar)",
                            dict_name,
                            res_tag,
                            num_cams
                        ),
                        &st2,
                        &alloc::format!(
                            "per_cam={}.{:02}fps agg={}.{:02}fps tags={}",
                            st2.fps_x100 / 100,
                            st2.fps_x100 % 100,
                            agg_fps_2c / 100,
                            agg_fps_2c % 100,
                            total_tags
                        ),
                    );
                }

                // Mode C: Cold Full-Frame Search (`reset()` every frame — worst-case!)
                if num_cams == 1 || num_cams == 2 || num_cams == 4 {
                    let cold_iters = iters.min(6);
                    let mut t_cold = Vec::with_capacity(cold_iters);
                    if num_cams == 1 {
                        for _ in 0..cold_iters {
                            dets[0].get_mut().reset();
                            let t0 = clk.now_us();
                            dets[0]
                                .get_mut()
                                .apply_frame_into_with_executor(frames[0], outs[0].get_mut(), dual)
                                .unwrap();
                            total_tags = outs[0].get_mut().validated.kept.items.len();
                            t_cold.push(clk.now_us().wrapping_sub(t0));
                        }
                        let stc = summarize_us(&mut t_cold);
                        print_stat_line(
                            &alloc::format!("{} {} COLD 1cam (2C-Band)", dict_name, res_tag),
                            &stc,
                            &alloc::format!(
                                "per_cam={}.{:02}fps agg={}.{:02}fps tags={}",
                                stc.fps_x100 / 100,
                                stc.fps_x100 % 100,
                                stc.fps_x100 / 100,
                                stc.fps_x100 % 100,
                                total_tags
                            ),
                        );
                    } else {
                        let p0 = SyncPtr(dets[0].get());
                        let p1 = SyncPtr(dets[1].get());
                        let p2 = SyncPtr(dets[2].get());
                        let p3 = SyncPtr(dets[3].get());
                        let o0 = SyncPtr(outs[0].get());
                        let o1 = SyncPtr(outs[1].get());
                        let o2 = SyncPtr(outs[2].get());
                        let o3 = SyncPtr(outs[3].get());
                        let fr0 = frames[0];
                        let fr1 = frames[1];
                        let fr2 = frames[2];
                        let fr3 = frames[3];
                        for _ in 0..cold_iters {
                            for c in 0..num_cams {
                                dets[c].get_mut().reset();
                            }
                            let mut c0_tags = 0usize;
                            let mut c1_tags = 0usize;
                            let t0 = clk.now_us();
                            dual.run_both_cores(
                                || {
                                    let d0 = unsafe { &mut *p0.0 };
                                    let out0 = unsafe { &mut *o0.0 };
                                    d0.apply_frame_into(fr0, out0).unwrap();
                                    c0_tags += out0.validated.kept.items.len();
                                    if num_cams >= 4 {
                                        let d2 = unsafe { &mut *p2.0 };
                                        let out2 = unsafe { &mut *o2.0 };
                                        d2.apply_frame_into(fr2, out2).unwrap();
                                        c0_tags += out2.validated.kept.items.len();
                                    }
                                },
                                || {
                                    let d1 = unsafe { p1.as_mut() };
                                    let out1 = unsafe { o1.as_mut() };
                                    d1.apply_frame_into(fr1, out1).unwrap();
                                    c1_tags += out1.validated.kept.items.len();
                                    if num_cams >= 4 {
                                        let d3 = unsafe { p3.as_mut() };
                                        let out3 = unsafe { o3.as_mut() };
                                        d3.apply_frame_into(fr3, out3).unwrap();
                                        c1_tags += out3.validated.kept.items.len();
                                    }
                                },
                            );
                            t_cold.push(clk.now_us().wrapping_sub(t0));
                            total_tags = c0_tags + c1_tags;
                        }
                        let stc = summarize_us(&mut t_cold);
                        let agg_cold = stc.fps_x100 * num_cams as u64;
                        print_stat_line(
                            &alloc::format!(
                                "{} {} COLD {}cam (2C-CamPar)",
                                dict_name,
                                res_tag,
                                num_cams
                            ),
                            &stc,
                            &alloc::format!(
                                "per_cam={}.{:02}fps agg={}.{:02}fps tags={}",
                                stc.fps_x100 / 100,
                                stc.fps_x100 % 100,
                                agg_cold / 100,
                                agg_cold % 100,
                                total_tags
                            ),
                        );
                    }
                    // Re-warm trackers after cold pass
                    for c in 0..num_cams {
                        let _ = dets[c]
                            .get_mut()
                            .apply_frame_into(frames[c], outs[c].get_mut());
                    }
                }
            }
        }
    }
}
