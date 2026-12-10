//! Pixels between Styx and PhotonVision, on styx-simd's rows: a Styx frame into the packed BGR
//! or grey PhotonVision asks cscore for, and PhotonVision's BGR or grey stream frames into JPEG
//! (styx-jpeg, from I420 or grey).

use styx_format::{FourCc, MediaFormat};
use styx_frame::CpuRead;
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
    ]
    .contains(&code)
}

/// A Styx frame's pixels into `dst` (rows of `stride` bytes) as `pixel_format`: BGR (3 bytes a
/// pixel) or GRAY. `scratch` holds one RGB row between passes.
pub fn to_packed(
    format: &MediaFormat,
    read: &CpuRead<'_, ()>,
    pixel_format: i32,
    dst: &mut [u8],
    stride: usize,
    scratch: &mut Vec<u8>,
) -> Result<(), String> {
    let w = format.resolution.width.get() as usize;
    let h = format.resolution.height.get() as usize;
    let code = format.code;
    let plane = |i: usize| read.plane(i).ok_or_else(|| format!("{code} frame without plane {i}"));
    let m = YuvMatrix::for_color(format.color);
    let gray = match pixel_format {
        BGR => false,
        GRAY => true,
        other => return Err(format!("pixel format {other} is not offered (BGR and GRAY are)")),
    };
    scratch.resize(w * 3, 0);
    for y in 0..h {
        let out = &mut dst[y * stride..y * stride + if gray { w } else { w * 3 }];
        if code == FourCc::NV12 {
            let (yp, uv) = (plane(0)?, plane(1)?);
            let yr = yp.row_bytes(y, w).ok_or("short NV12 Y plane")?;
            if gray {
                out.copy_from_slice(yr);
                continue;
            }
            let uvr = uv.row_bytes(y / 2, w.div_ceil(2) * 2).ok_or("short NV12 UV plane")?;
            styx_simd::nv12_rgb_row(yr, uvr, scratch, w, &m);
        } else if code == FourCc::I420 || code == FourCc::YU12 {
            let (yp, up, vp) = (plane(0)?, plane(1)?, plane(2)?);
            let yr = yp.row_bytes(y, w).ok_or("short I420 Y plane")?;
            if gray {
                out.copy_from_slice(yr);
                continue;
            }
            let half = w.div_ceil(2);
            let ur = up.row_bytes(y / 2, half).ok_or("short I420 U plane")?;
            let vr = vp.row_bytes(y / 2, half).ok_or("short I420 V plane")?;
            styx_simd::i420_rgb_row(yr, ur, vr, scratch, w, &m);
        } else if code == FourCc::YUYV {
            let r = plane(0)?.row_bytes(y, w.div_ceil(2) * 4).ok_or("short YUYV plane")?;
            if gray {
                for (o, px) in out.iter_mut().zip(r.as_chunks::<2>().0) {
                    *o = px[0];
                }
                continue;
            }
            styx_simd::yuyv_rgb_row(r, scratch, w, &m);
        } else if code == FourCc::GREY || code == FourCc::R8 {
            let r = plane(0)?.row_bytes(y, w).ok_or("short grey plane")?;
            if gray {
                out.copy_from_slice(r);
            } else {
                styx_simd::gray8_to_rgb24_row(r, out, w);
            }
            continue;
        } else if code == FourCc::RGB3 || code == FourCc::RG24 || code == FourCc::BGR3 || code == FourCc::BG24 {
            let r = plane(0)?.row_bytes(y, w * 3).ok_or("short RGB plane")?;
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
            return Err(format!("{code} frames are not converted (NV12, I420, YUYV, GREY and RGB are)"));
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
}

impl Jpeg {
    pub fn new() -> Self {
        Jpeg { encoder: None, y: Vec::new(), cb: Vec::new(), cr: Vec::new() }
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
        if self.encoder.as_ref().is_none_or(|(q, _)| *q != quality) {
            self.encoder = Some((quality, JpegEncoder::new(quality)));
        }
        let encoder = &mut self.encoder.as_mut().unwrap().1;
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
}

impl Default for Jpeg {
    fn default() -> Self {
        Self::new()
    }
}
