//! Pixels made when they are read, not when they are asked for.
//!
//! A [`Storage`](crate::mat::Storage) can carry a [`Recipe`]: where its pixels come from (a camera
//! frame, another Mat's pixels, or its own) and what was done to them since (colour conversions,
//! resizes, drawing). Nothing runs until something reads or writes the storage's pixels through
//! the adapter ([`Mat::row`](crate::mat::Mat::row), [`Mat::ptr`](crate::mat::Mat::ptr)) or hands
//! its address to a native that reads it ([`fill_at`]). So a camera frame nobody streams costs no
//! BGR conversion and no drawing, and grey for the tag detector is the frame's own luma.
//!
//! **Frames are held, not copied.** A camera frame is a [`Held`]: the Styx lease itself, read in
//! place. The camera holds at most [`HOLD`] of them; when a grab would leave an older one still
//! used by some Mat, its planes are copied out then (detached) and the lease given back, so a Mat
//! kept across frames never holds the camera's ring. [`COPIES`] counts those copies.
//!
//! **Grey is the luma.** BGR2GRAY of an untouched camera frame is the frame's Y (GREY: the frame
//! itself; YUV: Y, range-expanded in the one pass of the frame's own matrix). On grey pixels that
//! is exactly OpenCV's grey of the converted BGR; on saturated colours it differs by a few levels,
//! deliberately (the README's "Grey is the frame's luma").

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use styx_format::{FourCc, MediaFormat};
use styx_simd::YuvMatrix;

use crate::color::{self, COLOR_BGR2GRAY};
use crate::unjpeg;
use crate::mat::{Mat, Storage, channels_of, make_type, CV_8U};

/// Camera frames the adapter holds at once, per camera: the last grab's, until the next frame is there. Styx
/// cuts off a reader that keeps more than its ring can spare (one, of a V4L2 camera's four buffers),
/// and the reader then loses frames reconnecting. (A later Styx says how many:
/// `Reader::hold_room`; the adapter's pin does not have it yet.)
pub const HOLD: usize = 1;

/// Frames whose planes were copied out of their lease (detached), since start.
pub static COPIES: AtomicU64 = AtomicU64::new(0);

// ------------------------------------------------------------------------------------- planes

/// Rows of a frame's planes.
pub trait Planes {
    /// `n` bytes of row `y` of plane `plane`.
    fn plane_row(&self, plane: usize, y: usize, n: usize) -> Option<&[u8]>;
    /// All of plane `plane`'s bytes: a JPEG frame has one plane, the JPEG, and no rows.
    fn whole(&self, plane: usize) -> Option<&[u8]>;
}

impl Planes for styx_frame::CpuRead<'_, ()> {
    fn plane_row(&self, plane: usize, y: usize, n: usize) -> Option<&[u8]> {
        self.plane(plane)?.row_bytes(y, n)
    }
    fn whole(&self, plane: usize) -> Option<&[u8]> {
        Some(self.plane(plane)?.data)
    }
}

/// Each plane's row length and row count for a frame of `code`, `w`×`h`.
pub fn plane_dims(code: FourCc, w: usize, h: usize) -> Option<Vec<(usize, usize)>> {
    let (hw, hh) = (w.div_ceil(2), h.div_ceil(2));
    Some(if code == FourCc::NV12 {
        vec![(w, h), (hw * 2, hh)]
    } else if code == FourCc::I420 || code == FourCc::YU12 {
        vec![(w, h), (hw, hh), (hw, hh)]
    } else if code == FourCc::YUYV {
        vec![(hw * 4, h)]
    } else if code == FourCc::GREY || code == FourCc::R8 {
        vec![(w, h)]
    } else if [FourCc::RGB3, FourCc::RG24, FourCc::BGR3, FourCc::BG24].contains(&code) {
        vec![(w * 3, h)]
    } else {
        return None;
    })
}

/// Planes copied out of a lease, packed.
struct Copied {
    planes: Vec<(Vec<u8>, usize)>,
}

impl Planes for Copied {
    fn plane_row(&self, plane: usize, y: usize, n: usize) -> Option<&[u8]> {
        let (bytes, len) = self.planes.get(plane)?;
        bytes.get(y * len..y * len + n.min(*len)).filter(|r| r.len() == n)
    }
    fn whole(&self, plane: usize) -> Option<&[u8]> {
        Some(&self.planes.get(plane)?.0)
    }
}

/// A frame as its source holds it (a Styx lease, read in place).
pub trait Leased: Send {
    /// Calls `f` with the frame's planes; an error when they can no longer be read.
    fn with(&self, f: &mut dyn FnMut(&dyn Planes)) -> Result<(), String>;
}

/// A Styx frame from the camera's reader, held: its buffer stays out of the ring until dropped.
pub struct SocketFrame(pub styx_socket::Frame);

impl Leased for SocketFrame {
    fn with(&self, f: &mut dyn FnMut(&dyn Planes)) -> Result<(), String> {
        let done = self.0.read(|lease| match lease.read() {
            Some(read) => {
                f(&read);
                Ok(())
            }
            None => Err("the frame is not readable by the CPU".to_owned()),
        });
        done.map_err(|t| t.to_string())?
    }
}

enum HeldState {
    Lease(Box<dyn Leased>),
    Copied(Copied),
}

/// A camera frame: its format, and its pixels in its lease or copied out of it.
pub struct Held {
    pub format: MediaFormat,
    state: Mutex<HeldState>,
}

impl Held {
    pub fn new(format: MediaFormat, lease: Box<dyn Leased>) -> Arc<Self> {
        Arc::new(Self { format, state: Mutex::new(HeldState::Lease(lease)) })
    }

    pub fn width(&self) -> usize {
        self.format.resolution.width.get() as usize
    }
    pub fn height(&self) -> usize {
        self.format.resolution.height.get() as usize
    }

    /// Calls `f` with the planes, wherever they are now.
    pub fn with<R>(&self, f: impl FnOnce(&dyn Planes) -> R) -> Result<R, String> {
        let state = self.state.lock().unwrap();
        match &*state {
            HeldState::Copied(c) => Ok(f(c)),
            HeldState::Lease(l) => {
                let mut f = Some(f);
                let mut out = None;
                l.with(&mut |p| out = f.take().map(|f| f(p)))?;
                out.ok_or_else(|| "the frame's planes were not read".to_owned())
            }
        }
    }

    /// Whether the frame is still its source's lease.
    pub fn is_leased(&self) -> bool {
        matches!(*self.state.lock().unwrap(), HeldState::Lease(_))
    }

    /// Copies the planes out and gives the lease back (nothing when already copied). A frame
    /// whose planes cannot be read any more is left empty, and reads of it fail.
    pub fn detach(&self) {
        let mut state = self.state.lock().unwrap();
        let HeldState::Lease(lease) = &*state else { return };
        let (w, h) = (self.width(), self.height());
        let dims = plane_dims(self.format.code, w, h).unwrap_or_default();
        let mut planes = Vec::with_capacity(dims.len());
        let read = lease.with(&mut |p| {
            planes.clear();
            if unjpeg::is(self.format.code) {
                let jpeg = p.whole(0).unwrap_or_default().to_vec();
                let len = jpeg.len();
                planes.push((jpeg, len));
                return;
            }
            for (i, &(len, rows)) in dims.iter().enumerate() {
                let mut bytes = Vec::with_capacity(len * rows);
                for y in 0..rows {
                    match p.plane_row(i, y, len) {
                        Some(r) => bytes.extend_from_slice(r),
                        None => bytes.resize(bytes.len() + len, 0),
                    }
                }
                planes.push((bytes, len));
            }
        });
        if read.is_err() {
            planes.clear();
        }
        COPIES.fetch_add(1, Ordering::Relaxed);
        *state = HeldState::Copied(Copied { planes });
    }
}

/// The frames one camera holds, newest last; [`Holds::push`] keeps the bound.
#[derive(Default)]
pub struct Holds(Mutex<Vec<Arc<Held>>>);

impl Holds {
    /// Before a grab into the RawFrame buffer at `data`: the buffer's own recipe is dropped. The last grab's
    /// frame goes ([`Holds::release`]) when the next is there.
    pub fn before_grab(&self, data: *mut u8) {
        if let Some(buffer) = frame_storage_at(data) {
            buffer.discard();
        }
    }

    /// A newly grabbed frame. Frames beyond [`HOLD`] go: given back when no Mat uses them,
    /// detached (copied) when one still does.
    pub fn push(&self, frame: Arc<Held>) {
        let mut held = self.0.lock().unwrap();
        held.push(frame);
        while held.len() > HOLD {
            let old = held.remove(0);
            if Arc::strong_count(&old) > 1 {
                old.detach();
            }
        }
    }

    /// How many of this camera's frames are still leases.
    pub fn leased(&self) -> usize {
        self.0.lock().unwrap().iter().filter(|h| h.is_leased()).count()
    }

    /// Lets every frame go (the next one is there, none came, or the camera's reader is closing): detached (copied)
    /// where still used.
    pub fn release(&self) {
        for old in self.0.lock().unwrap().drain(..) {
            if Arc::strong_count(&old) > 1 {
                old.detach();
            }
        }
    }
}

// ---------------------------------------------------------------------------------- conversion

/// The frame's luma into `dst` (rows of `stride` bytes): GREY as it is, YUV's Y range-expanded by
/// the frame's matrix (`((Y - offset)·scale + 128) >> 8`, a neutral pixel's BGR value), RGB through
/// OpenCV's BGR2GRAY, a JPEG its own luma.
pub fn luma(format: &MediaFormat, p: &dyn Planes, dst: &mut [u8], stride: usize) -> Result<(), String> {
    let (w, h) = (format.resolution.width.get() as usize, format.resolution.height.get() as usize);
    let code = format.code;
    if unjpeg::is(code) {
        return unjpeg::decode(p.whole(0).ok_or("no JPEG plane")?, (w, h), true, dst, stride);
    }
    let m = YuvMatrix::for_color(format.color, format.range);
    let expand = m.y_offset != 0 || m.y_scale != 256;
    let mut lut = [0u8; 256];
    for (v, o) in lut.iter_mut().enumerate() {
        let c = i32::from(m.y_scale) * i32::from((v as u8).saturating_sub(m.y_offset)) + 128;
        *o = (c >> 8).clamp(0, 255) as u8;
    }
    for y in 0..h {
        let out = &mut dst[y * stride..y * stride + w];
        if code == FourCc::GREY || code == FourCc::R8 {
            out.copy_from_slice(p.plane_row(0, y, w).ok_or("short grey plane")?);
        } else if code == FourCc::NV12 || code == FourCc::I420 || code == FourCc::YU12 {
            let r = p.plane_row(0, y, w).ok_or("short Y plane")?;
            if expand {
                widen(r, out, m.y_offset, m.y_scale);
            } else {
                out.copy_from_slice(r);
            }
        } else if code == FourCc::YUYV {
            let r = p.plane_row(0, y, w.div_ceil(2) * 4).ok_or("short YUYV plane")?;
            for (o, px) in out.iter_mut().zip(r.as_chunks::<2>().0) {
                *o = lut[px[0] as usize];
            }
        } else if [FourCc::RGB3, FourCc::RG24].contains(&code) {
            let r = p.plane_row(0, y, w * 3).ok_or("short RGB plane")?;
            for (o, px) in out.iter_mut().zip(r.as_chunks::<3>().0) {
                *o = color::bgr_to_gray(px[2], px[1], px[0]);
            }
        } else if [FourCc::BGR3, FourCc::BG24].contains(&code) {
            color::bgr_to_gray_row(p.plane_row(0, y, w * 3).ok_or("short BGR plane")?, out);
        } else {
            return Err(format!("{code} frames are not converted"));
        }
    }
    Ok(())
}

/// A row of limited-range luma, full-range: `((v - offset)·scale + 128) >> 8`, 255 at most. In 16 bits, so the compiler
/// does sixteen pixels at a time: `scale` is 256 and a little more, whose 256 is the pixel itself.
fn widen(src: &[u8], dst: &mut [u8], offset: u8, scale: u16) {
    let more = scale.saturating_sub(256).min(256);
    for (o, &v) in dst.iter_mut().zip(src) {
        let c = u16::from(v.saturating_sub(offset));
        *o = (c + ((c * more + 128) >> 8)).min(255) as u8;
    }
}

// ------------------------------------------------------------------------------------- recipes

/// The layout a recipe fills: `rows` of `step` bytes from the storage's start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub rows: usize,
    pub cols: usize,
    pub typ: i32,
    pub step: usize,
}

impl Layout {
    pub fn of(m: &Mat) -> Self {
        Self { rows: m.rows.max(0) as usize, cols: m.cols.max(0) as usize, typ: m.typ, step: m.step }
    }
    fn row_bytes(&self) -> usize {
        self.cols * crate::mat::elem_size_of(self.typ)
    }
}

/// Where a recipe's pixels start.
#[derive(Clone)]
pub enum Base {
    /// A camera frame, as BGR (`grey` false) or its luma (`grey` true).
    Camera { frame: Arc<Held>, grey: bool },
    /// Another Mat's pixels (its own recipe runs when they are read).
    Pixels(Mat),
    /// The storage's own pixels as they are.
    InPlace,
}

/// What was done to the pixels since.
#[derive(Clone, Debug)]
pub enum Op {
    Cvt(i32),
    Resize { w: usize, h: usize, inv_x: f64, inv_y: f64 },
    Draw(crate::draw::Call),
}

#[derive(Clone)]
pub struct Recipe {
    pub base: Base,
    pub ops: Vec<Op>,
    pub out: Layout,
}

/// Packed pixels between steps.
struct Img<'a> {
    rows: usize,
    cols: usize,
    typ: i32,
    data: Cow<'a, [u8]>,
}

impl Img<'_> {
    fn cn(&self) -> usize {
        channels_of(self.typ) as usize
    }
    fn row(&self, r: usize) -> &[u8] {
        let n = self.cols * self.cn();
        &self.data[r * n..(r + 1) * n]
    }
}

static DRAW_WARNED: AtomicBool = AtomicBool::new(false);

pub(crate) fn warn_draw(why: &str) {
    if !DRAW_WARNED.swap(true, Ordering::Relaxed) {
        crate::cscore::log(crate::cscore::LOG_WARNING, &format!("HeliOS adapter: stream overlays are not drawn: {why}"));
    }
}

impl Recipe {
    /// The pixels into `mem`, laid out as `self.out`.
    pub fn run(&self, mem: &mut [u8]) {
        if let Err(why) = self.try_run(mem) {
            crate::cscore::log(crate::cscore::LOG_ERROR, &format!("HeliOS adapter: a frame could not be made: {why}"));
            // Its memory may be another picture's (`Storage::spare`).
            if !matches!(self.base, Base::InPlace) {
                mem.fill(0);
            }
        }
    }

    /// This recipe as a grey picture and what is drawn on it, when that is all it is: grey, resized or not, made
    /// BGR for the drawing's colours alone.
    pub fn grey_and_drawing(&self) -> Option<(Recipe, Vec<crate::draw::Call>)> {
        let grey = match &self.base {
            Base::Camera { grey, .. } => *grey,
            Base::Pixels(m) => m.typ == make_type(CV_8U, 1),
            Base::InPlace => false,
        };
        let at = self.ops.iter().position(|o| !matches!(o, Op::Resize { .. }))?;
        if !grey || !matches!(self.ops[at], Op::Cvt(color::COLOR_GRAY2BGR)) {
            return None;
        }
        let drawing = self.ops[at + 1..].iter().map(|o| if let Op::Draw(call) = o { Some(call.clone()) } else { None });
        let out = Layout { typ: make_type(CV_8U, 1), step: self.out.cols, ..self.out };
        Some((Recipe { base: self.base.clone(), ops: self.ops[..at].to_vec(), out }, drawing.collect::<Option<_>>()?))
    }

    fn try_run(&self, mem: &mut [u8]) -> Result<(), String> {
        let out = self.out;
        // Drawing changes no size: what is drawn last is drawn on the pixels where they end up.
        let made = self.ops.iter().rposition(|o| !matches!(o, Op::Draw(_))).map_or(0, |i| i + 1);
        let (mut ops, drawing) = self.ops.split_at(made);
        let n = out.row_bytes();
        let img = match &self.base {
            Base::Camera { frame, grey } => {
                // BGR2GRAY straight after the camera is the luma (no BGR made).
                let skip = !*grey && matches!(ops.first(), Some(Op::Cvt(COLOR_BGR2GRAY)));
                if skip {
                    ops = &ops[1..];
                }
                let grey = *grey || skip;
                let (w, h) = (frame.width(), frame.height());
                if ops.is_empty() {
                    camera(frame, grey, mem, out.step)?;
                    None
                } else {
                    let cn = if grey { 1 } else { 3 };
                    let mut data = vec![0u8; w * h * cn];
                    camera(frame, grey, &mut data, w * cn)?;
                    Some(Img { rows: h, cols: w, typ: make_type(CV_8U, cn as i32), data: data.into() })
                }
            }
            Base::Pixels(m) => {
                let rows = m.rows.max(0) as usize;
                let data = if m.whole() && rows > 0 {
                    m.row(0);
                    // SAFETY: a whole Mat's rows, one after another, made by the read above; `m` keeps them.
                    Cow::Borrowed(unsafe { std::slice::from_raw_parts(m.raw_ptr().cast_const(), m.row_bytes() * rows) })
                } else {
                    (0..rows).flat_map(|r| m.row(r)).copied().collect::<Vec<_>>().into()
                };
                Some(Img { rows, cols: m.cols.max(0) as usize, typ: m.typ, data })
            }
            Base::InPlace if ops.is_empty() => None,
            Base::InPlace => {
                let data: Vec<u8> = (0..out.rows).flat_map(|r| &mem[r * out.step..r * out.step + n]).copied().collect();
                Some(Img { rows: out.rows, cols: out.cols, typ: out.typ, data: data.into() })
            }
        };
        if let Some(mut img) = img {
            for op in ops {
                img = apply(op, img)?;
            }
            if (img.rows, img.cols, img.typ) != (out.rows, out.cols, out.typ) {
                return Err(format!("made {}x{} type {}, expected {}x{} type {}", img.rows, img.cols, img.typ, out.rows, out.cols, out.typ));
            }
            for r in 0..out.rows {
                mem[r * out.step..r * out.step + n].copy_from_slice(img.row(r));
            }
        }
        draw_all(drawing.iter(), mem, out);
        Ok(())
    }
}

/// Draws `calls` on the pixels in `mem`, laid out as `out`.
fn draw_all<'a>(calls: impl Iterator<Item = &'a Op>, mem: &mut [u8], out: Layout) {
    for op in calls {
        if let Op::Draw(call) = op
            && let Err(why) = crate::draw::apply(call, mem, out.rows, out.cols, out.typ, out.step)
        {
            warn_draw(&why);
        }
    }
}

/// `p`'s frame into `mem` as BGR, or as grey.
fn camera(frame: &Held, grey: bool, mem: &mut [u8], step: usize) -> Result<(), String> {
    frame.with(|p| {
        if grey {
            luma(&frame.format, p, mem, step)
        } else {
            crate::cscore::convert::to_packed(&frame.format, p, crate::cscore::rawframe::BGR, mem, step, &mut Vec::new())
        }
    })?
}

fn apply<'a>(op: &Op, mut img: Img<'a>) -> Result<Img<'a>, String> {
    match op {
        Op::Cvt(code) => {
            let to = color::channels_after(*code).ok_or_else(|| format!("cvtColor {code}"))?;
            let from = img.cn();
            let mut data = vec![0u8; img.rows * img.cols * to];
            color::convert(*code, |r| &img.data[r * img.cols * from..(r + 1) * img.cols * from], img.cols, &mut data);
            Ok(Img { rows: img.rows, cols: img.cols, typ: make_type(CV_8U, to as i32), data: data.into() })
        }
        Op::Resize { w, h, inv_x, inv_y } => {
            let cn = img.cn();
            let data = crate::resize::resize_u8(&img.data, img.cols, img.rows, cn, img.cols * cn, *w, *h, *inv_x, *inv_y);
            Ok(Img { rows: *h, cols: *w, typ: img.typ, data: data.into() })
        }
        Op::Draw(call) => {
            let step = img.cols * img.cn();
            if let Err(why) = crate::draw::apply(call, img.data.to_mut(), img.rows, img.cols, img.typ, step) {
                warn_draw(&why);
            }
            Ok(img)
        }
    }
}

// ----------------------------------------------------------------------------------- deferring

/// `op` from `src` into `dst`, recorded instead of run: `dst` becomes `out_rows`×`out_cols` of
/// `out_typ` with a recipe. False (nothing done) where it cannot be deferred; the caller runs it.
pub fn defer(src: &Mat, dst: &mut Mat, op: Op, out_rows: i32, out_cols: i32, out_typ: i32) -> crate::Result<bool> {
    let Some(src_storage) = src.data.clone() else { return Ok(false) };
    if !src.whole() {
        return Ok(false);
    }
    let src_recipe = src_storage.recipe();
    // A recipe on the source's own pixels can't move: read the source as it will be.
    let chain = match src_recipe {
        Some(r) if !matches!(r.base, Base::InPlace) => Some(r),
        _ => None,
    };
    let same = dst.data.as_ref().is_some_and(|d| Arc::ptr_eq(d, &src_storage));
    let reuses = same && dst.rows == out_rows && dst.cols == out_cols && dst.typ == out_typ & 0xFFF;
    if reuses {
        // In place, same size and type: the op joins the storage's own recipe.
        if src_storage.pending() {
            src_storage.append(op, Layout::of(src));
            return Ok(true);
        }
        return Ok(false);
    }
    let src_header = src.clone();
    dst.create_unset(out_rows, out_cols, out_typ)?;
    let Some(dst_storage) = dst.data.clone() else { return Ok(false) };
    if !dst.whole() || !dst.writable() || Arc::ptr_eq(&dst_storage, &src_storage) {
        return Ok(false);
    }
    let mut recipe = chain.unwrap_or(Recipe { base: Base::Pixels(src_header), ops: Vec::new(), out: Layout::of(src) });
    recipe.ops.push(op);
    recipe.out = Layout::of(dst);
    dst_storage.set_recipe(recipe);
    Ok(true)
}

/// `copyTo` recorded: `dst` takes `src`'s recipe when `src` is a whole pending storage.
pub fn defer_copy(src: &Mat, dst: &mut Mat) -> crate::Result<bool> {
    let Some(src_storage) = src.data.clone() else { return Ok(false) };
    if !src.whole() {
        return Ok(false);
    }
    let Some(recipe) = src_storage.recipe() else { return Ok(false) };
    if matches!(recipe.base, Base::InPlace) {
        return Ok(false);
    }
    dst.create_unset(src.rows, src.cols, src.typ)?;
    let Some(dst_storage) = dst.data.clone() else { return Ok(false) };
    if Arc::ptr_eq(&dst_storage, &src_storage) {
        return Ok(true);
    }
    if !dst.whole() || !dst.writable() {
        return Ok(false);
    }
    let mut recipe = recipe;
    recipe.out = Layout::of(dst);
    dst_storage.set_recipe(recipe);
    Ok(true)
}

/// A draw call on `m`, recorded on its storage (rasterised when the pixels are read).
pub fn draw(m: &mut Mat, call: crate::draw::Call) -> crate::Result<()> {
    if m.empty() {
        return Ok(());
    }
    m.make_writable();
    let Some(storage) = m.data.clone() else { return Ok(()) };
    if m.whole() {
        storage.append(Op::Draw(call), Layout::of(m));
        return Ok(());
    }
    // A view: draw now, offset into the view.
    let (rows, cols, typ, step) = (m.rows.max(0) as usize, m.cols.max(0) as usize, m.typ, m.step);
    let len = if rows == 0 { 0 } else { step * (rows - 1) + m.row_bytes() };
    // SAFETY: the view's rows lie within its storage (checked when the header was made).
    let mem = unsafe { std::slice::from_raw_parts_mut(m.ptr(), len) };
    if let Err(why) = crate::draw::apply(&call, mem, rows, cols, typ, step) {
        warn_draw(&why);
    }
    Ok(())
}

// ------------------------------------------------------------------------------ the registries

/// Storages with a recipe not yet run, by address: for natives that are handed an address
/// (`Mat.dataAddr()`) rather than a Mat.
static PENDING: Mutex<BTreeMap<usize, (usize, Weak<Storage>)>> = Mutex::new(BTreeMap::new());

pub(crate) fn register(at: usize, len: usize, s: Weak<Storage>) {
    PENDING.lock().unwrap().insert(at, (len, s));
}

pub(crate) fn unregister(at: usize) {
    PENDING.lock().unwrap().remove(&at);
}

/// The recipe not yet run of the storage whose pixels start at `addr`.
pub fn recipe_at(addr: usize) -> Option<Recipe> {
    let found = PENDING.lock().unwrap().get(&addr).and_then(|(_, w)| w.upgrade());
    found?.recipe()
}

/// Runs the recipe of whatever storage holds `addr`, before a native reads it there.
pub fn fill_at(addr: usize) {
    let found = {
        let p = PENDING.lock().unwrap();
        p.range(..=addr).next_back().filter(|(start, (len, _))| addr < **start + (*len).max(1)).and_then(|(_, (_, w))| w.upgrade())
    };
    if let Some(s) = found {
        s.run();
    }
}

/// The storages over RawFrame buffers, by address: so `wrapRawFrame` and `Mat(ByteBuffer)` over a
/// frame's buffer share its recipe.
static FRAMES: Mutex<BTreeMap<usize, Arc<Storage>>> = Mutex::new(BTreeMap::new());

/// The storage over the frame buffer at `ptr` (`len` bytes), made once per buffer.
pub fn frame_storage(ptr: *mut u8, len: usize) -> Arc<Storage> {
    let mut f = FRAMES.lock().unwrap();
    if let Some(s) = f.get(&(ptr as usize))
        && s.len() == len
    {
        return s.clone();
    }
    // SAFETY: the RawFrame's buffer, `len` bytes, alive until wpiutil frees it through
    // `free_frame_data` (which forgets it here).
    let s = unsafe { Storage::external(ptr, len, true, Box::new(())) };
    f.insert(ptr as usize, s.clone());
    s
}

/// The frame buffer storage at `ptr`, if it is one.
pub fn frame_storage_at(ptr: *mut u8) -> Option<Arc<Storage>> {
    FRAMES.lock().unwrap().get(&(ptr as usize)).cloned()
}

/// A RawFrame buffer's release function (wpiutil's `freeFunc`): forgets it, then frees it.
///
/// # Safety
/// `data` is a buffer this adapter allocated with `malloc` for a RawFrame.
pub unsafe extern "C" fn free_frame_data(_cb: *mut std::ffi::c_void, data: *mut std::ffi::c_void, _cap: usize) {
    if let Some(s) = FRAMES.lock().unwrap().remove(&(data as usize)) {
        s.forget();
    }
    // SAFETY: as the caller promises.
    unsafe { libc::free(data) };
}

#[cfg(test)]
mod tests;
