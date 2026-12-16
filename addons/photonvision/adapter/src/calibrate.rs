//! Calibration in PhotonVision's own page: OpenCV's board finders and camera solve over Eidos's.
//!
//! - `findChessboardCorners`: Eidos's chessboard detector; the inner corners in OpenCV's layout (row-major, the
//!   pattern's width a row), sub-pixel. A board it cannot place whole is not found, as OpenCV's.
//! - ChArUco (`CharucoBoard`, `CharucoDetector.detectBoard`, `Board.matchImagePoints`): Eidos's ChArUco board and
//!   detector, OpenCV's legacy pattern included; corner ids row-major over the inner corners, as OpenCV's.
//! - `calibrateCameraExtended`: Eidos's camera solve, a pinhole with OpenCV's five default coefficients (k1, k2, p1,
//!   p2, k3), started from the given camera matrix (PhotonVision passes `CALIB_USE_INTRINSIC_GUESS`). Per-view
//!   poses, per-view RMS errors, and the intrinsics' standard deviations from its covariance.
//! - The drawings (`drawChessboardCorners`, `drawDetectedCornersCharuco`) are OpenCV's marks: a circled corner, the
//!   rows joined, coloured by row; a box and the id.

use eidos_calibration::{
    CalibrationPointPair, CalibrationView, CameraCalibrationConfig, CameraCalibration, DistortionCoefficients, LensModel,
    Point2, calibrate_camera_from,
};
use eidos_core::{FrameRef, MemoryKind};
use eidos_detectors::calibration_target::{CharucoBoard, CharucoDetector, CharucoLayout, ChessboardBoard, ChessboardDetector};
use eidos_frame::BorrowedLuma;
use jni::JNIEnv;
use jni::objects::{JDoubleArray, JObject, JValue};
use jni::sys::{jboolean, jdouble, jfloat, jint, jlong, jobject};

use super::apriltag::grey_entry;
use super::aruco::{Obj, obj, predefined_of};
use super::calib3d::{camera, points, vector_mat, vector_of};
use super::draw::Call;
use super::mat::{CV_8U, CV_32F, CV_32S, CV_64F, Mat, make_type, mat as m};
use super::{Error, Result, cv};

/// A grey 8-bit image's pixels, its size and row step, without a copy.
fn grey(img: &Mat, what: &str) -> Result<(&'static [u8], u32, u32, usize)> {
    if img.empty() || img.typ != make_type(CV_8U, 1) {
        return cv(format!("{what} needs a grey 8-bit image"));
    }
    let len = (img.rows as usize - 1) * img.step + img.row_bytes();
    // SAFETY: rows 0..rows lie within the image's storage; the caller holds `img` (a clone sharing it) across the use.
    let pixels = unsafe { std::slice::from_raw_parts(img.read_ptr(), len) };
    Ok((pixels, img.cols as u32, img.rows as u32, img.step))
}

fn points_mat(pts: &[[f64; 2]]) -> Result<Mat> {
    if pts.is_empty() {
        return Ok(Mat { rows: 0, cols: 1, typ: make_type(CV_32F, 2), ..Mat::default() });
    }
    Mat::from_f64(pts.len() as i32, 1, make_type(CV_32F, 2), &pts.concat())
}

/// `findChessboardCorners(image, patternSize, corners, flags)`: the flags (OpenCV's thresholding and quad filters)
/// have no counterpart.
pub fn find_chessboard_corners(_: &mut JNIEnv, image: jlong, w: jdouble, h: jdouble, corners: jlong, _flags: jint) -> Result<jboolean> {
    let img = m(image)?.clone();
    let (pixels, width, height, stride) = grey(&img, "findChessboardCorners")?;
    let board = ChessboardBoard::new(h as u32, w as u32, 1.0).map_err(|e| Error::Cv(format!("chessboard {w}x{h}: {e:?}")))?;
    let luma = BorrowedLuma::grey(pixels, width as usize, height as usize, stride).map_err(|e| Error::Cv(format!("{e:?}")))?;
    let found = ChessboardDetector::new(board).detect_luma(luma);
    let pts: Vec<[f64; 2]> = found.as_ref().map_or(Vec::new(), |d| d.corners.iter().map(|c| [c.u, c.v]).collect());
    *m(corners)? = points_mat(&pts)?;
    Ok(u8::from(found.is_some()))
}

/// OpenCV's row colours for a found board, BGR.
const ROW_COLOURS: [[f64; 4]; 7] = [
    [0.0, 0.0, 255.0, 0.0],
    [0.0, 128.0, 255.0, 0.0],
    [0.0, 200.0, 200.0, 0.0],
    [0.0, 255.0, 0.0, 0.0],
    [200.0, 200.0, 0.0, 0.0],
    [255.0, 0.0, 0.0, 0.0],
    [255.0, 0.0, 255.0, 0.0],
];

/// `drawChessboardCorners(image, patternSize, corners, patternWasFound)`.
pub fn draw_chessboard_corners(_: &mut JNIEnv, image: jlong, w: jdouble, _h: jdouble, corners: jlong, found: jboolean) -> Result<()> {
    let pts = points(&m(corners)?.clone(), 2)?;
    let pts: Vec<(f64, f64)> = pts.chunks(2).map(|p| (p[0], p[1])).collect();
    let img = m(image)?;
    let r = 4;
    let w = (w as usize).max(1);
    if found == 0 {
        for p in &pts {
            let red = [0.0, 0.0, 255.0, 0.0];
            crate::lazy::draw(img, Call::Line { p1: (p.0 - 3.0, p.1 - 3.0), p2: (p.0 + 3.0, p.1 + 3.0), color: red, thickness: 1 })?;
            crate::lazy::draw(img, Call::Line { p1: (p.0 - 3.0, p.1 + 3.0), p2: (p.0 + 3.0, p.1 - 3.0), color: red, thickness: 1 })?;
            crate::lazy::draw(img, Call::Circle { center: *p, radius: r, color: red, thickness: 1 })?;
        }
        return Ok(());
    }
    for (i, p) in pts.iter().enumerate() {
        let color = ROW_COLOURS[(i / w) % ROW_COLOURS.len()];
        crate::lazy::draw(img, Call::Circle { center: *p, radius: r, color, thickness: 1 })?;
        if i > 0 {
            crate::lazy::draw(img, Call::Line { p1: pts[i - 1], p2: *p, color, thickness: 1 })?;
        }
    }
    Ok(())
}

/// The vector of point Mats OpenCV's Java passes (`List<Mat>`), each as its points.
fn point_lists(list: jlong, n: i32) -> Result<Vec<Vec<f64>>> {
    vector_of(m(list)?)?.into_iter().map(|h| points(&m(h)?.clone(), n)).collect()
}

const CALIB_USE_INTRINSIC_GUESS: i32 = 1;

/// `calibrateCameraExtended(objectPoints, imagePoints, imageSize, cameraMatrix, distCoeffs, rvecs, tvecs,
/// stdDeviationsIntrinsics, stdDeviationsExtrinsics, perViewErrors, flags)`: the RMS error over every point.
#[allow(clippy::too_many_arguments)]
pub fn calibrate_camera_extended(
    _: &mut JNIEnv,
    object: jlong,
    image: jlong,
    width: jdouble,
    height: jdouble,
    k: jlong,
    d: jlong,
    rvecs: jlong,
    tvecs: jlong,
    std_intrinsics: jlong,
    std_extrinsics: jlong,
    per_view: jlong,
    flags: jint,
) -> Result<jdouble> {
    let objects = point_lists(object, 3)?;
    let images = point_lists(image, 2)?;
    if objects.len() != images.len() || objects.is_empty() {
        return cv(format!("calibrateCamera: {} object views and {} image views", objects.len(), images.len()));
    }
    let mut views = Vec::with_capacity(objects.len());
    for (o, i) in objects.iter().zip(&images) {
        if o.len() / 3 != i.len() / 2 {
            return cv(format!("calibrateCamera: a view of {} object and {} image points", o.len() / 3, i.len() / 2));
        }
        if o.chunks(3).any(|p| p[2] != 0.0) {
            return Err(Error::Unsupported("calibrateCamera with a non-planar target".into()));
        }
        let points = o
            .chunks(3)
            .zip(i.chunks(2))
            .map(|(o, i)| CalibrationPointPair { object: Point2 { x: o[0], y: o[1] }, image: Point2 { x: i[0], y: i[1] } })
            .collect();
        views.push(CalibrationView { points });
    }
    let guess = if flags & CALIB_USE_INTRINSIC_GUESS != 0 {
        let mut g = camera(&m(k)?.clone(), &Mat::default(), false)?;
        g.distortion = DistortionCoefficients::default();
        Some(g)
    } else {
        let _ = (width, height);
        None
    };
    let config = CameraCalibrationConfig { lens_model: LensModel::Pinhole, ..CameraCalibrationConfig::default() };
    let fit = calibrate_camera_from(&views, config, guess.as_ref()).map_err(|e| Error::Cv(format!("calibrateCamera: {e:?}")))?;
    let CameraCalibration { intrinsics: c, distortion: dd, .. } = fit.calibration;
    *m(k)? = Mat::from_f64(3, 3, make_type(CV_64F, 1), &[c.fx, c.skew, c.cx, 0.0, c.fy, c.cy, 0.0, 0.0, 1.0])?;
    *m(d)? = Mat::from_f64(1, 5, make_type(CV_64F, 1), &[dd.k1, dd.k2, dd.p1, dd.p2, dd.k3])?;
    let column = |v: [f64; 3]| Mat::from_f64(3, 1, make_type(CV_64F, 1), &v);
    let rs = fit.poses.iter().map(|p| column([p.rotation.x, p.rotation.y, p.rotation.z])).collect::<Result<Vec<_>>>()?;
    let ts = fit.poses.iter().map(|p| column([p.translation.x, p.translation.y, p.translation.z])).collect::<Result<Vec<_>>>()?;
    vector_mat(m(rvecs)?, rs)?;
    vector_mat(m(tvecs)?, ts)?;
    // OpenCV's 18 intrinsic deviations: fx, fy, cx, cy, k1, k2, p1, p2, k3, k4, k5, k6, s1..s4, tauX, tauY.
    let n = (fit.covariance.len() as f64).sqrt() as usize;
    let sigma = |i: usize| if i < n { fit.covariance[i * n + i].max(0.0).sqrt() } else { 0.0 };
    let mut si = [0.0; 18];
    for (i, s) in si.iter_mut().enumerate().take(9) {
        *s = sigma(i);
    }
    *m(std_intrinsics)? = Mat::from_f64(18, 1, make_type(CV_64F, 1), &si)?;
    // Eidos marginalises the poses: their deviations are not given (zero), as PhotonVision does not read them.
    *m(std_extrinsics)? = Mat::new(6 * fit.poses.len() as i32, 1, make_type(CV_64F, 1))?;
    *m(per_view)? = Mat::from_f64(fit.view_rms.len() as i32, 1, make_type(CV_64F, 1), &fit.view_rms)?;
    Ok(fit.rms)
}

/// `projectPoints(objectPoints, rvec, tvec, K, D, imagePoints, jacobian, aspectRatio)`: the aspect ratio only bears
/// on the Jacobian, which is left empty as in [`super::calib3d::project_points_jacobian`].
#[allow(clippy::too_many_arguments)]
pub fn project_points_aspect(env: &mut JNIEnv, obj: jlong, rvec: jlong, tvec: jlong, k: jlong, d: jlong, out: jlong, jacobian: jlong, _aspect: jdouble) -> Result<()> {
    super::calib3d::project_points_jacobian(env, obj, rvec, tvec, k, d, out, jacobian)
}

// --- ChArUco

pub struct Charuco {
    pub board: CharucoBoard,
}

fn board(h: jlong) -> Result<&'static mut CharucoBoard> {
    match obj(h)? {
        Obj::Board(b) => Ok(&mut b.board),
        _ => Err(Error::Arg("not a ChArUco board".into())),
    }
}

fn charuco_detector(h: jlong) -> Result<&'static mut CharucoDetector> {
    match obj(h)? {
        Obj::CharucoDetector(d) => Ok(d),
        _ => Err(Error::Arg("not a ChArUco detector".into())),
    }
}

/// `new CharucoBoard(Size(squaresX, squaresY), squareLength, markerLength, dictionary)`.
pub fn new_charuco_board(_: &mut JNIEnv, sx: jdouble, sy: jdouble, square: jfloat, marker: jfloat, dict: jlong) -> Result<jlong> {
    let kind = predefined_of(dict)?;
    let b = CharucoBoard::new(sx as u32, sy as u32, f64::from(square), f64::from(marker), kind)
        .map_err(|e| Error::Cv(format!("CharucoBoard {sx}x{sy}: {e:?}")))?;
    Ok(super::aruco::new_obj(Obj::Board(Box::new(Charuco { board: b }))))
}

pub fn set_legacy_pattern(_: &mut JNIEnv, h: jlong, legacy: jboolean) -> Result<()> {
    let b = board(h)?;
    *b = b.clone().with_layout(if legacy != 0 { CharucoLayout::Legacy } else { CharucoLayout::Standard });
    Ok(())
}

/// `new CharucoDetector(board)`: the board as it is now.
pub fn new_charuco_detector(_: &mut JNIEnv, b: jlong) -> Result<jlong> {
    let b = board(b)?.clone();
    Ok(super::aruco::new_obj(Obj::CharucoDetector(Box::new(CharucoDetector::new(b)))))
}

/// A copy of OpenCV's default parameters: Eidos's ChArUco detector has none of them, so setting them changes nothing.
pub fn charuco_detector_parameters(_: &mut JNIEnv, h: jlong) -> Result<jlong> {
    charuco_detector(h)?;
    Ok(super::aruco::new_obj(Obj::Params(super::aruco::Params::default())))
}

/// `detectBoard(image, charucoCorners, charucoIds)`: n x 1 two-channel floats and n x 1 ints, in id order.
pub fn detect_board(_: &mut JNIEnv, h: jlong, image: jlong, corners: jlong, ids: jlong) -> Result<()> {
    let img = m(image)?.clone();
    let (pixels, width, height, stride) = grey(&img, "detectBoard")?;
    let entry = grey_entry(width, height, stride)?;
    let frame = FrameRef::new(&entry, pixels, MemoryKind::Host);
    let found = charuco_detector(h)?.detect_ref(&frame).map_err(|e| Error::Cv(format!("detectBoard: {e:?}")))?;
    let found = found.map_or(Vec::new(), |d| d.corners);
    let pts: Vec<[f64; 2]> = found.iter().map(|c| [c.position.u, c.position.v]).collect();
    *m(corners)? = points_mat(&pts)?;
    let id_values: Vec<f64> = found.iter().map(|c| f64::from(c.id)).collect();
    *m(ids)? = if found.is_empty() { Mat::default() } else { Mat::from_f64(found.len() as i32, 1, make_type(CV_32S, 1), &id_values)? };
    Ok(())
}

/// `matchImagePoints(detectedCorners, detectedIds, objPoints, imgPoints)` of a ChArUco board: each corner's board
/// point (z 0) beside it.
pub fn match_image_points(_: &mut JNIEnv, h: jlong, corners: jlong, ids: jlong, obj_points: jlong, img_points: jlong) -> Result<()> {
    let b = board(h)?.clone();
    let list = point_lists(corners, 2)?;
    let flat: Vec<f64> = list.concat();
    let idm = m(ids)?.clone();
    let id_list: Vec<f64> = if idm.empty() { Vec::new() } else { idm.to_f64() };
    if id_list.len() * 2 != flat.len() {
        return cv(format!("matchImagePoints: {} corners and {} ids", flat.len() / 2, id_list.len()));
    }
    let mut obj = Vec::with_capacity(id_list.len() * 3);
    let mut img = Vec::with_capacity(flat.len());
    for (i, id) in id_list.iter().enumerate() {
        let Some(p) = b.object_point(*id as u32) else { continue };
        obj.extend([p.x, p.y, 0.0]);
        img.extend([flat[2 * i], flat[2 * i + 1]]);
    }
    let n = (obj.len() / 3) as i32;
    *m(obj_points)? = if n == 0 { Mat::default() } else { Mat::from_f64(n, 1, make_type(CV_32F, 3), &obj)? };
    *m(img_points)? = if n == 0 { Mat::default() } else { Mat::from_f64(n, 1, make_type(CV_32F, 2), &img)? };
    Ok(())
}

/// `drawDetectedCornersCharuco(image, charucoCorners, charucoIds, cornerColor)`: a box around each corner and its id.
#[allow(clippy::too_many_arguments)]
pub fn draw_detected_corners_charuco(_: &mut JNIEnv, image: jlong, corners: jlong, ids: jlong, c0: jdouble, c1: jdouble, c2: jdouble, c3: jdouble) -> Result<()> {
    let pts = points(&m(corners)?.clone(), 2)?;
    let idm = m(ids)?.clone();
    let id_list: Vec<f64> = if idm.empty() { Vec::new() } else { idm.to_f64() };
    let img = m(image)?;
    let color = [c0, c1, c2, c3];
    for (i, p) in pts.chunks(2).enumerate() {
        let (x, y) = (p[0], p[1]);
        crate::lazy::draw(img, Call::Rectangle { p1: (x - 3.0, y - 3.0), p2: (x + 3.0, y + 3.0), color, thickness: 1 })?;
        if let Some(id) = id_list.get(i) {
            let text = format!("id={}", *id as i64);
            crate::lazy::draw(img, Call::Text { text, org: (x + 5.0, y - 5.0), font: 0, scale: 0.5, color, thickness: 1 })?;
        }
    }
    Ok(())
}

// --- MrCalJNI (org.photonvision.mrcal.MrCalJNI) over Eidos's calibration solver

#[derive(Debug)]
pub struct MrcalSolve {
    pub intrinsics: [f64; 12],
    pub poses: Vec<f64>,
    pub rms: f64,
    pub residuals: Vec<f64>,
    pub corners_used: Vec<u8>,
}

fn project_pinhole_brown_conrady(
    intr: &eidos_calibration::CameraIntrinsics,
    d: &DistortionCoefficients,
    rvec: [f64; 3],
    tvec: [f64; 3],
    obj_x: f64,
    obj_y: f64,
) -> (f64, f64) {
    let theta2 = rvec[0] * rvec[0] + rvec[1] * rvec[1] + rvec[2] * rvec[2];
    let p = [obj_x, obj_y, 0.0];
    let rot = if theta2 > 1e-24 {
        let theta = theta2.sqrt();
        let k = [rvec[0] / theta, rvec[1] / theta, rvec[2] / theta];
        let (s, c) = theta.sin_cos();
        let v = 1.0 - c;
        let k_dot_p = k[0] * p[0] + k[1] * p[1] + k[2] * p[2];
        let k_cross_p = [
            k[1] * p[2] - k[2] * p[1],
            k[2] * p[0] - k[0] * p[2],
            k[0] * p[1] - k[1] * p[0],
        ];
        [
            p[0] * c + k_cross_p[0] * s + k[0] * k_dot_p * v,
            p[1] * c + k_cross_p[1] * s + k[1] * k_dot_p * v,
            p[2] * c + k_cross_p[2] * s + k[2] * k_dot_p * v,
        ]
    } else {
        let r_cross_p = [
            rvec[1] * p[2] - rvec[2] * p[1],
            rvec[2] * p[0] - rvec[0] * p[2],
            rvec[0] * p[1] - rvec[1] * p[0],
        ];
        [p[0] + r_cross_p[0], p[1] + r_cross_p[1], p[2] + r_cross_p[2]]
    };
    let z = (rot[2] + tvec[2]).max(1e-6);
    let u = (rot[0] + tvec[0]) / z;
    let v = (rot[1] + tvec[1]) / z;
    let r2 = u * u + v * v;
    let radial = 1.0 + d.k1 * r2 + d.k2 * r2 * r2 + d.k3 * r2 * r2 * r2;
    let xd = u * radial + 2.0 * d.p1 * u * v + d.p2 * (r2 + 2.0 * u * u);
    let yd = v * radial + d.p1 * (r2 + 2.0 * v * v) + 2.0 * d.p2 * u * v;
    (
        intr.fx * xd + intr.skew * yd + intr.cx,
        intr.fy * yd + intr.cy,
    )
}

pub fn solve_mrcal(
    obs: &[f64],
    board_w: usize,
    board_h: usize,
    square_size: f64,
    width: u32,
    height: u32,
    focal_len: f64,
) -> Option<MrcalSolve> {
    if board_w < 2 || board_h < 2 || !square_size.is_finite() || square_size <= 0.0 || width == 0 || height == 0 {
        return None;
    }
    let corners_per_view = board_w.checked_mul(board_h)?;
    let stride = corners_per_view.checked_mul(3)?;
    if obs.is_empty() || !obs.len().is_multiple_of(stride) {
        return None;
    }
    let n_views = obs.len() / stride;
    let mut views = Vec::with_capacity(n_views);
    let mut view_to_fit: Vec<Option<usize>> = Vec::with_capacity(n_views);
    let mut corners_used = vec![0u8; n_views * corners_per_view];

    for v in 0..n_views {
        let mut points = Vec::with_capacity(corners_per_view);
        for c in 0..corners_per_view {
            let base = v * stride + c * 3;
            let (ix, iy, level) = (obs[base], obs[base + 1], obs[base + 2]);
            let ok = ix.is_finite() && iy.is_finite() && level.is_finite() && level >= 0.0 && ix >= 0.0 && iy >= 0.0;
            if ok {
                corners_used[v * corners_per_view + c] = 1;
                let row = c / board_w;
                let col = c % board_w;
                points.push(CalibrationPointPair {
                    object: Point2 { x: col as f64 * square_size, y: row as f64 * square_size },
                    image: Point2 { x: ix, y: iy },
                });
            }
        }
        if points.len() >= 4 {
            let fit_idx = views.len();
            views.push(CalibrationView { points });
            view_to_fit.push(Some(fit_idx));
        } else {
            // Reset unused view's corner mask cleanly if too few points.
            corners_used[v * corners_per_view..(v + 1) * corners_per_view].fill(0);
            view_to_fit.push(None);
        }
    }
    if views.len() < 3 {
        return None;
    }

    let guess = (focal_len.is_finite() && focal_len > 0.0).then(|| CameraCalibration {
        intrinsics: eidos_calibration::CameraIntrinsics {
            fx: focal_len,
            fy: focal_len,
            cx: f64::from(width) * 0.5,
            cy: f64::from(height) * 0.5,
            skew: 0.0,
        },
        distortion: DistortionCoefficients::default(),
        undistort_iters: 5,
        lens_model: LensModel::Pinhole,
    });
    let config = CameraCalibrationConfig { lens_model: LensModel::Pinhole, ..CameraCalibrationConfig::default() };
    let fit = calibrate_camera_from(&views, config, guess.as_ref()).ok()?;
    let CameraCalibration { intrinsics: c, distortion: dd, .. } = fit.calibration;
    let intrinsics = [
        c.fx,
        c.fy,
        c.cx,
        c.cy,
        dd.k1,
        dd.k2,
        dd.p1,
        dd.p2,
        dd.k3,
        0.0,
        0.0,
        0.0,
    ];
    let mut poses = vec![0.0_f64; n_views * 6];
    let mut residuals = vec![0.0_f64; n_views * corners_per_view * 2];
    for (v, fit_opt) in view_to_fit.iter().enumerate() {
        let Some(fit_idx) = fit_opt else { continue };
        let Some(pose) = fit.poses.get(*fit_idx) else { continue };
        let rv = [pose.rotation.x, pose.rotation.y, pose.rotation.z];
        let tv = [pose.translation.x, pose.translation.y, pose.translation.z];
        poses[v * 6..v * 6 + 3].copy_from_slice(&rv);
        poses[v * 6 + 3..v * 6 + 6].copy_from_slice(&tv);
        for c_idx in 0..corners_per_view {
            if corners_used[v * corners_per_view + c_idx] == 0 {
                continue;
            }
            let row = c_idx / board_w;
            let col = c_idx % board_w;
            let (px, py) = project_pinhole_brown_conrady(
                &c,
                &dd,
                rv,
                tv,
                col as f64 * square_size,
                row as f64 * square_size,
            );
            let base = v * stride + c_idx * 3;
            let rbase = (v * corners_per_view + c_idx) * 2;
            residuals[rbase] = px - obs[base];
            residuals[rbase + 1] = py - obs[base + 1];
        }
    }
    Some(MrcalSolve {
        intrinsics,
        poses,
        rms: fit.rms,
        residuals,
        corners_used,
    })
}

fn mrcal_result_fail(env: &mut JNIEnv) -> Result<jobject> {
    let cls = env.find_class("org/photonvision/mrcal/MrCalJNI$MrCalResult")?;
    let obj = env.new_object(cls, "(Z)V", &[JValue::Bool(0)])?;
    Ok(obj.into_raw())
}

/// `MrCalJNI.mrcal_calibrate_camera(double[] obs, int boardWidth, int boardHeight, double squareSize, int width, int height, double focalLen)`.
#[allow(clippy::too_many_arguments)]
pub fn mrcal_calibrate_camera(
    env: &mut JNIEnv,
    obs_arr: jobject,
    board_w: jint,
    board_h: jint,
    square_size: jdouble,
    width: jint,
    height: jint,
    focal_len: jdouble,
) -> Result<jobject> {
    if obs_arr.is_null() || board_w < 2 || board_h < 2 || width <= 0 || height <= 0 {
        return mrcal_result_fail(env);
    }
    // SAFETY: Caller passes a Java `double[]` (`[D`) valid for the duration of this JNI call.
    let j_obs = unsafe { JDoubleArray::from_raw(obs_arr) };
    let n_obs = env.get_array_length(&j_obs)? as usize;
    let mut obs = vec![0.0_f64; n_obs];
    if n_obs > 0 {
        env.get_double_array_region(&j_obs, 0, &mut obs)?;
    }
    let Some(solved) = solve_mrcal(
        &obs,
        board_w as usize,
        board_h as usize,
        square_size,
        width as u32,
        height as u32,
        focal_len,
    ) else {
        return mrcal_result_fail(env);
    };
    let j_intr = env.new_double_array(solved.intrinsics.len() as i32)?;
    env.set_double_array_region(&j_intr, 0, &solved.intrinsics)?;
    let j_poses = env.new_double_array(solved.poses.len() as i32)?;
    env.set_double_array_region(&j_poses, 0, &solved.poses)?;
    let j_res = env.new_double_array(solved.residuals.len() as i32)?;
    env.set_double_array_region(&j_res, 0, &solved.residuals)?;
    let j_used = env.new_boolean_array(solved.corners_used.len() as i32)?;
    env.set_boolean_array_region(&j_used, 0, &solved.corners_used)?;
    let cls = env.find_class("org/photonvision/mrcal/MrCalJNI$MrCalResult")?;
    let j_intr_obj: JObject = j_intr.into();
    let j_poses_obj: JObject = j_poses.into();
    let j_res_obj: JObject = j_res.into();
    let j_used_obj: JObject = j_used.into();
    let obj = env.new_object(
        cls,
        "(ZII[D[DD[DDDI[Z)V",
        &[
            JValue::Bool(1),
            JValue::Int(board_w),
            JValue::Int(board_h),
            JValue::Object(&j_intr_obj),
            JValue::Object(&j_poses_obj),
            JValue::Double(solved.rms),
            JValue::Object(&j_res_obj),
            JValue::Double(0.0),
            JValue::Double(0.0),
            JValue::Int(0),
            JValue::Object(&j_used_obj),
        ],
    )?;
    Ok(obj.into_raw())
}

#[cfg(test)]
mod tests {
    use super::*;
    use eidos_calibration::{CameraIntrinsics, PixelCoordinate};

    /// A 9 x 6 inner-corner board seen from a few poses through a known camera, solved back.
    #[test]
    fn the_solve_finds_the_camera_it_was_made_with() {
        let truth = CameraIntrinsics { fx: 900.0, fy: 905.0, cx: 640.0, cy: 400.0, skew: 0.0 };
        let (k1, k2) = (-0.12, 0.03);
        let mut views = Vec::new();
        for (ax, ay, tz) in [(0.0, 0.0, 1.0), (0.3, 0.1, 1.2), (-0.25, 0.2, 0.9), (0.1, -0.35, 1.1), (-0.1, -0.2, 1.4)] {
            let (sx, cx_) = (f64::sin(ax), f64::cos(ax));
            let (sy, cy_) = (f64::sin(ay), f64::cos(ay));
            let mut points = Vec::new();
            for r in 0..6 {
                for c in 0..9 {
                    let (x, y) = (c as f64 * 0.03 - 0.12, r as f64 * 0.03 - 0.075);
                    // Rotate about x then y, push away.
                    let (y1, z1) = (y * cx_, y * sx);
                    let (x2, z2) = (x * cy_ + z1 * sy, -x * sy + z1 * cy_);
                    let (xc, yc, zc) = (x2, y1, z2 + tz);
                    let (u, v) = (xc / zc, yc / zc);
                    let r2 = u * u + v * v;
                    let f = 1.0 + k1 * r2 + k2 * r2 * r2;
                    let px = PixelCoordinate { u: truth.fx * u * f + truth.cx, v: truth.fy * v * f + truth.cy };
                    points.push(CalibrationPointPair { object: Point2 { x, y }, image: Point2 { x: px.u, y: px.v } });
                }
            }
            views.push(CalibrationView { points });
        }
        let fit = calibrate_camera_from(&views, CameraCalibrationConfig::default(), None).unwrap();
        let c = fit.calibration.intrinsics;
        assert!((c.fx - truth.fx).abs() < 1.0 && (c.fy - truth.fy).abs() < 1.0, "{c:?}");
        assert!((c.cx - truth.cx).abs() < 1.0 && (c.cy - truth.cy).abs() < 1.0, "{c:?}");
        assert!((fit.calibration.distortion.k1 - k1).abs() < 0.01, "{:?}", fit.calibration.distortion);
        assert!(fit.rms < 0.01, "{}", fit.rms);
    }

    #[test]
    fn mrcal_solve_roundtrips_intrinsics_poses_and_residuals() {
        let truth = CameraIntrinsics { fx: 900.0, fy: 905.0, cx: 640.0, cy: 400.0, skew: 0.0 };
        let dd = DistortionCoefficients { k1: -0.08, k2: 0.02, p1: 0.0, p2: 0.0, k3: 0.0, ..DistortionCoefficients::default() };
        let (bw, bh, sq) = (9usize, 6usize, 0.03);
        let poses = [(0.0, 0.0, 0.0, 0.0, 0.0, 1.0), (0.3, 0.1, 0.0, -0.05, 0.02, 1.2), (-0.25, 0.2, 0.05, 0.04, -0.03, 0.9), (0.1, -0.35, -0.04, 0.01, 0.02, 1.1), (-0.1, -0.2, 0.02, -0.02, -0.01, 1.4)];
        let mut obs = Vec::with_capacity(poses.len() * bw * bh * 3);
        for &(rx, ry, rz, tx, ty, tz) in &poses {
            for r in 0..bh {
                for c in 0..bw {
                    let (u, v) = project_pinhole_brown_conrady(&truth, &dd, [rx, ry, rz], [tx, ty, tz], c as f64 * sq, r as f64 * sq);
                    obs.extend([u, v, 0.5]);
                }
            }
        }
        let solved = solve_mrcal(&obs, bw, bh, sq, 1280, 800, 900.0).unwrap();
        assert!((solved.intrinsics[0] - truth.fx).abs() < 1.5, "{:?}", solved.intrinsics);
        assert!((solved.intrinsics[1] - truth.fy).abs() < 1.5, "{:?}", solved.intrinsics);
        assert!((solved.intrinsics[4] - dd.k1).abs() < 0.01, "{:?}", solved.intrinsics);
        assert_eq!(solved.poses.len(), poses.len() * 6);
        assert_eq!(solved.residuals.len(), poses.len() * bw * bh * 2);
        assert!(solved.rms < 0.05, "{}", solved.rms);
        assert!(solved.corners_used.iter().all(|&b| b == 1));
    }
}
