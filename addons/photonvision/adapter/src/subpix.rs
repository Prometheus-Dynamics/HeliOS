//! `Imgproc.cornerSubPix` and `Imgproc.adaptiveThreshold`, as OpenCV computes them, on grey 8-bit images.
//!
//! cornerSubPix: OpenCV's iteration (each corner moves to where the gradients in a Gaussian-weighted window around
//! it are orthogonal to the lines to it), on a window sampled bilinearly with the edge repeated past the image, as
//! its getRectSubPix; a corner that moves farther than the window is put back.

use jni::JNIEnv;
use jni::sys::{jdouble, jint, jlong};

use super::mat::{CV_8U, CV_32F, Mat, make_type, mat as m};
use super::{Error, Result, cv};

const MAX_ITER: i32 = 1;
const EPS: i32 = 2;

fn grey(h: jlong, what: &str) -> Result<Mat> {
    let img = m(h)?.clone();
    if img.empty() || img.typ != make_type(CV_8U, 1) {
        return cv(format!("{what} needs a grey 8-bit image"));
    }
    Ok(img)
}

/// Pixel `(x, y)` with the edge repeated.
fn at(img: &Mat, x: i64, y: i64) -> f32 {
    let x = x.clamp(0, i64::from(img.cols) - 1) as usize;
    let y = y.clamp(0, i64::from(img.rows) - 1) as usize;
    f32::from(img.row(y)[x])
}

/// OpenCV's getRectSubPix: a `w` x `h` patch centred on `(cx, cy)`, bilinear.
fn patch(img: &Mat, cx: f32, cy: f32, w: usize, h: usize, out: &mut Vec<f32>) {
    let (x0, y0) = (cx - (w as f32 - 1.0) * 0.5, cy - (h as f32 - 1.0) * 0.5);
    let (ix, iy) = (x0.floor(), y0.floor());
    let (a, b) = (x0 - ix, y0 - iy);
    let (ix, iy) = (ix as i64, iy as i64);
    let (w00, w01, w10, w11) = ((1.0 - a) * (1.0 - b), a * (1.0 - b), (1.0 - a) * b, a * b);
    out.clear();
    for r in 0..h as i64 {
        for c in 0..w as i64 {
            let (x, y) = (ix + c, iy + r);
            out.push(w00 * at(img, x, y) + w01 * at(img, x + 1, y) + w10 * at(img, x, y + 1) + w11 * at(img, x + 1, y + 1));
        }
    }
}

/// The corners refined in place.
pub fn refine(img: &Mat, corners: &mut [[f32; 2]], win: (i32, i32), zero: (i32, i32), max_iters: i32, eps: f64) -> Result<()> {
    let (hw, hh) = win;
    if hw <= 0 || hh <= 0 {
        return cv(format!("cornerSubPix window {hw}x{hh}"));
    }
    let (ww, wh) = ((hw * 2 + 1) as usize, (hh * 2 + 1) as usize);
    let mut mask = vec![0f64; ww * wh];
    for i in 0..wh {
        let y = (i as f64 - f64::from(hh)) / f64::from(hh);
        for j in 0..ww {
            let x = (j as f64 - f64::from(hw)) / f64::from(hw);
            mask[i * ww + j] = (-y * y).exp() * (-x * x).exp();
        }
    }
    if zero.0 >= 0 && zero.1 >= 0 && zero.0 * 2 + 1 < ww as i32 && zero.1 * 2 + 1 < wh as i32 {
        for i in (hh - zero.1) as usize..=(hh + zero.1) as usize {
            for j in (hw - zero.0) as usize..=(hw + zero.0) as usize {
                mask[i * ww + j] = 0.0;
            }
        }
    }
    let mut sub = Vec::new();
    for p in corners.iter_mut() {
        let start = *p;
        let mut c = [f64::from(p[0]), f64::from(p[1])];
        for _ in 0..max_iters {
            patch(img, c[0] as f32, c[1] as f32, ww + 2, wh + 2, &mut sub);
            let (mut a, mut b, mut cc, mut bb1, mut bb2) = (0f64, 0f64, 0f64, 0f64, 0f64);
            let pw = ww + 2;
            for i in 0..wh {
                let py = i as f64 - f64::from(hh);
                for j in 0..ww {
                    let px = j as f64 - f64::from(hw);
                    let mk = mask[i * ww + j];
                    let tgx = f64::from(sub[(i + 1) * pw + j + 2] - sub[(i + 1) * pw + j]);
                    let tgy = f64::from(sub[(i + 2) * pw + j + 1] - sub[i * pw + j + 1]);
                    let (gxx, gxy, gyy) = (tgx * tgx * mk, tgx * tgy * mk, tgy * tgy * mk);
                    a += gxx;
                    b += gxy;
                    cc += gyy;
                    bb1 += gxx * px + gxy * py;
                    bb2 += gxy * px + gyy * py;
                }
            }
            let det = a * cc - b * b;
            if det.abs() <= f64::EPSILON * f64::EPSILON {
                break;
            }
            let s = 1.0 / det;
            let n = [c[0] + cc * s * bb1 - b * s * bb2, c[1] - b * s * bb1 + a * s * bb2];
            let err = (n[0] - c[0]).powi(2) + (n[1] - c[1]).powi(2);
            c = n;
            if c[0] < 0.0 || c[0] >= f64::from(img.cols) || c[1] < 0.0 || c[1] >= f64::from(img.rows) || err <= eps {
                break;
            }
        }
        *p = if (c[0] - f64::from(start[0])).abs() > f64::from(hw) || (c[1] - f64::from(start[1])).abs() > f64::from(hh) {
            start
        } else {
            [c[0] as f32, c[1] as f32]
        };
    }
    Ok(())
}

/// `cornerSubPix(image, corners, winSize, zeroZone, criteria)`; `corners` a two-channel float Mat, changed in place.
#[allow(clippy::too_many_arguments)]
pub fn corner_sub_pix(
    _: &mut JNIEnv,
    image: jlong,
    corners: jlong,
    win_w: jdouble,
    win_h: jdouble,
    zero_w: jdouble,
    zero_h: jdouble,
    ty: jint,
    max_count: jint,
    epsilon: jdouble,
) -> Result<()> {
    let img = grey(image, "cornerSubPix")?;
    let pts = m(corners)?;
    if pts.empty() {
        return Ok(());
    }
    if pts.typ != make_type(CV_32F, 2) || pts.check_vector(2, CV_32F, true) < 0 {
        return cv("cornerSubPix needs its corners as two-channel floats".to_string());
    }
    let mut values: Vec<[f32; 2]> = pts.to_f64().as_chunks::<2>().0.iter().map(|p| [p[0] as f32, p[1] as f32]).collect();
    let eps = if ty & EPS != 0 { epsilon.max(0.0).powi(2) } else { 0.0 };
    let max_iters = if ty & MAX_ITER != 0 { max_count.clamp(1, 100) } else { 100 };
    refine(&img, &mut values, (win_w as i32, win_h as i32), (zero_w as i32, zero_h as i32), max_iters, eps)?;
    let flat: Vec<f64> = values.iter().flat_map(|p| [f64::from(p[0]), f64::from(p[1])]).collect();
    let (rows, cols) = (pts.rows, pts.cols);
    *pts = Mat::from_f64(rows, cols, make_type(CV_32F, 2), &flat)?;
    Ok(())
}

const ADAPTIVE_THRESH_MEAN_C: i32 = 0;
const THRESH_BINARY: i32 = 0;
const THRESH_BINARY_INV: i32 = 1;

/// The mean of each `block` x `block` window, the edge repeated, rounded as OpenCV's boxFilter into 8 bits.
fn box_mean(img: &Mat, block: usize) -> Vec<u8> {
    let (w, h, r) = (img.cols as usize, img.rows as usize, (block / 2) as i64);
    let mut rows = vec![0u32; w * h];
    for y in 0..h {
        let line = img.row(y);
        let px = |x: i64| u32::from(line[x.clamp(0, w as i64 - 1) as usize]);
        let mut s: u32 = (-r..=r).map(px).sum();
        for x in 0..w {
            rows[y * w + x] = s;
            s = s + px(x as i64 + r + 1) - px(x as i64 - r);
        }
    }
    let n = (block * block) as f64;
    let mut out = vec![0u8; w * h];
    for x in 0..w {
        let col = |y: i64| rows[y.clamp(0, h as i64 - 1) as usize * w + x];
        let mut s: u32 = (-r..=r).map(col).sum();
        for y in 0..h {
            out[y * w + x] = (f64::from(s) / n).round().clamp(0.0, 255.0) as u8;
            s = s + col(y as i64 + r + 1) - col(y as i64 - r);
        }
    }
    out
}

/// `adaptiveThreshold(src, dst, maxValue, ADAPTIVE_THRESH_MEAN_C, THRESH_BINARY or _INV, blockSize, C)`.
#[allow(clippy::too_many_arguments)]
pub fn adaptive_threshold(_: &mut JNIEnv, src: jlong, dst: jlong, max_value: jdouble, method: jint, ty: jint, block: jint, c: jdouble) -> Result<()> {
    if method != ADAPTIVE_THRESH_MEAN_C {
        return Err(Error::Unsupported("adaptiveThreshold with ADAPTIVE_THRESH_GAUSSIAN_C".into()));
    }
    if ty != THRESH_BINARY && ty != THRESH_BINARY_INV {
        return cv(format!("adaptiveThreshold of type {ty}: only THRESH_BINARY and THRESH_BINARY_INV"));
    }
    if block % 2 != 1 || block <= 1 {
        return cv(format!("adaptiveThreshold block size {block}: odd and above 1"));
    }
    let img = grey(src, "adaptiveThreshold")?;
    let mean = box_mean(&img, block as usize);
    let top = max_value.round().clamp(0.0, 255.0) as u8;
    let delta = if ty == THRESH_BINARY { c.ceil() } else { c.floor() } as i32;
    let (w, h) = (img.cols as usize, img.rows as usize);
    let mut out = Mat::new(img.rows, img.cols, make_type(CV_8U, 1))?;
    for y in 0..h {
        let line = img.row(y).to_vec();
        let row = out.row_mut(y);
        for x in 0..w {
            let above = i32::from(line[x]) - i32::from(mean[y * w + x]) > -delta;
            row[x] = if above == (ty == THRESH_BINARY) { top } else { 0 };
        }
    }
    *m(dst)? = out;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A chessboard corner at (20.3, 17.6), drawn with sub-pixel area coverage.
    fn corner_image() -> Mat {
        let (cx, cy) = (20.3f64, 17.6f64);
        let mut img = Mat::new(40, 40, make_type(CV_8U, 1)).unwrap();
        for y in 0..40 {
            let row = img.row_mut(y);
            for (x, v) in row.iter_mut().enumerate() {
                let mut sum = 0.0f64;
                for sy in 0..8 {
                    for sx in 0..8 {
                        let (px, py) = (x as f64 + (sx as f64 + 0.5) / 8.0 - 0.5, y as f64 + (sy as f64 + 0.5) / 8.0 - 0.5);
                        sum += if (px < cx) == (py < cy) { 220.0 } else { 30.0 };
                    }
                }
                *v = (sum / 64.0).round() as u8;
            }
        }
        img
    }

    #[test]
    fn a_corner_moves_onto_the_crossing() {
        let img = corner_image();
        let mut c = [[18.0f32, 19.0]];
        refine(&img, &mut c, (5, 5), (-1, -1), 30, 1e-6).unwrap();
        assert!((c[0][0] - 20.3).abs() < 0.05 && (c[0][1] - 17.6).abs() < 0.05, "{c:?}");
    }

    #[test]
    fn a_flat_window_leaves_it() {
        let img = Mat::from_f64(20, 20, make_type(CV_8U, 1), &[100.0; 400]).unwrap();
        let mut c = [[10.0f32, 10.0]];
        refine(&img, &mut c, (3, 3), (-1, -1), 30, 1e-6).unwrap();
        assert_eq!(c, [[10.0, 10.0]]);
    }

    #[test]
    fn adaptive_mean_threshold_marks_the_dark_and_the_light() {
        let mut v = vec![200.0; 100];
        v[55] = 10.0;
        let img = Mat::from_f64(10, 10, make_type(CV_8U, 1), &v).unwrap();
        let mean = box_mean(&img, 3);
        assert_eq!(mean[0], 200);
        assert_eq!(mean[55], ((200.0 * 8.0 + 10.0) / 9.0f64).round() as u8);
    }
}
