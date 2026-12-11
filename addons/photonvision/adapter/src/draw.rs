//! OpenCV's drawing calls (`Imgproc.line`, `rectangle`, `circle`, `putText`, `drawContours`): recorded on the Mat
//! ([`crate::lazy::draw`]) and rasterised when its pixels are read, so a frame nobody streams is
//! never drawn on.

use jni::JNIEnv;
use jni::sys::{jdouble, jint, jlong, jobject};

use super::Result;
use super::hershey::SIMPLEX;
use super::mat::{CV_8U, channels_of, depth_of, mat};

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

impl Call {
    /// Its colour (blue, green, red on a BGR picture).
    pub fn ink(&self) -> [u8; 4] {
        match self {
            Call::Line { color, .. }
            | Call::Rectangle { color, .. }
            | Call::Circle { color, .. }
            | Call::Text { color, .. }
            | Call::Contours { color, .. } => color.map(|c| c.round().clamp(0.0, 255.0) as u8),
            #[cfg(test)]
            Call::Fill(v) => [*v; 4],
        }
    }
}

/// `call` drawn into `mem` (`rows`×`cols` of `typ`, rows `step` bytes apart), where and as thick as OpenCV draws it
/// (tests/draw/draw_oracle.py holds it to within a pixel of cv2's edges).
pub fn apply(call: &Call, mem: &mut [u8], rows: usize, cols: usize, typ: i32, step: usize) -> std::result::Result<(), String> {
    apply_in(call, call.ink(), mem, rows, cols, typ, step)
}

/// [`apply`] in another colour than the call's.
pub fn apply_in(call: &Call, ink: [u8; 4], mem: &mut [u8], rows: usize, cols: usize, typ: i32, step: usize) -> std::result::Result<(), String> {
    #[cfg(test)]
    if let Call::Fill(_) = call {
        let n = cols * crate::mat::elem_size_of(typ);
        for r in 0..rows {
            mem[r * step..r * step + n].fill(ink[0]);
        }
        return Ok(());
    }
    if depth_of(typ) != CV_8U {
        return Err(format!("drawing on a Mat of type {typ}"));
    }
    let cn = channels_of(typ) as usize;
    let thickness = match call {
        Call::Line { thickness, .. }
        | Call::Rectangle { thickness, .. }
        | Call::Circle { thickness, .. }
        | Call::Text { thickness, .. }
        | Call::Contours { thickness, .. } => *thickness,
        #[cfg(test)]
        Call::Fill(_) => return Ok(()),
    };
    let mut img = Canvas { mem, rows, cols, cn, step, color: &ink[..cn.min(4)] };
    // Half the pen's width; OpenCV's thickness 0 is 1.
    let pen = f64::from(thickness.max(1)) / 2.0;
    match call {
        Call::Line { p1, p2, .. } => img.segment(whole(*p1), whole(*p2), pen),
        Call::Rectangle { p1, p2, .. } => {
            let ((x1, y1), (x2, y2)) = (whole(*p1), whole(*p2));
            if thickness < 0 {
                img.rows_of(y1.min(y2), y1.max(y2), |_| Some((x1.min(x2), x1.max(x2))));
            } else {
                img.path(&[(x1, y1), (x2, y1), (x2, y2), (x1, y2)], true, pen);
            }
        }
        Call::Circle { center, radius, .. } => {
            let (c, r) = (whole(*center), f64::from(*radius));
            if thickness < 0 {
                img.disc(c, r + 0.5);
            } else {
                img.ring(c, (r - pen).max(0.0), r + pen);
            }
        }
        Call::Text { text, org, scale, .. } => img.text(text, whole(*org), *scale, pen),
        Call::Contours { contours, idx, .. } => {
            if thickness < 0 {
                return Err("drawContours filled".to_owned());
            }
            for (i, c) in contours.iter().enumerate() {
                if *idx < 0 || *idx == i as i32 {
                    let points: Vec<_> = c.iter().map(|p| (f64::from(p.0), f64::from(p.1))).collect();
                    img.path(&points, true, pen);
                }
            }
        }
        #[cfg(test)]
        Call::Fill(_) => {}
    }
    Ok(())
}

/// A point as OpenCV's Java passes it on: its coordinates cut to whole numbers.
fn whole(p: (f64, f64)) -> (f64, f64) {
    (f64::from(p.0 as i32), f64::from(p.1 as i32))
}


/// How far past its width OpenCV's fill reaches: it takes the pixels its edges run through.
const EDGE: f64 = 0.45;

struct Canvas<'a> {
    mem: &'a mut [u8],
    rows: usize,
    cols: usize,
    cn: usize,
    step: usize,
    color: &'a [u8],
}

impl Canvas<'_> {
    /// Fills, in each row from `top` to `bottom`, the pixels between the two ends `span` gives.
    fn rows_of(&mut self, top: f64, bottom: f64, span: impl Fn(f64) -> Option<(f64, f64)>) {
        // Also what no pixel is in: an empty Mat, or a point that is not a number.
        let (top, bottom) = (top.ceil().max(0.0), bottom.floor().min(self.rows as f64 - 1.0));
        if self.cols == 0 || top.is_nan() || bottom.is_nan() || top > bottom {
            return;
        }
        for r in top as usize..=bottom as usize {
            let Some((lo, hi)) = span(r as f64) else { continue };
            let (lo, hi) = ((lo - 1e-9).ceil().max(0.0), (hi + 1e-9).floor().min(self.cols as f64 - 1.0));
            if lo <= hi {
                let row = &mut self.mem[r * self.step..];
                let span = &mut row[lo as usize * self.cn..(hi as usize + 1) * self.cn];
                match *self.color {
                    [v] => span.fill(v),
                    [b, g, r] => span.as_chunks_mut().0.fill([b, g, r]),
                    _ => {
                        for px in span.chunks_exact_mut(self.cn) {
                            px[..self.color.len()].copy_from_slice(self.color);
                        }
                    }
                }
            }
        }
    }

    fn disc(&mut self, (x, y): (f64, f64), r: f64) {
        self.rows_of(y - r, y + r, |row| disc_span((x, y), r, row));
    }

    /// The pixels between two circles about `c`.
    fn ring(&mut self, c: (f64, f64), inner: f64, outer: f64) {
        let (top, bottom) = (c.1 - outer, c.1 + outer);
        // Left of the hole, then right of it.
        for right in [false, true] {
            self.rows_of(top, bottom, |row| {
                let (lo, hi) = disc_span(c, outer, row)?;
                Some(match disc_span(c, inner, row) {
                    None => (lo, hi),
                    Some((l, _)) if !right => (lo, l),
                    Some((_, r)) => (r, hi),
                })
            });
        }
    }

    /// The pixels within `pen` of the line from `a` to `b`, with round ends: a disc about the pixel nearest each end,
    /// of `pen` rounded up, as OpenCV has them (so a 3-pixel line's ends are 5 wide).
    fn segment(&mut self, a: (f64, f64), b: (f64, f64), pen: f64) {
        let cap = if pen > 0.5 { (pen + 0.5).floor() + EDGE } else { pen };
        let near = |p: (f64, f64)| if pen > 0.5 { (p.0.round(), p.1.round()) } else { p };
        self.disc(near(a), cap);
        self.disc(near(b), cap);
        let len = (b.0 - a.0).hypot(b.1 - a.1);
        if len == 0.0 {
            return;
        }
        let pen = if pen > 0.5 { pen + EDGE } else { pen };
        let (nx, ny) = (-(b.1 - a.1) / len * pen, (b.0 - a.0) / len * pen);
        let body = [(a.0 + nx, a.1 + ny), (b.0 + nx, b.1 + ny), (b.0 - nx, b.1 - ny), (a.0 - nx, a.1 - ny)];
        self.rows_of(a.1.min(b.1) - pen, a.1.max(b.1) + pen, |row| {
            let mut run: Option<(f64, f64)> = None;
            for i in 0..4 {
                let (p, q) = (body[i], body[(i + 1) % 4]);
                if p.1 != q.1 && (p.1.min(q.1)..=p.1.max(q.1)).contains(&row) {
                    let x = p.0 + (q.0 - p.0) * (row - p.1) / (q.1 - p.1);
                    run = Some(run.map_or((x, x), |(l, h)| (l.min(x), h.max(x))));
                }
            }
            run
        });
    }

    fn path(&mut self, points: &[(f64, f64)], closed: bool, pen: f64) {
        for w in points.windows(2) {
            self.segment(w[0], w[1], pen);
        }
        if let (true, Some(first), Some(last)) = (closed, points.first(), points.last()) {
            self.segment(*last, *first, pen);
        }
    }

    /// OpenCV's putText: `org` is the first letter's bottom left. Every font is drawn as FONT_HERSHEY_SIMPLEX, the
    /// one PhotonVision uses.
    fn text(&mut self, text: &str, org: (f64, f64), scale: f64, pen: f64) {
        let at = |b: u8| f64::from(b) - f64::from(b'R');
        let mut x = org.0;
        for c in text.bytes() {
            let glyph = SIMPLEX[if (b' '..=b'~').contains(&c) { c - b' ' } else { b'?' - b' ' } as usize].as_bytes();
            x -= at(glyph[0]) * scale;
            for stroke in glyph[2..].split(|b| *b == b' ') {
                // 9: from the middle of a letter, which its points are measured from, to the line it stands on.
                let points: Vec<_> = stroke.as_chunks::<2>().0.iter().map(|p| (x + at(p[0]) * scale, org.1 + (at(p[1]) - 9.0) * scale)).collect();
                self.path(&points, false, pen);
            }
            x += at(glyph[1]) * scale;
        }
    }
}

/// Where the row crosses a disc.
fn disc_span((x, y): (f64, f64), r: f64, row: f64) -> Option<(f64, f64)> {
    let half = (r * r - (row - y) * (row - y)).sqrt();
    (!half.is_nan()).then_some((x - half, x + half))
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
    use super::{Call, apply};
    use crate::mat::{CV_8U, make_type};

    /// tests/draw/draw_oracle.py: each case drawn as it says, into the file beside it.
    #[test]
    fn oracle_cases() {
        let Ok(dir) = std::env::var("DRAW_ORACLE") else { return };
        let cases = std::fs::read_to_string(format!("{dir}/cases")).unwrap();
        for (i, line) in cases.lines().enumerate() {
            let f: Vec<&str> = line.split(' ').collect();
            let n = |k: usize| f[k].parse::<f64>().unwrap();
            let (w, h, cn, thickness) = (n(1) as usize, n(2) as usize, n(3) as usize, n(4) as i32);
            let color = [10.0, 200.0, 90.0, 255.0];
            let call = match f[0] {
                "line" => Call::Line { p1: (n(5), n(6)), p2: (n(7), n(8)), color, thickness },
                "rectangle" => Call::Rectangle { p1: (n(5), n(6)), p2: (n(7), n(8)), color, thickness },
                "circle" => Call::Circle { center: (n(5), n(6)), radius: n(7) as i32, color, thickness },
                "text" => Call::Text { org: (n(5), n(6)), scale: n(7), text: f[8..].join(" "), font: 0, color, thickness },
                "contour" => Call::Contours { contours: vec![f[5..].chunks(2).map(|p| (p[0].parse().unwrap(), p[1].parse().unwrap())).collect()], idx: -1, color, thickness },
                other => panic!("{other}"),
            };
            let mut mem = vec![0u8; w * h * cn];
            apply(&call, &mut mem, h, w, make_type(CV_8U, cn as i32), w * cn).unwrap();
            std::fs::write(format!("{dir}/{i}.out"), mem).unwrap();
        }
    }

    /// What is off the picture draws nothing, and nothing is an error.
    #[test]
    fn off_the_picture() {
        let color = [255.0; 4];
        for call in [
            Call::Line { p1: (f64::NAN, 2.0), p2: (3.0, f64::INFINITY), color, thickness: 3 },
            Call::Line { p1: (-1e18, -50.0), p2: (1e18, -9.0), color, thickness: 3 },
            Call::Circle { center: (900.0, -900.0), radius: 20, color, thickness: -1 },
            Call::Circle { center: (8.0, 8.0), radius: -4, color, thickness: 1 },
            Call::Rectangle { p1: (90.0, 90.0), p2: (99.0, 99.0), color, thickness: -1 },
            Call::Text { text: "7é".into(), org: (-400.0, 4.0), font: 0, scale: 1.0, color, thickness: 2 },
            Call::Contours { contours: vec![vec![]], idx: 0, color, thickness: 2 },
        ] {
            let mut mem = vec![0u8; 16 * 16 * 3];
            apply(&call, &mut mem, 16, 16, make_type(CV_8U, 3), 48).unwrap();
            let reaches = matches!(&call, Call::Circle { radius: -4, .. }) || matches!(&call, Call::Line { p1, .. } if p1.0.is_nan());
            assert!(reaches || mem.iter().all(|b| *b == 0), "{call:?}");
        }
    }
}
