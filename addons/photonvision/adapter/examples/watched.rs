//! What one watched picture costs, step by step: a grey frame, drawn on as PhotonVision draws four tags, to JPEG.
//! `before` is how alpha-2.6 made it (grey to BGR, drawn on, copied, to YCbCr); `now` is the stream's own code.
//!
//! `watched <grey frames> <width> <height> [seconds a case]`: frames back to back, as Eidos's recordings keep them.
//! Each figure is the median of one thread's CPU time a picture, in ms. (alpha-2.6 spread `colour` over the cores.)

use pvadapter::cscore::convert::Jpeg;
use pvadapter::draw::{Call, apply};
use pvadapter::{color, resize};
use styx_jpeg::{JpegEncoder, PlanarInput};
use std::time::Instant;

const QUALITY: u8 = 75;
const GREEN: [f64; 4] = [0.0, 255.0, 0.0, 0.0];
const BLUE: [f64; 4] = [255.0, 0.0, 0.0, 0.0];
const RED: [f64; 4] = [0.0, 0.0, 255.0, 0.0];
const ORANGE: [f64; 4] = [0.0, 200.0, 255.0, 0.0];

fn line(p1: (f64, f64), p2: (f64, f64), color: [f64; 4], thickness: i32) -> Call {
    Call::Line { p1, p2, color, thickness }
}

/// The calls of PhotonVision's Draw2dTargetsPipe, or its Draw3dTargetsPipe, for four tags of `side` pixels.
fn tags(w: usize, h: usize, three: bool) -> Vec<Call> {
    let side = h as f64 / 4.0;
    let thick = ((w + h) as f64 * 0.007).ceil() as i32;
    let mut calls = Vec::new();
    for k in 0..4 {
        let (x, y) = (w as f64 * (0.1 + 0.5 * f64::from(k % 2)), h as f64 * (0.1 + 0.45 * f64::from(k / 2)));
        let at = |dx: f64, dy: f64| (x + dx * side, y + dy * side);
        let (floor, top) = ([at(0.0, 0.1), at(1.0, 0.0), at(1.0, 1.0), at(0.0, 0.9)], [at(0.3, 0.4), at(1.3, 0.3), at(1.3, 1.3), at(0.3, 1.2)]);
        if three {
            calls.extend((0..4).map(|i| line(floor[i], floor[(i + 1) % 4], GREEN, 3)));
            calls.push(line(at(0.5, 0.5), at(0.1, 0.5), GREEN, 3));
            calls.push(line(at(0.5, 0.5), at(0.5, 0.1), BLUE, 3));
            calls.push(line(at(0.5, 0.5), at(0.8, 0.8), RED, 3));
            calls.extend((0..4).map(|i| line(floor[i], top[i], BLUE, 3)));
            calls.extend((0..4).map(|i| line(top[i], top[(i + 1) % 4], ORANGE, 3)));
            calls.extend(floor.map(|center| Call::Circle { center, radius: 2, color: RED, thickness: 2 }));
        } else {
            let points = floor.map(|p| (p.0 as i32, p.1 as i32)).to_vec();
            calls.push(Call::Contours { contours: vec![points], idx: 0, color: BLUE, thickness: thick });
            calls.push(Call::Rectangle { p1: at(0.0, 0.0), p2: at(1.0, 1.0), color: RED, thickness: thick });
            let size = (w + h) as f64;
            calls.push(Call::Text { text: "16".into(), org: at(0.9, 0.1), font: 0, scale: size * 0.0025, color: GREEN, thickness: (size * 0.008) as i32 });
            let r = (size * 0.03).floor() / side;
            calls.push(line(at(0.5 + r, 0.5), at(0.5 - r, 0.5), GREEN, thick));
            calls.push(line(at(0.5, 0.5 + r), at(0.5, 0.5 - r), GREEN, thick));
        }
    }
    calls
}

/// Times the steps between one `lap` and the next.
#[derive(Default)]
struct Steps(Vec<(&'static str, Vec<f64>)>, f64);

/// This thread's CPU time, in ms: another program's share of a core is not counted.
fn cpu() -> f64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: fills `t`.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) };
    t.tv_sec as f64 * 1e3 + t.tv_nsec as f64 / 1e6
}

impl Steps {
    fn start(&mut self) {
        self.1 = cpu();
    }
    fn lap(&mut self, name: &'static str) {
        let ms = cpu() - self.1;
        match self.0.iter_mut().find(|s| s.0 == name) {
            Some(s) => s.1.push(ms),
            None => self.0.push((name, vec![ms])),
        }
        self.start();
    }
    fn print(mut self, case: &str) {
        let mut total = 0.0;
        for (name, v) in &mut self.0 {
            v.sort_by(f64::total_cmp);
            let m = v[v.len() / 2];
            total += m;
            println!("{case:<14} {name:<32} {m:7.2}   ({} pictures)", v.len());
        }
        println!("{case:<14} {:<32} {total:7.2}", "ALL");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (w, h): (usize, usize) = (args[2].parse().unwrap(), args[3].parse().unwrap());
    let seconds: f64 = args.get(4).map_or(3.0, |s| s.parse().unwrap());
    let file = std::fs::read(&args[1]).unwrap();
    let frames: Vec<&[u8]> = file.chunks_exact(w * h).collect();
    // `colour` on one thread, so the figures are the CPU's.
    // SAFETY: no other thread yet.
    unsafe { std::env::set_var("PV_ADAPTER_THREADS", "1") };
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    for (name, three) in [("2D", false), ("3D", true)] {
        let calls = tags(w, h, three);
        let mut out = Vec::new();
        let (mut mat, mut put) = (vec![0u8; w * h * 3], Vec::new());
        let (mut y, mut cb, mut cr) = (vec![0u8; w * h], vec![0u8; cw * ch], vec![0u8; cw * ch]);
        let mut encoder = JpegEncoder::new(QUALITY);
        let (mut s, began, mut n) = (Steps::default(), Instant::now(), 0);
        while began.elapsed().as_secs_f64() < seconds {
            let grey = frames[n % frames.len()];
            n += 1;
            s.start();
            let same = resize::resize_u8(grey, w, h, 1, w, w, h, 1.0, 1.0);
            y.copy_from_slice(&same);
            s.lap("copy onto itself (resize)");
            let mut src = Vec::with_capacity(w * h);
            for r in 0..h {
                src.extend_from_slice(&y[r * w..(r + 1) * w]);
            }
            let mut bgr = vec![0u8; w * h * 3];
            color::convert(color::COLOR_GRAY2BGR, |r| &src[r * w..(r + 1) * w], w, &mut bgr);
            s.lap("grey to BGR");
            for c in &calls {
                apply(c, &mut bgr, h, w, 16, w * 3).unwrap();
            }
            s.lap("drawing");
            mat.copy_from_slice(&bgr);
            s.lap("copy to the Mat");
            put.clear();
            put.extend_from_slice(&mat);
            s.lap("copy to the stream");
            for r in 0..ch {
                let (a, b) = y[2 * r * w..].split_at_mut(w);
                let (top, bottom) = (&put[2 * r * w * 3..], &put[(2 * r + 1) * w * 3..]);
                styx_simd::jpeg::rgb_ycc420_rows(top, bottom, a, &mut b[..w], &mut cb[r * cw..(r + 1) * cw], &mut cr[r * cw..(r + 1) * cw], w, styx_simd::ColorLayout::Bgr24);
            }
            s.lap("BGR to YCbCr");
            encoder.encode(&PlanarInput::I420 { y: &y, u: &cb, v: &cr, width: w, height: h, y_stride: w, c_stride: cw }, &mut out).unwrap();
            s.lap("JPEG");
        }
        let before = out.clone();
        s.print(&format!("before, {name}"));

        let (mut s, mut jpeg, mut data) = (Steps::default(), Jpeg::new(), Vec::new());
        let (mut grey_s, mut flat) = (Steps::default(), Vec::new());
        let began = Instant::now();
        let last = n - 1;
        for k in (0..=last).rev() {
            let grey = frames[(last - k) % frames.len()];
            if k > 0 && began.elapsed().as_secs_f64() > seconds {
                continue;
            }
            data.clear();
            s.start();
            data.extend_from_slice(grey);
            s.lap("copy to the stream");
            jpeg.planes_drawn(&mut data, w, h, &calls);
            s.lap("drawing");
            jpeg.encode_planes(&data, w, h, QUALITY, &mut out).unwrap();
            s.lap("JPEG");
            // What drawing is of it, and what a JPEG of grey alone would be.
            grey_s.start();
            jpeg.encode_drawn(&mut data, w, h, &[], QUALITY, &mut flat).unwrap();
            grey_s.lap("the same, nothing drawn");
            jpeg.encode(&data, w, h, w, pvadapter::cscore::rawframe::GRAY, QUALITY, &mut flat).unwrap();
            grey_s.lap("the same as a grey JPEG");
        }
        s.print(&format!("now, {name}"));
        grey_s.print(&format!("  of it, {name}"));
        println!("{name}: the last picture's JPEG is {} bytes, {}", out.len(), if out == before { "the same both ways" } else { "NOT THE SAME" });
    }
}
