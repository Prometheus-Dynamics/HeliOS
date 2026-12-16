//! The camera module (feature `camera`): a board's camera hands the main loop its frames, the vision pipeline
//! runs on them in place of the rendered scene, the dashboard shows them, and `board.camera.frame` answers a
//! small preview of the newest one.
//!
//! A frame is the camera's own buffer, read where the camera wrote it: the loop wraps it as a Styx frame
//! (`eidos_frame::frame_in_memory`, the format the camera states) for the tag detector, and reads its luma for
//! the viewport and the preview. Nothing copies a frame. The camera keeps two buffers, one it captures into and
//! one the loop holds, and swaps them when a new frame is whole ([`Camera::poll`]).

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

use crate::node_proto::{STREAM_BYTES, STREAM_H, STREAM_W};

/// How a camera's frame holds its pixels: the two layouts the loop reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pixels {
    /// One byte of luma a pixel.
    R8,
    /// Packed YUV 4:2:2, `U Y0 V Y1` for each two pixels.
    Uyvy,
}

impl Pixels {
    /// The bytes of a pixel.
    pub const fn bytes(self) -> usize {
        match self {
            Pixels::R8 => 1,
            Pixels::Uyvy => 2,
        }
    }

    /// The pixel's luma byte within it.
    pub const fn luma_offset(self) -> usize {
        match self {
            Pixels::R8 => 0,
            Pixels::Uyvy => 1,
        }
    }

    /// The Styx format the frame is wrapped as.
    pub const fn fourcc(self) -> styx_format::FourCc {
        match self {
            Pixels::R8 => styx_format::FourCc::R8,
            Pixels::Uyvy => styx_format::FourCc::UYVY,
        }
    }
}

/// What every frame of a camera is: its layout and size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameShape {
    pub pixels: Pixels,
    pub width: usize,
    pub height: usize,
}

impl FrameShape {
    /// A frame's bytes.
    pub const fn bytes(&self) -> usize {
        self.width * self.height * self.pixels.bytes()
    }

    /// The luma of pixel (`x`, `y`) of `frame`.
    #[inline]
    pub fn luma(&self, frame: &[u8], x: usize, y: usize) -> u8 {
        frame[(y * self.width + x) * self.pixels.bytes() + self.pixels.luma_offset()]
    }

    /// The luma of `frame` scaled to the preview's `80x60` (nearest pixel) into `dst`.
    pub fn luma_80x60(&self, frame: &[u8], dst: &mut [u8; STREAM_BYTES]) {
        if self.width == 0 || self.height == 0 || frame.len() < self.bytes() {
            dst.fill(0);
            return;
        }
        for dy in 0..STREAM_H {
            let sy = dy * self.height / STREAM_H;
            for dx in 0..STREAM_W {
                dst[dy * STREAM_W + dx] = self.luma(frame, dx * self.width / STREAM_W, sy);
            }
        }
    }
}

/// A board's camera, as the loop drives it.
pub trait Camera {
    /// Its name in the telemetry and the pipeline's config (`ov5647`).
    fn name(&self) -> &'static str;
    /// The dashboard's label for the viewport while it shows this camera (`CAM 1280X720 UYVY`).
    fn label(&self) -> &'static str;
    /// What every frame is.
    fn shape(&self) -> FrameShape;
    /// The newest whole frame, without waiting. `held` is the frame the loop holds (none the first time). With a
    /// new frame since the last call the camera takes `held` back to capture into, puts the new frame in its
    /// place, and gives true; with none it leaves `held` as it is and gives false. A frame given is
    /// [`FrameShape::bytes`] long and the loop's until it gives it back.
    fn poll(&mut self, held: &mut Option<&'static mut [u8]>) -> bool;
    /// Optional CPU-side preparation (e.g. PSRAM cache invalidation + AE/AWB metering) run right
    /// AFTER any hardware DMA2D/PPA viewport blit has been kicked and BEFORE CPU detection reads
    /// `frame`, overlapping cache invalidation with hardware scaling.
    fn prepare_cpu(&mut self, _frame: &[u8]) {}
}

/// The preview's format: a 4-bit grey BMP of the frame's luma at `80x60`, which a browser shows as it is and
/// whose base64 fits one answer of the link with room to spare (2,518 bytes, 3,360 in base64).
pub const PREVIEW_MIME: &str = "image/bmp";
/// The BMP's headers (file 14, info 40) and its 16-entry grey palette (64).
const BMP_HEAD: usize = 14 + 40 + 16 * 4;
/// A row of 4-bit pixels, padded to four bytes (80 pixels are 40 bytes, already a multiple).
const BMP_ROW: usize = STREAM_W.div_ceil(2).next_multiple_of(4);
/// The preview's bytes.
pub const PREVIEW_BYTES: usize = BMP_HEAD + BMP_ROW * STREAM_H;

/// `luma` (`80x60`) as the preview's BMP.
pub fn preview_bmp(luma: &[u8; STREAM_BYTES]) -> Vec<u8> {
    let mut out = Vec::with_capacity(PREVIEW_BYTES);
    let le32 = |out: &mut Vec<u8>, v: u32| out.extend_from_slice(&v.to_le_bytes());
    let le16 = |out: &mut Vec<u8>, v: u16| out.extend_from_slice(&v.to_le_bytes());
    out.extend_from_slice(b"BM");
    le32(&mut out, PREVIEW_BYTES as u32);
    le32(&mut out, 0);
    le32(&mut out, BMP_HEAD as u32);
    le32(&mut out, 40);
    le32(&mut out, STREAM_W as u32);
    le32(&mut out, STREAM_H as u32); // positive: the rows go bottom up
    le16(&mut out, 1);
    le16(&mut out, 4);
    le32(&mut out, 0); // no compression
    le32(&mut out, (BMP_ROW * STREAM_H) as u32);
    le32(&mut out, 2835); // 72 dpi
    le32(&mut out, 2835);
    le32(&mut out, 16);
    le32(&mut out, 16);
    for level in 0..16u8 {
        let g = level * 17;
        out.extend_from_slice(&[g, g, g, 0]);
    }
    for y in (0..STREAM_H).rev() {
        let row = &luma[y * STREAM_W..(y + 1) * STREAM_W];
        let start = out.len();
        for pair in row.chunks(2) {
            let hi = pair[0] >> 4;
            let lo = pair.get(1).map_or(0, |p| p >> 4);
            out.push((hi << 4) | lo);
        }
        out.resize(start + BMP_ROW, 0);
    }
    out
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// `bytes` in standard base64, padded.
pub fn base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(char::from(B64[((n >> shift) & 0x3F) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The answer of `board.camera.frame` for a preview taken at `at_ms` (the API's `frame`).
pub fn frame_json(bmp: &[u8], at_ms: u64) -> String {
    let mut out = String::from("{\"mime\":\"");
    out.push_str(PREVIEW_MIME);
    out.push_str("\",\"data_base64\":\"");
    out.push_str(&base64(bmp));
    let _ = write!(out, "\",\"bytes\":{},\"at_ms\":{at_ms}}}", bmp.len());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_is_the_standard_one() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn the_preview_is_a_4_bit_grey_bmp_of_the_luma_bottom_up() {
        let mut luma = [0u8; STREAM_BYTES];
        // The top row white, the left column of the bottom row mid-grey.
        luma[..STREAM_W].fill(0xFF);
        luma[(STREAM_H - 1) * STREAM_W] = 0x80;
        let bmp = preview_bmp(&luma);
        assert_eq!(bmp.len(), PREVIEW_BYTES);
        assert_eq!(&bmp[..2], b"BM");
        assert_eq!(
            u32::from_le_bytes(bmp[2..6].try_into().unwrap()) as usize,
            bmp.len()
        );
        assert_eq!(
            u32::from_le_bytes(bmp[10..14].try_into().unwrap()) as usize,
            BMP_HEAD
        );
        assert_eq!(u16::from_le_bytes(bmp[28..30].try_into().unwrap()), 4);
        // The first row stored is the bottom one, the last the top.
        assert_eq!(bmp[BMP_HEAD], 0x80);
        assert_eq!(bmp[BMP_HEAD + 1], 0x00);
        assert!(
            bmp[BMP_HEAD + (STREAM_H - 1) * BMP_ROW..]
                .iter()
                .all(|&b| b == 0xFF)
        );
        // The answer fits one answer of the link.
        let json = frame_json(&bmp, 1234);
        assert!(
            json.len() < crate::orion::TX - crate::orion::ANSWER_OVERHEAD,
            "{}",
            json.len()
        );
        assert!(
            json.starts_with(r#"{"mime":"image/bmp","data_base64":"Qk"#),
            "{json}"
        );
        assert!(
            json.ends_with(&alloc::format!(r#""bytes":{PREVIEW_BYTES},"at_ms":1234}}"#)),
            "{json}"
        );
    }

    #[test]
    fn the_luma_of_a_uyvy_frame_is_its_odd_bytes() {
        let shape = FrameShape {
            pixels: Pixels::Uyvy,
            width: 160,
            height: 120,
        };
        let mut frame = alloc::vec![0x80u8; shape.bytes()];
        for y in 0..120 {
            for x in 0..160 {
                frame[(y * 160 + x) * 2 + 1] = (x + y) as u8;
            }
        }
        let mut small = [0u8; STREAM_BYTES];
        shape.luma_80x60(&frame, &mut small);
        assert_eq!(small[0], 0);
        assert_eq!(small[1], 2);
        assert_eq!(small[STREAM_W + 1], 4);
    }
}
