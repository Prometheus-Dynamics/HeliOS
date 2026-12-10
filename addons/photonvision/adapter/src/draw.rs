//! OpenCV's drawing calls (`Imgproc.line`, `rectangle`, `circle`, `putText`, `drawContours`): recorded on the Mat
//! ([`crate::lazy::draw`]) and rasterised when its pixels are read, so a frame nobody streams is
//! never drawn on. Rasterising is Eidos's (eidos-draw); until the adapter pins a rev that draws
//! into a borrowed image, [`apply`] draws nothing and says so, and `known-gaps.txt` lists it.

use jni::JNIEnv;
use jni::sys::{jdouble, jint, jlong, jobject};

use super::Result;
use super::mat::mat;

/// One drawing call, as PhotonVision made it.
#[derive(Clone, Debug, PartialEq)]
pub enum Call {
    Line { p1: (f64, f64), p2: (f64, f64), color: [f64; 4], thickness: i32 },
    Rectangle { p1: (f64, f64), p2: (f64, f64), color: [f64; 4], thickness: i32 },
    Circle { center: (f64, f64), radius: i32, color: [f64; 4], thickness: i32 },
    Text { text: String, org: (f64, f64), font: i32, scale: f64, color: [f64; 4], thickness: i32 },
    /// `drawContours`: the contours' points, which to draw (`idx`, negative for all).
    Contours { contours: Vec<Vec<(i32, i32)>>, idx: i32, color: [f64; 4], thickness: i32 },
    /// Tests: every byte set to the value (a drawing whose effect a test can see).
    #[cfg(test)]
    Fill(u8),
}

/// Whether [`apply`] rasterises (false until eidos-draw does it for the adapter).
pub const RASTERISES: bool = false;

/// `call` drawn into `mem` (`rows`×`cols` of `typ`, rows `step` bytes apart).
pub fn apply(call: &Call, mem: &mut [u8], rows: usize, cols: usize, typ: i32, step: usize) -> std::result::Result<(), String> {
    #[cfg(test)]
    if let Call::Fill(v) = call {
        let n = cols * crate::mat::elem_size_of(typ);
        for r in 0..rows {
            mem[r * step..r * step + n].fill(*v);
        }
        return Ok(());
    }
    let _ = (call, mem, rows, cols, typ, step);
    Err("rasterising waits on Eidos (eidos-draw drawing into a borrowed image)".to_owned())
}

/// `line(img, pt1, pt2, color, thickness)`.
#[allow(clippy::too_many_arguments)]
pub fn line_2(_: &mut JNIEnv, img: jlong, x1: jdouble, y1: jdouble, x2: jdouble, y2: jdouble, c0: jdouble, c1: jdouble, c2: jdouble, c3: jdouble, thickness: jint) -> Result<()> {
    crate::lazy::draw(mat(img)?, Call::Line { p1: (x1, y1), p2: (x2, y2), color: [c0, c1, c2, c3], thickness })
}

/// `line(img, pt1, pt2, color)`.
#[allow(clippy::too_many_arguments)]
pub fn line_3(env: &mut JNIEnv, img: jlong, x1: jdouble, y1: jdouble, x2: jdouble, y2: jdouble, c0: jdouble, c1: jdouble, c2: jdouble, c3: jdouble) -> Result<()> {
    line_2(env, img, x1, y1, x2, y2, c0, c1, c2, c3, 1)
}

/// `rectangle(img, pt1, pt2, color, thickness)`.
#[allow(clippy::too_many_arguments)]
pub fn rectangle_2(_: &mut JNIEnv, img: jlong, x1: jdouble, y1: jdouble, x2: jdouble, y2: jdouble, c0: jdouble, c1: jdouble, c2: jdouble, c3: jdouble, thickness: jint) -> Result<()> {
    crate::lazy::draw(mat(img)?, Call::Rectangle { p1: (x1, y1), p2: (x2, y2), color: [c0, c1, c2, c3], thickness })
}

/// `rectangle(img, rect, color, thickness)`: corners (x, y) and (x + w - 1, y + h - 1), as OpenCV.
#[allow(clippy::too_many_arguments)]
pub fn rectangle_6(_: &mut JNIEnv, img: jlong, x: jint, y: jint, w: jint, h: jint, c0: jdouble, c1: jdouble, c2: jdouble, c3: jdouble, thickness: jint) -> Result<()> {
    let p2 = (f64::from(x + w - 1), f64::from(y + h - 1));
    crate::lazy::draw(mat(img)?, Call::Rectangle { p1: (f64::from(x), f64::from(y)), p2, color: [c0, c1, c2, c3], thickness })
}

/// `circle(img, center, radius, color, thickness)`.
#[allow(clippy::too_many_arguments)]
pub fn circle_2(_: &mut JNIEnv, img: jlong, cx: jdouble, cy: jdouble, radius: jint, c0: jdouble, c1: jdouble, c2: jdouble, c3: jdouble, thickness: jint) -> Result<()> {
    crate::lazy::draw(mat(img)?, Call::Circle { center: (cx, cy), radius, color: [c0, c1, c2, c3], thickness })
}

/// `putText(img, text, org, fontFace, fontScale, color, thickness)`.
#[allow(clippy::too_many_arguments)]
pub fn put_text_2(env: &mut JNIEnv, img: jlong, text: jobject, x: jdouble, y: jdouble, font: jint, scale: jdouble, c0: jdouble, c1: jdouble, c2: jdouble, c3: jdouble, thickness: jint) -> Result<()> {
    // SAFETY: OpenCV Java passes a java.lang.String here.
    let text = unsafe { jni::objects::JString::from_raw(text) };
    let text: String = env.get_string(&text)?.into();
    crate::lazy::draw(mat(img)?, Call::Text { text, org: (x, y), font, scale, color: [c0, c1, c2, c3], thickness })
}

/// OpenCV Java's `vector<vector<Point>>` argument (`Converters.vector_vector_Point_to_Mat`): an
/// `n x 1` CV_32SC2 Mat of MatOfPoint handles, each as (high 32 bits, low 32 bits).
fn contours_of(list: jlong) -> Result<Vec<Vec<(i32, i32)>>> {
    let list = mat(list)?.clone();
    let mut out = Vec::with_capacity(list.rows.max(0) as usize);
    for r in 0..list.rows.max(0) as usize {
        let (hi, lo) = (list.get_f64(r, 0, 0) as i64, list.get_f64(r, 0, 1) as i64);
        let points = mat((hi << 32) | (lo & 0xFFFF_FFFF))?;
        let n = points.total();
        let cols = points.cols.max(1) as usize;
        out.push((0..n).map(|i| (points.get_f64(i / cols, i % cols, 0) as i32, points.get_f64(i / cols, i % cols, 1) as i32)).collect());
    }
    Ok(out)
}

/// `drawContours(image, contours, contourIdx, color, thickness)`.
#[allow(clippy::too_many_arguments)]
pub fn draw_contours_4(_: &mut JNIEnv, img: jlong, contours: jlong, idx: jint, c0: jdouble, c1: jdouble, c2: jdouble, c3: jdouble, thickness: jint) -> Result<()> {
    let contours = contours_of(contours)?;
    crate::lazy::draw(mat(img)?, Call::Contours { contours, idx, color: [c0, c1, c2, c3], thickness })
}

#[cfg(test)]
mod tests {
    /// `known-gaps.txt` lists drawing exactly while the adapter does not rasterise: the lane fails
    /// when eidos-draw lands and the gap is still listed.
    #[test]
    fn drawing_gap_is_listed_while_it_is_one() {
        let listed = include_str!("../known-gaps.txt").lines().any(|l| l.starts_with("draw "));
        assert_eq!(listed, !super::RASTERISES, "known-gaps.txt's draw line and draw::RASTERISES disagree");
    }
}
