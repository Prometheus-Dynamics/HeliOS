//! OpenCV's `Imgproc.resize` with `INTER_LINEAR` (the only interpolation PhotonVision asks for) on
//! 8-bit images of 1 to 4 channels, in OpenCV's own arithmetic, so the pixels are OpenCV's:
//! - **Same size:** a copy.
//! - **Exactly half in both directions:** OpenCV takes this as `INTER_AREA`, each pixel the mean of
//!   its 2×2 block, `(a + b + c + d + 2) >> 2`.
//! - **Otherwise** OpenCV's fixed-point bilinear (`resizeGeneric_`): the source position
//!   `(d + 0.5)·scale − 0.5` in `float`, weights rounded to 11 bits; horizontally clamped at the
//!   edges (weight moved onto the edge pixel), vertically by clamping the rows. The vertical blend
//!   is OpenCV's 8-bit one (its SIMD lanes and its scalar tail alike),
//!   `(((S0>>4)·b0 >> 16) + ((S1>>4)·b1 >> 16) + 2) >> 2`.
//!
//! `tests/resize_oracle.py` checks it against `cv2.resize` on sizes PhotonVision uses and odd ones.

use jni::JNIEnv;
use jni::sys::{jdouble, jint, jlong};

use super::mat::{CV_8U, mat as m};
use super::{Error, Result};

const INTER_LINEAR: i32 = 1;
const COEF_BITS: i32 = 11;
const COEF_SCALE: f32 = (1 << COEF_BITS) as f32;

/// `saturate_cast<short>(float)`: round half to even.
fn coef(v: f32) -> i32 {
    v.round_ties_even() as i32
}

/// `src` (`h` rows of `w` pixels of `cn` bytes, rows `stride` apart) resized to `dw`×`dh`, packed.
/// `inv_x`, `inv_y`: OpenCV's `inv_scale` (destination over source size, or the caller's `fx`, `fy`).
#[allow(clippy::too_many_arguments)]
pub fn resize_u8(src: &[u8], w: usize, h: usize, cn: usize, stride: usize, dw: usize, dh: usize, inv_x: f64, inv_y: f64) -> Vec<u8> {
    let mut out = vec![0u8; dw * dh * cn];
    if dw == 0 || dh == 0 || w == 0 || h == 0 {
        return out;
    }
    let row = |y: usize| &src[y * stride..y * stride + w * cn];
    if dw == w && dh == h {
        for y in 0..h {
            out[y * w * cn..(y + 1) * w * cn].copy_from_slice(row(y));
        }
        return out;
    }
    let (scale_x, scale_y) = (1.0 / inv_x, 1.0 / inv_y);
    let iscale = |s: f64| s.round_ties_even() as i64;
    let area_fast = (scale_x - iscale(scale_x) as f64).abs() < f64::EPSILON && (scale_y - iscale(scale_y) as f64).abs() < f64::EPSILON;
    if area_fast && iscale(scale_x) == 2 && iscale(scale_y) == 2 && dw * 2 <= w && dh * 2 <= h {
        super::par::stripes(&mut out, dw * cn, |first, stripe| {
            let mut sum = vec![0u16; dw * 2 * cn];
            for (i, o) in stripe.chunks_exact_mut(dw * cn).enumerate() {
                let dy = first + i;
                let (a, b) = (&row(dy * 2)[..dw * 2 * cn], &row(dy * 2 + 1)[..dw * 2 * cn]);
                for ((s, &x), &y) in sum.iter_mut().zip(a).zip(b) {
                    *s = u16::from(x) + u16::from(y);
                }
                match cn {
                    1 => pairs::<1>(&sum, o),
                    2 => pairs::<2>(&sum, o),
                    3 => pairs::<3>(&sum, o),
                    _ => pairs::<4>(&sum, o),
                }
            }
        });
        return out;
    }

    // Horizontal: source pixel and weights per destination pixel.
    let mut xofs = Vec::with_capacity(dw);
    let mut alpha = Vec::with_capacity(dw);
    for dx in 0..dw {
        let mut fx = ((dx as f64 + 0.5) * scale_x - 0.5) as f32;
        let mut sx = fx.floor() as i64;
        fx -= sx as f32;
        if sx < 0 {
            fx = 0.0;
            sx = 0;
        }
        if sx >= w as i64 - 1 {
            fx = 0.0;
            sx = w as i64 - 1;
        }
        xofs.push(sx as usize);
        alpha.push((coef((1.0 - fx) * COEF_SCALE), coef(fx * COEF_SCALE)));
    }
    let width = dw * cn;
    // Per output value: its two source bytes and their weights (the second weight 0, and the
    // second byte the first, at the right edge).
    let mut o0 = Vec::with_capacity(width);
    let mut o1 = Vec::with_capacity(width);
    let mut a0 = Vec::with_capacity(width);
    let mut a1 = Vec::with_capacity(width);
    for dx in 0..dw {
        let (sx, (w0, w1)) = (xofs[dx], alpha[dx]);
        for k in 0..cn {
            o0.push((sx * cn + k) as u32);
            if sx + 1 < w {
                o1.push(((sx + 1) * cn + k) as u32);
                a0.push(w0);
                a1.push(w1);
            } else {
                o1.push((sx * cn + k) as u32);
                a0.push(1 << COEF_BITS);
                a1.push(0);
            }
        }
    }
    let hresize = |y: usize, d: &mut [i32]| {
        let s = row(y);
        for ((((d, &i0), &i1), &w0), &w1) in d.iter_mut().zip(&o0).zip(&o1).zip(&a0).zip(&a1) {
            *d = i32::from(s[i0 as usize]) * w0 + i32::from(s[i1 as usize]) * w1;
        }
    };
    let clip = |y: i64| y.clamp(0, h as i64 - 1) as usize;
    super::par::stripes(&mut out, width, |first, stripe| {
        let mut rows: [(Option<usize>, Vec<i32>); 2] = [(None, vec![0; width]), (None, vec![0; width])];
        for (i, o) in stripe.chunks_exact_mut(width).enumerate() {
            let dy = first + i;
            let mut fy = ((dy as f64 + 0.5) * scale_y - 0.5) as f32;
            let sy = fy.floor() as i64;
            fy -= sy as f32;
            let (b0, b1) = (coef((1.0 - fy) * COEF_SCALE), coef(fy * COEF_SCALE));
            let want = [clip(sy), clip(sy + 1)];
            // Reuse the horizontally resized rows of the last destination row: moving down a
            // row, the old second row is the new first.
            if rows[0].0 != Some(want[0]) && rows[1].0 == Some(want[0]) {
                rows.swap(0, 1);
            }
            for (k, &y) in want.iter().enumerate() {
                if rows[k].0 != Some(y) {
                    hresize(y, &mut rows[k].1);
                    rows[k].0 = Some(y);
                }
            }
            let (s0, s1) = (&rows[0].1, &rows[1].1);
            for ((o, &p0), &p1) in o.iter_mut().zip(s0.iter()).zip(s1.iter()) {
                let v = (((p0 >> 4) * b0) >> 16) + (((p1 >> 4) * b1) >> 16) + 2;
                *o = (v >> 2).clamp(0, 255) as u8;
            }
        }
    });
    out
}

/// One row of the 2×2 means: `sum` is the row pair's sums, `N` bytes a pixel.
fn pairs<const N: usize>(sum: &[u16], out: &mut [u8]) {
    for (o, p) in out.as_chunks_mut::<N>().0.iter_mut().zip(sum.chunks_exact(2 * N)) {
        for k in 0..N {
            o[k] = ((p[k] + p[N + k] + 2) >> 2) as u8;
        }
    }
}

/// `resize(src, dst, dsize, fx, fy, interpolation)`.
#[allow(clippy::too_many_arguments)]
pub fn resize(_: &mut JNIEnv, src: jlong, dst: jlong, dsize_w: jdouble, dsize_h: jdouble, fx: jdouble, fy: jdouble, interpolation: jint) -> Result<()> {
    if interpolation != INTER_LINEAR {
        return Err(Error::Unsupported(format!("HeliOS adapter: resize interpolation {interpolation} is not provided (INTER_LINEAR is)")));
    }
    let s = m(src)?;
    if s.depth() != CV_8U || !(1..=4).contains(&s.channels()) {
        return Err(Error::Unsupported(format!("HeliOS adapter: resize of type {} is not provided (8-bit, 1 to 4 channels, is)", s.typ)));
    }
    let (w, h) = (s.cols.max(0) as usize, s.rows.max(0) as usize);
    // Java's Size(double, double) is cast to int, as OpenCV's JNI does.
    let (mut dw, mut dh) = (dsize_w as i32, dsize_h as i32);
    let (inv_x, inv_y);
    if dw > 0 && dh > 0 {
        inv_x = f64::from(dw) / w as f64;
        inv_y = f64::from(dh) / h as f64;
    } else {
        if fx <= 0.0 || fy <= 0.0 {
            return Err(Error::Cv("resize: dsize is empty and fx, fy are not both positive".into()));
        }
        dw = (w as f64 * fx).round_ties_even() as i32;
        dh = (h as f64 * fy).round_ties_even() as i32;
        (inv_x, inv_y) = (fx, fy);
    }
    if w == 0 || h == 0 || dw <= 0 || dh <= 0 {
        return Err(Error::Cv("resize: empty source or destination".into()));
    }
    let typ = s.typ;
    let src_header = s.clone();
    let op = crate::lazy::Op::Resize { w: dw as usize, h: dh as usize, inv_x, inv_y };
    if crate::lazy::defer(&src_header, m(dst)?, op, dh, dw, typ)? {
        return Ok(());
    }
    let s = &src_header;
    let packed = {
        let stride = s.step;
        // SAFETY: the Mat's h rows, `step` apart, each `w·cn` bytes long.
        let all = unsafe { std::slice::from_raw_parts(s.read_ptr(), stride * (h - 1) + s.row_bytes()) };
        resize_u8(all, w, h, s.channels() as usize, stride, dw as usize, dh as usize, inv_x, inv_y)
    };
    m(dst)?.write_packed(dh, dw, typ, &packed)
}

pub fn resize_size(env: &mut JNIEnv, src: jlong, dst: jlong, dsize_w: jdouble, dsize_h: jdouble) -> Result<()> {
    resize(env, src, dst, dsize_w, dsize_h, 0.0, 0.0, INTER_LINEAR)
}

pub fn resize_size_fx(env: &mut JNIEnv, src: jlong, dst: jlong, dsize_w: jdouble, dsize_h: jdouble, fx: jdouble) -> Result<()> {
    resize(env, src, dst, dsize_w, dsize_h, fx, 0.0, INTER_LINEAR)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With `RESIZE_ORACLE` set to a directory of cases (`<name>.case`: `w h cn dw dh inv_x inv_y`,
    /// `<name>.in` packed source), writes `<name>.out`; `tests/resize_oracle.py` makes the cases and
    /// compares the outputs with `cv2.resize`.
    #[test]
    fn oracle_cases() {
        let Some(dir) = std::env::var_os("RESIZE_ORACLE") else { return };
        for e in std::fs::read_dir(&dir).unwrap() {
            let p = e.unwrap().path();
            if p.extension().is_none_or(|x| x != "case") {
                continue;
            }
            let spec = std::fs::read_to_string(&p).unwrap();
            let v: Vec<&str> = spec.split_whitespace().collect();
            let n = |i: usize| v[i].parse::<usize>().unwrap();
            let f = |i: usize| v[i].parse::<f64>().unwrap();
            let src = std::fs::read(p.with_extension("in")).unwrap();
            let out = resize_u8(&src, n(0), n(1), n(2), n(0) * n(2), n(3), n(4), f(5), f(6));
            std::fs::write(p.with_extension("out"), out).unwrap();
        }
    }
}

#[cfg(test)]
mod timing {
    /// With `PV_TIMING` set: the fastest of 200 calls, in µs, for PhotonVision's frame-sized resizes and colour
    /// conversions (1280×720 BGR), for the comparison with cv2 in the hand-off notes.
    #[test]
    fn frame_timings() {
        if std::env::var_os("PV_TIMING").is_none() {
            return;
        }
        let (w, h) = (1280usize, 720usize);
        let src: Vec<u8> = (0..w * h * 3).map(|i| ((i * 2654435761usize) >> 13) as u8).collect();
        let time = |name: &str, f: &dyn Fn()| {
            for _ in 0..5 {
                f();
            }
            // The fastest of 200: the least disturbed by the rest of the machine.
            let mut best = f64::MAX;
            for _ in 0..200 {
                let t = std::time::Instant::now();
                f();
                best = best.min(t.elapsed().as_secs_f64());
            }
            println!("TIMING {name} {:.1} us", best * 1e6);
        };
        time("resize_half", &|| drop(std::hint::black_box(super::resize_u8(&src, w, h, 3, w * 3, w / 2, h / 2, 0.5, 0.5))));
        time("resize_quarter", &|| drop(std::hint::black_box(super::resize_u8(&src, w, h, 3, w * 3, w / 4, h / 4, 0.25, 0.25))));
        let row = |r: usize| &src[r * w * 3..(r + 1) * w * 3];
        time("bgr2gray", &|| {
            let mut out = vec![0u8; w * h];
            crate::color::convert(crate::color::COLOR_BGR2GRAY, row, w, &mut out);
            std::hint::black_box(out);
        });
        time("bgr2hsv", &|| {
            let mut out = vec![0u8; w * h * 3];
            crate::color::convert(crate::color::COLOR_BGR2HSV, row, w, &mut out);
            std::hint::black_box(out);
        });
    }
}
