//! A camera's JPEG frames (a USB camera's MJPG modes) into the BGR or grey PhotonVision reads.
//!
//! The frame is held as the camera sent it and decoded when its pixels are read, as what is read:
//! grey is the JPEG's own luma, and decoding it makes no colour. A JPEG that does not decode, or
//! whose size is not the frame's, is an error and its pixels are not made.

use styx_format::FourCc;
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

/// Whether frames of `code` are JPEGs.
pub fn is(code: FourCc) -> bool {
    code == FourCc::MJPG || code == FourCc::JPEG
}

/// The `w`×`h` JPEG `jpeg` into `dst` (rows of `stride` bytes), as grey or as BGR.
pub fn decode(jpeg: &[u8], (w, h): (usize, usize), grey: bool, dst: &mut [u8], stride: usize) -> Result<(), String> {
    let want = if grey { ColorSpace::Luma } else { ColorSpace::BGR };
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(jpeg), DecoderOptions::default().jpeg_set_out_colorspace(want));
    decoder.decode_headers().map_err(|e| format!("JPEG header: {e:?}"))?;
    if decoder.dimensions() != Some((w, h)) {
        return Err(format!("the JPEG is {:?}, the frame {w}x{h}", decoder.dimensions()));
    }
    // A grey camera's JPEG has no colour to make BGR of: its luma, three times.
    let spread = !grey && decoder.input_colorspace() == Some(ColorSpace::Luma);
    if spread {
        let mut luma = vec![0u8; w * h];
        decode(jpeg, (w, h), true, &mut luma, w)?;
        for (y, row) in luma.chunks_exact(w).enumerate() {
            let out = dst.get_mut(y * stride..y * stride + w * 3).ok_or("short output")?;
            styx_simd::gray8_to_rgb24_row(row, out, w);
        }
        return Ok(());
    }
    let row = if grey { w } else { w * 3 };
    if stride == row {
        let out = dst.get_mut(..row * h).ok_or("short output")?;
        return decoder.decode_into(out).map_err(|e| format!("JPEG: {e:?}"));
    }
    let mut packed = vec![0u8; row * h];
    decoder.decode_into(&mut packed).map_err(|e| format!("JPEG: {e:?}"))?;
    for (y, from) in packed.chunks_exact(row).enumerate() {
        dst.get_mut(y * stride..y * stride + row).ok_or("short output")?.copy_from_slice(from);
    }
    Ok(())
}

/// A JPEG of any size: its width and height, and its pixels as BGR.
pub fn picture(jpeg: &[u8]) -> Option<(usize, usize, Vec<u8>)> {
    let mut decoder = JpegDecoder::new(ZCursor::new(jpeg));
    decoder.decode_headers().ok()?;
    let (w, h) = decoder.dimensions()?;
    let mut bgr = vec![0; w * h * 3];
    decode(jpeg, (w, h), false, &mut bgr, w * 3).ok()?;
    Some((w, h, bgr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use styx_jpeg::{JpegEncoder, PlanarInput};

    const W: usize = 64;
    const H: usize = 48;

    /// A smooth picture's I420 planes, and its JPEG.
    fn picture() -> (Vec<u8>, Vec<u8>) {
        let y: Vec<u8> = (0..W * H).map(|i| (40 + (i % W) * 2 + (i / W)) as u8).collect();
        let cb = vec![90u8; W * H / 4];
        let cr = vec![170u8; W * H / 4];
        let mut out = Vec::new();
        let planes = PlanarInput::I420 { y: &y, u: &cb, v: &cr, width: W, height: H, y_stride: W, c_stride: W / 2 };
        JpegEncoder::new(95).encode(&planes, &mut out).unwrap();
        (y, out)
    }

    fn near(a: u8, b: i32) -> bool {
        (i32::from(a) - b).abs() <= 4
    }

    #[test]
    fn grey_is_the_luma_and_colour_is_bgr() {
        let (y, jpeg) = picture();
        let mut grey = vec![0; W * H];
        decode(&jpeg, (W, H), true, &mut grey, W).unwrap();
        assert!(grey.iter().zip(&y).all(|(&a, &b)| near(a, i32::from(b))));

        // Rows further apart than they are long: the gap is left alone.
        let stride = W * 3 + 5;
        let mut bgr = vec![7; stride * H];
        decode(&jpeg, (W, H), false, &mut bgr, stride).unwrap();
        for (i, &l) in y.iter().enumerate() {
            let at = (i / W) * stride + (i % W) * 3;
            // JPEG's own matrix (BT.601, full range) for Cb 90, Cr 170.
            let (l, cb, cr) = (f64::from(l), 90.0 - 128.0, 170.0 - 128.0);
            let expect = [l + 1.772 * cb, l - 0.344136 * cb - 0.714136 * cr, l + 1.402 * cr];
            for (k, e) in expect.iter().enumerate() {
                assert!(near(bgr[at + k], e.clamp(0.0, 255.0).round() as i32), "pixel {i} channel {k}: {} not {e}", bgr[at + k]);
            }
        }
        assert!((0..H).all(|y| bgr[y * stride + W * 3..(y + 1) * stride].iter().all(|&b| b == 7)));
    }

    /// A UVC camera's JPEG: marked AVI1, with no Huffman tables (they are the standard's).
    #[test]
    fn a_jpeg_without_its_huffman_tables() {
        let (y, jpeg) = picture();
        let mut bare = vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 16];
        bare.extend_from_slice(b"AVI1\0\0\0\0\0\0\0\0\0\0");
        let (mut at, mut dropped) = (2, 0);
        while jpeg[at + 1] != 0xDA {
            let len = 2 + usize::from(u16::from_be_bytes([jpeg[at + 2], jpeg[at + 3]]));
            match jpeg[at + 1] {
                0xC4 => dropped += 1,
                0xE0 => {}
                _ => bare.extend_from_slice(&jpeg[at..at + len]),
            }
            at += len;
        }
        bare.extend_from_slice(&jpeg[at..]);
        assert!(dropped > 0, "the JPEG had tables to drop");
        let mut grey = vec![0; W * H];
        decode(&bare, (W, H), true, &mut grey, W).unwrap();
        assert!(grey.iter().zip(&y).all(|(&a, &b)| near(a, i32::from(b))));
    }

    #[test]
    fn a_grey_cameras_jpeg() {
        let (y, _) = picture();
        let mut jpeg = Vec::new();
        JpegEncoder::new(95).encode(&PlanarInput::Gray { y: &y, width: W, height: H, stride: W }, &mut jpeg).unwrap();
        let mut bgr = vec![0; W * H * 3];
        decode(&jpeg, (W, H), false, &mut bgr, W * 3).unwrap();
        for (px, &l) in bgr.as_chunks::<3>().0.iter().zip(&y) {
            assert!(px.iter().all(|&b| near(b, i32::from(l))), "{px:?} not {l}");
        }
    }

    #[test]
    fn what_is_not_the_frame_is_refused() {
        let (_, jpeg) = picture();
        let mut grey = vec![0; W * H * 4];
        assert!(decode(&jpeg, (W * 2, H * 2), true, &mut grey, W * 2).is_err(), "another size");
        assert!(decode(b"not a jpeg at all", (W, H), true, &mut grey, W).is_err());
        assert!(decode(&[], (W, H), false, &mut grey, W * 3).is_err());
        assert!(decode(&jpeg, (W, H), true, &mut [0; 10], W).is_err(), "no room");
    }
}
