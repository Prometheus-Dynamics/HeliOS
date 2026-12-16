use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum LensModel {
    #[default]
    Fisheye,
    Pinhole,
}

impl LensModel {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "fisheye" | "equidistant" | "kannala_brandt" | "kb" => Ok(Self::Fisheye),
            "pinhole" | "brown_conrady" | "perspective" => Ok(Self::Pinhole),
            other => Err(format!("unsupported lens model {other:?}")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fisheye => "fisheye",
            Self::Pinhole => "pinhole",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SimScene {
    #[default]
    Frc2026,
    Ftc2026,
    Ftc2027,
    EmptyFrc,
    EmptyFtc,
    OpenWorld,
    Charuco,
    Macbeth,
    External,
}

impl SimScene {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "frc2026"
            | "frc2026_rebuilt"
            | "2026-rebuilt-welded"
            | "2026-rebuilt-andymark"
            | "field"
            | "frc" => Ok(Self::Frc2026),
            "ftc2026" | "ftc2026_decode" | "2025-2026-ftc-decode" => Ok(Self::Ftc2026),
            "ftc2027" | "2026-2027-ftc-biobuzz" | "ftc" => Ok(Self::Ftc2027),
            "empty-frc" | "empty_frc" => Ok(Self::EmptyFrc),
            "empty-ftc" | "empty_ftc" => Ok(Self::EmptyFtc),
            "open-world" | "open_world" | "empty" | "none" => Ok(Self::OpenWorld),
            "charuco" | "calibration" => Ok(Self::Charuco),
            "macbeth" | "color" => Ok(Self::Macbeth),
            "external" | "studio" | "gpu" => Ok(Self::External),
            other => Err(format!("unsupported scene {other:?}")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum SimMotion {
    Static,
    #[default]
    Orbit,
    Drive,
    Waypoints,
    CharucoSweep,
    PoseDriven,
}

impl SimMotion {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "static" => Ok(Self::Static),
            "orbit" => Ok(Self::Orbit),
            "drive" => Ok(Self::Drive),
            "waypoints" | "trajectory" => Ok(Self::Waypoints),
            "charuco-sweep" | "charuco_sweep" | "sweep" => Ok(Self::CharucoSweep),
            "pose-driven" | "pose_driven" | "external" => Ok(Self::PoseDriven),
            other => Err(format!("unsupported motion {other:?}")),
        }
    }
}

fn default_waypoint_duration() -> f64 {
    2.0
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Waypoint {
    #[serde(flatten)]
    pub pose: Pose6D,
    #[serde(default)]
    pub dwell_s: f64,
    #[serde(default = "default_waypoint_duration")]
    pub duration_s: f64,
}

impl Default for Waypoint {
    fn default() -> Self {
        Self {
            pose: Pose6D::default(),
            dwell_s: 0.0,
            duration_s: default_waypoint_duration(),
        }
    }
}

/// 6-DoF pose in WPILib meters & degrees (+X forward, +Y left, +Z up).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct Pose6D {
    #[serde(default)]
    pub x: f64,
    #[serde(default)]
    pub y: f64,
    #[serde(default)]
    pub z: f64,
    #[serde(default, alias = "roll")]
    pub roll_deg: f64,
    #[serde(default, alias = "pitch")]
    pub pitch_deg: f64,
    #[serde(default, alias = "yaw")]
    pub yaw_deg: f64,
}

impl Pose6D {
    pub fn from_value(v: &Value) -> Option<Self> {
        if let Some(arr) = v.as_array()
            && arr.len() >= 3
        {
            let f = |i: usize| arr.get(i).and_then(Value::as_f64).unwrap_or(0.0);
            return Some(Self {
                x: f(0),
                y: f(1),
                z: f(2),
                roll_deg: f(3),
                pitch_deg: f(4),
                yaw_deg: f(5),
            });
        }
        let obj = v.as_object()?;
        let num = |keys: &[&str]| -> f64 {
            for k in keys {
                if let Some(val) = obj.get(*k).and_then(Value::as_f64)
                    && val.is_finite()
                {
                    return val;
                }
            }
            0.0
        };
        let to_deg = |rad_keys: &[&str], deg_keys: &[&str]| -> f64 {
            for k in deg_keys {
                if let Some(val) = obj.get(*k).and_then(Value::as_f64)
                    && val.is_finite()
                {
                    return val;
                }
            }
            for k in rad_keys {
                if let Some(val) = obj.get(*k).and_then(Value::as_f64)
                    && val.is_finite()
                {
                    return val.to_degrees();
                }
            }
            0.0
        };
        let has_euler = obj.contains_key("roll_deg")
            || obj.contains_key("pitch_deg")
            || obj.contains_key("yaw_deg")
            || obj.contains_key("roll")
            || obj.contains_key("pitch")
            || obj.contains_key("yaw")
            || obj.contains_key("roll_rad")
            || obj.contains_key("pitch_rad")
            || obj.contains_key("yaw_rad");
        let (roll_deg, pitch_deg, yaw_deg) = if !has_euler
            && let Some(q) = obj.get("quat").and_then(Value::as_array)
            && q.len() >= 4
        {
            quat_to_euler_deg(
                q[0].as_f64().unwrap_or(1.0),
                q[1].as_f64().unwrap_or(0.0),
                q[2].as_f64().unwrap_or(0.0),
                q[3].as_f64().unwrap_or(0.0),
            )
        } else if !has_euler && obj.contains_key("qw") {
            quat_to_euler_deg(num(&["qw"]), num(&["qx"]), num(&["qy"]), num(&["qz"]))
        } else {
            (
                to_deg(
                    &["roll_rad", "rx_rad"],
                    &["roll_deg", "roll", "rx_deg", "rx"],
                ),
                to_deg(
                    &["pitch_rad", "ry_rad"],
                    &["pitch_deg", "pitch", "ry_deg", "ry"],
                ),
                to_deg(&["yaw_rad", "rz_rad"], &["yaw_deg", "yaw", "rz_deg", "rz"]),
            )
        };
        let tx = obj
            .get("translation")
            .and_then(Value::as_array)
            .filter(|a| a.len() >= 3);
        Some(Self {
            x: tx
                .and_then(|a| a[0].as_f64())
                .unwrap_or_else(|| num(&["x", "x_m"])),
            y: tx
                .and_then(|a| a[1].as_f64())
                .unwrap_or_else(|| num(&["y", "y_m"])),
            z: tx
                .and_then(|a| a[2].as_f64())
                .unwrap_or_else(|| num(&["z", "z_m"])),
            roll_deg,
            pitch_deg,
            yaw_deg,
        })
    }
}

fn quat_to_euler_deg(w: f64, x: f64, y: f64, z: f64) -> (f64, f64, f64) {
    let norm = (w * w + x * x + y * y + z * z).sqrt();
    if norm <= 1e-12 {
        return (0.0, 0.0, 0.0);
    }
    let (w, x, y, z) = (w / norm, x / norm, y / norm, z / norm);
    let sinr_cosp = 2.0 * (w * x + y * z);
    let cosr_cosp = 1.0 - 2.0 * (x * x + y * y);
    let roll = sinr_cosp.atan2(cosr_cosp).to_degrees();
    let sinp = (2.0 * (w * y - z * x)).clamp(-1.0, 1.0);
    let pitch = sinp.asin().to_degrees();
    let siny_cosp = 2.0 * (w * z + x * y);
    let cosy_cosp = 1.0 - 2.0 * (y * y + z * z);
    let yaw = siny_cosp.atan2(cosy_cosp).to_degrees();
    (roll, pitch, yaw)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SimConfig {
    pub name: String,
    pub serial: String,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub hfov_deg: f64,
    pub lens_model: LensModel,
    pub distortion: [f64; 4],
    pub exposure_us: u32,
    pub gain_db: f64,
    pub noise_sigma: f64,
    pub scene: SimScene,
    pub motion: SimMotion,
    pub robot_pose: Pose6D,
    pub camera_pose: Pose6D,
    #[serde(default)]
    pub waypoints: Vec<Waypoint>,
    #[serde(default = "default_true")]
    pub waypoints_loop: bool,
    pub nt4_server: Option<String>,
}

impl Default for SimConfig {
    fn default() -> Self {
        Self {
            name: "sim-cam-0".to_owned(),
            serial: "sim-00000001".to_owned(),
            width: 1280,
            height: 800,
            fps: 60.0,
            hfov_deg: 120.0,
            lens_model: LensModel::Fisheye,
            distortion: [0.0; 4],
            exposure_us: 2500,
            gain_db: 1.0,
            noise_sigma: 2.0,
            scene: SimScene::Frc2026,
            motion: SimMotion::Orbit,
            // Positioned on the FRC 2026 field looking +X toward Reef tags 3 & 4 (~2.0 m away).
            robot_pose: Pose6D {
                x: 9.3,
                y: 4.15,
                z: 0.0,
                roll_deg: 0.0,
                pitch_deg: 0.0,
                yaw_deg: 0.0,
            },
            camera_pose: Pose6D {
                x: 0.25,
                y: 0.0,
                z: 0.45,
                roll_deg: 0.0,
                pitch_deg: 0.0,
                yaw_deg: 0.0,
            },
            waypoints: Vec::new(),
            waypoints_loop: true,
            nt4_server: None,
        }
    }
}

impl SimConfig {
    pub fn sanitize(&mut self) {
        self.width = self.width.clamp(64, 3840) & !1;
        self.height = self.height.clamp(64, 2160) & !1;
        if !self.fps.is_finite() {
            self.fps = 60.0;
        }
        self.fps = self.fps.clamp(1.0, 240.0);
        if !self.hfov_deg.is_finite() {
            self.hfov_deg = 120.0;
        }
        self.hfov_deg = self.hfov_deg.clamp(20.0, 175.0);
        self.exposure_us = self.exposure_us.clamp(20, 100_000);
        if !self.gain_db.is_finite() {
            self.gain_db = 1.0;
        }
        self.gain_db = self.gain_db.clamp(0.0, 36.0);
        if !self.noise_sigma.is_finite() {
            self.noise_sigma = 0.0;
        }
        self.noise_sigma = self.noise_sigma.clamp(0.0, 40.0);
    }

    pub fn isp1_size(&self) -> (u32, u32) {
        if self.width >= 640 && self.height >= 400 {
            (640, 400)
        } else {
            (
                (self.width / 2).max(32) & !1,
                (self.height / 2).max(32) & !1,
            )
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ConfigPatch {
    pub name: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub hfov_deg: Option<f64>,
    pub lens_model: Option<LensModel>,
    pub distortion: Option<[f64; 4]>,
    pub exposure_us: Option<u32>,
    pub gain_db: Option<f64>,
    pub noise_sigma: Option<f64>,
    pub scene: Option<SimScene>,
    pub motion: Option<SimMotion>,
    pub robot_pose: Option<Pose6D>,
    pub camera_pose: Option<Pose6D>,
    pub waypoints: Option<Vec<Waypoint>>,
    pub waypoints_loop: Option<bool>,
    pub nt4_server: Option<Option<String>>,
}

pub struct ExternalFrame {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
    pub updated: Instant,
}

pub struct SimState {
    pub config: SimConfig,
    pub calibrations_dir: Option<std::path::PathBuf>,
    pub controls_seq: u64,
    pub mode_switches: u64,
    pub isp_changes: u64,
    pub auto_exposure: bool,
    pub brightness: i32,
    pub contrast: f64,
    pub saturation: f64,
    pub sharpness: f64,
    pub wb_mode: String,
    pub red_gain: f64,
    pub blue_gain: f64,
    pub colour_temperature: u32,
    pub flicker: String,
    pub ae_target: i32,
    pub preview_fps_milli: u32,
    pub preview_max_width: u32,
    pub preview_quality: u8,
    pub isp0_enabled: bool,
    pub isp1_enabled: bool,
    pub led_ring: Vec<[u8; 4]>,
    pub external_frame: Option<ExternalFrame>,
    pub frame_count: u64,
    pub fps_actual: f64,
    pub orion_addr: String,
    pub http_url: String,
    pub sim_url: String,
    pub children: Vec<u32>,
    pub started: Instant,
    pub stop: Arc<AtomicBool>,
}

impl SimState {
    pub fn new(config: SimConfig, stop: Arc<AtomicBool>) -> Self {
        Self {
            config,
            calibrations_dir: None,
            controls_seq: 1,
            mode_switches: 0,
            isp_changes: 0,
            auto_exposure: false,
            brightness: 0,
            contrast: 1.0,
            saturation: 1.0,
            sharpness: 1.0,
            wb_mode: "auto".to_owned(),
            red_gain: 1.0,
            blue_gain: 1.0,
            colour_temperature: 4500,
            flicker: "off".to_owned(),
            ae_target: 0,
            preview_fps_milli: 30_000,
            preview_max_width: 1280,
            preview_quality: 82,
            isp0_enabled: true,
            isp1_enabled: true,
            led_ring: vec![[0, 0, 0, 0]; 16],
            external_frame: None,
            frame_count: 0,
            fps_actual: 0.0,
            orion_addr: String::new(),
            http_url: String::new(),
            sim_url: String::new(),
            children: Vec::new(),
            started: Instant::now(),
            stop,
        }
    }

    pub fn sync_calibrations(&self) {
        if let Some(dir) = &self.calibrations_dir {
            sync_sim_calibration_files(dir, &self.config);
        }
    }

    pub fn apply_patch(&mut self, patch: ConfigPatch) -> bool {
        let mut size_changed = false;
        let mut sync_needed = false;
        if let Some(name) = patch.name {
            self.config.name = name;
        }
        if let Some(w) = patch.width
            && w != self.config.width
        {
            self.config.width = w;
            size_changed = true;
            sync_needed = true;
            self.mode_switches += 1;
        }
        if let Some(h) = patch.height
            && h != self.config.height
        {
            self.config.height = h;
            size_changed = true;
            sync_needed = true;
            self.mode_switches += 1;
        }
        if let Some(fps) = patch.fps {
            self.config.fps = fps;
        }
        if let Some(hfov) = patch.hfov_deg {
            self.config.hfov_deg = hfov;
            sync_needed = true;
        }
        if let Some(lens) = patch.lens_model {
            self.config.lens_model = lens;
            sync_needed = true;
        }
        if let Some(dist) = patch.distortion {
            self.config.distortion = dist;
            sync_needed = true;
        }
        if let Some(exp) = patch.exposure_us {
            self.config.exposure_us = exp;
        }
        if let Some(gain) = patch.gain_db {
            self.config.gain_db = gain;
        }
        if let Some(noise) = patch.noise_sigma {
            self.config.noise_sigma = noise;
        }
        if let Some(scene) = patch.scene {
            self.config.scene = scene;
            if self.config.motion != SimMotion::PoseDriven
                && self.config.motion != SimMotion::Waypoints
            {
                match scene {
                    SimScene::Ftc2026 | SimScene::Ftc2027 | SimScene::EmptyFtc => {
                        self.config.robot_pose = Pose6D {
                            x: 1.818,
                            y: 1.60,
                            z: 0.0,
                            roll_deg: 0.0,
                            pitch_deg: 0.0,
                            yaw_deg: 90.0,
                        };
                    }
                    SimScene::Frc2026 | SimScene::EmptyFrc => {
                        self.config.robot_pose = Pose6D {
                            x: 9.3,
                            y: 4.15,
                            z: 0.0,
                            roll_deg: 0.0,
                            pitch_deg: 0.0,
                            yaw_deg: 0.0,
                        };
                    }
                    SimScene::OpenWorld => {
                        self.config.robot_pose = Pose6D::default();
                    }
                    _ => {}
                }
            }
        }
        if let Some(motion) = patch.motion {
            self.config.motion = motion;
        }
        if let Some(pose) = patch.robot_pose {
            self.config.robot_pose = pose;
        }
        if let Some(pose) = patch.camera_pose {
            self.config.camera_pose = pose;
            sync_needed = true;
        }
        if let Some(waypoints) = patch.waypoints {
            self.config.waypoints = waypoints;
        }
        if let Some(looping) = patch.waypoints_loop {
            self.config.waypoints_loop = looping;
        }
        if let Some(nt4) = patch.nt4_server {
            self.config.nt4_server = nt4;
        }
        self.config.sanitize();
        self.controls_seq += 1;
        if sync_needed {
            self.sync_calibrations();
        }
        size_changed
    }

    pub fn effective_robot_pose(&self, elapsed_s: f64) -> Pose6D {
        let base = self.config.robot_pose;
        match self.config.motion {
            SimMotion::Static | SimMotion::PoseDriven => base,
            SimMotion::Orbit => {
                let phase = elapsed_s * 0.7;
                Pose6D {
                    x: base.x + 0.18 * phase.cos(),
                    y: base.y + 0.22 * phase.sin(),
                    z: base.z,
                    roll_deg: base.roll_deg,
                    pitch_deg: base.pitch_deg + 1.5 * (phase * 1.3).sin(),
                    yaw_deg: base.yaw_deg + 6.0 * (phase * 0.8).sin(),
                }
            }
            SimMotion::Drive => {
                let phase = elapsed_s * 0.45;
                Pose6D {
                    x: base.x + 0.45 * phase.sin(),
                    y: base.y + 0.35 * (phase * 0.5).sin(),
                    z: base.z,
                    roll_deg: base.roll_deg,
                    pitch_deg: base.pitch_deg,
                    yaw_deg: base.yaw_deg + 10.0 * (phase * 0.5).cos(),
                }
            }
            SimMotion::Waypoints => evaluate_waypoints(
                &self.config.waypoints,
                self.config.waypoints_loop,
                elapsed_s,
                base,
            ),
            SimMotion::CharucoSweep => {
                let phase = elapsed_s * 0.85;
                Pose6D {
                    x: -0.95 + 0.12 * (phase * 0.7).sin(),
                    y: 0.22 * phase.sin(),
                    z: 0.0,
                    roll_deg: 4.0 * (phase * 1.1).sin(),
                    pitch_deg: 6.0 * (phase * 0.9).cos(),
                    yaw_deg: 12.0 * (phase * 0.6).sin(),
                }
            }
        }
    }
}

fn shortest_angle_delta_deg(from: f64, to: f64) -> f64 {
    ((to - from + 540.0).rem_euclid(360.0)) - 180.0
}

fn lerp_pose(a: Pose6D, b: Pose6D, u: f64) -> Pose6D {
    let t = 0.5 - 0.5 * (std::f64::consts::PI * u.clamp(0.0, 1.0)).cos();
    Pose6D {
        x: a.x + (b.x - a.x) * t,
        y: a.y + (b.y - a.y) * t,
        z: a.z + (b.z - a.z) * t,
        roll_deg: a.roll_deg + shortest_angle_delta_deg(a.roll_deg, b.roll_deg) * t,
        pitch_deg: a.pitch_deg + shortest_angle_delta_deg(a.pitch_deg, b.pitch_deg) * t,
        yaw_deg: a.yaw_deg + shortest_angle_delta_deg(a.yaw_deg, b.yaw_deg) * t,
    }
}

pub fn evaluate_waypoints(
    waypoints: &[Waypoint],
    looping: bool,
    elapsed_s: f64,
    fallback: Pose6D,
) -> Pose6D {
    if waypoints.is_empty() {
        return fallback;
    }
    if waypoints.len() == 1 {
        return waypoints[0].pose;
    }
    let n = waypoints.len();
    let segs = if looping { n } else { n - 1 };
    let initial_dwell = waypoints[0].dwell_s.max(0.0);
    let mut period = initial_dwell;
    for s in 0..segs {
        let next = &waypoints[(s + 1) % n];
        period += next.duration_s.max(0.05) + next.dwell_s.max(0.0);
    }
    if period <= 1e-6 {
        return waypoints[0].pose;
    }
    let t = if looping {
        elapsed_s.max(0.0).rem_euclid(period)
    } else if elapsed_s >= period {
        return waypoints[n - 1].pose;
    } else {
        elapsed_s.max(0.0)
    };
    if t < initial_dwell {
        return waypoints[0].pose;
    }
    let mut cursor = initial_dwell;
    for s in 0..segs {
        let from = waypoints[s].pose;
        let next = &waypoints[(s + 1) % n];
        let travel = next.duration_s.max(0.05);
        if t < cursor + travel {
            return lerp_pose(from, next.pose, (t - cursor) / travel);
        }
        cursor += travel;
        let dwell = next.dwell_s.max(0.0);
        if t < cursor + dwell {
            return next.pose;
        }
        cursor += dwell;
    }
    waypoints[if looping { 0 } else { n - 1 }].pose
}

fn euler_deg_to_quat_wxyz(roll_deg: f64, pitch_deg: f64, yaw_deg: f64) -> [f64; 4] {
    let (sr, cr) = (roll_deg.to_radians() * 0.5).sin_cos();
    let (sp, cp) = (pitch_deg.to_radians() * 0.5).sin_cos();
    let (sy, cy) = (yaw_deg.to_radians() * 0.5).sin_cos();
    let w = cr * cp * cy + sr * sp * sy;
    let x = sr * cp * cy - cr * sp * sy;
    let y = cr * sp * cy + sr * cp * sy;
    let z = cr * cp * sy - sr * sp * cy;
    let norm = (w * w + x * x + y * y + z * z).sqrt().max(1e-12);
    [w / norm, x / norm, y / norm, z / norm]
}

fn write_json_atomic(path: &std::path::Path, value: &Value) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("json.tmp");
    if let Ok(bytes) = serde_json::to_vec_pretty(value)
        && std::fs::write(&tmp, bytes).is_ok()
    {
        let _ = std::fs::rename(&tmp, path);
    }
}

/// Writes exact camera calibrations (`{w}x{h}.json`) and mount transforms (`mount.json`) for
/// `cam0.isp0` and `cam0.isp1` so HeliOS / Eidos sees exact intrinsics matching the renderer.
pub fn sync_sim_calibration_files(calibrations_dir: &std::path::Path, config: &SimConfig) {
    let mount_q = euler_deg_to_quat_wxyz(
        config.camera_pose.roll_deg,
        config.camera_pose.pitch_deg,
        config.camera_pose.yaw_deg,
    );
    let mount_json = serde_json::json!({
        "translation": {
            "x": config.camera_pose.x,
            "y": config.camera_pose.y,
            "z": config.camera_pose.z,
        },
        "rotation": {
            "w": mount_q[0],
            "x": mount_q[1],
            "y": mount_q[2],
            "z": mount_q[3],
        },
    });
    let (w1, h1) = config.isp1_size();
    for (stream, w, h) in [
        ("cam0.isp0", config.width, config.height),
        ("cam0.isp1", w1, h1),
    ] {
        let dir = calibrations_dir.join(stream);
        write_json_atomic(&dir.join("mount.json"), &mount_json);
        let f = crate::render::Intrinsics::focal_length_px(
            w as f64,
            config.hfov_deg,
            config.lens_model,
        );
        let cx = (w as f64) * 0.5 - 0.5;
        let cy = (h as f64) * 0.5 - 0.5;
        let dist_sigma = if config.lens_model == LensModel::Fisheye {
            serde_json::json!([0.001, 0.001, 0.001, 0.001])
        } else {
            serde_json::json!([0.001, 0.001, 0.0001, 0.0001, 0.001])
        };
        let cal_json = serde_json::json!({
            "lens": config.lens_model.as_str(),
            "fx": f,
            "fy": f,
            "cx": cx,
            "cy": cy,
            "skew": 0.0,
            "k1": config.distortion[0],
            "k2": config.distortion[1],
            "k3": config.distortion[2],
            "k4": config.distortion[3],
            "p1": 0.0,
            "p2": 0.0,
            "width": w,
            "height": h,
            "uncertainty": {
                "kind": "known",
                "rms_px": 0.0,
                "views": 0,
                "sigma": {
                    "fx": (f * 0.001 * 1e6).round() / 1e6,
                    "fy": (f * 0.001 * 1e6).round() / 1e6,
                    "cx": 0.25,
                    "cy": 0.25,
                    "distortion": dist_sigma,
                },
            },
        });
        write_json_atomic(&dir.join(format!("{w}x{h}.json")), &cal_json);
    }
}
