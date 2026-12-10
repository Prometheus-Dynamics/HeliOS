//! The adapter's AprilTag stand-in against the reference rendering: tags drawn by the AprilTag
//! library (WPILib's `generate36h11AprilTagImage`) at their 2024 field poses through a LifeCam
//! calibration (`TagTruthRenderer.java`, kept with the frames), with each tag's true corners and camera-to-tag pose.
//! Stock PhotonVision is within 0.41 px, 1.0 cm and 1.5° of this truth, which is what validates
//! the rendering. Here the adapter's own detection and pose, on the path PhotonVision drives them
//! (detect, undistort the corners as `AprilTagPoseEstimatorPipe` does, estimate), must be too, to
//! compare.py's tolerances. A half turn in the corner order shows as ~100 px and 180°.
//!
//! The frames are not in the repository: `PV_TRUTH_DIR` names the directory (check.sh sets it).
//! Unset, the test says so and passes; check.sh fails if the directory is missing.

use std::path::Path;

use eidos_calibration::{CameraCalibration, CameraIntrinsics, DistortionCoefficients, LensModel, PixelCoordinate, undistort_points};
use serde_json::Value;

use crate::apriltag::{self, Detector};
use crate::linalg;

const CORNER_PX: f64 = 0.5;
const POSE_M: f64 = 0.02;
const POSE_REL: f64 = 0.01;
const POSE_DEG: f64 = 2.0;
const TAG_SIZE: f64 = 0.1651;

fn pgm(path: &Path) -> (Vec<u8>, u32, u32) {
    let bytes = std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut fields = Vec::new();
    let mut i = 0;
    while fields.len() < 4 {
        while bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let start = i;
        while !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        fields.push(String::from_utf8_lossy(&bytes[start..i]).into_owned());
    }
    assert_eq!(fields[0], "P5", "{}", path.display());
    let (w, h): (u32, u32) = (fields[1].parse().unwrap(), fields[2].parse().unwrap());
    let data = bytes[i + 1..].to_vec();
    assert_eq!(data.len(), (w * h) as usize, "{}", path.display());
    (data, w, h)
}

fn numbers(v: &Value) -> Vec<f64> {
    v.as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect()
}

/// WPILib quaternion (w, x, y, z) to a rotation matrix.
fn rot(w: f64, x: f64, y: f64, z: f64) -> [[f64; 3]; 3] {
    [
        [1.0 - 2.0 * (y * y + z * z), 2.0 * (x * y - z * w), 2.0 * (x * z + y * w)],
        [2.0 * (x * y + z * w), 1.0 - 2.0 * (x * x + z * z), 2.0 * (y * z - x * w)],
        [2.0 * (x * z - y * w), 2.0 * (y * z + x * w), 1.0 - 2.0 * (x * x + y * y)],
    ]
}

fn mul(a: &[[f64; 3]; 3], b: &[[f64; 3]; 3]) -> [[f64; 3]; 3] {
    std::array::from_fn(|i| std::array::from_fn(|j| (0..3).map(|k| a[i][k] * b[k][j]).sum()))
}

/// PhotonVision's camera-to-target (camera NWU, WPILib tag frame: x out of the face, y right, z up)
/// as the AprilTag library's pose (camera EDN, tag frame x right, y down, z into the tag).
fn apriltag_pose_of(pv: &[f64]) -> ([[f64; 3]; 3], [f64; 3]) {
    const EDN_FROM_NWU: [[f64; 3]; 3] = [[0.0, -1.0, 0.0], [0.0, 0.0, -1.0], [1.0, 0.0, 0.0]];
    const WPILIB_FROM_APRILTAG: [[f64; 3]; 3] = [[0.0, 0.0, -1.0], [1.0, 0.0, 0.0], [0.0, -1.0, 0.0]];
    let r = rot(pv[3], pv[4], pv[5], pv[6]);
    let t = linalg::mat_vec(&EDN_FROM_NWU, [pv[0], pv[1], pv[2]]);
    (mul(&mul(&EDN_FROM_NWU, &r), &WPILIB_FROM_APRILTAG), t)
}

fn angle_deg(a: &[[f64; 3]; 3], b: &[[f64; 3]; 3]) -> f64 {
    let trace: f64 = (0..3).map(|i| (0..3).map(|k| a[k][i] * b[k][i]).sum::<f64>()).sum();
    ((trace - 1.0) / 2.0).clamp(-1.0, 1.0).acos().to_degrees()
}

/// The calibration the truth was rendered through, as PhotonVision's pose step uses it.
struct Setup {
    calibration: CameraCalibration,
    intrinsics: CameraIntrinsics,
    kk: [f64; 4],
}

fn setup(dir: &Path) -> Setup {
    let cal: Value = serde_json::from_slice(&std::fs::read(dir.join("lifecam_1280.json")).unwrap()).unwrap();
    let k = numbers(&cal["cameraIntrinsics"]["data"]);
    let d = numbers(&cal["distCoeffs"]["data"]);
    let intrinsics = CameraIntrinsics { fx: k[0], fy: k[4], cx: k[2], cy: k[5], skew: 0.0 };
    let calibration = CameraCalibration {
        intrinsics,
        distortion: DistortionCoefficients { k1: d[0], k2: d[1], p1: d[2], p2: d[3], k3: d[4], k4: d[5], k5: d[6], k6: d[7] },
        undistort_iters: 5,
        lens_model: LensModel::Pinhole,
    };
    Setup { calibration, intrinsics, kk: [k[0], k[4], k[2], k[5]] }
}

/// One truth tag on a grey frame: worst corner (px), pose translation (m), range (m) and
/// rotation (deg); `None` when the tag is not found.
type Measured = Option<(f64, f64, f64, f64)>;

/// Detect on `pixels` and measure each of `tags` against its truth, on PhotonVision's path
/// (detect, undistort the corners as `AprilTagPoseEstimatorPipe` does, estimate).
fn measure(s: &Setup, pixels: &[u8], w: u32, h: u32, tags: &[Value]) -> Vec<(i32, Measured)> {
    let mut det = Detector::new();
    assert!(det.add_family("tag36h11", 1));
    let found = apriltag::detect_grey(&mut det, pixels, w, h, w as usize).unwrap();
    tags.iter()
        .map(|tag| {
            let id = tag["id"].as_i64().unwrap() as i32;
            let Some(f) = found.iter().find(|f| f.id == id) else { return (id, None) };
            // Truth corners are in OpenCV's pixel-centre convention, the adapter's in apriltag's.
            let want = numbers(&tag["corners"]);
            let corner = (0..4)
                .map(|i| (f.corners[2 * i] - 0.5 - want[2 * i]).hypot(f.corners[2 * i + 1] - 0.5 - want[2 * i + 1]))
                .fold(0.0, f64::max);
            let pts: Vec<PixelCoordinate> = (0..4).map(|i| PixelCoordinate { u: f.corners[2 * i], v: f.corners[2 * i + 1] }).collect();
            let und = undistort_points(&pts, &s.calibration, s.intrinsics);
            let mut c = [0.0; 8];
            for (i, p) in und.iter().enumerate() {
                let p = p.expect("corner undistorts");
                c[2 * i] = p.u;
                c[2 * i + 1] = p.v;
            }
            let (best, ..) = apriltag::estimate(&c, TAG_SIZE, s.kk).expect("pose");
            let (r_true, t_true) = apriltag_pose_of(&numbers(&tag["cameraToTarget"]));
            let t = [best.translation.x, best.translation.y, best.translation.z];
            let dt = (0..3).map(|i| (t[i] - t_true[i]).powi(2)).sum::<f64>().sqrt();
            let range = t_true.iter().map(|v| v * v).sum::<f64>().sqrt();
            (id, Some((corner, dt, range, angle_deg(&best.rotation.m, &r_true))))
        })
        .collect()
}

/// compare.py's tolerances: a failure line for a tag outside them.
fn judge(what: &str, id: i32, m: Measured) -> Option<String> {
    let Some((corner, dt, range, ang)) = m else { return Some(format!("{what} tag {id}: not found")) };
    if corner > CORNER_PX {
        return Some(format!("{what} tag {id}: corners {corner:.2} px off"));
    }
    if dt > POSE_M + POSE_REL * range || ang > POSE_DEG {
        return Some(format!("{what} tag {id}: pose {dt:.3} m / {ang:.1} deg off"));
    }
    None
}

fn truths(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(dir.join("truth.jsonl")).unwrap().lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect()
}

#[test]
fn adapter_matches_the_rendered_truth() {
    let Some(dir) = std::env::var_os("PV_TRUTH_DIR") else {
        eprintln!("PV_TRUTH_DIR unset: the truth test runs from check.sh");
        return;
    };
    let dir = Path::new(&dir);
    let s = setup(dir);
    let mut failures = Vec::new();
    let mut tags = 0;
    for truth in truths(dir) {
        let frame = truth["frame"].as_str().unwrap();
        let (pixels, w, h) = pgm(&dir.join(format!("{frame}.pgm")));
        for (id, m) in measure(&s, &pixels, w, h, truth["tags"].as_array().unwrap()) {
            tags += 1;
            if let Some((corner, dt, _, ang)) = m {
                eprintln!("{frame} tag {id}: corners {corner:.3} px, pose {dt:.4} m / {ang:.3} deg");
            }
            failures.extend(judge(frame, id, m));
        }
    }
    assert!(tags >= 9, "only {tags} truth tags read from {}", dir.display());
    assert!(failures.is_empty(), "against the truth:\n{}", failures.join("\n"));
}

mod colour;
