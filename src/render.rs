//! Turns any image file into the JPEG the key LCD expects.
//!
//! The source is always decoded and re-encoded, so no metadata (EXIF etc., which
//! is reported to brick some AJAZZ firmwares) can ever reach the device.

use std::{io::Cursor, path::Path};

use anyhow::{Context, Result, bail};
use image::{
    DynamicImage, ImageReader, RgbImage,
    codecs::jpeg::JpegEncoder,
    imageops::{self, FilterType},
};

use crate::protocol::KEY_IMAGE_SIZE;

/// Stay well under the size other AJAZZ tools treat as the per-key limit (~10 kB).
const MAX_JPEG_BYTES: usize = 10 * 1024;

pub fn key_image(path: &Path) -> Result<Vec<u8>> {
    let img = ImageReader::open(path)
        .with_context(|| format!("opening {}", path.display()))?
        .with_guessed_format()?
        .decode()
        .with_context(|| format!("decoding {}", path.display()))?;
    encode_key(&img)
}

pub fn encode_key(img: &DynamicImage) -> Result<Vec<u8>> {
    let size = KEY_IMAGE_SIZE;
    // Fit inside the square, keep aspect ratio, composite onto black
    // (transparent PNG areas become black, which is what the LCD shows when off).
    let fitted = img.resize(size, size, FilterType::Lanczos3).into_rgba8();
    let mut canvas = RgbImage::new(size, size);
    let (ox, oy) = ((size - fitted.width()) / 2, (size - fitted.height()) / 2);
    for (x, y, px) in fitted.enumerate_pixels() {
        let a = px[3] as u16;
        let blend = |c: u8| ((c as u16 * a) / 255) as u8;
        canvas.put_pixel(ox + x, oy + y, image::Rgb([blend(px[0]), blend(px[1]), blend(px[2])]));
    }
    // The panel is mounted upside down.
    let canvas = imageops::rotate180(&canvas);

    for quality in [90u8, 80, 70, 60, 50] {
        let mut buf = Vec::new();
        JpegEncoder::new_with_quality(Cursor::new(&mut buf), quality).encode_image(&canvas)?;
        if buf.len() <= MAX_JPEG_BYTES {
            return Ok(buf);
        }
    }
    bail!("image does not fit in {MAX_JPEG_BYTES} bytes even at JPEG quality 50")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_any_aspect_to_square_jpeg() {
        let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(300, 100, image::Rgb([200, 30, 30])));
        let jpeg = encode_key(&img).unwrap();
        assert!(jpeg.starts_with(&[0xFF, 0xD8]));
        let back = image::load_from_memory(&jpeg).unwrap();
        assert_eq!((back.width(), back.height()), (KEY_IMAGE_SIZE, KEY_IMAGE_SIZE));
        assert!(jpeg.len() <= MAX_JPEG_BYTES);
    }
}
