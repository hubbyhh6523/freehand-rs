//! Budgets for user-attached images, separate from file previews and model tool output.
//!
//! Parity port of `src/freehand/attachments.py` (microsoft/FreeHand main a5e3ebe). Pillow is
//! replaced by the `image` crate (features `png`, `jpeg`, `gif`, `webp`): decoding is restricted
//! to the format [`crate::providers::image_mime`] sniffed, which is the same set Pillow was
//! restricted to, and EXIF orientation comes from `ImageDecoder::orientation` (image >= 0.25.4)
//! where Pillow used `ImageOps.exif_transpose`. The error strings are the Python `ValueError`
//! messages verbatim; callers interpolate them into "was not attached (...)" notes.

use std::fs::File;
use std::io::{self, Cursor, Read};
use std::path::Path;

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::imageops::FilterType as ResizeFilter;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use serde_json::{Map, Value};

use crate::providers::image_mime;

pub const INPUT_MAX: usize = 20_000_000;
pub const IMAGES_MAX: usize = 8;
// Eight base64 attachments must still fit in the 64 MB message envelope, with room for text.
pub const OUTPUT_MAX: usize = 4_000_000;
pub const OUTPUT_MIN: usize = 1024;

/// A session may need a smaller copy for its model or gateway.
///
/// Python: `min(limit, OUTPUT_MAX) if type(limit) is int and limit > 0 else OUTPUT_MAX` — a
/// bool, a float (even `500000.0`), a string, or a non-positive value all fall back.
pub fn budget(cfg: &Map<String, Value>) -> usize {
    let limit = match cfg.get("image_max_bytes") {
        Some(Value::Number(n)) if !n.is_f64() => n.as_i64().filter(|v| *v > 0),
        _ => None,
    };
    match limit {
        Some(v) => (v as usize).min(OUTPUT_MAX),
        None => OUTPUT_MAX,
    }
}

/// At most `INPUT_MAX + 1` bytes, so an oversized file is detected by [`prepare`] without
/// reading all of it.
pub fn read(path: &Path) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    File::open(path)?
        .take(INPUT_MAX as u64 + 1)
        .read_to_end(&mut data)?;
    Ok(data)
}

/// Terminal equivalent of the browser canvas path. Never re-encode a fitting attachment.
///
/// On failure returns the Python `ValueError` message verbatim.
pub fn prepare(data: &[u8], limit: usize) -> Result<Vec<u8>, String> {
    if data.len() > INPUT_MAX {
        return Err("too large · limit 20 MB".to_string());
    }
    let mime = image_mime(data);
    if mime.is_empty() {
        return Err("not a valid image".to_string());
    }
    if data.len() <= limit {
        return Ok(data.to_vec());
    }
    if limit < OUTPUT_MIN {
        return Err("too large".to_string());
    }

    // Only the terminal needs a decoder, and only for an oversized paste or file. The format is
    // the sniffed one, as Pillow's formats=("PNG", "JPEG", "GIF", "WEBP") restricted it.
    let format = match mime {
        "image/png" => ImageFormat::Png,
        "image/jpeg" => ImageFormat::Jpeg,
        "image/gif" => ImageFormat::Gif,
        _ => ImageFormat::WebP,
    };
    let unreadable = || "could not read this image".to_string();
    let mut decoder = ImageReader::with_format(Cursor::new(data), format)
        .into_decoder()
        .map_err(|_| unreadable())?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > 40_000_000 {
        return Err("too many pixels · limit 40 MP".to_string());
    }
    let orientation = decoder.orientation().map_err(|_| unreadable())?;
    let mut source = DynamicImage::from_decoder(decoder).map_err(|_| unreadable())?;

    let jpeg = mime == "image/jpeg";
    // Pillow's thumbnail((4096, 4096), LANCZOS) only ever shrinks; image's resize would enlarge
    // a small-but-heavy file to fill the box, so it runs only when a side is over.
    if source.width() > 4096 || source.height() > 4096 {
        source = source.resize(4096, 4096, ResizeFilter::Lanczos3);
    }
    source.apply_orientation(orientation);
    let mut image = if jpeg {
        DynamicImage::ImageRgb8(source.to_rgb8())
    } else {
        DynamicImage::ImageRgba8(source.to_rgba8())
    };

    for _ in 0..8 {
        let mut out = Cursor::new(Vec::new());
        let encoded = if jpeg {
            image.write_with_encoder(JpegEncoder::new_with_quality(&mut out, 90))
        } else {
            // Pillow's PNG default is zlib level 6; image's own default is Fast, which would
            // make the loop shrink further than the original for the same budget.
            image.write_with_encoder(PngEncoder::new_with_quality(
                &mut out,
                CompressionType::Default,
                FilterType::Adaptive,
            ))
        };
        encoded.map_err(|_| unreadable())?;
        let out = out.into_inner();
        if out.len() <= limit {
            return Ok(out);
        }
        // Preserve small text: scale by the estimated excess area, not a fixed half each time.
        let scale = 0.9f64.min((limit as f64 / out.len() as f64).sqrt() * 0.96);
        let size = (
            py_round(f64::from(image.width()) * scale).max(1),
            py_round(f64::from(image.height()) * scale).max(1),
        );
        image = image.resize_exact(size.0, size.1, ResizeFilter::Lanczos3);
    }
    Err("too large after resizing".to_string())
}

/// Python `round()` on a float: half to even, unlike `f64::round` (half away from zero).
fn py_round(x: f64) -> u32 {
    let floor = x.floor();
    let frac = x - floor;
    let rounded = if frac < 0.5 {
        floor
    } else if frac > 0.5 {
        floor + 1.0
    } else if (floor as i64) % 2 == 0 {
        floor
    } else {
        floor + 1.0
    };
    rounded.max(0.0) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Seek, SeekFrom, Write};

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00";

    fn cfg(value: Value) -> Map<String, Value> {
        let mut map = Map::new();
        map.insert("image_max_bytes".to_string(), value);
        map
    }

    /// Deterministic noise, so the encoded image is incompressible like a screenshot of text.
    fn noise_image(width: u32, height: u32) -> DynamicImage {
        let mut state = 42u64;
        let mut next = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as u8
        };
        let buffer =
            image::RgbImage::from_fn(width, height, |_, _| image::Rgb([next(), next(), next()]));
        DynamicImage::ImageRgb8(buffer)
    }

    fn encode(image: &DynamicImage, format: ImageFormat) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        image.write_to(&mut out, format).unwrap();
        out.into_inner()
    }

    #[test]
    fn budget_only_accepts_a_positive_int() {
        assert_eq!(budget(&Map::new()), OUTPUT_MAX);
        assert_eq!(budget(&cfg(json!(500_000))), 500_000);
        assert_eq!(budget(&cfg(json!(OUTPUT_MAX + 1))), OUTPUT_MAX);
        assert_eq!(budget(&cfg(json!(0))), OUTPUT_MAX);
        assert_eq!(budget(&cfg(json!(-5))), OUTPUT_MAX);
        assert_eq!(budget(&cfg(json!(500_000.0))), OUTPUT_MAX);
        assert_eq!(budget(&cfg(json!(true))), OUTPUT_MAX);
        assert_eq!(budget(&cfg(json!("500000"))), OUTPUT_MAX);
        assert_eq!(budget(&cfg(Value::Null)), OUTPUT_MAX);
    }

    #[test]
    fn fitting_bytes_are_untouched_and_smaller_gateway_budgets_keep_jpeg() {
        // test_large_attachments.py: a noisy 640x320 JPEG, first at its own size, then 50_000.
        let original = encode(&noise_image(640, 320), ImageFormat::Jpeg);
        assert_eq!(prepare(&original, original.len()).unwrap(), original);
        let copy = prepare(&original, 50_000).unwrap();
        assert!(copy.len() <= 50_000);
        assert_eq!(image_mime(&copy), "image/jpeg");
        let small = image::load_from_memory(&copy).unwrap();
        assert!((small.width() as i64 - 2 * small.height() as i64).abs() <= 1);
    }

    #[test]
    fn a_large_png_is_shrunk_to_the_budget_keeping_its_shape() {
        let original = encode(&noise_image(800, 400), ImageFormat::Png);
        assert!(original.len() > 100_000);
        let copy = prepare(&original, 100_000).unwrap();
        assert!(copy.len() <= 100_000);
        assert_eq!(image_mime(&copy), "image/png");
        let small = image::load_from_memory(&copy).unwrap();
        assert!(small.width() < 800);
        assert!((small.width() as i64 - 2 * small.height() as i64).abs() <= 1);
    }

    #[test]
    fn invalid_and_oversize_inputs_keep_the_python_messages() {
        assert_eq!(
            prepare(b"not an image", 100).unwrap_err(),
            "not a valid image"
        );
        assert_eq!(prepare(PNG, 1).unwrap_err(), "too large");
        // A fitting image is returned before the OUTPUT_MIN check, as in Python.
        assert_eq!(prepare(PNG, PNG.len()).unwrap(), PNG);
        let huge = {
            let mut data = PNG.to_vec();
            data.resize(INPUT_MAX + 1, 0);
            data
        };
        assert_eq!(
            prepare(&huge, OUTPUT_MAX).unwrap_err(),
            "too large · limit 20 MB"
        );
    }

    #[test]
    fn a_large_corrupt_image_could_not_be_read() {
        // PNG magic and then nothing decodable, but over the limit so the decoder runs.
        let mut data = PNG.to_vec();
        data.resize(20_000, 0);
        assert_eq!(
            prepare(&data, OUTPUT_MAX.min(10_000)).unwrap_err(),
            "could not read this image"
        );
    }

    #[test]
    fn too_many_pixels_is_rejected_from_the_header() {
        // A PNG whose IHDR claims 10000x5000 (50 MP), padded past the limit so prepare decodes.
        fn chunk(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
            let mut out = (body.len() as u32).to_be_bytes().to_vec();
            out.extend_from_slice(kind);
            out.extend_from_slice(body);
            let crc = crc32(&out[4..]);
            out.extend_from_slice(&crc.to_be_bytes());
            out
        }
        fn crc32(data: &[u8]) -> u32 {
            let mut crc = 0xffff_ffffu32;
            for byte in data {
                crc ^= u32::from(*byte);
                for _ in 0..8 {
                    crc = if crc & 1 != 0 {
                        (crc >> 1) ^ 0xedb8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        }
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&10_000u32.to_be_bytes());
        ihdr.extend_from_slice(&5_000u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.extend(chunk(b"IHDR", &ihdr));
        data.extend(chunk(b"IDAT", &[]));
        data.extend(chunk(b"IEND", &[]));
        data.resize(4096, 0);
        assert_eq!(
            prepare(&data, OUTPUT_MIN).unwrap_err(),
            "too many pixels · limit 40 MP"
        );
    }

    #[test]
    fn read_stops_one_byte_past_the_input_limit() {
        let dir =
            std::env::temp_dir().join(format!("freehand-attachments-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bad.png");
        {
            let mut file = File::create(&path).unwrap();
            file.write_all(b"\x89PNG\r\n\x1a\n").unwrap();
            file.seek(SeekFrom::Start(INPUT_MAX as u64)).unwrap();
            file.write_all(b"x").unwrap();
        }
        let data = read(&path).unwrap();
        assert_eq!(data.len(), INPUT_MAX + 1);
        assert_eq!(
            prepare(&data, OUTPUT_MAX).unwrap_err(),
            "too large · limit 20 MB"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn py_round_is_half_to_even() {
        assert_eq!(py_round(2.5), 2);
        assert_eq!(py_round(3.5), 4);
        assert_eq!(py_round(2.4), 2);
        assert_eq!(py_round(2.6), 3);
        assert_eq!(py_round(0.4), 0);
    }
}
