//! Image preparation for the LCDs: fitting, text drawing, JPEG encoding.
//!
//! Sources are always decoded and re-encoded, so no metadata (EXIF etc., which
//! is reported to brick some AJAZZ firmwares) can ever reach the device.

use std::{io::Cursor, path::Path, sync::OnceLock};

use ab_glyph::{Font, FontRef, PxScale, ScaleFont};
use anyhow::{Context, Result, bail};
use image::{
    DynamicImage, ImageReader, Rgb, RgbImage,
    codecs::jpeg::JpegEncoder,
    imageops::{self, FilterType},
};

use crate::protocol::KEY_IMAGE_SIZE;

/// Stay well under the size other AJAZZ tools treat as the per-key limit (~10 kB).
pub const KEY_MAX_JPEG: usize = 10 * 1024;
/// The 800x128 strip is a much larger panel; its upload length field is 16-bit.
pub const STRIP_MAX_JPEG: usize = 60 * 1024;

pub fn load(path: &Path) -> Result<DynamicImage> {
    ImageReader::open(path)
        .with_context(|| format!("opening {}", path.display()))?
        .with_guessed_format()?
        .decode()
        .with_context(|| format!("decoding {}", path.display()))
}

/// Ready-to-upload JPEG for a key, from an image file.
pub fn key_image(path: &Path) -> Result<Vec<u8>> {
    encode_key(&load(path)?)
}

pub fn encode_key(img: &DynamicImage) -> Result<Vec<u8>> {
    encode_panel(&fit(img, KEY_IMAGE_SIZE, KEY_IMAGE_SIZE), KEY_MAX_JPEG)
}

/// Fits `img` inside `w`x`h` keeping its aspect ratio, centred on black
/// (transparent areas become black, which is what the LCD shows when off).
pub fn fit(img: &DynamicImage, w: u32, h: u32) -> RgbImage {
    let fitted = img.resize(w, h, FilterType::Lanczos3).into_rgba8();
    let mut canvas = RgbImage::new(w, h);
    let (ox, oy) = ((w - fitted.width()) / 2, (h - fitted.height()) / 2);
    for (x, y, px) in fitted.enumerate_pixels() {
        let a = px[3] as u16;
        let blend = |c: u8| ((c as u16 * a) / 255) as u8;
        canvas.put_pixel(
            ox + x,
            oy + y,
            Rgb([blend(px[0]), blend(px[1]), blend(px[2])]),
        );
    }
    canvas
}

/// Rotates 180° (the panels are mounted upside down) and encodes as JPEG,
/// lowering quality until it fits in `max_bytes`.
pub fn encode_panel(canvas: &RgbImage, max_bytes: usize) -> Result<Vec<u8>> {
    let canvas = imageops::rotate180(canvas);
    for quality in [90u8, 80, 70, 60, 50] {
        let mut buf = Vec::new();
        JpegEncoder::new_with_quality(Cursor::new(&mut buf), quality).encode_image(&canvas)?;
        if buf.len() <= max_bytes {
            return Ok(buf);
        }
    }
    bail!("image does not fit in {max_bytes} bytes even at JPEG quality 50")
}

fn font() -> &'static FontRef<'static> {
    static FONT: OnceLock<FontRef<'static>> = OnceLock::new();
    FONT.get_or_init(|| {
        FontRef::try_from_slice(include_bytes!("../assets/fonts/NotoSans-Bold.ttf"))
            .expect("embedded font is valid")
    })
}

/// Width in pixels of `text` at `size` px.
pub fn text_width(text: &str, size: f32) -> f32 {
    let font = font().as_scaled(PxScale::from(size));
    let mut width = 0.0;
    let mut prev = None;
    for c in text.chars() {
        let id = font.glyph_id(c);
        if let Some(p) = prev {
            width += font.kern(p, id);
        }
        width += font.h_advance(id);
        prev = Some(id);
    }
    width
}

/// Draws `text` horizontally centred on `cx`, with its baseline at `baseline`.
pub fn draw_text_centered(
    canvas: &mut RgbImage,
    text: &str,
    cx: f32,
    baseline: f32,
    size: f32,
    color: Rgb<u8>,
) {
    let scale = PxScale::from(size);
    let scaled = font().as_scaled(scale);
    let mut x = cx - text_width(text, size) / 2.0;
    let mut prev = None;
    for c in text.chars() {
        let id = scaled.glyph_id(c);
        if let Some(p) = prev {
            x += scaled.kern(p, id);
        }
        let glyph = id.with_scale_and_position(scale, ab_glyph::point(x, baseline));
        if let Some(outline) = font().outline_glyph(glyph) {
            let bounds = outline.px_bounds();
            outline.draw(|gx, gy, coverage| {
                let (px, py) = (
                    bounds.min.x as i32 + gx as i32,
                    bounds.min.y as i32 + gy as i32,
                );
                if px < 0 || py < 0 || px >= canvas.width() as i32 || py >= canvas.height() as i32 {
                    return;
                }
                let dst = canvas.get_pixel_mut(px as u32, py as u32);
                for i in 0..3 {
                    let (s, d) = (color[i] as f32, dst[i] as f32);
                    dst[i] = (d + (s - d) * coverage.min(1.0)).round() as u8;
                }
            });
        }
        x += scaled.h_advance(id);
        prev = Some(id);
    }
}

/// Fills an axis-aligned rectangle, clipped to the canvas.
pub fn fill_rect(canvas: &mut RgbImage, x: u32, y: u32, w: u32, h: u32, color: Rgb<u8>) {
    for py in y..(y + h).min(canvas.height()) {
        for px in x..(x + w).min(canvas.width()) {
            canvas.put_pixel(px, py, color);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_any_aspect_to_square_jpeg() {
        let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(300, 100, Rgb([200, 30, 30])));
        let jpeg = encode_key(&img).unwrap();
        assert!(jpeg.starts_with(&[0xFF, 0xD8]));
        let back = image::load_from_memory(&jpeg).unwrap();
        assert_eq!(
            (back.width(), back.height()),
            (KEY_IMAGE_SIZE, KEY_IMAGE_SIZE)
        );
        assert!(jpeg.len() <= KEY_MAX_JPEG);
    }

    #[test]
    fn draws_text() {
        let mut canvas = RgbImage::new(200, 128);
        draw_text_centered(&mut canvas, "65%", 100.0, 80.0, 48.0, Rgb([255, 255, 255]));
        let lit = canvas.pixels().filter(|p| p[0] > 128).count();
        assert!(lit > 200, "text should light some pixels, got {lit}");
        assert!(text_width("100%", 48.0) > text_width("5%", 48.0));
    }
}
