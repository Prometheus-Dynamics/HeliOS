//! The deferred pixels: what runs when, what is held and what is copied.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use styx_format::{ColorRange, ColorSpace, FourCc, MediaFormat, Resolution};

use super::*;
use crate::color::{COLOR_BGR2GRAY, COLOR_GRAY2BGR, bgr_to_gray};
use crate::draw::Call;
use crate::mat::{Mat, copy_to, make_type, CV_8U};

/// A frame as a lease would give it: counts the leases alive and the times its planes are read.
struct Fake {
    planes: Copied,
    alive: Arc<AtomicUsize>,
    reads: Arc<AtomicUsize>,
}

impl Leased for Fake {
    fn with(&self, f: &mut dyn FnMut(&dyn Planes)) -> Result<(), String> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        f(&self.planes);
        Ok(())
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.alive.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Default, Clone)]
struct Counts {
    alive: Arc<AtomicUsize>,
    reads: Arc<AtomicUsize>,
}

fn format(code: FourCc, w: u32, h: u32, color: ColorSpace) -> MediaFormat {
    MediaFormat::new(code, Resolution::new(w, h).unwrap(), color, ColorRange::Unknown)
}

fn frame(code: FourCc, w: usize, h: usize, color: ColorSpace, planes: Vec<Vec<u8>>, counts: &Counts) -> Arc<Held> {
    let dims = plane_dims(code, w, h).unwrap();
    let planes = Copied { planes: planes.into_iter().zip(&dims).map(|(p, &(len, _))| (p, len)).collect() };
    counts.alive.fetch_add(1, Ordering::SeqCst);
    let fake = Fake { planes, alive: counts.alive.clone(), reads: counts.reads.clone() };
    Held::new(format(code, w as u32, h as u32, color), Box::new(fake))
}

/// Bytes from a small hash, so frames differ.
fn noise(n: usize, seed: u32) -> Vec<u8> {
    (0..n as u32).map(|i| (i.wrapping_mul(2654435761).wrapping_add(seed.wrapping_mul(40503)) >> 13) as u8).collect()
}

fn nv12(w: usize, h: usize, seed: u32, counts: &Counts) -> Arc<Held> {
    let dims = plane_dims(FourCc::NV12, w, h).unwrap();
    let planes = dims.iter().enumerate().map(|(i, &(len, rows))| noise(len * rows, seed * 3 + i as u32)).collect();
    frame(FourCc::NV12, w, h, ColorSpace::Unknown, planes, counts)
}

/// A camera Mat as a grab leaves it: a BGR (or grey) storage with the frame's recipe.
fn camera_mat(held: &Arc<Held>, grey: bool) -> Mat {
    let (w, h) = (held.width(), held.height());
    let cn = if grey { 1 } else { 3 };
    let m = Mat::new(h as i32, w as i32, make_type(CV_8U, cn)).unwrap();
    let out = Layout::of(&m);
    m.data.as_ref().unwrap().set_recipe(Recipe { base: Base::Camera { frame: held.clone(), grey }, ops: Vec::new(), out });
    m
}

/// The frame's BGR made at once, as the grab used to.
fn eager_bgr(held: &Held) -> Vec<u8> {
    let (w, h) = (held.width(), held.height());
    let mut out = vec![0u8; w * h * 3];
    held.with(|p| crate::cscore::convert::to_packed(&held.format, p, crate::cscore::rawframe::BGR, &mut out, w * 3, &mut Vec::new())).unwrap().unwrap();
    out
}

fn pixels(m: &Mat) -> Vec<u8> {
    (0..m.rows as usize).flat_map(|r| m.row(r).to_vec()).collect()
}

fn pending(m: &Mat) -> bool {
    m.data.as_ref().unwrap().pending()
}

fn check_nv12_range(range: ColorRange, expected: [u8; 4]) {
    // Neutral chroma makes each BGR channel equal to luma. With an unknown range,
    // Styx defaults to full for sRGB and limited for BT.709 and BT.601.
    for color in [ColorSpace::Bt709, ColorSpace::Bt601, ColorSpace::Srgb] {
        let planes = vec![vec![16, 64, 128, 235], vec![128, 128]];
        let mut held = frame(FourCc::NV12, 2, 2, color, planes, &Counts::default());
        Arc::get_mut(&mut held).unwrap().format.range = range;

        let bgr = expected.map(|y| [y; 3]);
        assert_eq!(eager_bgr(&held), bgr.as_flattened(), "{color:?} {range:?} BGR");
        assert_eq!(pixels(&camera_mat(&held, true)), expected, "{color:?} {range:?} luma");
    }
}

#[test]
fn nv12_range_full_preserves_levels() {
    check_nv12_range(ColorRange::Full, [16, 64, 128, 235]);
}

#[test]
fn nv12_range_limited_expands_levels() {
    check_nv12_range(ColorRange::Limited, [0, 56, 130, 255]);
}

#[test]
fn a_camera_mat_is_made_when_read_and_only_then() {
    let counts = Counts::default();
    let held = nv12(64, 48, 1, &counts);
    let m = camera_mat(&held, false);
    let view = m.clone();
    assert!(pending(&m));
    assert_eq!(counts.reads.load(Ordering::SeqCst), 0, "nothing read before the pixels are");
    assert_eq!(pixels(&view), eager_bgr(&held));
    assert!(!pending(&m));
    // Made once: reading again reads the made pixels, not the frame.
    let reads = counts.reads.load(Ordering::SeqCst);
    let _ = pixels(&m);
    assert_eq!(counts.reads.load(Ordering::SeqCst), reads);
}

#[test]
fn copy_to_passes_the_recipe_on_without_making_either() {
    let counts = Counts::default();
    let held = nv12(32, 16, 2, &counts);
    let src = camera_mat(&held, false);
    let mut dst = Mat::default();
    copy_to(&src, &mut dst).unwrap();
    assert!(pending(&src) && pending(&dst), "copyTo made pixels");
    assert_eq!(pixels(&dst), eager_bgr(&held));
    assert!(pending(&src), "reading the copy made the original");
    assert_eq!(pixels(&src), eager_bgr(&held));
}

#[test]
fn grey_of_a_camera_frame_is_its_luma_and_makes_no_bgr() {
    // GREY: the frame itself.
    let counts = Counts::default();
    let g = noise(40 * 30, 9);
    let held = frame(FourCc::GREY, 40, 30, ColorSpace::Unknown, vec![g.clone()], &counts);
    let src = camera_mat(&held, false);
    let mut grey = Mat::default();
    assert!(defer(&src, &mut grey, Op::Cvt(COLOR_BGR2GRAY), 30, 40, make_type(CV_8U, 1)).unwrap());
    assert_eq!(pixels(&grey), g);
    assert!(pending(&src), "grey made the BGR");

    // A grey ramp through YUV (neutral chroma), limited and full range: exactly OpenCV's grey of the
    // converted BGR.
    for color in [ColorSpace::Unknown, ColorSpace::Bt709, ColorSpace::Bt601, ColorSpace::Bt2020] {
        let (w, h) = (256usize, 2usize);
        let y: Vec<u8> = (0..w * h).map(|i| (i % 256) as u8).collect();
        let uv = vec![128u8; w * h.div_ceil(2)];
        let held = frame(FourCc::NV12, w, h, color, vec![y, uv], &counts);
        let src = camera_mat(&held, false);
        let mut grey = Mat::default();
        assert!(defer(&src, &mut grey, Op::Cvt(COLOR_BGR2GRAY), h as i32, w as i32, make_type(CV_8U, 1)).unwrap());
        let cv: Vec<u8> = eager_bgr(&held).as_chunks::<3>().0.iter().map(|p| bgr_to_gray(p[0], p[1], p[2])).collect();
        assert_eq!(pixels(&grey), cv, "{color:?}: the luma of a grey ramp is not OpenCV's grey");
    }
}

/// Colour bars (75% EBU bars and full-saturation primaries and secondaries, BT.709 limited): the
/// largest difference between the luma and OpenCV's grey of the converted BGR, pinned so a change
/// is seen. The deliberate difference of README "Grey is the frame's luma".
#[test]
fn luma_against_opencv_grey_on_colour_bars() {
    let counts = Counts::default();
    let mut worst = 0u8;
    for (rgb_scale, bars) in [(191.0, 8), (255.0, 8)] {
        let mut set_worst = 0u8;
        for bar in 0..bars {
            let (r, g, b) = (((bar >> 1) & 1) as f64, ((bar >> 2) & 1) as f64, (bar & 1) as f64);
            let (r, g, b) = (r * rgb_scale, g * rgb_scale, b * rgb_scale);
            // BT.709 limited-range YCbCr of the bar.
            let yv = 16.0 + (0.2126 * r + 0.7152 * g + 0.0722 * b) * 219.0 / 255.0;
            let cb = 128.0 + (b - (0.2126 * r + 0.7152 * g + 0.0722 * b)) / 1.8556 * 224.0 / 255.0;
            let cr = 128.0 + (r - (0.2126 * r + 0.7152 * g + 0.0722 * b)) / 1.5748 * 224.0 / 255.0;
            let (w, h) = (4, 2);
            let y = vec![yv.round() as u8; w * h];
            let uv: Vec<u8> = [cb.round() as u8, cr.round() as u8].repeat(w / 2);
            let held = frame(FourCc::NV12, w, h, ColorSpace::Bt709, vec![y, uv], &counts);
            let src = camera_mat(&held, false);
            let mut grey = Mat::default();
            defer(&src, &mut grey, Op::Cvt(COLOR_BGR2GRAY), h as i32, w as i32, make_type(CV_8U, 1)).unwrap();
            let bgr = eager_bgr(&held);
            let mut d = 0u8;
            for (l, p) in pixels(&grey).iter().zip(bgr.as_chunks::<3>().0) {
                d = d.max(l.abs_diff(bgr_to_gray(p[0], p[1], p[2])));
            }
            println!("bars at {rgb_scale}: bar {bar} (r g b = {r} {g} {b}): {d}");
            set_worst = set_worst.max(d);
        }
        println!("bars at {rgb_scale}: largest {set_worst}");
        worst = worst.max(set_worst);
    }
    println!("luma against OpenCV grey, colour bars: largest difference {worst}");
    assert_eq!(worst, WORST_ON_BARS, "the luma's difference on colour bars moved");
}

/// Full-saturation green: BT.709's luma weighs green 0.7152, OpenCV's BGR2GRAY (BT.601) 0.587.
const WORST_ON_BARS: u8 = 33;

#[test]
fn stream_steps_are_recorded_and_run_once_when_read() {
    let counts = Counts::default();
    let held = nv12(64, 32, 3, &counts);
    let input = camera_mat(&held, false);
    let mut small = Mat::default();
    let op = Op::Resize { w: 32, h: 16, inv_x: 0.5, inv_y: 0.5 };
    assert!(defer(&input, &mut small, op, 16, 32, input.typ).unwrap());
    draw(&mut small, Call::Line { p1: (0.0, 0.0), p2: (5.0, 5.0), color: [0.0, 255.0, 0.0, 0.0], thickness: 1 }).unwrap();
    assert!(pending(&input) && pending(&small));
    assert_eq!(counts.reads.load(Ordering::SeqCst), 0);
    let mut expect = crate::resize::resize_u8(&eager_bgr(&held), 64, 32, 3, 64 * 3, 32, 16, 0.5, 0.5);
    for i in 0..6 {
        expect[i * (32 + 1) * 3..][..3].copy_from_slice(&[0, 255, 0]);
    }
    assert!(pixels(&small) == expect, "the deferred resize and line are not the resize and the line");
    assert!(pending(&input), "reading the stream frame made the camera frame's BGR in place");
}

#[test]
fn a_drawn_mat_is_drawn_for_every_reader() {
    let counts = Counts::default();
    let held = nv12(16, 8, 4, &counts);

    // Read directly.
    let m = camera_mat(&held, false);
    let mut d = m.clone();
    draw(&mut d, Call::Fill(7)).unwrap();
    assert!(pixels(&m).iter().all(|&v| v == 7));

    // Fed back into a pipeline step (cvtColor, resize, copyTo).
    let mut m = camera_mat(&held, false);
    draw(&mut m, Call::Fill(9)).unwrap();
    let mut grey = Mat::default();
    defer(&m, &mut grey, Op::Cvt(COLOR_BGR2GRAY), 8, 16, make_type(CV_8U, 1)).unwrap();
    assert!(pixels(&grey).iter().all(|&v| v == 9), "a drawn Mat fed to cvtColor lost its drawing");
    let mut m = camera_mat(&held, false);
    draw(&mut m, Call::Fill(11)).unwrap();
    let mut half = Mat::default();
    defer(&m, &mut half, Op::Resize { w: 8, h: 4, inv_x: 0.5, inv_y: 0.5 }, 4, 8, m.typ).unwrap();
    assert!(pixels(&half).iter().all(|&v| v == 11), "a drawn Mat fed to resize lost its drawing");
    let mut m = camera_mat(&held, false);
    draw(&mut m, Call::Fill(13)).unwrap();
    let mut copy = Mat::default();
    copy_to(&m, &mut copy).unwrap();
    assert!(pixels(&copy).iter().all(|&v| v == 13), "a drawn Mat's copy lost its drawing");

    // Handed on by address (Mat.dataAddr(): AprilTagDetector.detect, CvSource.putFrame).
    let mut m = camera_mat(&held, false);
    draw(&mut m, Call::Fill(15)).unwrap();
    let at = m.raw_ptr() as usize;
    assert!(pending(&m), "dataAddr made the pixels");
    fill_at(at + 5);
    assert!(!pending(&m));
    // SAFETY: the Mat's own pixels, made above.
    let bytes = unsafe { std::slice::from_raw_parts(at as *const u8, 16 * 8 * 3) };
    assert!(bytes.iter().all(|&v| v == 15));

    // Drawn on once its pixels are made.
    let m = camera_mat(&held, false);
    let _ = pixels(&m);
    draw(&mut m.clone(), Call::Fill(19)).unwrap();
    assert!(pixels(&m).iter().all(|&v| v == 19), "what was drawn on made pixels is lost");

    // Written: the drawing first, then the write.
    let mut m = camera_mat(&held, false);
    draw(&mut m, Call::Fill(17)).unwrap();
    m.row_mut(0)[0] = 1;
    assert_eq!(m.row(0)[..2], [1, 17]);
}

#[test]
fn a_write_runs_the_recipes_that_read_the_old_pixels() {
    let mut grey = Mat::new(4, 4, make_type(CV_8U, 1)).unwrap();
    for r in 0..4 {
        grey.row_mut(r).fill(10);
    }
    let mut bgr = Mat::default();
    assert!(defer(&grey, &mut bgr, Op::Cvt(COLOR_GRAY2BGR), 4, 4, make_type(CV_8U, 3)).unwrap());
    grey.row_mut(0).fill(99);
    assert!(pixels(&bgr).iter().all(|&v| v == 10), "the conversion saw the later write");
}

#[test]
fn replacing_every_pixel_drops_the_recipe_unrun() {
    let counts = Counts::default();
    let held = nv12(16, 8, 5, &counts);
    let mut m = camera_mat(&held, false);
    m.write_packed(8, 16, m.typ, &vec![3u8; 16 * 8 * 3]).unwrap();
    assert_eq!(counts.reads.load(Ordering::SeqCst), 0, "a whole overwrite made the frame first");
    assert!(pixels(&m).iter().all(|&v| v == 3));
}

/// PhotonVision's steady pipeline (grab into the frame's storage, copyTo, grey, detect, drop):
/// no frame's planes are ever copied, and at most `HOLD` frames are held.
#[test]
fn the_steady_pipeline_copies_nothing() {
    let counts = Counts::default();
    let holds = Holds::default();
    // The RawFrame's buffer, and the Mat PhotonVision makes over it.
    let backing = Mat::new(24, 32, make_type(CV_8U, 3)).unwrap();
    let data = backing.raw_ptr();
    let buffer = frame_storage(data, backing.data.as_ref().unwrap().len());
    let mut frame_mat = backing.clone();
    frame_mat.data = Some(buffer.clone());
    for k in 0..30 {
        holds.before_grab(data);
        holds.release();
        assert_eq!(counts.alive.load(Ordering::SeqCst), 0, "frame {k}: the last frame is still held at the next grab");
        let held = nv12(32, 24, 100 + k, &counts);
        buffer.set_recipe(Recipe { base: Base::Camera { frame: held.clone(), grey: false }, ops: Vec::new(), out: Layout::of(&frame_mat) });
        holds.push(held);
        assert!(counts.alive.load(Ordering::SeqCst) <= HOLD, "more than HOLD frames held");
        let mut input = Mat::default();
        copy_to(&frame_mat, &mut input).unwrap();
        let mut grey = Mat::default();
        defer(&input, &mut grey, Op::Cvt(COLOR_BGR2GRAY), 24, 32, make_type(CV_8U, 1)).unwrap();
        let _ = pixels(&grey);
    }
    FRAMES.lock().unwrap().remove(&(data as usize));
    // One read a frame, by the grey: none by a copy.
    assert_eq!(counts.reads.load(Ordering::SeqCst), 30, "a frame's planes were read more than once (copied)");
}

/// A Mat kept across many frames is detached (its frame copied) when it would hold the ring, and
/// still shows its own frame.
#[test]
fn a_kept_mat_never_holds_the_ring() {
    let counts = Counts::default();
    let holds = Holds::default();
    let first = nv12(32, 24, 7, &counts);
    let expect = eager_bgr(&first);
    let kept = camera_mat(&first, false);
    holds.push(first);
    for k in 0..20 {
        holds.push(nv12(32, 24, 200 + k, &counts));
        assert!(counts.alive.load(Ordering::SeqCst) <= HOLD, "frame {k}: more than HOLD frames held");
    }
    assert_eq!(holds.leased(), HOLD);
    assert_eq!(pixels(&kept), expect, "the kept Mat lost its frame");
}

/// A JPEG frame is held as the JPEG: its grey and its BGR are the same read in the lease and after
/// the JPEG was copied out of it, and one that does not decode is an error.
#[test]
fn a_jpeg_frame_is_decoded_when_read() {
    use styx_jpeg::{JpegEncoder, PlanarInput};
    let (w, h) = (48, 32);
    let y: Vec<u8> = (0..w * h).map(|i| (30 + i % w * 3) as u8).collect();
    let mut jpeg = Vec::new();
    JpegEncoder::new(90).encode(&PlanarInput::Gray { y: &y, width: w, height: h, stride: w }, &mut jpeg).unwrap();
    let held = |jpeg: Vec<u8>| {
        let len = jpeg.len();
        let counts = Counts::default();
        counts.alive.fetch_add(1, Ordering::SeqCst);
        let fake = Fake { planes: Copied { planes: vec![(jpeg, len)] }, alive: counts.alive.clone(), reads: counts.reads.clone() };
        (Held::new(format(FourCc::MJPG, w as u32, h as u32, ColorSpace::Unknown), Box::new(fake)), counts)
    };
    let (frame, counts) = held(jpeg.clone());
    let read = || {
        let (mut grey, mut bgr) = (vec![0; w * h], vec![0; w * h * 3]);
        frame.with(|p| luma(&frame.format, p, &mut grey, w)).unwrap().unwrap();
        frame.with(|p| crate::cscore::convert::to_packed(&frame.format, p, crate::cscore::rawframe::BGR, &mut bgr, w * 3, &mut Vec::new())).unwrap().unwrap();
        (grey, bgr)
    };
    let leased = read();
    assert!(leased.0.iter().zip(&y).all(|(a, b)| a.abs_diff(*b) <= 3));
    assert!(leased.1.as_chunks::<3>().0.iter().zip(&leased.0).all(|(px, l)| px == &[*l; 3]));
    frame.detach();
    assert_eq!(counts.alive.load(Ordering::SeqCst), 0, "given back");
    assert_eq!(read(), leased);

    let (broken, _) = held(jpeg[..20].to_vec());
    let mut grey = vec![0; w * h];
    assert!(broken.with(|p| luma(&broken.format, p, &mut grey, w)).unwrap().is_err());
}

/// What PhotonVision streams of a tag pipeline (grey, shrunk or not, made BGR and drawn on) is grey and a drawing.
#[test]
fn grey_drawn_on_is_told_apart() {
    let mut grey = Mat::new(8, 16, make_type(CV_8U, 1)).unwrap();
    for r in 0..8 {
        grey.row_mut(r).fill(r as u8);
    }
    let line = Call::Line { p1: (0.0, 0.0), p2: (5.0, 5.0), color: [0.0; 4], thickness: 1 };
    let recipe = |m: &Mat| m.data.as_ref().unwrap().recipe().unwrap();
    for shrunk in [false, true] {
        let mut m = grey.clone();
        let (w, h) = if shrunk { (8, 4) } else { (16, 8) };
        if shrunk {
            let op = Op::Resize { w: 8, h: 4, inv_x: 0.5, inv_y: 0.5 };
            assert!(defer(&m.clone(), &mut m, op, 4, 8, make_type(CV_8U, 1)).unwrap());
        }
        assert!(defer(&m.clone(), &mut m, Op::Cvt(COLOR_GRAY2BGR), h, w, make_type(CV_8U, 3)).unwrap());
        draw(&mut m, line.clone()).unwrap();
        let (base, drawing) = recipe(&m).grey_and_drawing().unwrap();
        assert!(drawing == std::slice::from_ref(&line));
        let mut made = vec![0; (w * h) as usize];
        base.run(&mut made);
        assert_eq!((made[0], made[made.len() - 1]), (u8::from(shrunk), 7));
    }
    // A colour picture is not.
    let counts = Counts::default();
    let mut m = camera_mat(&nv12(16, 8, 1, &counts), false);
    draw(&mut m, line).unwrap();
    assert!(recipe(&m).grey_and_drawing().is_none());
}

#[test]
fn limited_range_luma_widens_as_the_formula_says() {
    let src: Vec<u8> = (0..=255).collect();
    let mut dst = vec![0; 256];
    for (offset, scale) in [(16u8, 298u16), (0, 256), (16, 256), (0, 298)] {
        widen(&src, &mut dst, offset, scale);
        for (v, &o) in src.iter().zip(&dst) {
            let c = i32::from(scale) * i32::from(v.saturating_sub(offset)) + 128;
            assert_eq!(i32::from(o), (c >> 8).clamp(0, 255), "{v} by {scale} from {offset}");
        }
    }
}

/// A picture's memory is another's again, uncleared, only where all of it is made: a new Mat is clear, and one that could
/// not be made too.
#[test]
fn freed_pictures_memory_never_shows() {
    let counts = Counts::default();
    let (w, h) = (320, 240);
    let typ = make_type(CV_8U, 1);
    let dirty = || drop({
        let mut m = Mat::new(h, w, typ).unwrap();
        (0..h as usize).for_each(|r| m.row_mut(r).fill(0xAB));
        m
    });
    dirty();
    let held = nv12(w as usize, h as usize, 50, &counts);
    let colour = camera_mat(&held, false);
    let mut grey = Mat::default();
    assert!(defer(&colour, &mut grey, Op::Cvt(COLOR_BGR2GRAY), h, w, typ).unwrap());
    let plain = camera_mat(&held, true);
    assert_eq!(pixels(&grey), pixels(&plain));
    dirty();
    assert!(pixels(&Mat::new(h, w, typ).unwrap()).iter().all(|&p| p == 0));
    dirty();
    let mut broken = Mat::default();
    assert!(defer(&colour, &mut broken, Op::Cvt(-1), h, w, typ).unwrap());
    assert!(pixels(&broken).iter().all(|&p| p == 0));
}
