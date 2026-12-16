use std::f64::consts::PI;

use crate::config::{LensModel, Pose6D, SimScene, SimState};

/// AprilTag 36h11 packed canonical 6x6 bits (5 bytes/marker, MSB-first, 1=white) for IDs 0..=32.
/// Copied verbatim from AprilTag 3.4.5 `tag36h11.c` / Eidos `dict_apriltag_36h11`.
const APRILTAG_36H11_PACKED: &[u8] = &[
    213, 214, 40, 88, 64, 217, 127, 24, 180, 144, 221, 40, 9, 16, 224, 228, 121, 233, 201, 128,
    235, 203, 202, 130, 32, 243, 29, 171, 58, 192, 5, 106, 93, 8, 80, 16, 101, 46, 29, 64, 34, 177,
    223, 234, 208, 38, 90, 208, 71, 32, 52, 254, 145, 184, 96, 63, 249, 98, 205, 80, 67, 162, 83,
    41, 160, 71, 75, 67, 133, 240, 78, 157, 36, 62, 144, 82, 70, 20, 154, 224, 89, 151, 245, 83,
    128, 104, 59, 182, 196, 192, 107, 228, 167, 33, 16, 126, 49, 88, 238, 160, 129, 218, 73, 74,
    240, 133, 131, 57, 167, 64, 140, 213, 26, 95, 224, 159, 33, 204, 45, 112, 162, 202, 188, 137,
    192, 173, 197, 141, 158, 176, 177, 110, 125, 251, 0, 184, 192, 94, 179, 160, 210, 94, 241, 57,
    208, 214, 7, 225, 150, 32, 228, 171, 163, 7, 96, 45, 222, 106, 61, 160, 67, 212, 12, 103, 128,
];

/// OpenCV DICT_4X4_50 packed canonical 4x4 bits (2 bytes/marker, MSB-first, 1=white) for IDs 0..=17
/// used by the default 7x5 ChArUco calibration board.
const ARUCO_4X4_PACKED: &[u8] = &[
    181, 50, 15, 154, 51, 45, 153, 70, 84, 158, 121, 205, 158, 46, 196, 242, 254, 218, 207, 86,
    249, 145, 17, 167, 14, 183, 42, 15, 36, 177, 38, 62, 70, 101, 102, 0,
];

type TagLayoutEntry = (u32, f64, f64, f64, f64, f64, f64, f64);

/// FRC 2026 REBUILT (Welded) AprilTag 36h11 layout: `(id, x, y, z, roll_deg, pitch_deg, yaw_deg, side_m)`.
const FRC_2026_TAGS: &[TagLayoutEntry] = &[
    (1, 11.877980, 7.424776, 0.889000, 0.0, 0.0, 180.0, 0.1651),
    (2, 11.915419, 4.638040, 1.123950, 0.0, 0.0, 90.0, 0.1651),
    (3, 11.311865, 4.390238, 1.123950, 0.0, 0.0, 180.0, 0.1651),
    (4, 11.311865, 4.034638, 1.123950, 0.0, 0.0, 180.0, 0.1651),
    (5, 11.915419, 3.431235, 1.123950, 0.0, 0.0, -90.0, 0.1651),
    (6, 11.877980, 0.644500, 0.889000, 0.0, 0.0, 180.0, 0.1651),
    (7, 11.952884, 0.644500, 0.889000, 0.0, 0.0, 0.0, 0.1651),
    (8, 12.271019, 3.431235, 1.123950, 0.0, 0.0, -90.0, 0.1651),
    (9, 12.519177, 3.679038, 1.123950, 0.0, 0.0, 0.0, 0.1651),
    (10, 12.519177, 4.034638, 1.123950, 0.0, 0.0, 0.0, 0.1651),
    (11, 12.271019, 4.638040, 1.123950, 0.0, 0.0, 90.0, 0.1651),
    (12, 11.952884, 7.424776, 0.889000, 0.0, 0.0, 0.0, 0.1651),
    (13, 16.533317, 7.403313, 0.552450, 0.0, 0.0, 180.0, 0.1651),
    (14, 16.533317, 6.971513, 0.552450, 0.0, 0.0, 180.0, 0.1651),
    (15, 16.532962, 4.323563, 0.552450, 0.0, 0.0, 180.0, 0.1651),
    (16, 16.532962, 3.891763, 0.552450, 0.0, 0.0, 180.0, 0.1651),
    (17, 4.663084, 0.644500, 0.889000, 0.0, 0.0, 0.0, 0.1651),
    (18, 4.625619, 3.431235, 1.123950, 0.0, 0.0, -90.0, 0.1651),
    (19, 5.229174, 3.679038, 1.123950, 0.0, 0.0, 0.0, 0.1651),
    (20, 5.229174, 4.034638, 1.123950, 0.0, 0.0, 0.0, 0.1651),
    (21, 4.625619, 4.638040, 1.123950, 0.0, 0.0, 90.0, 0.1651),
    (22, 4.663084, 7.424776, 0.889000, 0.0, 0.0, 0.0, 0.1651),
    (23, 4.588180, 7.424776, 0.889000, 0.0, 0.0, 180.0, 0.1651),
    (24, 4.270019, 4.638040, 1.123950, 0.0, 0.0, 90.0, 0.1651),
    (25, 4.021861, 4.390238, 1.123950, 0.0, 0.0, 180.0, 0.1651),
    (26, 4.021861, 4.034638, 1.123950, 0.0, 0.0, 180.0, 0.1651),
    (27, 4.270019, 3.431235, 1.123950, 0.0, 0.0, -90.0, 0.1651),
    (28, 4.588180, 0.644500, 0.889000, 0.0, 0.0, 180.0, 0.1651),
    (29, 0.007747, 0.665963, 0.552450, 0.0, 0.0, 0.0, 0.1651),
    (30, 0.007747, 1.097763, 0.552450, 0.0, 0.0, 0.0, 0.1651),
    (31, 0.008077, 3.745713, 0.552450, 0.0, 0.0, 0.0, 0.1651),
    (32, 0.008077, 4.177513, 0.552450, 0.0, 0.0, 0.0, 0.1651),
];

/// FTC 2025/2026 DECODE AprilTag 36h11 field layout (`3.637 x 3.637 m`).
const FTC_2026_TAGS: &[TagLayoutEntry] = &[
    (20, 0.4054, 3.3004, 0.749, 0.0, 0.0, -36.0, 0.1016),
    (21, 1.8184, 3.6364, 0.461, 0.0, 0.0, -90.0, 0.1016),
    (22, 1.9024, 3.7654, 0.461, 0.0, 0.0, 30.0, 0.1016),
    (23, 1.7484, 3.7734, 0.461, 0.0, 0.0, 150.0, 0.1016),
    (24, 3.2314, 3.3004, 0.749, 0.0, 0.0, -144.0, 0.1016),
];

/// FTC 2026/2027 AprilTag 36h11 field layout (`3.637 x 3.637 m`).
const FTC_2027_TAGS: &[TagLayoutEntry] = &[
    (20, 0.4054, 3.3004, 0.749, 0.0, 0.0, -36.0, 0.1016),
    (21, 1.8184, 3.6364, 0.461, 0.0, 0.0, -90.0, 0.1016),
    (22, 1.9024, 3.7654, 0.461, 0.0, 0.0, 30.0, 0.1016),
    (23, 1.7484, 3.7734, 0.461, 0.0, 0.0, 150.0, 0.1016),
    (24, 3.2314, 3.3004, 0.749, 0.0, 0.0, -144.0, 0.1016),
    (11, 1.8184, 0.005, 0.461, 0.0, 0.0, 90.0, 0.1016),
    (12, 0.005, 1.8184, 0.461, 0.0, 0.0, 0.0, 0.1016),
    (13, 3.632, 1.8184, 0.461, 0.0, 0.0, 180.0, 0.1016),
];

/// Standard 24-patch Macbeth ColorChecker `(R, G, B)` sRGB values.
const MACBETH_RGB: [[u8; 3]; 24] = [
    [115, 82, 68],
    [194, 150, 130],
    [98, 122, 157],
    [87, 108, 67],
    [133, 128, 177],
    [103, 189, 170],
    [214, 126, 44],
    [80, 91, 166],
    [193, 90, 99],
    [94, 60, 108],
    [157, 188, 64],
    [224, 163, 46],
    [56, 61, 150],
    [70, 148, 73],
    [175, 54, 60],
    [231, 199, 31],
    [187, 86, 149],
    [8, 133, 161],
    [243, 243, 242],
    [200, 200, 200],
    [160, 160, 160],
    [122, 122, 121],
    [85, 85, 85],
    [52, 52, 52],
];

/// Reusable zero-allocation-per-frame renderer producing NV12 buffers for `isp0` and `isp1`.
pub struct SimRenderer {
    pub nv12_0: Vec<u8>,
    pub nv12_1: Vec<u8>,
    yuyv_lut: [u8; 256],
    rng_state: u64,
}

impl SimRenderer {
    pub fn new() -> Self {
        let mut s = Self {
            nv12_0: Vec::new(),
            nv12_1: Vec::new(),
            yuyv_lut: [0; 256],
            rng_state: 0x9e37_79b9_7f4a_7c15,
        };
        for (i, slot) in s.yuyv_lut.iter_mut().enumerate() {
            *slot = i as u8;
        }
        s
    }

    pub fn render_into(
        &mut self,
        state: &SimState,
        elapsed_s: f64,
        w0: u32,
        h0: u32,
        w1: u32,
        h1: u32,
    ) {
        let y_len0 = (w0 * h0) as usize;
        let uv_len0 = y_len0 / 2;
        if self.nv12_0.len() != y_len0 + uv_len0 {
            self.nv12_0.resize(y_len0 + uv_len0, 128);
        }

        // If `External` (or fresh GPU Studio frame pushed within last 1s), ingest external RGB.
        if let Some(ext) = state.external_frame.as_ref()
            && (state.config.scene == SimScene::External
                || ext.updated.elapsed().as_secs_f64() < 1.0)
        {
            self.blit_external_rgb(&ext.rgb, ext.width, ext.height, w0, h0);
            self.apply_sensor_photometry(state, w0, h0);
            self.downsample_nv12(w0, h0, w1, h1);
            return;
        }

        // Clear background with gentle horizon + subtle grid floor texture (neutral UV = 128).
        let (y0, uv0) = self.nv12_0.split_at_mut(y_len0);
        uv0.fill(128);
        let horizon = (h0 as i32) / 2;
        for row in 0..h0 as usize {
            let luma = if (row as i32) < horizon {
                195u8.saturating_sub(((row * 25) / (horizon.max(1) as usize)) as u8)
            } else {
                let d = row as i32 - horizon;
                105u8.saturating_add(((d * 35) / ((h0 as i32 - horizon).max(1))) as u8)
            };
            let start = row * (w0 as usize);
            y0[start..start + (w0 as usize)].fill(luma);
        }

        let cam_world = compose_pose(
            state.effective_robot_pose(elapsed_s),
            state.config.camera_pose,
        );
        let intr = Intrinsics::from_config(
            w0 as f64,
            h0 as f64,
            state.config.hfov_deg,
            state.config.lens_model,
            state.config.distortion,
        );

        // Draw subtle ground grid markers for visual odometry / optical-flow motion cues.
        self.draw_ground_grid(&cam_world, &intr, w0, h0, elapsed_s);

        match state.config.scene {
            SimScene::Frc2026 => {
                for &(id, tx, ty, tz, r, p, y, side_m) in FRC_2026_TAGS {
                    let wp = Pose6D {
                        x: tx,
                        y: ty,
                        z: tz,
                        roll_deg: r,
                        pitch_deg: p,
                        yaw_deg: y,
                    };
                    self.project_apriltag_quad(id, wp, side_m, &cam_world, &intr, w0, h0);
                }
            }
            SimScene::Ftc2026 => {
                for &(id, tx, ty, tz, r, p, y, side_m) in FTC_2026_TAGS {
                    let wp = Pose6D {
                        x: tx,
                        y: ty,
                        z: tz,
                        roll_deg: r,
                        pitch_deg: p,
                        yaw_deg: y,
                    };
                    self.project_apriltag_quad(id, wp, side_m, &cam_world, &intr, w0, h0);
                }
            }
            SimScene::Ftc2027 => {
                for &(id, tx, ty, tz, r, p, y, side_m) in FTC_2027_TAGS {
                    let wp = Pose6D {
                        x: tx,
                        y: ty,
                        z: tz,
                        roll_deg: r,
                        pitch_deg: p,
                        yaw_deg: y,
                    };
                    self.project_apriltag_quad(id, wp, side_m, &cam_world, &intr, w0, h0);
                }
            }
            SimScene::EmptyFrc => {
                self.draw_field_perimeter(16.541, 8.069, &cam_world, &intr, w0, h0);
            }
            SimScene::EmptyFtc => {
                self.draw_field_perimeter(3.637, 3.637, &cam_world, &intr, w0, h0);
            }
            SimScene::OpenWorld => {
                // Endless open-world ground markers for VO/SLAM without any field AprilTags.
                self.draw_open_world_landmarks(&cam_world, &intr, w0, h0);
            }
            SimScene::Charuco => {
                // Default 7x5 0.04m square / 0.03m 4x4_50 ChArUco board directly ahead of origin.
                let board_pose = Pose6D {
                    x: 0.0,
                    y: 0.0,
                    z: 0.45,
                    roll_deg: 0.0,
                    pitch_deg: 0.0,
                    yaw_deg: 180.0,
                };
                self.project_charuco_board(board_pose, &cam_world, &intr, w0, h0);
            }
            SimScene::Macbeth => {
                let card_pose = Pose6D {
                    x: 1.4,
                    y: 0.0,
                    z: 0.45,
                    roll_deg: 0.0,
                    pitch_deg: 0.0,
                    yaw_deg: 180.0,
                };
                self.project_macbeth_chart(card_pose, &cam_world, &intr, w0, h0);
            }
            SimScene::External => {
                // Fallback neutral test card waiting for `POST /v1/sim/frame`.
                let tag_pose = Pose6D {
                    x: 1.5,
                    y: 0.0,
                    z: 0.45,
                    roll_deg: 0.0,
                    pitch_deg: 0.0,
                    yaw_deg: 180.0,
                };
                self.project_apriltag_quad(1, tag_pose, 0.25, &cam_world, &intr, w0, h0);
            }
        }

        self.apply_sensor_photometry(state, w0, h0);
        self.downsample_nv12(w0, h0, w1, h1);
    }

    fn blit_external_rgb(&mut self, rgb: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) {
        if sw == 0 || sh == 0 || rgb.len() < (sw * sh * 3) as usize {
            return;
        }
        let y_len = (dw * dh) as usize;
        let (y_plane, uv_plane) = self.nv12_0.split_at_mut(y_len);
        for dy in 0..dh as usize {
            let sy = (dy * sh as usize) / dh as usize;
            let row_out = dy * dw as usize;
            let row_in = sy * sw as usize;
            for dx in 0..dw as usize {
                let sx = (dx * sw as usize) / dw as usize;
                let idx = (row_in + sx) * 3;
                let r = rgb[idx] as i32;
                let g = rgb[idx + 1] as i32;
                let b = rgb[idx + 2] as i32;
                let y = ((77 * r + 150 * g + 29 * b + 128) >> 8).clamp(0, 255) as u8;
                y_plane[row_out + dx] = y;
                if (dy & 1) == 0 && (dx & 1) == 0 {
                    let u = (((-43 * r - 85 * g + 128 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
                    let v = (((128 * r - 107 * g - 21 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
                    let uv_idx = (dy / 2) * (dw as usize) + dx;
                    uv_plane[uv_idx] = u;
                    uv_plane[uv_idx + 1] = v;
                }
            }
        }
    }

    fn apply_sensor_photometry(&mut self, state: &SimState, w: u32, h: u32) {
        // Gain (dB) and exposure (relative to 2500 us baseline) + brightness/contrast LUT.
        let exp_scale = (state.config.exposure_us as f64 / 2500.0).clamp(0.08, 4.0);
        let gain_lin = 10.0_f64.powf(state.config.gain_db / 20.0);
        let total = (exp_scale * gain_lin * state.contrast).clamp(0.08, 6.0);
        let bias = state.brightness as f64;
        if (total - 1.0).abs() > 0.01 || bias.abs() > 0.5 || state.config.noise_sigma > 0.01 {
            for (i, slot) in self.yuyv_lut.iter_mut().enumerate() {
                let v =
                    ((i as f64 - 128.0) * state.contrast + 128.0) * (exp_scale * gain_lin) + bias;
                *slot = v.round().clamp(0.0, 255.0) as u8;
            }
            let y_len = (w * h) as usize;
            let y_plane = &mut self.nv12_0[..y_len];
            let sigma = state.config.noise_sigma;
            if sigma > 0.05 {
                let scale = (sigma * 2.0) as i32;
                let mut rng = self.rng_state;
                for px in y_plane.iter_mut() {
                    rng ^= rng << 13;
                    rng ^= rng >> 7;
                    rng ^= rng << 17;
                    let n = ((rng & 0xff) as i32 * scale / 256) - (scale / 2);
                    let base = self.yuyv_lut[*px as usize] as i32;
                    *px = (base + n).clamp(0, 255) as u8;
                }
                self.rng_state = rng;
            } else {
                for px in y_plane.iter_mut() {
                    *px = self.yuyv_lut[*px as usize];
                }
            }
        }
    }

    fn downsample_nv12(&mut self, w0: u32, h0: u32, w1: u32, h1: u32) {
        let y_len1 = (w1 * h1) as usize;
        let uv_len1 = y_len1 / 2;
        if self.nv12_1.len() != y_len1 + uv_len1 {
            self.nv12_1.resize(y_len1 + uv_len1, 128);
        }
        if w0 == w1 && h0 == h1 {
            self.nv12_1.copy_from_slice(&self.nv12_0);
            return;
        }
        let y_len0 = (w0 * h0) as usize;
        let (src_y, src_uv) = self.nv12_0.split_at(y_len0);
        let (dst_y, dst_uv) = self.nv12_1.split_at_mut(y_len1);
        for dy in 0..h1 as usize {
            let sy = (dy * h0 as usize) / h1 as usize;
            let srow = sy * w0 as usize;
            let drow = dy * w1 as usize;
            for dx in 0..w1 as usize {
                let sx = (dx * w0 as usize) / w1 as usize;
                dst_y[drow + dx] = src_y[srow + sx];
            }
        }
        let ch1 = h1 as usize / 2;
        let cw1 = w1 as usize / 2;
        let ch0 = h0 as usize / 2;
        let cw0 = w0 as usize / 2;
        for dy in 0..ch1 {
            let sy = (dy * ch0) / ch1;
            for dx in 0..cw1 {
                let sx = (dx * cw0) / cw1;
                let si = sy * w0 as usize + sx * 2;
                let di = dy * w1 as usize + dx * 2;
                dst_uv[di] = src_uv[si];
                dst_uv[di + 1] = src_uv[si + 1];
            }
        }
    }

    fn draw_ground_grid(
        &mut self,
        cam: &WorldPoseMat,
        intr: &Intrinsics,
        w: u32,
        h: u32,
        elapsed_s: f64,
    ) {
        let y_len = (w * h) as usize;
        let y_plane = &mut self.nv12_0[..y_len];
        // Project a few floor anchor features every 0.8m in a local grid ahead of camera.
        let cx_snap = (cam.pos[0] * 1.25).floor() * 0.8;
        let cy_snap = (cam.pos[1] * 1.25).floor() * 0.8;
        let _ = elapsed_s;
        for gx in -3..=5 {
            for gy in -4..=4 {
                let wx = cx_snap + (gx as f64) * 0.8;
                let wy = cy_snap + (gy as f64) * 0.8;
                if let Some((px, py)) = intr.project_world([wx, wy, 0.0], cam) {
                    let ix = px.round() as i32;
                    let iy = py.round() as i32;
                    if ix >= 3 && iy >= 3 && ix + 3 < w as i32 && iy + 3 < h as i32 {
                        for dy in -2..=2 {
                            let row = (iy + dy) as usize * w as usize;
                            for dx in -2..=2 {
                                y_plane[row + (ix + dx) as usize] = 48;
                            }
                        }
                    }
                }
            }
        }
    }

    fn draw_field_perimeter(
        &mut self,
        len_m: f64,
        wid_m: f64,
        cam: &WorldPoseMat,
        intr: &Intrinsics,
        w: u32,
        h: u32,
    ) {
        let y_len = (w * h) as usize;
        let y_plane = &mut self.nv12_0[..y_len];
        let mut plot = |pt: [f64; 3], val: u8| {
            if let Some((px, py)) = intr.project_world(pt, cam) {
                let ix = px.round() as i32;
                let iy = py.round() as i32;
                if ix >= 2 && iy >= 2 && ix + 2 < w as i32 && iy + 2 < h as i32 {
                    for dy in -1..=1 {
                        let row = (iy + dy) as usize * w as usize;
                        for dx in -1..=1 {
                            y_plane[row + (ix + dx) as usize] = val;
                        }
                    }
                }
            }
        };
        let steps_x = (len_m / 0.25).ceil() as usize;
        for i in 0..=steps_x {
            let x = (i as f64) * (len_m / steps_x as f64);
            plot([x, 0.0, 0.0], 230);
            plot([x, wid_m, 0.0], 230);
            plot([x, wid_m * 0.5, 0.0], 190);
        }
        let steps_y = (wid_m / 0.25).ceil() as usize;
        for i in 0..=steps_y {
            let y = (i as f64) * (wid_m / steps_y as f64);
            plot([0.0, y, 0.0], 230);
            plot([len_m, y, 0.0], 230);
            plot([len_m * 0.5, y, 0.0], 210);
        }
    }

    fn draw_open_world_landmarks(&mut self, cam: &WorldPoseMat, intr: &Intrinsics, w: u32, h: u32) {
        let y_len = (w * h) as usize;
        let y_plane = &mut self.nv12_0[..y_len];
        let cx_snap = (cam.pos[0]).floor();
        let cy_snap = (cam.pos[1]).floor();
        for gx in -4_i32..=6 {
            for gy in -5_i32..=5 {
                let wx = cx_snap + (gx as f64);
                let wy = cy_snap + (gy as f64);
                if let Some((px, py)) = intr.project_world([wx, wy, 0.0], cam) {
                    let ix = px.round() as i32;
                    let iy = py.round() as i32;
                    if ix >= 5 && iy >= 5 && ix + 5 < w as i32 && iy + 5 < h as i32 {
                        let tone = if ((gx + gy).abs() % 2) == 0 { 225 } else { 32 };
                        for dy in -4_i32..=4 {
                            let row = (iy + dy) as usize * w as usize;
                            for dx in -4_i32..=4 {
                                if dy.abs() <= 1 || dx.abs() <= 1 {
                                    y_plane[row + (ix + dx) as usize] = tone;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn project_apriltag_quad(
        &mut self,
        id: u32,
        tag_pose: Pose6D,
        side_m: f64,
        cam: &WorldPoseMat,
        intr: &Intrinsics,
        w: u32,
        h: u32,
    ) {
        // Outer white quiet border is 10x10 cells around the 8x8 dark border + 6x6 inner pattern.
        let total_side = side_m * (10.0 / 8.0);
        let Ok(quad) = QuadInCam::from_wpilib_tag(tag_pose, total_side, total_side, cam) else {
            return;
        };
        let Some((x0, y0, x1, y1)) = quad.bbox(intr, w, h) else {
            return;
        };
        let marker = apriltag36h11_bytes(id);
        let y_len = (w * h) as usize;
        let y_plane = &mut self.nv12_0[..y_len];
        for py in y0..=y1 {
            let row = py as usize * w as usize;
            for px in x0..=x1 {
                let Some((u, v)) =
                    quad.intersect_uv(intr.unproject(px as f64 + 0.5, py as f64 + 0.5))
                else {
                    continue;
                };
                // u, v in [-1, 1] -> [0..10) cells
                let col = ((u + 1.0) * 5.0).floor() as i32;
                let rw = ((v + 1.0) * 5.0).floor() as i32;
                let white = if col <= 0 || col >= 9 || rw <= 0 || rw >= 9 {
                    true
                } else if col == 1 || col == 8 || rw == 1 || rw == 8 {
                    false
                } else {
                    let br = (rw - 2) as usize;
                    let bc = (col - 2) as usize;
                    let bit_idx = br * 6 + bc;
                    ((marker[bit_idx / 8] >> (7 - (bit_idx % 8))) & 1) != 0
                };
                y_plane[row + px as usize] = if white { 236 } else { 18 };
            }
        }
    }

    fn project_charuco_board(
        &mut self,
        board_pose: Pose6D,
        cam: &WorldPoseMat,
        intr: &Intrinsics,
        w: u32,
        h: u32,
    ) {
        // 7 columns x 5 rows of 0.08m squares (width 0.56m + border, height 0.40m + border) for crystal clear subpixel detection.
        let sq = 0.085_f64;
        let cols = 7usize;
        let rows = 5usize;
        let total_w = sq * cols as f64;
        let total_h = sq * rows as f64;
        let Ok(quad) = QuadInCam::from_wpilib_tag(board_pose, total_w * 1.12, total_h * 1.12, cam)
        else {
            return;
        };
        let Some((x0, y0, x1, y1)) = quad.bbox(intr, w, h) else {
            return;
        };
        let y_len = (w * h) as usize;
        let y_plane = &mut self.nv12_0[..y_len];
        for py in y0..=y1 {
            let row = py as usize * w as usize;
            for px in x0..=x1 {
                let Some((u, v)) =
                    quad.intersect_uv(intr.unproject(px as f64 + 0.5, py as f64 + 0.5))
                else {
                    continue;
                };
                // Margin outside board
                let bu = (u * 1.12 + 1.0) * 0.5;
                let bv = (v * 1.12 + 1.0) * 0.5;
                if bu < 0.0 || bu >= 1.0 || bv < 0.0 || bv >= 1.0 {
                    y_plane[row + px as usize] = 240;
                    continue;
                }
                let fx = bu * cols as f64;
                let fy = bv * rows as f64;
                let cx = fx.floor() as usize;
                let cy = fy.floor() as usize;
                let sx = fx - cx as f64;
                let sy = fy - cy as f64;
                // Even sum = black square; odd sum = white square holding a 4x4 ArUco marker (ID row-major).
                if (cx + cy).is_multiple_of(2) {
                    y_plane[row + px as usize] = 16;
                } else {
                    // ArUco marker occupies 0.72/1.0 centered inside white square (6x6 cells: 1 border + 4 data).
                    let margin = (1.0 - 0.72) * 0.5;
                    let mx = (sx - margin) / 0.72;
                    let my = (sy - margin) / 0.72;
                    if (0.0..1.0).contains(&mx) && (0.0..1.0).contains(&my) {
                        let mc = (mx * 6.0).floor() as usize;
                        let mr = (my * 6.0).floor() as usize;
                        let white = if mc == 0 || mc == 5 || mr == 0 || mr == 5 {
                            false
                        } else {
                            let id = (cy * cols + cx) / 2;
                            let bytes = aruco4x4_bytes(id as u32);
                            let bit_idx = (mr - 1) * 4 + (mc - 1);
                            ((bytes[bit_idx / 8] >> (7 - (bit_idx % 8))) & 1) != 0
                        };
                        y_plane[row + px as usize] = if white { 238 } else { 16 };
                    } else {
                        y_plane[row + px as usize] = 238;
                    }
                }
            }
        }
    }

    fn project_macbeth_chart(
        &mut self,
        card_pose: Pose6D,
        cam: &WorldPoseMat,
        intr: &Intrinsics,
        w: u32,
        h: u32,
    ) {
        let Ok(quad) = QuadInCam::from_wpilib_tag(card_pose, 0.90, 0.60, cam) else {
            return;
        };
        let Some((x0, y0, x1, y1)) = quad.bbox(intr, w, h) else {
            return;
        };
        let y_len = (w * h) as usize;
        let (y_plane, uv_plane) = self.nv12_0.split_at_mut(y_len);
        for py in y0..=y1 {
            let row = py as usize * w as usize;
            for px in x0..=x1 {
                let Some((u, v)) =
                    quad.intersect_uv(intr.unproject(px as f64 + 0.5, py as f64 + 0.5))
                else {
                    continue;
                };
                let fx = ((u + 1.0) * 0.5 * 6.0).clamp(0.0, 5.999);
                let fy = ((v + 1.0) * 0.5 * 4.0).clamp(0.0, 3.999);
                let c = fx.floor() as usize;
                let r = fy.floor() as usize;
                let lx = fx - c as f64;
                let ly = fy - r as f64;
                let [rr, gg, bb] = if lx < 0.08 || lx > 0.92 || ly < 0.08 || ly > 0.92 {
                    [28i32, 28, 28]
                } else {
                    let s = MACBETH_RGB[r * 6 + c];
                    [s[0] as i32, s[1] as i32, s[2] as i32]
                };
                let yv = ((77 * rr + 150 * gg + 29 * bb + 128) >> 8).clamp(0, 255) as u8;
                y_plane[row + px as usize] = yv;
                if (py & 1) == 0 && (px & 1) == 0 {
                    let uu =
                        (((-43 * rr - 85 * gg + 128 * bb + 128) >> 8) + 128).clamp(0, 255) as u8;
                    let vv =
                        (((128 * rr - 107 * gg - 21 * bb + 128) >> 8) + 128).clamp(0, 255) as u8;
                    let uv_idx = (py as usize / 2) * (w as usize) + (px as usize);
                    uv_plane[uv_idx] = uu;
                    uv_plane[uv_idx + 1] = vv;
                }
            }
        }
    }
}

fn apriltag36h11_bytes(id: u32) -> [u8; 5] {
    let idx = (id as usize) % (APRILTAG_36H11_PACKED.len() / 5);
    let base = idx * 5;
    [
        APRILTAG_36H11_PACKED[base],
        APRILTAG_36H11_PACKED[base + 1],
        APRILTAG_36H11_PACKED[base + 2],
        APRILTAG_36H11_PACKED[base + 3],
        APRILTAG_36H11_PACKED[base + 4],
    ]
}

fn aruco4x4_bytes(id: u32) -> [u8; 2] {
    let idx = (id as usize) % (ARUCO_4X4_PACKED.len() / 2);
    let base = idx * 2;
    [ARUCO_4X4_PACKED[base], ARUCO_4X4_PACKED[base + 1]]
}

#[derive(Clone, Copy)]
struct WorldPoseMat {
    pos: [f64; 3],
    /// Columns are `[+X_world_right, +Y_world_down, +Z_world_forward]` of the OpenCV camera axes.
    cam_axes_in_world: [[f64; 3]; 3],
}

fn rot3_from_euler(roll_deg: f64, pitch_deg: f64, yaw_deg: f64) -> [[f64; 3]; 3] {
    let (sr, cr) = roll_deg.to_radians().sin_cos();
    let (sp, cp) = pitch_deg.to_radians().sin_cos();
    let (sy, cy) = yaw_deg.to_radians().sin_cos();
    [
        [cy * cp, cy * sp * sr - sy * cr, cy * sp * cr + sy * sr],
        [sy * cp, sy * sp * sr + cy * cr, sy * sp * cr - cy * sr],
        [-sp, cp * sr, cp * cr],
    ]
}

fn mat3_mul(a: [[f64; 3]; 3], b: [[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let mut out = [[0.0; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            out[i][j] = a[i][0] * b[0][j] + a[i][1] * b[1][j] + a[i][2] * b[2][j];
        }
    }
    out
}

fn mat3_vec(m: [[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [
        m[0][0] * v[0] + m[0][1] * v[1] + m[0][2] * v[2],
        m[1][0] * v[0] + m[1][1] * v[1] + m[1][2] * v[2],
        m[2][0] * v[0] + m[2][1] * v[1] + m[2][2] * v[2],
    ]
}

fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn compose_pose(robot: Pose6D, cam_mount: Pose6D) -> WorldPoseMat {
    let r_wr = rot3_from_euler(robot.roll_deg, robot.pitch_deg, robot.yaw_deg);
    let offset = mat3_vec(r_wr, [cam_mount.x, cam_mount.y, cam_mount.z]);
    let pos = [
        robot.x + offset[0],
        robot.y + offset[1],
        robot.z + offset[2],
    ];
    let r_rc = rot3_from_euler(cam_mount.roll_deg, cam_mount.pitch_deg, cam_mount.yaw_deg);
    let r_wc_wp = mat3_mul(r_wr, r_rc);
    // OpenCV camera axes: +X_c = -Y_w, +Y_c = -Z_w, +Z_c = +X_w
    let cam_axes_in_world = [
        [-r_wc_wp[0][1], -r_wc_wp[0][2], r_wc_wp[0][0]],
        [-r_wc_wp[1][1], -r_wc_wp[1][2], r_wc_wp[1][0]],
        [-r_wc_wp[2][1], -r_wc_wp[2][2], r_wc_wp[2][0]],
    ];
    WorldPoseMat {
        pos,
        cam_axes_in_world,
    }
}

fn world_to_cam(pt: [f64; 3], cam: &WorldPoseMat) -> [f64; 3] {
    let d = [pt[0] - cam.pos[0], pt[1] - cam.pos[1], pt[2] - cam.pos[2]];
    let m = &cam.cam_axes_in_world;
    [
        m[0][0] * d[0] + m[1][0] * d[1] + m[2][0] * d[2],
        m[0][1] * d[0] + m[1][1] * d[1] + m[2][1] * d[2],
        m[0][2] * d[0] + m[1][2] * d[1] + m[2][2] * d[2],
    ]
}

pub struct Intrinsics {
    pub fx: f64,
    pub fy: f64,
    pub cx: f64,
    pub cy: f64,
    pub lens: LensModel,
    pub k: [f64; 4],
}

impl Intrinsics {
    pub(crate) fn focal_length_px(w: f64, hfov_deg: f64, lens: LensModel) -> f64 {
        let half_rad = (hfov_deg.to_radians() * 0.5).clamp(0.1, PI * 0.49);
        match lens {
            LensModel::Fisheye => (w * 0.5) / half_rad,
            LensModel::Pinhole => (w * 0.5) / half_rad.tan(),
        }
    }

    pub fn from_config(w: f64, h: f64, hfov_deg: f64, lens: LensModel, k: [f64; 4]) -> Self {
        let f = Self::focal_length_px(w, hfov_deg, lens);
        Self {
            fx: f,
            fy: f,
            cx: w * 0.5,
            cy: h * 0.5,
            lens,
            k,
        }
    }

    fn project_world(&self, pt: [f64; 3], cam: &WorldPoseMat) -> Option<(f64, f64)> {
        self.project_cam(world_to_cam(pt, cam))
    }

    pub fn project_cam(&self, c: [f64; 3]) -> Option<(f64, f64)> {
        match self.lens {
            LensModel::Pinhole => {
                if c[2] <= 0.08 {
                    return None;
                }
                let xn = c[0] / c[2];
                let yn = c[1] / c[2];
                let r2 = xn * xn + yn * yn;
                let rad = 1.0 + self.k[0] * r2 + self.k[1] * r2 * r2;
                Some((self.cx + self.fx * xn * rad, self.cy + self.fy * yn * rad))
            }
            LensModel::Fisheye => {
                let rho = (c[0] * c[0] + c[1] * c[1]).sqrt();
                let theta = rho.atan2(c[2]);
                if theta > PI * 0.52 {
                    return None;
                }
                let t2 = theta * theta;
                let theta_d =
                    theta * (1.0 + self.k[0] * t2 + self.k[1] * t2 * t2 + self.k[2] * t2 * t2 * t2);
                let scale = if rho > 1e-9 { theta_d / rho } else { 1.0 };
                Some((
                    self.cx + self.fx * c[0] * scale,
                    self.cy + self.fy * c[1] * scale,
                ))
            }
        }
    }

    pub fn unproject(&self, px: f64, py: f64) -> [f64; 3] {
        let xd = (px - self.cx) / self.fx;
        let yd = (py - self.cy) / self.fy;
        match self.lens {
            LensModel::Pinhole => {
                let (mut x, mut y) = (xd, yd);
                if self.k[0].abs() > 1e-9 || self.k[1].abs() > 1e-9 {
                    for _ in 0..3 {
                        let r2 = x * x + y * y;
                        let rad = (1.0 + self.k[0] * r2 + self.k[1] * r2 * r2).max(0.2);
                        x = xd / rad;
                        y = yd / rad;
                    }
                }
                let inv_norm = 1.0 / (x * x + y * y + 1.0).sqrt();
                [x * inv_norm, y * inv_norm, inv_norm]
            }
            LensModel::Fisheye => {
                let theta_d = (xd * xd + yd * yd).sqrt();
                if theta_d < 1e-9 {
                    return [0.0, 0.0, 1.0];
                }
                let mut theta = theta_d;
                if self.k[0].abs() > 1e-9 || self.k[1].abs() > 1e-9 || self.k[2].abs() > 1e-9 {
                    for _ in 0..3 {
                        let t2 = theta * theta;
                        let t4 = t2 * t2;
                        let t6 = t4 * t2;
                        let f = theta * (1.0 + self.k[0] * t2 + self.k[1] * t4 + self.k[2] * t6)
                            - theta_d;
                        let df = 1.0
                            + 3.0 * self.k[0] * t2
                            + 5.0 * self.k[1] * t4
                            + 7.0 * self.k[2] * t6;
                        if df.abs() > 1e-6 {
                            theta = (theta - f / df).clamp(0.0, PI * 0.5);
                        }
                    }
                }
                let (st, ct) = theta.sin_cos();
                [st * (xd / theta_d), st * (yd / theta_d), ct]
            }
        }
    }
}

struct QuadInCam {
    center: [f64; 3],
    right: [f64; 3],
    down: [f64; 3],
    normal: [f64; 3],
    half_w: f64,
    half_h: f64,
    plane_d: f64,
}

impl QuadInCam {
    fn from_wpilib_tag(
        tag: Pose6D,
        width_m: f64,
        height_m: f64,
        cam: &WorldPoseMat,
    ) -> Result<Self, ()> {
        let r_tag = rot3_from_euler(tag.roll_deg, tag.pitch_deg, tag.yaw_deg);
        let center = world_to_cam([tag.x, tag.y, tag.z], cam);
        let wp_x = [r_tag[0][0], r_tag[1][0], r_tag[2][0]];
        let wp_y = [r_tag[0][1], r_tag[1][1], r_tag[2][1]];
        let wp_z = [r_tag[0][2], r_tag[1][2], r_tag[2][2]];
        let cam_dir = |v: [f64; 3]| -> [f64; 3] {
            let m = &cam.cam_axes_in_world;
            [
                m[0][0] * v[0] + m[1][0] * v[1] + m[2][0] * v[2],
                m[0][1] * v[0] + m[1][1] * v[1] + m[2][1] * v[2],
                m[0][2] * v[0] + m[1][2] * v[1] + m[2][2] * v[2],
            ]
        };
        // Tag front faces +X_wp, so normal pointing INTO tag from viewer is -X_wp.
        let normal = cam_dir([-wp_x[0], -wp_x[1], -wp_x[2]]);
        let plane_d = dot(center, normal);
        // Backface cull: camera is at origin so ray to center hits front iff plane_d > 0.
        if plane_d <= 0.1 || center[2] < -0.5 {
            return Err(());
        }
        let right = cam_dir([wp_y[0], wp_y[1], wp_y[2]]);
        let down = cam_dir([-wp_z[0], -wp_z[1], -wp_z[2]]);
        Ok(Self {
            center,
            right,
            down,
            normal,
            half_w: width_m * 0.5,
            half_h: height_m * 0.5,
            plane_d,
        })
    }

    fn bbox(&self, intr: &Intrinsics, w: u32, h: u32) -> Option<(u32, u32, u32, u32)> {
        let mut min_x = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        let mut any = false;
        // Sample perimeter including edge midpoints to safely bound curved fisheye edges.
        for su in [-1.0, 0.0, 1.0] {
            for sv in [-1.0, 0.0, 1.0] {
                let pt = [
                    self.center[0]
                        + su * self.half_w * self.right[0]
                        + sv * self.half_h * self.down[0],
                    self.center[1]
                        + su * self.half_w * self.right[1]
                        + sv * self.half_h * self.down[1],
                    self.center[2]
                        + su * self.half_w * self.right[2]
                        + sv * self.half_h * self.down[2],
                ];
                if let Some((px, py)) = intr.project_cam(pt) {
                    min_x = min_x.min(px);
                    max_x = max_x.max(px);
                    min_y = min_y.min(py);
                    max_y = max_y.max(py);
                    any = true;
                }
            }
        }
        if !any {
            return None;
        }
        let x0 = (min_x.floor() as i32 - 2).clamp(0, w as i32 - 1) as u32;
        let y0 = (min_y.floor() as i32 - 2).clamp(0, h as i32 - 1) as u32;
        let x1 = (max_x.ceil() as i32 + 2).clamp(0, w as i32 - 1) as u32;
        let y1 = (max_y.ceil() as i32 + 2).clamp(0, h as i32 - 1) as u32;
        if x1 <= x0 || y1 <= y0 || (x1 - x0) < 6 || (y1 - y0) < 6 {
            return None;
        }
        Some((x0, y0, x1, y1))
    }

    #[inline]
    fn intersect_uv(&self, dir: [f64; 3]) -> Option<(f64, f64)> {
        let denom = dot(dir, self.normal);
        if denom <= 1e-4 {
            return None;
        }
        let t = self.plane_d / denom;
        if t <= 0.1 {
            return None;
        }
        let hx = t * dir[0] - self.center[0];
        let hy = t * dir[1] - self.center[1];
        let hz = t * dir[2] - self.center[2];
        let u = (hx * self.right[0] + hy * self.right[1] + hz * self.right[2]) / self.half_w;
        if !(-1.0..=1.0).contains(&u) {
            return None;
        }
        let v = (hx * self.down[0] + hy * self.down[1] + hz * self.down[2]) / self.half_h;
        if !(-1.0..=1.0).contains(&v) {
            return None;
        }
        Some((u, v))
    }
}

#[cfg(test)]
/// Computes `(mean_luma, min_luma, max_luma)` for tests & diagnostics.
pub fn luma_stats(nv12: &[u8], w: u32, h: u32) -> (f64, u8, u8) {
    let y_len = (w * h) as usize;
    let y = &nv12[..y_len.min(nv12.len())];
    if y.is_empty() {
        return (0.0, 0, 0);
    }
    let mut sum = 0u64;
    let mut lo = 255u8;
    let mut hi = 0u8;
    for &b in y {
        sum += b as u64;
        lo = lo.min(b);
        hi = hi.max(b);
    }
    (sum as f64 / y.len() as f64, lo, hi)
}
