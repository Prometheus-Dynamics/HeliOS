//! Pixels between Styx and PhotonVision, on styx-simd's rows: a Styx frame into the packed BGR
//! or grey PhotonVision asks cscore for, and PhotonVision's BGR or grey stream frames into JPEG
//! (styx-jpeg, from I420 or grey).

use crate::draw::{Call, apply_in};
use crate::lazy::Planes;
use styx_format::{FourCc, MediaFormat};
use styx_jpeg::{JpegEncoder, PlanarInput};
use styx_simd::{ColorLayout, YuvMatrix};

use super::rawframe::{BGR, BGRA, GRAY, MJPEG};

/// Whether `code` is a format [`to_packed`] converts.
pub fn convertible(code: FourCc) -> bool {
    [
        FourCc::NV12,
        FourCc::I420,
        FourCc::YU12,
        FourCc::YUYV,
        FourCc::GREY,
        FourCc::R8,
        FourCc::RGB3,
        FourCc::RG24,
        FourCc::BGR3,
        FourCc::BG24,
        FourCc::MJPG,
        FourCc::JPEG,
    ]
    .contains(&code)
}

/// A Styx frame's pixels into `dst` (rows of `stride` bytes) as `pixel_format`: BGR (3 bytes a
/// pixel) or GRAY. `scratch` holds one RGB row between passes.
pub fn to_packed(
    format: &MediaFormat,
    read: &dyn Planes,
    pixel_format: i32,
    dst: &mut [u8],
    stride: usize,
    scratch: &mut Vec<u8>,
) -> Result<(), String> {
    let w = format.resolution.width.get() as usize;
    let h = format.resolution.height.get() as usize;
    let code = format.code;
    let m = YuvMatrix::for_color(format.color, format.range);
    let gray = match pixel_format {
        BGR => false,
        GRAY => true,
        other => return Err(format!("pixel format {other} is not offered (BGR and GRAY are)")),
    };
    if crate::unjpeg::is(code) {
        return crate::unjpeg::decode(read.whole(0).ok_or("no JPEG plane")?, (w, h), gray, dst, stride);
    }
    scratch.resize(w * 3, 0);
    for y in 0..h {
        let out = &mut dst[y * stride..y * stride + if gray { w } else { w * 3 }];
        if code == FourCc::NV12 {
            let yr = read.plane_row(0, y, w).ok_or("short NV12 Y plane")?;
            if gray {
                out.copy_from_slice(yr);
                continue;
            }
            let uvr = read.plane_row(1, y / 2, w.div_ceil(2) * 2).ok_or("short NV12 UV plane")?;
            styx_simd::nv12_rgb_row(yr, uvr, scratch, w, &m);
        } else if code == FourCc::I420 || code == FourCc::YU12 {
            let yr = read.plane_row(0, y, w).ok_or("short I420 Y plane")?;
            if gray {
                out.copy_from_slice(yr);
                continue;
            }
            let half = w.div_ceil(2);
            let ur = read.plane_row(1, y / 2, half).ok_or("short I420 U plane")?;
            let vr = read.plane_row(2, y / 2, half).ok_or("short I420 V plane")?;
            styx_simd::i420_rgb_row(yr, ur, vr, scratch, w, &m);
        } else if code == FourCc::YUYV {
            let r = read.plane_row(0, y, w.div_ceil(2) * 4).ok_or("short YUYV plane")?;
            if gray {
                for (o, px) in out.iter_mut().zip(r.as_chunks::<2>().0) {
                    *o = px[0];
                }
                continue;
            }
            styx_simd::yuyv_rgb_row(r, scratch, w, &m);
        } else if code == FourCc::GREY || code == FourCc::R8 {
            let r = read.plane_row(0, y, w).ok_or("short grey plane")?;
            if gray {
                out.copy_from_slice(r);
            } else {
                styx_simd::gray8_to_rgb24_row(r, out, w);
            }
            continue;
        } else if code == FourCc::RGB3 || code == FourCc::RG24 || code == FourCc::BGR3 || code == FourCc::BG24 {
            let r = read.plane_row(0, y, w * 3).ok_or("short RGB plane")?;
            let rgb = code == FourCc::RGB3 || code == FourCc::RG24;
            if gray {
                let layout = if rgb { ColorLayout::Rgb24 } else { ColorLayout::Bgr24 };
                styx_simd::rgb_to_luma_row(r, out, w, layout);
            } else if rgb {
                styx_simd::swap_rb24_row(r, out, w);
            } else {
                out.copy_from_slice(r);
            }
            continue;
        } else {
            return Err(format!("{code} frames are not converted (NV12, I420, YUYV, GREY, RGB and JPEG are)"));
        }
        // The YUV rows give R, G, B; PhotonVision's BGR is the other way round.
        styx_simd::swap_rb24_row(scratch, out, w);
    }
    Ok(())
}

/// A stream frame PhotonVision put (`CvSource.putFrame`), JPEG-encoded.
pub struct Jpeg {
    encoder: Option<(u8, JpegEncoder)>,
    y: Vec<u8>,
    cb: Vec<u8>,
    cr: Vec<u8>,
    /// What [`Jpeg::encode_drawn`] draws, as the colour's number; all 0 between pictures.
    marks: Vec<u8>,
}

/// OpenCV's type of a grey picture.
const CV_8UC1: i32 = 0;

impl Jpeg {
    pub fn new() -> Self {
        Jpeg { encoder: None, y: Vec::new(), cb: Vec::new(), cr: Vec::new(), marks: Vec::new() }
    }

    /// `data` (rows of `stride` bytes, `pixel_format`) as JFIF at `quality` (1..=100) into `out`.
    pub fn encode(
        &mut self,
        data: &[u8],
        width: usize,
        height: usize,
        stride: usize,
        pixel_format: i32,
        quality: u8,
        out: &mut Vec<u8>,
    ) -> Result<(), String> {
        if pixel_format == MJPEG {
            out.clear();
            out.extend_from_slice(data);
            return Ok(());
        }
        if width == 0 || height == 0 {
            return Err("an empty frame".into());
        }
        let encoder = at_quality(&mut self.encoder, quality);
        let input = match pixel_format {
            GRAY => PlanarInput::Gray { y: data, width, height, stride },
            BGR | BGRA => {
                let layout = if pixel_format == BGR { ColorLayout::Bgr24 } else { ColorLayout::Bgra32 };
                let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
                self.y.resize(width * height, 0);
                self.cb.resize(cw * ch, 0);
                self.cr.resize(cw * ch, 0);
                let mut y_rows = self.y.chunks_exact_mut(width);
                for r in 0..ch {
                    let top = &data[2 * r * stride..];
                    // An odd last row is paired with itself.
                    let bottom = &data[(2 * r + 1).min(height - 1) * stride..];
                    let y_top = y_rows.next().unwrap();
                    let mut spare = vec![0u8; 0];
                    let y_bottom = match y_rows.next() {
                        Some(row) => row,
                        None => {
                            spare.resize(width, 0);
                            &mut spare[..]
                        }
                    };
                    styx_simd::jpeg::rgb_ycc420_rows(
                        top,
                        bottom,
                        y_top,
                        y_bottom,
                        &mut self.cb[r * cw..(r + 1) * cw],
                        &mut self.cr[r * cw..(r + 1) * cw],
                        width,
                        layout,
                    );
                }
                PlanarInput::I420 {
                    y: &self.y,
                    u: &self.cb,
                    v: &self.cr,
                    width,
                    height,
                    y_stride: width,
                    c_stride: cw,
                }
            }
            other => return Err(format!("stream frames in pixel format {other} are not encoded")),
        };
        encoder.encode(&input, out).map_err(|e| format!("JPEG encoding failed: {e:?}"))
    }

    /// A grey picture (`grey`, packed) with `drawing` on it in colour, as JFIF at `quality` into `out`: the JPEG of
    /// that picture made BGR and drawn on, byte for byte, without making it. Draws on `grey`.
    pub fn encode_drawn(&mut self, grey: &mut [u8], width: usize, height: usize, drawing: &[Call], quality: u8, out: &mut Vec<u8>) -> Result<(), String> {
        if width == 0 || height == 0 || grey.len() != width * height {
            return Err("an empty frame".into());
        }
        self.planes_drawn(grey, width, height, drawing);
        self.encode_planes(grey, width, height, quality, out)
    }

    /// Its other half: `luma` and the chroma made with it, encoded.
    pub fn encode_planes(&mut self, luma: &[u8], width: usize, height: usize, quality: u8, out: &mut Vec<u8>) -> Result<(), String> {
        let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
        let input = PlanarInput::I420 { y: luma, u: &self.cb[..cw * ch], v: &self.cr[..cw * ch], width, height, y_stride: width, c_stride: cw };
        at_quality(&mut self.encoder, quality).encode(&input, out).map_err(|e| format!("JPEG encoding failed: {e:?}"))
    }

    /// [`Jpeg::encode_drawn`]'s first half: draws on the luma, and makes the chroma, flat but where something is drawn.
    pub fn planes_drawn(&mut self, grey: &mut [u8], width: usize, height: usize, drawing: &[Call]) {
        let (cw, ch) = (width.div_ceil(2), height.div_ceil(2));
        for plane in [&mut self.cb, &mut self.cr] {
            plane.clear();
            plane.resize(cw * ch, 128);
        }
        self.marks.resize(width * height, 0);
        // The colours drawn in, each marked by its place here and one more. (Past 255 the last stands for the rest:
        // PhotonVision draws in a handful.)
        let mut inks: Vec<[u8; 3]> = Vec::new();
        for call in drawing {
            let [b, g, r, _] = call.ink();
            let at = inks.iter().position(|i| *i == [r, g, b]).unwrap_or_else(|| {
                inks.push([r, g, b]);
                inks.len() - 1
            });
            let ink = at.min(254) as u8 + 1;
            if let Err(why) = apply_in(call, [ink; 4], &mut self.marks, height, width, CV_8UC1, width) {
                crate::lazy::warn_draw(&why);
            }
        }
        if inks.is_empty() {
            return;
        }
        let luma: Vec<u8> = inks.iter().map(|[r, g, b]| styx_simd::jpeg::luma(*r, *g, *b)).collect();
        for r in 0..ch {
            // An odd last row, or column, is paired with itself.
            let rows = [2 * r * width, (2 * r + 1).min(height - 1) * width];
            for left in (0..width).step_by(BLOCK) {
                let n = BLOCK.min(width - left);
                if rows.iter().all(|row| blank(&self.marks[row + left..][..n])) {
                    continue;
                }
                for c in left / 2..(left + n).div_ceil(2) {
                    let columns = [2 * c, (2 * c + 1).min(width - 1)];
                    // A grey pixel counts for nothing: grey has no chroma.
                    let mut sum = [0u32; 3];
                    for mark in rows.iter().flat_map(|row| columns.map(|x| usize::from(self.marks[row + x]))) {
                        if mark > 0 {
                            for (s, i) in sum.iter_mut().zip(inks[mark - 1]) {
                                *s += u32::from(i);
                            }
                        }
                    }
                    (self.cb[r * cw + c], self.cr[r * cw + c]) = styx_simd::jpeg::chroma(sum[0], sum[1], sum[2]);
                }
                for row in rows {
                    for (mark, y) in self.marks[row + left..][..n].iter_mut().zip(&mut grey[row + left..][..n]) {
                        if *mark > 0 {
                            *y = luma[usize::from(*mark) - 1];
                            *mark = 0;
                        }
                    }
                }
            }
        }
    }
}

/// Pixels of a row looked at together, for whether any is drawn on.
const BLOCK: usize = 16;

/// Whether nothing is drawn on these.
fn blank(marks: &[u8]) -> bool {
    match <&[u8; BLOCK]>::try_from(marks) {
        Ok(block) => u128::from_ne_bytes(*block) == 0,
        Err(_) => marks.iter().all(|m| *m == 0),
    }
}

/// The encoder at `quality`.
fn at_quality(encoder: &mut Option<(u8, JpegEncoder)>, quality: u8) -> &mut JpegEncoder {
    if encoder.as_ref().is_some_and(|(q, _)| *q != quality) {
        *encoder = None;
    }
    &mut encoder.get_or_insert_with(|| (quality, JpegEncoder::new(quality))).1
}

impl Default for Jpeg {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A grey picture drawn on is encoded as the same picture made BGR, drawn on and encoded.
    #[test]
    fn drawn_grey_is_the_bgr_picture() {
        let mut jpeg = Jpeg::new();
        for (w, h) in [(64usize, 48usize), (65, 47), (33, 1), (1, 1), (320, 200)] {
            let green = [0.0, 255.0, 0.0, 0.0];
            let drawing = [
                Call::Line { p1: (-3.0, 2.0), p2: (w as f64, h as f64 - 5.0), color: green, thickness: 1 },
                Call::Circle { center: (20.0, 20.0), radius: 7, color: [0.0, 0.0, 255.0, 0.0], thickness: 2 },
                Call::Rectangle { p1: (30.0, 10.0), p2: (60.0, 40.0), color: [255.0, 17.0, 90.0, 0.0], thickness: 3 },
                Call::Text { text: "16".into(), org: (5.0, 40.0), font: 0, scale: 0.8, color: green, thickness: 2 },
            ];
            // Twice, and without drawing: nothing of one picture is left in the next.
            for drawing in [&drawing[..], &drawing[..2], &[]] {
                let mut grey: Vec<u8> = (0..(w * h) as u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect();
                let mut bgr: Vec<u8> = grey.iter().flat_map(|v| [*v; 3]).collect();
                for call in drawing {
                    crate::draw::apply(call, &mut bgr, h, w, 16, w * 3).unwrap();
                }
                let (mut expect, mut made) = (Vec::new(), Vec::new());
                Jpeg::new().encode(&bgr, w, h, w * 3, BGR, 75, &mut expect).unwrap();
                jpeg.encode_drawn(&mut grey, w, h, drawing, 75, &mut made).unwrap();
                assert!(made == expect, "{w}x{h} with {} drawn", drawing.len());
            }
        }
    }
}
