//! OpenCV's `Imgproc.cvtColor` for the conversions PhotonVision makes, on 8-bit images, with
//! OpenCV's own integer arithmetic (so the pixels are OpenCV's, not close to them):
//! - `COLOR_BGR2GRAY` (6): `(B·3735 + G·19235 + R·9798 + 2¹⁴) >> 15` (OpenCV's 15-bit fixed-point BT.601).
//! - `COLOR_GRAY2BGR` (8): the grey value in all three channels.
//! - `COLOR_BGR2HSV` (40): OpenCV's 8-bit HSV: H in 0..180, S and V in 0..255, through its
//!   division tables (`sdiv_table`, `hdiv_table180`, 12-bit fixed point).
//!
//! Any other conversion, or another depth, is refused with the code named.

use jni::JNIEnv;
use jni::sys::{jint, jlong};

use super::mat::{CV_8U, make_type, mat as m};
use super::{Error, Result};

pub const COLOR_BGR2GRAY: i32 = 6;
pub const COLOR_GRAY2BGR: i32 = 8;
pub const COLOR_BGR2HSV: i32 = 40;

const HSV_SHIFT: i32 = 12;

/// OpenCV's `saturate_cast<int>(double)`: round half to even (`cvRound`).
fn round(v: f64) -> i32 {
    v.round_ties_even() as i32
}

struct HsvTables {
    sdiv: [i32; 256],
    hdiv: [i32; 256],
}

fn hsv_tables() -> &'static HsvTables {
    static T: std::sync::OnceLock<HsvTables> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let mut t = HsvTables { sdiv: [0; 256], hdiv: [0; 256] };
        for i in 1..256 {
            t.sdiv[i] = round(f64::from(255 << HSV_SHIFT) / i as f64);
            t.hdiv[i] = round(f64::from(180 << HSV_SHIFT) / (6.0 * i as f64));
        }
        t
    })
}

pub fn bgr_to_gray(b: u8, g: u8, r: u8) -> u8 {
    ((i32::from(b) * 3735 + i32::from(g) * 19235 + i32::from(r) * 9798 + (1 << 14)) >> 15) as u8
}

pub fn bgr_to_hsv(b: u8, g: u8, r: u8) -> [u8; 3] {
    let t = hsv_tables();
    let (b, g, r) = (i32::from(b), i32::from(g), i32::from(r));
    let v = b.max(g).max(r);
    let diff = v - b.min(g).min(r);
    let vr = if v == r { -1 } else { 0 };
    let vg = if v == g { -1 } else { 0 };
    let s = (diff * t.sdiv[v as usize] + (1 << (HSV_SHIFT - 1))) >> HSV_SHIFT;
    let h = (vr & (g - b)) + (!vr & ((vg & (b - r + 2 * diff)) + (!vg & (r - g + 4 * diff))));
    let mut h = (h * t.hdiv[diff as usize] + (1 << (HSV_SHIFT - 1))) >> HSV_SHIFT;
    if h < 0 {
        h += 180;
    }
    [h as u8, s as u8, v as u8]
}

/// Channels `code` makes, for the codes provided.
pub fn channels_after(code: i32) -> Option<usize> {
    match code {
        COLOR_BGR2GRAY => Some(1),
        COLOR_GRAY2BGR | COLOR_BGR2HSV => Some(3),
        _ => None,
    }
}

/// A row of packed BGR to grey, OpenCV's `BGR2GRAY`.
pub fn bgr_to_gray_row(src: &[u8], dst: &mut [u8]) {
    for (d, p) in dst.iter_mut().zip(src.as_chunks::<3>().0) {
        let v = u32::from(p[0]) * 3735 + u32::from(p[1]) * 19235 + u32::from(p[2]) * 9798 + (1 << 14);
        *d = (v >> 15) as u8;
    }
}

/// `code`'s conversion of the rows `row(r)` (`cols` pixels each) into packed `out`, in stripes.
pub fn convert<'a>(code: i32, row: impl Fn(usize) -> &'a [u8] + Sync, cols: usize, out: &mut [u8]) {
    let to = if code == COLOR_BGR2GRAY { 1 } else { 3 };
    super::par::stripes(out, cols * to, |first, stripe| {
        for (i, o) in stripe.chunks_exact_mut(cols * to).enumerate() {
            let row = row(first + i);
            match code {
                COLOR_BGR2GRAY => bgr_to_gray_row(row, o),
                COLOR_GRAY2BGR => {
                    for (d, &p) in o.as_chunks_mut::<3>().0.iter_mut().zip(row) {
                        *d = [p; 3];
                    }
                }
                _ => {
                    for (d, p) in o.as_chunks_mut::<3>().0.iter_mut().zip(row.as_chunks::<3>().0) {
                        *d = bgr_to_hsv(p[0], p[1], p[2]);
                    }
                }
            }
        }
    });
}

/// `cvtColor(src, dst, code, dstCn)`; `dstCn` 0 is the conversion's own channel count.
pub fn cvt_color(_: &mut JNIEnv, src: jlong, dst: jlong, code: jint, dst_cn: jint) -> Result<()> {
    let s = m(src)?;
    let (from, to): (usize, usize) = match code {
        COLOR_BGR2GRAY => (3, 1),
        COLOR_GRAY2BGR => (1, 3),
        COLOR_BGR2HSV => (3, 3),
        _ => return Err(Error::Unsupported(format!("HeliOS adapter: cvtColor code {code} is not provided (BGR2GRAY, GRAY2BGR, BGR2HSV are)"))),
    };
    if s.depth() != CV_8U || s.channels() != from as i32 {
        return Err(Error::Cv(format!("cvtColor {code}: expected an 8-bit {from}-channel image, got type {}", s.typ)));
    }
    // OpenCV takes dstCn only where the conversion has a choice (GRAY2BGR: 3 or 4).
    if code == COLOR_GRAY2BGR && dst_cn != 0 && dst_cn != 3 {
        return Err(Error::Unsupported(format!("HeliOS adapter: cvtColor GRAY2BGR to {dst_cn} channels is not provided")));
    }
    let (rows, cols) = (s.rows.max(0) as usize, s.cols.max(0) as usize);
    // Recorded, run when the result is read (BGR2GRAY of a camera frame is then its luma).
    let src_header = s.clone();
    if crate::lazy::defer(&src_header, m(dst)?, crate::lazy::Op::Cvt(code), rows as i32, cols as i32, make_type(CV_8U, to as i32))? {
        return Ok(());
    }
    let s = &src_header;
    let mut out = vec![0u8; rows * cols * to];
    convert(code, |r| &s.row(r)[..cols * from], cols, &mut out);
    m(dst)?.write_packed(rows as i32, cols as i32, make_type(CV_8U, to as i32), &out)
}

pub fn cvt_color_default(env: &mut JNIEnv, src: jlong, dst: jlong, code: jint) -> Result<()> {
    cvt_color(env, src, dst, code, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Values from OpenCV's `cv2.cvtColor` (4.13) on single pixels.
    #[test]
    fn opencv_values() {
        assert_eq!(bgr_to_gray(255, 255, 255), 255);
        assert_eq!(bgr_to_gray(0, 0, 255), 76);
        assert_eq!(bgr_to_gray(0, 255, 0), 150);
        assert_eq!(bgr_to_gray(255, 0, 0), 29);
        assert_eq!(bgr_to_hsv(0, 0, 255), [0, 255, 255]);
        assert_eq!(bgr_to_hsv(0, 255, 0), [60, 255, 255]);
        assert_eq!(bgr_to_hsv(255, 0, 0), [120, 255, 255]);
        assert_eq!(bgr_to_hsv(10, 20, 30), [15, 170, 30]);
        assert_eq!(bgr_to_hsv(200, 100, 50), [110, 191, 200]);
        assert_eq!(bgr_to_hsv(7, 7, 7), [0, 0, 7]);
    }

    /// Every 8-bit BGR colour, against OpenCV's (`cv2.cvtColor` 4.13 on the 4096×4096 image of all
    /// 2²⁴ colours, pixel i = (B, G, R) = (i & 255, i >> 8 & 255, i >> 16)): Σ value·(i + 1) mod 2⁶⁴.
    #[test]
    fn every_colour_is_opencvs() {
        let (mut gray, mut hsv) = (0u64, [0u64; 3]);
        for i in 0u32..1 << 24 {
            let (b, g, r) = (i as u8, (i >> 8) as u8, (i >> 16) as u8);
            let w = u64::from(i) + 1;
            gray = gray.wrapping_add(u64::from(bgr_to_gray(b, g, r)).wrapping_mul(w));
            for (sum, v) in hsv.iter_mut().zip(bgr_to_hsv(b, g, r)) {
                *sum = sum.wrapping_add(u64::from(v).wrapping_mul(w));
            }
        }
        assert_eq!(gray, 19753296375866138);
        assert_eq!(hsv, [12551199955718353, 22483864972310301, 28759551408298944]);
    }
}
