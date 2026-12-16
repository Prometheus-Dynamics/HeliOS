//! The truth frames in colour, through the camera path's grey: is the luma as good for finding
//! tags as OpenCV's grey of the converted BGR? Each truth frame becomes two colour scenes, the
//! tags where they were:
//!
//! - **scene**: the tags black and white, everything else a fully saturated hue field;
//! - **light**: the whole frame under saturated green light, tags included (where BT.709's luma
//!   and BT.601's grey weigh it most differently).
//!
//! Each is encoded as BT.709 limited-range NV12 and YUYV, tagged so, and its grey made two ways:
//! the adapter's (a camera Mat's BGR2GRAY: the luma) and cv2's as stock PhotonVision gets it
//! (cscore's YUV to BGR, BT.601 limited, then BGR2GRAY). Both go through the same detector and
//! pose path; the luma must meet compare.py's tolerances, and both are printed side by side.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use styx_format::{ColorRange, ColorSpace, FourCc, MediaFormat, Resolution};

use super::{judge, measure, numbers, pgm, setup, truths};
use crate::color::{COLOR_BGR2GRAY, bgr_to_gray};
use crate::lazy::{self, Base, Held, Layout, Leased, Op, Planes, Recipe};
use crate::mat::{CV_8U, Mat, make_type};

/// A frame's planes, packed, as a lease would hand them.
struct Frame(PlaneSet);

impl Planes for Frame {
    fn plane_row(&self, plane: usize, y: usize, n: usize) -> Option<&[u8]> {
        let (b, len) = self.0.get(plane)?;
        b.get(y * len..y * len + n)
    }
    fn whole(&self, plane: usize) -> Option<&[u8]> {
        Some(&self.0.get(plane)?.0)
    }
}

impl Leased for Frame {
    fn with(&self, f: &mut dyn FnMut(&dyn Planes)) -> Result<(), String> {
        f(self);
        Ok(())
    }
}

/// BT.709 limited-range Y, Cb, Cr of an RGB pixel.
fn ycbcr709(r: f64, g: f64, b: f64) -> [f64; 3] {
    let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    [16.0 + 219.0 * y / 255.0, 128.0 + 224.0 * (b - y) / (1.8556 * 255.0), 128.0 + 224.0 * (r - y) / (1.5748 * 255.0)]
}

fn byte(v: f64) -> u8 {
    v.round().clamp(0.0, 255.0) as u8
}

/// A frame's planes: each plane's bytes and row length.
type PlaneSet = Vec<(Vec<u8>, usize)>;

/// RGB (packed, `w`×`h`) as NV12 and YUYV planes, chroma averaged over each block.
fn encode(rgb: &[[f64; 3]], w: usize, h: usize) -> (PlaneSet, PlaneSet) {
    let ycc: Vec<[f64; 3]> = rgb.iter().map(|p| ycbcr709(p[0], p[1], p[2])).collect();
    let y: Vec<u8> = ycc.iter().map(|p| byte(p[0])).collect();
    let (hw, hh) = (w.div_ceil(2), h.div_ceil(2));
    let mut uv = Vec::with_capacity(hw * 2 * hh);
    for by in 0..hh {
        for bx in 0..hw {
            let mut s = [0.0; 2];
            let mut n = 0.0;
            for (dy, dx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                let (yy, xx) = (2 * by + dy, 2 * bx + dx);
                if yy < h && xx < w {
                    s[0] += ycc[yy * w + xx][1];
                    s[1] += ycc[yy * w + xx][2];
                    n += 1.0;
                }
            }
            uv.extend([byte(s[0] / n), byte(s[1] / n)]);
        }
    }
    let mut yuyv = Vec::with_capacity(hw * 4 * h);
    for yy in 0..h {
        for bx in 0..hw {
            let (a, b) = (yy * w + 2 * bx, yy * w + (2 * bx + 1).min(w - 1));
            yuyv.extend([y[a], byte((ycc[a][1] + ycc[b][1]) / 2.0), y[b], byte((ycc[a][2] + ycc[b][2]) / 2.0)]);
        }
    }
    (vec![(y, w), (uv, hw * 2)], vec![(yuyv, hw * 4)])
}

/// The adapter's grey of a camera frame: a camera Mat (as a grab leaves it), BGR2GRAY, read.
fn luma(code: FourCc, w: usize, h: usize, planes: PlaneSet) -> Vec<u8> {
    let format = MediaFormat::new(code, Resolution::new(w as u32, h as u32).unwrap(), ColorSpace::Bt709, ColorRange::Limited);
    let held: Arc<Held> = Held::new(format, Box::new(Frame(planes)));
    let src = Mat::new(h as i32, w as i32, make_type(CV_8U, 3)).unwrap();
    src.data.as_ref().unwrap().set_recipe(Recipe { base: Base::Camera { frame: held, grey: false }, ops: Vec::new(), out: Layout::of(&src) });
    let mut grey = Mat::default();
    assert!(lazy::defer(&src, &mut grey, Op::Cvt(COLOR_BGR2GRAY), h as i32, w as i32, make_type(CV_8U, 1)).unwrap());
    assert!(src.data.as_ref().unwrap().pending(), "the grey made the BGR");
    (0..h).flat_map(|r| grey.row(r).to_vec()).collect()
}

/// cv2's grey as stock gets it: YUV to BGR the way cscore converts (BT.601 limited range,
/// OpenCV's YUV2BGR coefficients), then BGR2GRAY.
fn cv2_grey(code: FourCc, w: usize, h: usize, planes: &[(Vec<u8>, usize)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(w * h);
    for yy in 0..h {
        for xx in 0..w {
            let (y, u, v) = if code == FourCc::NV12 {
                let (yp, yl) = &planes[0];
                let (uvp, uvl) = &planes[1];
                (yp[yy * yl + xx], uvp[(yy / 2) * uvl + (xx / 2) * 2], uvp[(yy / 2) * uvl + (xx / 2) * 2 + 1])
            } else {
                let (p, l) = &planes[0];
                let g = &p[yy * l + (xx / 2) * 4..];
                (g[(xx % 2) * 2], g[1], g[3])
            };
            let (y, u, v) = (1.164 * (f64::from(y) - 16.0), f64::from(u) - 128.0, f64::from(v) - 128.0);
            let (r, g, b) = (byte(y + 1.596 * v), byte(y - 0.391 * u - 0.813 * v), byte(y + 2.018 * u));
            out.push(bgr_to_gray(b, g, r));
        }
    }
    out
}

/// HSV (hue in degrees, full saturation) to RGB, value `v` (0 to 255).
fn hue(deg: f64, v: f64) -> [f64; 3] {
    let h = (deg.rem_euclid(360.0)) / 60.0;
    let x = v * (1.0 - (h % 2.0 - 1.0).abs());
    match h as u32 {
        0 => [v, x, 0.0],
        1 => [x, v, 0.0],
        2 => [0.0, v, x],
        3 => [0.0, x, v],
        4 => [x, 0.0, v],
        _ => [v, 0.0, x],
    }
}

/// Whether (x, y) lies in a tag (its corners' quad grown by a quarter about its centre: the
/// quiet zone and some field).
fn in_tag(x: f64, y: f64, quads: &[[f64; 8]]) -> bool {
    quads.iter().any(|q| {
        let (cx, cy) = ((q[0] + q[2] + q[4] + q[6]) / 4.0, (q[1] + q[3] + q[5] + q[7]) / 4.0);
        let p: Vec<(f64, f64)> = (0..4).map(|i| (cx + 1.25 * (q[2 * i] - cx), cy + 1.25 * (q[2 * i + 1] - cy))).collect();
        let side = |i: usize| {
            let (a, b) = (p[i], p[(i + 1) % 4]);
            (b.0 - a.0) * (y - a.1) - (b.1 - a.1) * (x - a.0)
        };
        let s: Vec<f64> = (0..4).map(side).collect();
        s.iter().all(|v| *v >= 0.0) || s.iter().all(|v| *v <= 0.0)
    })
}

#[test]
fn colour_truths_through_the_luma_path() {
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
        let tag_list: &Vec<Value> = truth["tags"].as_array().unwrap();
        let quads: Vec<[f64; 8]> = tag_list.iter().map(|t| numbers(&t["corners"]).try_into().unwrap()).collect();
        let (pixels, w, h) = pgm(&dir.join(format!("{frame}.pgm")));
        let (wu, hu) = (w as usize, h as usize);
        for scene in ["scene", "light"] {
            let rgb: Vec<[f64; 3]> = (0..wu * hu)
                .map(|i| {
                    let (x, y, g) = ((i % wu) as f64, (i / wu) as f64, f64::from(pixels[i]));
                    match scene {
                        "scene" if !in_tag(x, y, &quads) => hue(x / wu as f64 * 360.0 + y / hu as f64 * 120.0, g),
                        "scene" => [g, g, g],
                        _ => [g * 80.0 / 255.0, g, g * 120.0 / 255.0],
                    }
                })
                .collect();
            let (nv12, yuyv) = encode(&rgb, wu, hu);
            for (code, planes) in [(FourCc::NV12, nv12), (FourCc::YUYV, yuyv)] {
                let cv = cv2_grey(code, wu, hu, &planes);
                let ours = luma(code, wu, hu, planes);
                let what = format!("{frame} {scene} {code}");
                let a = measure(&s, &ours, w, h, tag_list);
                let b = measure(&s, &cv, w, h, tag_list);
                for ((id, m), (_, c)) in a.into_iter().zip(b) {
                    tags += 1;
                    let show = |m: Option<(f64, f64, f64, f64)>| m.map_or("not found".to_owned(), |(cr, dt, _, ang)| format!("{cr:.3} px {dt:.4} m {ang:.3} deg"));
                    eprintln!("{what} tag {id}: luma {} | cv2 grey {}", show(m), show(c));
                    failures.extend(judge(&format!("{what} (luma)"), id, m));
                }
            }
        }
    }
    assert!(tags >= 36, "only {tags} colour truth tags measured");
    assert!(failures.is_empty(), "the luma path against the truth:\n{}", failures.join("\n"));
}
