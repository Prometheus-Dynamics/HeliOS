//! OpenCV's ArUco detector (`objdetect`) over Eidos's tag detector: what PhotonVision's ArUco pipeline calls.
//!
//! - A dictionary is OpenCV's predefined one by its number; Eidos has each of them.
//! - Corners are OpenCV's order for the dictionary (`eidos_aruco::opencv_order`: for the AprilTag families OpenCV's
//!   tables are a half turn from the printed tag), in pixels whose centres are whole numbers: Eidos's and OpenCV's
//!   convention both (apriltag's is half a pixel off it).
//! - `errorCorrectionRate` is OpenCV's: the dictionary's correction bits times it. The adaptive-threshold and
//!   ArUco3 parameters have no Eidos counterpart (it has one staged detector): kept, so they read back, and unused.
//! - Every frame is a full search at full size, as OpenCV's detector is stateless. No rejected candidates are given.
//!
//! The objects (dictionary, parameters, detector) are boxed [`Obj`]s: `Algorithm.delete`, which frees any of
//! OpenCV's algorithms, frees whichever it is.

use eidos_aruco::{ArucoDictionaryKind, dictionary, opencv_order};
use eidos_core::catalog::OpParams;
use eidos_core::{FrameRef, MemoryKind};
use eidos_detectors::aruco::{TrackedTagArgs, TrackedTagDetector, TrackedTagOutput};
use eidos_detectors::catalog::TrackedDetectorParams;
use jni::JNIEnv;
use jni::sys::{jboolean, jdouble, jfloat, jint, jlong};

use super::apriltag::grey_entry;
use super::mat::{CV_8U, CV_32F, CV_32S, Mat, make_type, mat as m};
use super::{Error, Result};

/// OpenCV's `DetectorParameters`, those PhotonVision sets.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Params {
    pub adaptive_thresh_win_size_min: i32,
    pub adaptive_thresh_win_size_max: i32,
    pub adaptive_thresh_win_size_step: i32,
    pub adaptive_thresh_constant: f64,
    pub error_correction_rate: f64,
    pub use_aruco3_detection: bool,
    pub min_side_length_canonical_img: i32,
    pub min_marker_length_ratio_original_img: f32,
}

impl Default for Params {
    /// OpenCV's defaults.
    fn default() -> Self {
        Params {
            adaptive_thresh_win_size_min: 3,
            adaptive_thresh_win_size_max: 23,
            adaptive_thresh_win_size_step: 10,
            adaptive_thresh_constant: 7.0,
            error_correction_rate: 0.6,
            use_aruco3_detection: false,
            min_side_length_canonical_img: 32,
            min_marker_length_ratio_original_img: 0.0,
        }
    }
}

pub struct Detector {
    kind: ArucoDictionaryKind,
    params: Params,
    detector: TrackedTagDetector,
    out: TrackedTagOutput,
}

pub enum Obj {
    Dictionary(ArucoDictionaryKind),
    Params(Params),
    Detector(Box<Detector>),
    /// A ChArUco board (`calibrate.rs`).
    Board(Box<super::calibrate::Charuco>),
    CharucoDetector(Box<eidos_detectors::calibration_target::CharucoDetector>),
}

/// OpenCV's `PredefinedDictionaryType`, by number.
pub fn predefined(n: i32) -> Option<ArucoDictionaryKind> {
    use ArucoDictionaryKind::*;
    const ALL: [ArucoDictionaryKind; 22] = [
        Aruco4x4_50, Aruco4x4_100, Aruco4x4_250, Aruco4x4_1000, Aruco5x5_50, Aruco5x5_100, Aruco5x5_250, Aruco5x5_1000,
        Aruco6x6_50, Aruco6x6_100, Aruco6x6_250, Aruco6x6_1000, Aruco7x7_50, Aruco7x7_100, Aruco7x7_250, Aruco7x7_1000,
        ArucoOriginal, AprilTag16h5, AprilTag25h9, AprilTag36h10, AprilTag36h11, ArucoMip36h12,
    ];
    usize::try_from(n).ok().and_then(|i| ALL.get(i).copied())
}

impl Detector {
    pub fn new(kind: ArucoDictionaryKind, params: Params) -> Detector {
        Detector { kind, params, detector: Self::build(kind, &params), out: TrackedTagOutput::default() }
    }

    /// OpenCV's correction bits: `int(dictionary.maxCorrectionBits * errorCorrectionRate)`.
    fn correction_bits(kind: ArucoDictionaryKind, params: &Params) -> i16 {
        (f64::from(dictionary(kind).max_correction_bits) * params.error_correction_rate.clamp(0.0, 1.0)) as i16
    }

    fn build(kind: ArucoDictionaryKind, params: &Params) -> TrackedTagDetector {
        let mut p = TrackedDetectorParams::from_params(&[]);
        p.dictionary = kind;
        p.full_search_every = 1;
        p.max_correction_bits = Self::correction_bits(kind, params);
        p.detector()
    }

    fn rebuild(&mut self) {
        self.detector = Self::build(self.kind, &self.params);
    }

    /// Markers on a grey image (`stride` bytes a row): each one's id and corners in OpenCV's order and convention.
    pub fn detect(&mut self, pixels: &[u8], width: u32, height: u32, stride: usize) -> Result<Vec<(i32, [[f32; 2]; 4])>> {
        let entry = grey_entry(width, height, stride)?;
        let frame = FrameRef::new(&entry, pixels, MemoryKind::Host);
        self.detector
            .apply_into(TrackedTagArgs { frame, level: frame }, &mut self.out)
            .map_err(|e| Error::Cv(format!("marker detection failed: {e:?}")))?;
        let mut found = Vec::new();
        for (i, det) in self.out.validated.kept.items.iter().enumerate() {
            let Some(quad) = self.out.refined.items.get(i).or_else(|| self.out.corners.items.get(i)) else { continue };
            let c = opencv_order(self.kind, quad.corners.map(|p| [p.x, p.y]));
            found.push((det.id as i32, c));
        }
        Ok(found)
    }
}

pub(crate) fn new_obj(o: Obj) -> jlong {
    Box::into_raw(Box::new(o)) as jlong
}

pub(crate) fn obj<'a>(h: jlong) -> Result<&'a mut Obj> {
    if h == 0 {
        return Err(Error::Arg("null object".into()));
    }
    // SAFETY: `h` is a handle from `new_obj`, freed only by `delete`.
    Ok(unsafe { &mut *(h as *mut Obj) })
}

pub(crate) fn predefined_of(h: jlong) -> Result<ArucoDictionaryKind> {
    match obj(h)? {
        Obj::Dictionary(k) => Ok(*k),
        _ => Err(Error::Arg("not a dictionary".into())),
    }
}

fn params(h: jlong) -> Result<&'static mut Params> {
    match obj(h)? {
        Obj::Params(p) => Ok(p),
        _ => Err(Error::Arg("not detector parameters".into())),
    }
}

fn detector(h: jlong) -> Result<&'static mut Detector> {
    match obj(h)? {
        Obj::Detector(d) => Ok(d),
        _ => Err(Error::Arg("not an ArUco detector".into())),
    }
}

/// `Objdetect.getPredefinedDictionary(int)`.
pub fn get_predefined_dictionary(_: &mut JNIEnv, n: jint) -> Result<jlong> {
    let kind = predefined(n).ok_or_else(|| Error::Arg(format!("no predefined dictionary {n}")))?;
    Ok(new_obj(Obj::Dictionary(kind)))
}

/// `delete` of any of them (`Algorithm`, `Dictionary`, `DetectorParameters`, `Board`), from its finalizer.
pub fn delete(_: &mut JNIEnv, h: jlong) -> Result<()> {
    if h != 0 {
        // SAFETY: as in `obj`; Java's finalizer calls this once.
        drop(unsafe { Box::from_raw(h as *mut Obj) });
    }
    Ok(())
}

/// `new ArucoDetector(dictionary)`, OpenCV's default parameters.
pub fn new_detector(_: &mut JNIEnv, dict: jlong) -> Result<jlong> {
    Ok(new_obj(Obj::Detector(Box::new(Detector::new(predefined_of(dict)?, Params::default())))))
}

pub fn set_dictionary(_: &mut JNIEnv, h: jlong, dict: jlong) -> Result<()> {
    let kind = predefined_of(dict)?;
    let d = detector(h)?;
    if d.kind != kind {
        d.kind = kind;
        d.rebuild();
    }
    Ok(())
}

/// A copy, as OpenCV's: changed, it is given back by `setDetectorParameters`.
pub fn get_detector_parameters(_: &mut JNIEnv, h: jlong) -> Result<jlong> {
    Ok(new_obj(Obj::Params(detector(h)?.params)))
}

pub fn set_detector_parameters(_: &mut JNIEnv, h: jlong, p: jlong) -> Result<()> {
    let p = *params(p)?;
    let d = detector(h)?;
    if d.params != p {
        d.params = p;
        d.rebuild();
    }
    Ok(())
}

pub fn set_adaptive_thresh_constant(_: &mut JNIEnv, h: jlong, v: jdouble) -> Result<()> {
    params(h)?.adaptive_thresh_constant = v;
    Ok(())
}

pub fn set_adaptive_thresh_win_size_max(_: &mut JNIEnv, h: jlong, v: jint) -> Result<()> {
    params(h)?.adaptive_thresh_win_size_max = v;
    Ok(())
}

pub fn set_adaptive_thresh_win_size_min(_: &mut JNIEnv, h: jlong, v: jint) -> Result<()> {
    params(h)?.adaptive_thresh_win_size_min = v;
    Ok(())
}

pub fn set_adaptive_thresh_win_size_step(_: &mut JNIEnv, h: jlong, v: jint) -> Result<()> {
    params(h)?.adaptive_thresh_win_size_step = v;
    Ok(())
}

pub fn set_error_correction_rate(_: &mut JNIEnv, h: jlong, v: jdouble) -> Result<()> {
    params(h)?.error_correction_rate = v;
    Ok(())
}

pub fn set_min_marker_length_ratio_original_img(_: &mut JNIEnv, h: jlong, v: jfloat) -> Result<()> {
    params(h)?.min_marker_length_ratio_original_img = v;
    Ok(())
}

pub fn set_min_side_length_canonical_img(_: &mut JNIEnv, h: jlong, v: jint) -> Result<()> {
    params(h)?.min_side_length_canonical_img = v;
    Ok(())
}

pub fn set_use_aruco3_detection(_: &mut JNIEnv, h: jlong, v: jboolean) -> Result<()> {
    params(h)?.use_aruco3_detection = v != 0;
    Ok(())
}

/// `detectMarkers(image, corners, ids)`: `corners` a vector of 1x4 two-channel float Mats (OpenCV's Java converts it
/// to its List), `ids` an n x 1 int Mat.
pub fn detect_markers(_: &mut JNIEnv, h: jlong, image: jlong, corners: jlong, ids: jlong) -> Result<()> {
    let img = m(image)?.clone();
    if img.empty() {
        return Err(Error::Cv("detectMarkers on an empty image".into()));
    }
    if img.typ != make_type(CV_8U, 1) {
        return Err(Error::Cv(format!("detectMarkers on a {}-channel image: a grey one is expected", img.channels())));
    }
    let (w, hgt) = (img.cols as u32, img.rows as u32);
    let len = (img.rows as usize - 1) * img.step + img.row_bytes();
    // SAFETY: rows 0..rows of `img` lie within its storage, which `img` (a clone sharing it) keeps alive.
    let pixels = unsafe { std::slice::from_raw_parts(img.read_ptr(), len) };
    let found = detector(h)?.detect(pixels, w, hgt, img.step)?;
    let mats = found
        .iter()
        .map(|(_, c)| Mat::from_f64(1, 4, make_type(CV_32F, 2), &c.iter().flat_map(|p| [f64::from(p[0]), f64::from(p[1])]).collect::<Vec<_>>()))
        .collect::<Result<Vec<_>>>()?;
    super::calib3d::vector_mat(m(corners)?, mats)?;
    let id_values: Vec<f64> = found.iter().map(|(id, _)| f64::from(*id)).collect();
    *m(ids)? = if found.is_empty() { Mat::default() } else { Mat::from_f64(found.len() as i32, 1, make_type(CV_32S, 1), &id_values)? };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencvs_dictionary_numbers() {
        assert_eq!(predefined(0), Some(ArucoDictionaryKind::Aruco4x4_50));
        assert_eq!(predefined(17), Some(ArucoDictionaryKind::AprilTag16h5));
        assert_eq!(predefined(20), Some(ArucoDictionaryKind::AprilTag36h11));
        assert_eq!(predefined(21), Some(ArucoDictionaryKind::ArucoMip36h12));
        assert_eq!(predefined(22), None);
        assert_eq!(predefined(-1), None);
    }

    #[test]
    fn correction_bits_follow_the_rate() {
        let kind = ArucoDictionaryKind::AprilTag36h11;
        let all = i16::from(dictionary(kind).max_correction_bits);
        let at = |r| Detector::correction_bits(kind, &Params { error_correction_rate: r, ..Params::default() });
        assert!(all > 0);
        assert_eq!((at(0.0), at(1.0), at(2.0)), (0, all, all));
        assert_eq!(at(0.6), (f64::from(all as i32) * 0.6) as i16);
    }
}
