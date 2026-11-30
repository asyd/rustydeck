//! `memory` plugin: RAM in use, refreshed periodically, on a key or on the
//! touch-strip segment above a dial. Pressing switches between percent and GB.
//!
//! ```toml
//! settings = {
//!   interval = 2,        # seconds between refreshes, default 2
//!   show = "percent",    # "percent" (default) or "used" (GB)
//! }
//! ```
//!
//! "Used" is `MemTotal - MemAvailable` from `/proc/meminfo`, i.e. what
//! applications hold; reclaimable page cache does not count (same as `free`'s
//! "used" column, and what desktop system monitors show). Sizes are in GiB,
//! labelled "GB" as desktop tools do.

use std::{fs, time::Duration};

use anyhow::{Context, Result, bail};
use image::{Rgb, RgbImage, imageops};
use serde::Deserialize;

use super::{ControlKind, Ctx, Event, Plugin};
use crate::{
    icons::{self, Icon, Source},
    render::{draw_text_centered, fill_rect, text_width},
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default = "default_interval")]
    interval: u64,
    #[serde(default)]
    show: Show,
}

fn default_interval() -> u64 {
    2
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Show {
    #[default]
    Percent,
    Used,
}

pub struct Memory {
    interval: Duration,
    show: Show,
    /// Rendered icon, cached for the surface size.
    icon: Option<RgbImage>,
    /// Last image sent, so an unchanged reading costs nothing.
    shown: Option<RgbImage>,
}

impl Memory {
    pub fn new(settings: toml::Table, _kind: ControlKind) -> Result<Self> {
        let s: Settings = settings.try_into().context("memory settings")?;
        if !(1..=3600).contains(&s.interval) {
            bail!(
                "memory: interval must be 1..=3600 seconds, got {}",
                s.interval
            );
        }
        Ok(Self {
            interval: Duration::from_secs(s.interval),
            show: s.show,
            icon: None,
            shown: None,
        })
    }

    fn refresh(&mut self, ctx: &Ctx) -> Result<()> {
        let text = fs::read_to_string("/proc/meminfo").context("reading /proc/meminfo")?;
        let usage = parse_meminfo(&text)?;
        let (w, h) = ctx.size();
        if self.icon.is_none() {
            let size = (h as f32 * 0.36) as u32;
            let icon = Icon {
                source: Source::Mdi("memory".into()),
                color: Rgb([200, 200, 200]),
                background: Rgb([0, 0, 0]),
                padding: 0,
            };
            self.icon = Some(icons::render(&icon, size, size)?);
        }
        let img = draw(w, h, self.icon.as_ref(), usage, self.show);
        if self.shown.as_ref() != Some(&img) {
            ctx.set_image(Some(img.clone()))?;
            self.shown = Some(img);
        }
        Ok(())
    }
}

impl Plugin for Memory {
    fn start(&mut self, ctx: &Ctx) -> Result<()> {
        self.refresh(ctx)
    }

    fn handle(&mut self, event: Event, ctx: &Ctx) -> Result<()> {
        if event == Event::Press {
            self.show = match self.show {
                Show::Used => Show::Percent,
                Show::Percent => Show::Used,
            };
            self.refresh(ctx)?;
        }
        Ok(())
    }

    fn tick_every(&self) -> Option<Duration> {
        Some(self.interval)
    }

    fn tick(&mut self, ctx: &Ctx) -> Result<()> {
        self.refresh(ctx)
    }
}

/// Bytes in use and in total.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Usage {
    used: u64,
    total: u64,
}

impl Usage {
    fn ratio(self) -> f32 {
        self.used as f32 / self.total as f32
    }
}

fn parse_meminfo(text: &str) -> Result<Usage> {
    let field = |name: &str| -> Result<u64> {
        let line = text
            .lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'))
            .with_context(|| format!("/proc/meminfo has no {name}"))?;
        let kb: u64 = line
            .split_whitespace()
            .next()
            .and_then(|v| v.parse().ok())
            .with_context(|| format!("/proc/meminfo: bad {name} line"))?;
        Ok(kb * 1024)
    };
    let total = field("MemTotal")?;
    let available = field("MemAvailable")?;
    if total == 0 {
        bail!("/proc/meminfo: MemTotal is 0");
    }
    Ok(Usage {
        used: total.saturating_sub(available),
        total,
    })
}

const GIB: f32 = (1u64 << 30) as f32;

/// Icon on top, the reading in big, a bar coloured by pressure, the sizes below.
fn draw(w: u32, h: u32, icon: Option<&RgbImage>, usage: Usage, show: Show) -> RgbImage {
    const WHITE: Rgb<u8> = Rgb([255, 255, 255]);
    const GREY: Rgb<u8> = Rgb([150, 150, 150]);
    const TRACK: Rgb<u8> = Rgb([50, 50, 50]);
    const OK: Rgb<u8> = Rgb([67, 160, 71]);
    const HIGH: Rgb<u8> = Rgb([251, 140, 0]);
    const CRITICAL: Rgb<u8> = Rgb([229, 57, 53]);

    let mut img = RgbImage::new(w, h);
    let (wf, hf) = (w as f32, h as f32);
    let cx = wf / 2.0;

    if let Some(icon) = icon {
        let x = w.saturating_sub(icon.width()) / 2;
        imageops::replace(&mut img, icon, x as i64, (hf * 0.03) as i64);
    }

    let ratio = usage.ratio();
    let text = match show {
        Show::Used => format!("{:.1} GB", usage.used as f32 / GIB),
        Show::Percent => format!("{}%", (ratio * 100.0).round() as u32),
    };
    draw_text_centered(
        &mut img,
        &text,
        cx,
        hf * 0.66,
        fit(&text, hf * 0.27, wf),
        WHITE,
    );

    let margin = (wf * 0.09) as u32;
    let (bar_y, bar_h) = ((hf * 0.73) as u32, ((hf * 0.07) as u32).max(4));
    let bar_w = w - 2 * margin;
    fill_rect(&mut img, margin, bar_y, bar_w, bar_h, TRACK);
    let color = match ratio {
        r if r >= 0.90 => CRITICAL,
        r if r >= 0.75 => HIGH,
        _ => OK,
    };
    let filled = (ratio.clamp(0.0, 1.0) * bar_w as f32).round() as u32;
    fill_rect(&mut img, margin, bar_y, filled, bar_h, color);

    let total_gb = usage.total as f32 / GIB;
    let total = match show {
        Show::Percent => format!("{:.1} / {total_gb:.0} GB", usage.used as f32 / GIB),
        Show::Used => format!("/ {total_gb:.0} GB"),
    };
    draw_text_centered(
        &mut img,
        &total,
        cx,
        hf * 0.95,
        fit(&total, hf * 0.13, wf),
        GREY,
    );
    img
}

/// `size`, shrunk if needed so `text` fits in 92% of `width`.
fn fit(text: &str, size: f32, width: f32) -> f32 {
    let w = text_width(text, size);
    if w > width * 0.92 {
        size * width * 0.92 / w
    } else {
        size
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_meminfo() {
        let u = parse_meminfo(
            "MemTotal:       32764904 kB\nMemFree:          874388 kB\nMemAvailable:   10381200 kB\n",
        )
        .unwrap();
        assert_eq!(u.total, 32764904 * 1024);
        assert_eq!(u.used, (32764904 - 10381200) * 1024);
        assert!((u.ratio() - 0.683).abs() < 0.001);
        assert!(parse_meminfo("MemTotal: 1 kB\n").is_err());
    }

    #[test]
    fn settings_validation() {
        let ok = |t: &str| Memory::new(toml::from_str(t).unwrap(), ControlKind::Key).is_ok();
        assert!(ok(""));
        assert!(ok("interval = 5\nshow = \"used\""));
        assert!(!ok("interval = 0"));
        assert!(!ok("show = \"free\""));
        assert!(!ok("refresh = 1"));
    }

    #[test]
    fn draws_on_key_and_strip() {
        let usage = Usage {
            used: 21 << 30,
            total: 32 << 30,
        };
        for (w, h) in [(112, 112), (200, 128)] {
            let img = draw(w, h, None, usage, Show::Used);
            assert_eq!((img.width(), img.height()), (w, h));
            assert!(img.pixels().filter(|p| p[0] > 128).count() > 100);
        }
    }
}
