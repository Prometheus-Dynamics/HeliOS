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
use jni::sys::{jboolean, jdouble, jfloat, jint, jlong};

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
}
