//! Vector icons: the embedded Material Design Icons set (`mdi:name`) and SVG files,
//! rendered at the exact panel size, so they stay sharp instead of being rescaled.
//!
//! ```toml
//! icon = "mdi:play-pause"                     # white on black, default padding
//! icon = { mdi = "volume-high", color = "#ffffff", background = "#1e88e5", padding = 12 }
//! icon = { svg = "icons/logo.svg", color = "#ffcc00" }   # color fills `currentColor`
//! ```
//!
//! Browse names at <https://pictogrammers.com/library/mdi/>.

use std::{
    collections::HashMap,
    io::Read,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use anyhow::{Context, Result, anyhow, bail};
use image::{Rgb, RgbImage};
use resvg::{tiny_skia, usvg};

#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    Mdi(String),
    Svg(PathBuf),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Icon {
    pub source: Source,
    pub color: Rgb<u8>,
    pub background: Rgb<u8>,
    /// Empty border around the icon, in pixels.
    pub padding: u32,
}

pub const DEFAULT_COLOR: Rgb<u8> = Rgb([255, 255, 255]);
pub const DEFAULT_BACKGROUND: Rgb<u8> = Rgb([0, 0, 0]);
pub const DEFAULT_PADDING: u32 = 14;

/// Parses `#rgb` or `#rrggbb`.
pub fn parse_color(s: &str) -> Result<Rgb<u8>> {
    let hex = s
        .strip_prefix('#')
        .ok_or_else(|| anyhow!("color {s:?} must start with #"))?;
    let digit = |c: char| {
        c.to_digit(16)
            .map(|d| d as u8)
            .ok_or_else(|| anyhow!("bad color {s:?}"))
    };
    let chars: Vec<char> = hex.chars().collect();
    Ok(match chars.len() {
        3 => Rgb([
            digit(chars[0])? * 17,
            digit(chars[1])? * 17,
            digit(chars[2])? * 17,
        ]),
        6 => {
            let byte =
                |i: usize| Ok::<_, anyhow::Error>(digit(chars[i])? * 16 + digit(chars[i + 1])?);
            Rgb([byte(0)?, byte(2)?, byte(4)?])
        }
        _ => bail!("bad color {s:?}, expected #rgb or #rrggbb"),
    })
}

fn hex(c: Rgb<u8>) -> String {
    format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])
}

/// The embedded icon table, decompressed on first use (~2.7 MB, kept for the
/// lifetime of the process).
fn mdi_table() -> &'static HashMap<&'static str, &'static str> {
    static TABLE: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let gz: &[u8] = include_bytes!("../assets/mdi/mdi.tsv.gz");
        let mut text = String::new();
        flate2::read::GzDecoder::new(gz)
            .read_to_string(&mut text)
            .expect("embedded MDI table is valid gzip");
        let text: &'static str = Box::leak(text.into_boxed_str());
        text.lines().filter_map(|l| l.split_once('\t')).collect()
    })
}

/// SVG path data of an MDI icon, with close-match suggestions when unknown.
pub fn mdi_path(name: &str) -> Result<&'static str> {
    let table = mdi_table();
    if let Some(path) = table.get(name) {
        return Ok(path);
    }
    let mut close: Vec<&str> = table.keys().copied().filter(|k| k.contains(name)).collect();
    close.sort_by_key(|k| (k.len(), *k));
    close.truncate(6);
    if close.is_empty() {
        bail!("unknown MDI icon {name:?} (see https://pictogrammers.com/library/mdi/)")
    }
    bail!(
        "unknown MDI icon {name:?}; did you mean: {}?",
        close.join(", ")
    )
}

fn load_tree(icon: &Icon) -> Result<usvg::Tree> {
    let color = hex(icon.color);
    let (svg, resources_dir) = match &icon.source {
        Source::Mdi(name) => (
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path fill="{color}" d="{}"/></svg>"#,
                mdi_path(name)?
            ),
            None,
        ),
        Source::Svg(path) => (
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?,
            path.parent().map(Path::to_owned),
        ),
    };
    let opts = usvg::Options {
        resources_dir,
        // Gives `currentColor` (common in icon sets) the configured color.
        style_sheet: Some(format!("svg {{ color: {color}; }}")),
        ..Default::default()
    };
    usvg::Tree::from_str(&svg, &opts).context("parsing SVG")
}

/// Renders the icon centred in a `w`x`h` image over its background.
pub fn render(icon: &Icon, w: u32, h: u32) -> Result<RgbImage> {
    let tree = load_tree(icon)?;
    let mut pixmap = tiny_skia::Pixmap::new(w, h).context("zero-sized surface")?;
    let room = (w.min(h).saturating_sub(2 * icon.padding)).max(1) as f32;
    let size = tree.size();
    let scale = (room / size.width()).min(room / size.height());
    let (dx, dy) = (
        (w as f32 - size.width() * scale) / 2.0,
        (h as f32 - size.height() * scale) / 2.0,
    );
    let transform = tiny_skia::Transform::from_scale(scale, scale).post_translate(dx, dy);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    // Composite the premultiplied RGBA render over the background.
    let bg = icon.background;
    let mut out = RgbImage::new(w, h);
    for (dst, px) in out.pixels_mut().zip(pixmap.pixels()) {
        let inv = 255 - px.alpha() as u16;
        let mix = |src: u8, b: u8| (src as u16 + (b as u16 * inv) / 255).min(255) as u8;
        *dst = Rgb([
            mix(px.red(), bg[0]),
            mix(px.green(), bg[1]),
            mix(px.blue(), bg[2]),
        ]);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mdi(name: &str) -> Icon {
        Icon {
            source: Source::Mdi(name.into()),
            color: DEFAULT_COLOR,
            background: Rgb([0, 0, 255]),
            padding: DEFAULT_PADDING,
        }
    }

    #[test]
    fn colors() {
        assert_eq!(parse_color("#fff").unwrap(), Rgb([255, 255, 255]));
        assert_eq!(parse_color("#1e88e5").unwrap(), Rgb([0x1e, 0x88, 0xe5]));
        assert!(parse_color("1e88e5").is_err());
        assert!(parse_color("#12345").is_err());
        assert!(parse_color("#ggg").is_err());
    }

    #[test]
    fn mdi_lookup() {
        assert!(mdi_path("play-pause").unwrap().starts_with('M'));
        assert!(mdi_table().len() > 7000);
        let err = mdi_path("volume-hig").unwrap_err().to_string();
        assert!(err.contains("volume-high"), "{err}");
    }

    #[test]
    fn renders_mdi_on_background() {
        let img = render(&mdi("play-pause"), 112, 112).unwrap();
        // Corners are background (inside the padding), the icon draws white.
        assert_eq!(*img.get_pixel(0, 0), Rgb([0, 0, 255]));
        assert!(img.pixels().any(|p| *p == Rgb([255, 255, 255])));
        let wide = render(&mdi("volume-high"), 200, 128).unwrap();
        assert_eq!((wide.width(), wide.height()), (200, 128));
        // RUSTYDECK_PREVIEW=dir writes the renders out for a visual check.
        if let Some(dir) = std::env::var_os("RUSTYDECK_PREVIEW") {
            let dir = std::path::PathBuf::from(dir);
            img.save(dir.join("icon-key.png")).unwrap();
            wide.save(dir.join("icon-segment.png")).unwrap();
        }
    }

    #[test]
    fn svg_file_uses_current_color() {
        let dir = std::env::temp_dir().join(format!("rustydeck-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("dot.svg");
        std::fs::write(
            &file,
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><rect width="10" height="10" fill="currentColor"/></svg>"#,
        )
        .unwrap();
        let icon = Icon {
            source: Source::Svg(file),
            color: Rgb([255, 0, 0]),
            background: Rgb([0, 0, 0]),
            padding: 0,
        };
        let img = render(&icon, 20, 20).unwrap();
        assert_eq!(*img.get_pixel(10, 10), Rgb([255, 0, 0]));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
