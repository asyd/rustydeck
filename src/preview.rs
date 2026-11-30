//! `rustydeck preview`: renders what the keypad would show with a config into
//! a PNG, without touching the device. Plugins run for real (Home Assistant,
//! audio…) for a few seconds so that their first images are in.

use std::{
    path::Path,
    sync::mpsc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use image::{Rgb, RgbImage, imageops};

use crate::{
    Event, Screen, State,
    config::Config,
    protocol::{
        DIAL_COUNT, KEY_COLS, KEY_COUNT, KEY_IMAGE_SIZE, STRIP_HEIGHT, STRIP_SEGMENT_WIDTH,
    },
    render::fill_rect,
};

const BODY: Rgb<u8> = Rgb([28, 28, 30]);
const BEZEL: Rgb<u8> = Rgb([8, 8, 8]);
const DIAL: Rgb<u8> = Rgb([58, 58, 62]);
const DIAL_RIM: Rgb<u8> = Rgb([90, 90, 96]);
const MARGIN: u32 = 48;
/// Gap between keys: five keys and four gaps span the 800 px strip.
const GAP: u32 = 60;
const ROW_GAP: u32 = 40;
const DIAL_RADIUS: u32 = 52;

pub fn run(cfg: Config, out: &Path, wait: Duration) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let mut state = State::new(cfg, tx);
    let deadline = Instant::now() + wait;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(Event::PluginFrame {
                control,
                worker,
                frame,
            }) => {
                state.set_frame(control, worker, frame);
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let img = mockup(&state.screen(true))?;
    img.save(out)
        .with_context(|| format!("writing {}", out.display()))?;
    println!("{}: {}x{}", out.display(), img.width(), img.height());
    Ok(())
}

/// Panel images are stored rotated 180° for the device; this undoes it.
fn decode_panel(jpeg: &[u8]) -> Result<RgbImage> {
    let img = image::load_from_memory(jpeg).context("decoding a key image")?;
    Ok(imageops::rotate180(&img.to_rgb8()))
}

fn mockup(screen: &Screen) -> Result<RgbImage> {
    let k = KEY_IMAGE_SIZE;
    let cols = KEY_COLS as u32;
    let rows = KEY_COUNT as u32 / cols;
    let inner_w = cols * k + (cols - 1) * GAP;
    let keys_h = rows * k + (rows - 1) * GAP / 2;
    let w = inner_w + 2 * MARGIN;
    let strip_y = MARGIN + keys_h + ROW_GAP;
    let dials_y = strip_y + STRIP_HEIGHT + ROW_GAP + DIAL_RADIUS;
    let h = dials_y + DIAL_RADIUS + MARGIN;

    let mut img = RgbImage::from_pixel(w, h, BODY);
    for i in 0..KEY_COUNT as u32 {
        let (x, y) = (
            MARGIN + (i % cols) * (k + GAP),
            MARGIN + (i / cols) * (k + GAP / 2),
        );
        fill_rect(&mut img, x - 3, y - 3, k + 6, k + 6, BEZEL);
        if let Some(jpeg) = &screen.keys[i as usize] {
            imageops::replace(&mut img, &decode_panel(jpeg)?, x as i64, y as i64);
        }
    }
    fill_rect(
        &mut img,
        MARGIN - 3,
        strip_y - 3,
        inner_w + 6,
        STRIP_HEIGHT + 6,
        BEZEL,
    );
    if let Some(strip) = &screen.strip {
        imageops::replace(&mut img, strip, MARGIN as i64, strip_y as i64);
    }
    for d in 0..DIAL_COUNT as u32 {
        let cx = MARGIN + d * STRIP_SEGMENT_WIDTH + STRIP_SEGMENT_WIDTH / 2;
        disc(&mut img, cx, dials_y, DIAL_RADIUS, DIAL_RIM);
        disc(&mut img, cx, dials_y, DIAL_RADIUS - 6, DIAL);
    }
    Ok(img)
}

fn disc(img: &mut RgbImage, cx: u32, cy: u32, r: u32, color: Rgb<u8>) {
    let r2 = (r * r) as i64;
    for y in cy.saturating_sub(r)..=(cy + r).min(img.height() - 1) {
        for x in cx.saturating_sub(r)..=(cx + r).min(img.width() - 1) {
            let (dx, dy) = (x as i64 - cx as i64, y as i64 - cy as i64);
            if dx * dx + dy * dy <= r2 {
                img.put_pixel(x, y, color);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lays_out_keys_and_strip() {
        let key = RgbImage::from_pixel(KEY_IMAGE_SIZE, KEY_IMAGE_SIZE, Rgb([255, 0, 0]));
        let jpeg = crate::render::encode_panel(&key, crate::render::KEY_MAX_JPEG).unwrap();
        let mut keys: [Option<Vec<u8>>; KEY_COUNT] = Default::default();
        keys[6] = Some(jpeg);
        let screen = Screen {
            brightness: 50,
            keys,
            strip: Some(RgbImage::from_pixel(800, STRIP_HEIGHT, Rgb([0, 0, 255]))),
        };
        let img = mockup(&screen).unwrap();
        assert_eq!(img.width(), 800 + 2 * MARGIN);
        // Key 7 = second key of the bottom row.
        let (x, y) = (
            MARGIN + KEY_IMAGE_SIZE + GAP + 50,
            MARGIN + KEY_IMAGE_SIZE + GAP / 2 + 50,
        );
        assert!(img.get_pixel(x, y)[0] > 200);
        let strip_y = MARGIN + 2 * KEY_IMAGE_SIZE + GAP / 2 + ROW_GAP;
        assert_eq!(*img.get_pixel(MARGIN + 10, strip_y + 10), Rgb([0, 0, 255]));
    }
}
