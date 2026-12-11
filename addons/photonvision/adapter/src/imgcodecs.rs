//! OpenCV's `Imgcodecs`, as far as PhotonVision uses it: the snapshots it saves, as JPEG, and the pictures of an
//! imported calibration, which are PNG, as its page shows them.

use jni::JNIEnv;
use jni::sys::{jboolean, jlong, jobject};

use super::cscore::convert::Jpeg;
use super::cscore::jstring;
use super::cscore::rawframe::{BGR, BGRA, GRAY};
use super::mat::{CV_8U, CV_32S, Mat, into_handle, make_type, mat as m};
use super::{Result, cv};

/// OpenCV's own, where none is asked for.
const QUALITY: u8 = 95;
/// `IMWRITE_JPEG_QUALITY`.
const JPEG_QUALITY: i32 = 1;

fn is_jpeg(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.ends_with(".jpg") || name.ends_with(".jpeg")
}

/// The picture as a JPEG file's bytes.
fn jpeg(mat: &Mat, quality: u8) -> Result<Vec<u8>> {
    if mat.empty() {
        return cv("an empty picture");
    }
    let format = match (mat.depth(), mat.channels()) {
        (CV_8U, 1) => GRAY,
        (CV_8U, 3) => BGR,
        (CV_8U, 4) => BGRA,
        (depth, channels) => return cv(format!("a picture of depth {depth} with {channels} channels")),
    };
    let (w, h) = (mat.cols as usize, mat.rows as usize);
    // SAFETY: the rows lie within the Mat's storage, which outlives this.
    let pixels = unsafe { std::slice::from_raw_parts(mat.read_ptr(), mat.step * (h - 1) + mat.row_bytes()) };
    let mut out = Vec::new();
    match Jpeg::new().encode(pixels, w, h, mat.step, format, quality, &mut out) {
        Ok(()) => Ok(out),
        Err(why) => cv(why),
    }
}

/// The quality among `imencode`'s parameters, which come in pairs.
fn quality(params: &[i32]) -> u8 {
    params.as_chunks::<2>().0.iter().find(|[name, _]| *name == JPEG_QUALITY).map_or(QUALITY, |[_, q]| (*q).clamp(1, 100) as u8)
}

/// `imwrite(filename, img)`. False, as OpenCV has it, where the file cannot be written; what there is of it is removed,
/// since PhotonVision's page shows no snapshot at all while one of them does not read.
pub fn imwrite(env: &mut JNIEnv, filename: jobject, img: jlong) -> Result<jboolean> {
    let name = jstring(env, filename)?;
    if !is_jpeg(&name) {
        return cv(format!("no writer for {name}"));
    }
    let data = jpeg(m(img)?, QUALITY)?;
    if let Err(why) = std::fs::write(&name, data) {
        eprintln!("photonvision add-on: {name} was not saved: {why}");
        let _ = std::fs::remove_file(&name);
        return Ok(0);
    }
    Ok(1)
}

/// `imencode(ext, img, buf, params)`.
pub fn imencode(env: &mut JNIEnv, ext: jobject, img: jlong, buf: jlong, params: jlong) -> Result<jboolean> {
    let ext = jstring(env, ext)?;
    if !is_jpeg(&ext) {
        return cv(format!("no encoder for {ext}"));
    }
    let params = m(params)?;
    let params: Vec<i32> = if params.empty() || params.depth() != CV_32S { Vec::new() } else { params.to_f64().into_iter().map(|v| v as i32).collect() };
    let data = jpeg(m(img)?, quality(&params))?;
    m(buf)?.write_packed(data.len() as i32, 1, make_type(CV_8U, 1), &data)?;
    Ok(1)
}

/// A file's picture as BGR; none, as OpenCV has it, where it is not a JPEG or PNG that reads.
fn picture(data: &[u8]) -> Option<Mat> {
    let (w, h, bgr) = if data.starts_with(b"\x89PNG") { png(data)? } else { crate::unjpeg::picture(data)? };
    let mut out = Mat::default();
    out.write_packed(i32::try_from(h).ok()?, i32::try_from(w).ok()?, make_type(CV_8U, 3), &bgr).ok()?;
    Some(out)
}

fn png(data: &[u8]) -> Option<(usize, usize, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(data));
    // A palette and small or 16-bit samples as 8-bit ones.
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let mut pixels = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut pixels).ok()?;
    let n = info.color_type.samples();
    let (w, h) = (info.width as usize, info.height as usize);
    let bgr = |px: &[u8]| if n < 3 { [px[0]; 3] } else { [px[2], px[1], px[0]] };
    Some((w, h, pixels[..w * h * n].chunks_exact(n).flat_map(bgr).collect()))
}

/// `imread(filename)`.
pub fn imread(env: &mut JNIEnv, filename: jobject) -> Result<jlong> {
    let name = jstring(env, filename)?;
    let read = std::fs::read(&name).ok().and_then(|data| picture(&data));
    Ok(into_handle(read.unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: usize = 50;
    const H: usize = 31;

    /// A smooth picture, `channels` bytes a pixel in BGR order.
    fn smooth(channels: usize) -> Vec<u8> {
        (0..H).flat_map(|y| (0..W).flat_map(move |x| [x * 2 + 40, y * 3 + 30, 200 - x, 0].into_iter().take(channels))).map(|v| v as u8).collect()
    }

    fn mat_of(channels: usize) -> Mat {
        let mut mat = Mat::default();
        mat.write_packed(H as i32, W as i32, make_type(CV_8U, channels as i32), &smooth(channels)).unwrap();
        mat
    }

    #[test]
    fn a_saved_picture_is_the_picture() {
        for channels in [1, 3, 4] {
            let back = picture(&jpeg(&mat_of(channels), QUALITY).unwrap()).unwrap();
            assert_eq!((back.rows, back.cols, back.channels()), (H as i32, W as i32, 3));
            let want = smooth(channels);
            let worst = (0..W * H * 3).map(|i| back.row(i / (W * 3))[i % (W * 3)].abs_diff(want[i / 3 * channels + (i % 3).min(channels - 1)])).max();
            assert!(worst < Some(20), "{channels} channels: a pixel is {worst:?} away");
        }
    }

    /// Part of a larger picture: its rows lie further apart than they are long, and the last ends with the storage.
    #[test]
    fn part_of_a_picture() {
        let whole = mat_of(3);
        let part = whole.row_range(20, H as i32).unwrap().col_range(30, W as i32).unwrap();
        let back = picture(&jpeg(&part, QUALITY).unwrap()).unwrap();
        assert_eq!((back.rows, back.cols), (H as i32 - 20, W as i32 - 30));
        assert!(back.row(5)[15].abs_diff(part.row(5)[15]) < 20);
    }

    #[test]
    fn what_is_no_picture() {
        assert!(jpeg(&Mat::default(), QUALITY).is_err());
        assert!(jpeg(&Mat::new(4, 4, make_type(CV_32S, 1)).unwrap(), QUALITY).is_err());
        let mut whole = jpeg(&mat_of(3), QUALITY).unwrap();
        for data in [&b""[..], b"GIF89a", b"\x89PNG\r\n\x1a\n", &whole[..20]] {
            assert!(picture(data).is_none());
        }
        whole.clear();
        assert!(picture(&whole).is_none());
    }

    #[test]
    fn a_png() {
        for (color, samples) in [(png::ColorType::Grayscale, 1), (png::ColorType::Rgb, 3), (png::ColorType::Rgba, 4)] {
            let mut data = Vec::new();
            let mut encoder = png::Encoder::new(&mut data, 2, 1);
            encoder.set_color(color);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.write_header().unwrap().write_image_data(&[10, 20, 30, 40, 50, 60, 70, 80][..2 * samples]).unwrap();
            let want: [u8; 6] = match samples {
                1 => [10, 10, 10, 20, 20, 20],
                3 => [30, 20, 10, 60, 50, 40],
                _ => [30, 20, 10, 70, 60, 50],
            };
            assert_eq!(picture(&data).unwrap().row(0), want);
        }
    }

    #[test]
    fn the_quality_asked_for() {
        assert_eq!([&[][..], &[JPEG_QUALITY, 60], &[2, 1, JPEG_QUALITY, 400], &[7]].map(quality), [95, 60, 100, 95]);
        let sizes = [60, 95].map(|q| jpeg(&mat_of(3), q).unwrap().len());
        assert!(sizes[0] < sizes[1], "{sizes:?}");
    }
}
