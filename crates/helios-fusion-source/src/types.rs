//! Canonical cross-plugin Daedalus wire types (`eidos:multi_tag_pose`, `lemnos:imu_sample`,
//! `lemnos:orientation`) and parsers for Limelight NT4, PhotonVision NT4, and peer HeliOS/Orion
//! detection & IMU streams.

use daedalus_derive::{Type, WireForm};
use daedalus_types::{Field, Scalar, TypeExpr, TypeKey, Typed, Variant, WireForm as WireFormTrait};
use serde_json::Value;

macro_rules! field_def {
    ($name:expr, $ty:expr) => {
        Field {
            name: $name,
            ty: $ty,
        }
    };
}

const fn unit_variant(name: &'static str) -> Variant {
    Variant {
        name,
        payload: None,
    }
}

const BOOL_TYPE: TypeExpr = TypeExpr::Scalar(Scalar::Bool);
const U32_TYPE: TypeExpr = TypeExpr::Scalar(Scalar::U32);
const U64_TYPE: TypeExpr = TypeExpr::Scalar(Scalar::U64);
const FLOAT_TYPE: TypeExpr = TypeExpr::Scalar(Scalar::Float);

const STATUS: TypeExpr = TypeExpr::Enum(&[
    unit_variant("uncalibrated"),
    unit_variant("calibrated"),
    unit_variant("image_size_mismatch"),
]);
const ROW3: [TypeExpr; 3] = [FLOAT_TYPE; 3];
const ROW3_TYPE: TypeExpr = TypeExpr::Tuple(&ROW3);
const MATRIX3: [TypeExpr; 3] = [ROW3_TYPE; 3];
const TRANSLATION: TypeExpr = TypeExpr::Struct(&[
    field_def!("x", FLOAT_TYPE),
    field_def!("y", FLOAT_TYPE),
    field_def!("z", FLOAT_TYPE),
]);
const SE3: TypeExpr = TypeExpr::Struct(&[
    field_def!("rotation", TypeExpr::Tuple(&MATRIX3)),
    field_def!("translation", TRANSLATION),
]);
const ROW6: [TypeExpr; 6] = [FLOAT_TYPE; 6];
const ROW6_TYPE: TypeExpr = TypeExpr::Tuple(&ROW6);
const MATRIX6: [TypeExpr; 6] = [ROW6_TYPE; 6];
const COVARIANCE: TypeExpr = TypeExpr::Tuple(&MATRIX6);
const OPTIONAL_COVARIANCE: TypeExpr = TypeExpr::Optional(&COVARIANCE);
const CANDIDATE: TypeExpr = TypeExpr::Struct(&[
    field_def!("camera_from_object", SE3),
    field_def!("rms_px", FLOAT_TYPE),
]);
const SQUARE_SOLUTION: TypeExpr = TypeExpr::Struct(&[
    field_def!("best", CANDIDATE),
    field_def!("alternative", TypeExpr::Optional(&CANDIDATE)),
    field_def!("ambiguity", FLOAT_TYPE),
]);
const MULTI_TAG_TAG: TypeExpr = TypeExpr::Struct(&[
    field_def!("id", U32_TYPE),
    field_def!("single", SQUARE_SOLUTION),
    field_def!("camera_from_tag", SE3),
    field_def!("rms_px", FLOAT_TYPE),
    field_def!("inlier", BOOL_TYPE),
]);

const MULTI_TAG_POSE_EXPR: TypeExpr = TypeExpr::Struct(&[
    field_def!("timestamp_ns", U64_TYPE),
    field_def!("sequence", U64_TYPE),
    field_def!("status", STATUS),
    field_def!("valid", BOOL_TYPE),
    field_def!("camera_from_reference", SE3),
    field_def!("reference_from_camera", SE3),
    field_def!("reference_from_rig", TypeExpr::Optional(&SE3)),
    field_def!("rms_px", FLOAT_TYPE),
    field_def!("inlier_tags", U32_TYPE),
    field_def!("ambiguity", FLOAT_TYPE),
    field_def!("unknown_tags", U32_TYPE),
    field_def!("unsolved_tags", U32_TYPE),
    field_def!("tags", TypeExpr::List(&MULTI_TAG_TAG)),
    field_def!("covariance", OPTIONAL_COVARIANCE),
]);

const SE3_BYTES: usize = 12 * 8;
/// Fixed wire length of [`ExternalPose`] (`tags = []`, `covariance = None`, `reference_from_rig = Some`).
const EXTERNAL_POSE_WIRE_LEN: usize =
    16 + 4 + 1 + SE3_BYTES + SE3_BYTES + 1 + SE3_BYTES + 8 + 4 + 8 + 4 + 4 + 4 + 1;

/// Rigid SE(3) transform (3x3 row-major rotation matrix + 3D translation in metres).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Se3 {
    pub rotation: [[f64; 3]; 3],
    pub translation: [f64; 3],
}

impl Default for Se3 {
    fn default() -> Self {
        Self::identity()
    }
}

impl Se3 {
    pub const fn identity() -> Self {
        Self {
            rotation: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            translation: [0.0, 0.0, 0.0],
        }
    }

    pub fn from_quat_translation(qw: f64, qx: f64, qy: f64, qz: f64, t: [f64; 3]) -> Self {
        let n = (qw * qw + qx * qx + qy * qy + qz * qz).sqrt();
        let (w, x, y, z) = if n > 1e-12 && n.is_finite() {
            (qw / n, qx / n, qy / n, qz / n)
        } else {
            (1.0, 0.0, 0.0, 0.0)
        };
        let rotation = [
            [
                1.0 - 2.0 * (y * y + z * z),
                2.0 * (x * y - w * z),
                2.0 * (x * z + w * y),
            ],
            [
                2.0 * (x * y + w * z),
                1.0 - 2.0 * (x * x + z * z),
                2.0 * (y * z - w * x),
            ],
            [
                2.0 * (x * z - w * y),
                2.0 * (y * z + w * x),
                1.0 - 2.0 * (x * x + y * y),
            ],
        ];
        Self {
            rotation,
            translation: t,
        }
    }

    pub fn from_euler_rad_translation(roll: f64, pitch: f64, yaw: f64, t: [f64; 3]) -> Self {
        let (qw, qx, qy, qz) = euler_to_quat(roll, pitch, yaw);
        Self::from_quat_translation(qw, qx, qy, qz, t)
    }

    /// Rigid inverse: `R^T` and `-R^T * t`.
    pub fn inverse(&self) -> Self {
        let r = self.rotation;
        let rt = [
            [r[0][0], r[1][0], r[2][0]],
            [r[0][1], r[1][1], r[2][1]],
            [r[0][2], r[1][2], r[2][2]],
        ];
        let [tx, ty, tz] = self.translation;
        Self {
            rotation: rt,
            translation: [
                -(rt[0][0] * tx + rt[0][1] * ty + rt[0][2] * tz),
                -(rt[1][0] * tx + rt[1][1] * ty + rt[1][2] * tz),
                -(rt[2][0] * tx + rt[2][1] * ty + rt[2][2] * tz),
            ],
        }
    }
}

/// External robot/camera pose encoded identically to Eidos's `eidos:multi_tag_pose` wire form so
/// Limelight NT4, PhotonVision NT4, and peer HeliOS/Raze Orion pose sources plug directly into
/// `eidos:localization.imu_fuse`, `eidos:localization.multi_pose_fuse`, and `eidos:export.apriltag_json`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ExternalPose {
    pub timestamp_ns: u64,
    pub sequence: u64,
    pub valid: bool,
    pub reference_from_rig: Se3,
    pub rms_px: f64,
    pub inlier_tags: u32,
    pub ambiguity: f64,
}

impl Typed for ExternalPose {
    const KEY: TypeKey = TypeKey::new("eidos:multi_tag_pose");
    const EXPR: TypeExpr = MULTI_TAG_POSE_EXPR;
}

fn write_se3(out: &mut [u8], pos: &mut usize, se3: &Se3) {
    for row in &se3.rotation {
        for &v in row {
            out[*pos..*pos + 8].copy_from_slice(&v.to_le_bytes());
            *pos += 8;
        }
    }
    for &v in &se3.translation {
        out[*pos..*pos + 8].copy_from_slice(&v.to_le_bytes());
        *pos += 8;
    }
}

fn read_se3(bytes: &[u8], pos: &mut usize) -> Option<Se3> {
    if *pos + SE3_BYTES > bytes.len() {
        return None;
    }
    let mut rotation = [[0.0_f64; 3]; 3];
    for row in &mut rotation {
        for cell in row {
            *cell = f64::from_le_bytes(bytes[*pos..*pos + 8].try_into().ok()?);
            *pos += 8;
        }
    }
    let mut translation = [0.0_f64; 3];
    for cell in &mut translation {
        *cell = f64::from_le_bytes(bytes[*pos..*pos + 8].try_into().ok()?);
        *pos += 8;
    }
    Some(Se3 {
        rotation,
        translation,
    })
}

impl WireFormTrait for ExternalPose {
    fn wire_len(&self) -> usize {
        EXTERNAL_POSE_WIRE_LEN
    }

    fn write_wire(&self, out: &mut [u8]) -> usize {
        let mut pos = 0;
        let put_u32 = |out: &mut [u8], pos: &mut usize, v: u32| {
            out[*pos..*pos + 4].copy_from_slice(&v.to_le_bytes());
            *pos += 4;
        };
        let put_u64 = |out: &mut [u8], pos: &mut usize, v: u64| {
            out[*pos..*pos + 8].copy_from_slice(&v.to_le_bytes());
            *pos += 8;
        };
        let put_f64 = |out: &mut [u8], pos: &mut usize, v: f64| {
            out[*pos..*pos + 8].copy_from_slice(&v.to_le_bytes());
            *pos += 8;
        };

        let ref_from_cam = self.reference_from_rig;
        let cam_from_ref = ref_from_cam.inverse();

        put_u64(out, &mut pos, self.timestamp_ns);
        put_u64(out, &mut pos, self.sequence);
        // CalibrationStatus::Calibrated = 1 when valid, Uncalibrated = 0 when invalid.
        put_u32(out, &mut pos, u32::from(self.valid));
        out[pos] = u8::from(self.valid);
        pos += 1;
        write_se3(out, &mut pos, &cam_from_ref);
        write_se3(out, &mut pos, &ref_from_cam);
        out[pos] = 1; // Some(reference_from_rig)
        pos += 1;
        write_se3(out, &mut pos, &self.reference_from_rig);
        put_f64(out, &mut pos, self.rms_px);
        put_u32(out, &mut pos, self.inlier_tags);
        put_f64(out, &mut pos, self.ambiguity);
        put_u32(out, &mut pos, 0); // unknown_tags
        put_u32(out, &mut pos, 0); // unsolved_tags
        put_u32(out, &mut pos, 0); // tags.len()
        out[pos] = 0; // covariance = None
        pos += 1;
        pos
    }

    fn read_wire(bytes: &[u8]) -> Option<(Self, usize)> {
        if bytes.len() < 16 + 4 + 1 + SE3_BYTES * 2 + 1 {
            return None;
        }
        let mut pos = 0;
        let get_u32 = |bytes: &[u8], pos: &mut usize| -> Option<u32> {
            let v = u32::from_le_bytes(bytes.get(*pos..*pos + 4)?.try_into().ok()?);
            *pos += 4;
            Some(v)
        };
        let get_u64 = |bytes: &[u8], pos: &mut usize| -> Option<u64> {
            let v = u64::from_le_bytes(bytes.get(*pos..*pos + 8)?.try_into().ok()?);
            *pos += 8;
            Some(v)
        };
        let get_f64 = |bytes: &[u8], pos: &mut usize| -> Option<f64> {
            let v = f64::from_le_bytes(bytes.get(*pos..*pos + 8)?.try_into().ok()?);
            *pos += 8;
            Some(v)
        };

        let timestamp_ns = get_u64(bytes, &mut pos)?;
        let sequence = get_u64(bytes, &mut pos)?;
        let _status = get_u32(bytes, &mut pos)?;
        let valid = *bytes.get(pos)? != 0;
        pos += 1;
        let _cam_from_ref = read_se3(bytes, &mut pos)?;
        let ref_from_cam = read_se3(bytes, &mut pos)?;
        let has_rig = *bytes.get(pos)? != 0;
        pos += 1;
        let reference_from_rig = if has_rig {
            read_se3(bytes, &mut pos)?
        } else {
            ref_from_cam
        };
        let rms_px = get_f64(bytes, &mut pos)?;
        let inlier_tags = get_u32(bytes, &mut pos)?;
        let ambiguity = get_f64(bytes, &mut pos)?;
        let _unknown = get_u32(bytes, &mut pos)?;
        let _unsolved = get_u32(bytes, &mut pos)?;
        let tags_len = get_u32(bytes, &mut pos)?;
        if tags_len != 0 {
            return None;
        }
        let has_cov = *bytes.get(pos)? != 0;
        pos += 1;
        if has_cov {
            pos = pos.checked_add(36 * 8)?;
            if pos > bytes.len() {
                return None;
            }
        }
        Some((
            Self {
                timestamp_ns,
                sequence,
                valid,
                reference_from_rig,
                rms_px,
                inlier_tags,
                ambiguity,
            },
            pos,
        ))
    }
}

/// Six-axis IMU + die temperature sample matching `lemnos:imu_sample`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Type, WireForm)]
#[type_key("lemnos:imu_sample")]
pub struct ImuSample {
    pub timestamp_ns: u64,
    pub ax: f64,
    pub ay: f64,
    pub az: f64,
    pub gx: f64,
    pub gy: f64,
    pub gz: f64,
    pub temp_c: f64,
    pub valid: bool,
}

/// Fused orientation sample matching `lemnos:orientation`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Type, WireForm)]
#[type_key("lemnos:orientation")]
pub struct OrientationSample {
    pub timestamp_ns: u64,
    pub qw: f64,
    pub qx: f64,
    pub qy: f64,
    pub qz: f64,
    pub roll: f64,
    pub pitch: f64,
    pub yaw: f64,
    pub valid: bool,
}

/// Intrinsic ZYX Euler `(roll, pitch, yaw)` in radians to unit quaternion `(qw, qx, qy, qz)`.
pub fn euler_to_quat(roll: f64, pitch: f64, yaw: f64) -> (f64, f64, f64, f64) {
    let (sr, cr) = (roll * 0.5).sin_cos();
    let (sp, cp) = (pitch * 0.5).sin_cos();
    let (sy, cy) = (yaw * 0.5).sin_cos();
    (
        cr * cp * cy + sr * sp * sy,
        sr * cp * cy - cr * sp * sy,
        cr * sp * cy + sr * cp * sy,
        cr * cp * sy - sr * sp * cy,
    )
}

/// Parses a Limelight NT4 `botpose_wpiblue` / `botpose_orb_wpiblue` array:
/// `[x, y, z, roll_deg, pitch_deg, yaw_deg, latency_ms, tag_count, tag_span, avg_dist, avg_area, ...]`.
pub fn parse_limelight_botpose(values: &[f64], now_ns: u64, sequence: u64) -> Option<ExternalPose> {
    if values.len() < 6 || !values[..6].iter().all(|v| v.is_finite()) {
        return None;
    }
    let tag_count = if values.len() >= 8 && values[7].is_finite() {
        values[7].max(0.0).round() as u32
    } else if values[0].abs() > 1e-6 || values[1].abs() > 1e-6 {
        1
    } else {
        0
    };
    if tag_count == 0 {
        return Some(ExternalPose {
            timestamp_ns: now_ns,
            sequence,
            valid: false,
            ..ExternalPose::default()
        });
    }
    let latency_ns = values
        .get(6)
        .copied()
        .filter(|v| v.is_finite() && *v > 0.0)
        .map_or(0_u64, |ms| (ms * 1_000_000.0) as u64);
    let timestamp_ns = now_ns.saturating_sub(latency_ns);
    let reference_from_rig = Se3::from_euler_rad_translation(
        values[3].to_radians(),
        values[4].to_radians(),
        values[5].to_radians(),
        [values[0], values[1], values[2]],
    );
    // Estimate ambiguity from tag count & average tag distance when Limelight doesn't publish one directly.
    let avg_dist = values
        .get(9)
        .copied()
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(2.0);
    let ambiguity = if tag_count >= 2 {
        (0.02 * avg_dist).clamp(0.01, 0.12)
    } else {
        (0.06 * avg_dist).clamp(0.03, 0.25)
    };
    Some(ExternalPose {
        timestamp_ns,
        sequence,
        valid: true,
        reference_from_rig,
        rms_px: if tag_count >= 2 { 0.4 } else { 0.8 },
        inlier_tags: tag_count,
        ambiguity,
    })
}

/// Parses a WPILib 56-byte little-endian `struct:Pose3d` (`x, y, z, qw, qx, qy, qz` as `f64`).
pub fn parse_wpilib_struct_pose3d(
    bytes: &[u8],
    timestamp_ns: u64,
    sequence: u64,
    inlier_tags: u32,
    ambiguity: f64,
) -> Option<ExternalPose> {
    if bytes.len() < 56 {
        return None;
    }
    let mut vals = [0.0_f64; 7];
    for (i, slot) in vals.iter_mut().enumerate() {
        *slot = f64::from_le_bytes(bytes[i * 8..(i + 1) * 8].try_into().ok()?);
        if !slot.is_finite() {
            return None;
        }
    }
    let reference_from_rig = Se3::from_quat_translation(
        vals[3],
        vals[4],
        vals[5],
        vals[6],
        [vals[0], vals[1], vals[2]],
    );
    Some(ExternalPose {
        timestamp_ns,
        sequence,
        valid: inlier_tags > 0 || vals[0].abs() > 1e-6 || vals[1].abs() > 1e-6,
        reference_from_rig,
        rms_px: 0.5,
        inlier_tags: inlier_tags.max(1),
        ambiguity: ambiguity.clamp(0.0, 1.0),
    })
}

/// Parses a PhotonVision / WPILib `double[]` pose (`[x, y, z, qw, qx, qy, qz]`,
/// `[x, y, z, roll_rad, pitch_rad, yaw_rad]`, or `[x, y, yaw_rad]`).
pub fn parse_photonvision_double_pose(
    values: &[f64],
    timestamp_ns: u64,
    sequence: u64,
    inlier_tags: u32,
    ambiguity: f64,
) -> Option<ExternalPose> {
    if !values.iter().all(|v| v.is_finite()) {
        return None;
    }
    let reference_from_rig = if values.len() >= 7 {
        Se3::from_quat_translation(
            values[3],
            values[4],
            values[5],
            values[6],
            [values[0], values[1], values[2]],
        )
    } else if values.len() >= 6 {
        Se3::from_euler_rad_translation(
            values[3],
            values[4],
            values[5],
            [values[0], values[1], values[2]],
        )
    } else if values.len() >= 3 {
        Se3::from_euler_rad_translation(0.0, 0.0, values[2], [values[0], values[1], 0.0])
    } else {
        return None;
    };
    Some(ExternalPose {
        timestamp_ns,
        sequence,
        valid: inlier_tags > 0,
        reference_from_rig,
        rms_px: 0.5,
        inlier_tags,
        ambiguity: ambiguity.clamp(0.0, 1.0),
    })
}

/// Parses a peer HeliOS/Raze `<resource>.detections` JSON payload into [`ExternalPose`].
pub fn parse_orion_detections_pose(
    json_text: &str,
    fallback_ns: u64,
    sequence: u64,
) -> Option<ExternalPose> {
    let root: Value = serde_json::from_str(json_text).ok()?;
    let timestamp_ns = root
        .get("timestamp_ns")
        .and_then(Value::as_u64)
        .filter(|t| *t > 0)
        .unwrap_or(fallback_ns);
    let Some(rp) = root.get("robot_pose").filter(|v| v.is_object()) else {
        return Some(ExternalPose {
            timestamp_ns,
            sequence,
            valid: false,
            ..ExternalPose::default()
        });
    };
    let valid = rp.get("valid").and_then(Value::as_bool).unwrap_or(true);
    if !valid {
        return Some(ExternalPose {
            timestamp_ns,
            sequence,
            valid: false,
            ..ExternalPose::default()
        });
    }
    let x = rp.get("x").and_then(Value::as_f64)?;
    let y = rp.get("y").and_then(Value::as_f64)?;
    let z = rp.get("z").and_then(Value::as_f64).unwrap_or(0.0);
    if !(x.is_finite() && y.is_finite() && z.is_finite()) {
        return None;
    }
    let reference_from_rig = if let Some(q) = rp.get("quat").and_then(Value::as_array)
        && q.len() == 4
        && let (Some(qw), Some(qx), Some(qy), Some(qz)) =
            (q[0].as_f64(), q[1].as_f64(), q[2].as_f64(), q[3].as_f64())
    {
        Se3::from_quat_translation(qw, qx, qy, qz, [x, y, z])
    } else {
        let roll = rp
            .get("roll_deg")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .to_radians();
        let pitch = rp
            .get("pitch_deg")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .to_radians();
        let yaw = rp
            .get("yaw_deg")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .to_radians();
        Se3::from_euler_rad_translation(roll, pitch, yaw, [x, y, z])
    };
    let inlier_tags = rp
        .get("inlier_tags")
        .or_else(|| rp.get("tag_count"))
        .and_then(Value::as_u64)
        .unwrap_or(1) as u32;
    let ambiguity = rp
        .get("ambiguity")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .unwrap_or(0.05);
    let rms_px = rp
        .get("rms_px")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .unwrap_or(0.5);
    Some(ExternalPose {
        timestamp_ns,
        sequence,
        valid: inlier_tags > 0,
        reference_from_rig,
        rms_px,
        inlier_tags,
        ambiguity,
    })
}
