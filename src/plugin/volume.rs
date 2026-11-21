//! `volume` plugin: PipeWire volume through `wpctl` (WirePlumber).
//!
//! On a dial: turning changes the volume by `step` % per detent, pushing toggles
//! mute; the level is shown on the touch-strip segment above the dial.
//! On a key: pressing toggles mute; the level is shown on the key.
//! The display also follows changes made elsewhere (polled every second).
//!
//! ```toml
//! settings = {
//!   target = "@DEFAULT_AUDIO_SINK@",  # default; "@DEFAULT_AUDIO_SOURCE@" = microphone, or a node id
//!   step = 5,                         # percent per detent, default 5
//!   max = 1.0,                        # volume ceiling, 1.0 = 100% (default), up to 1.5
//!   unmute_on_change = true,          # turning the dial also unmutes (default true)
//!   label = "Volume",                 # title drawn above the level
//!   display = true,                   # draw the level at all (default true)
//! }
//! ```

use std::{
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use image::{Rgb, RgbImage};
use serde::Deserialize;

use super::{ControlKind, Ctx, Event, Plugin};
use crate::render::{draw_text_centered, fill_rect};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    target: String,
    step: u32,
    max: f32,
    unmute_on_change: bool,
    label: String,
    display: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            target: "@DEFAULT_AUDIO_SINK@".into(),
            step: 5,
            max: 1.0,
            unmute_on_change: true,
            label: "Volume".into(),
            display: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Level {
    volume: f32,
    muted: bool,
}

pub struct Volume {
    s: Settings,
    shown: Option<Level>,
}

impl Volume {
    pub fn new(settings: toml::Table, _kind: ControlKind) -> Result<Self> {
        let s: Settings = settings.try_into().context("volume settings")?;
        if !(1..=100).contains(&s.step) {
            bail!("volume: step must be 1..=100, got {}", s.step);
        }
        if !(0.0..=1.5).contains(&s.max) || s.max == 0.0 {
            bail!("volume: max must be in (0.0, 1.5], got {}", s.max);
        }
        if s.target.trim().is_empty() {
            bail!("volume: empty target");
        }
        Ok(Self { s, shown: None })
    }

    /// Reads the current level and redraws if it changed since last time.
    fn refresh(&mut self, ctx: &Ctx) -> Result<()> {
        if !self.s.display {
            return Ok(());
        }
        let level = read_level(&self.s.target)?;
        if self.shown != Some(level) {
            let (w, h) = ctx.size();
            ctx.set_image(Some(draw(w, h, &self.s.label, level, self.s.max)))?;
            self.shown = Some(level);
        }
        Ok(())
    }
}

impl Plugin for Volume {
    fn start(&mut self, ctx: &Ctx) -> Result<()> {
        self.refresh(ctx)
    }

    fn handle(&mut self, event: Event, ctx: &Ctx) -> Result<()> {
        match event {
            Event::Press => wpctl(&["set-mute", &self.s.target, "toggle"])?,
            Event::Release | Event::Turn(0) => return Ok(()),
            Event::Turn(n) => {
                if self.s.unmute_on_change {
                    wpctl(&["set-mute", &self.s.target, "0"])?;
                }
                let delta = format!(
                    "{}%{}",
                    self.s.step * n.unsigned_abs(),
                    if n > 0 { '+' } else { '-' }
                );
                let limit = self.s.max.to_string();
                wpctl(&["set-volume", "-l", &limit, &self.s.target, &delta])?;
            }
        }
        self.refresh(ctx)
    }

    fn tick_every(&self) -> Option<Duration> {
        self.s.display.then_some(Duration::from_secs(1))
    }

    fn tick(&mut self, ctx: &Ctx) -> Result<()> {
        self.refresh(ctx)
    }
}

fn read_level(target: &str) -> Result<Level> {
    let out = Command::new("wpctl")
        .args(["get-volume", target])
        .stdin(Stdio::null())
        .output()
        .context("running wpctl (is WirePlumber installed?)")?;
    if !out.status.success() {
        bail!("wpctl get-volume {target} exited with {}", out.status);
    }
    parse_level(&String::from_utf8_lossy(&out.stdout))
}

/// Parses `Volume: 0.65` / `Volume: 0.65 [MUTED]`.
fn parse_level(text: &str) -> Result<Level> {
    let rest = text
        .trim()
        .strip_prefix("Volume:")
        .context("unexpected wpctl output")?;
    let mut parts = rest.split_whitespace();
    let volume = parts.next().context("no volume in wpctl output")?.parse()?;
    let muted = parts.any(|p| p == "[MUTED]");
    Ok(Level { volume, muted })
}

/// Label on top, big percentage (or MUTE), and a level bar relative to `max`.
fn draw(w: u32, h: u32, label: &str, level: Level, max: f32) -> RgbImage {
    const WHITE: Rgb<u8> = Rgb([255, 255, 255]);
    const GREY: Rgb<u8> = Rgb([150, 150, 150]);
    const TRACK: Rgb<u8> = Rgb([50, 50, 50]);
    const ACCENT: Rgb<u8> = Rgb([30, 136, 229]);
    const MUTED: Rgb<u8> = Rgb([229, 57, 53]);

    let mut img = RgbImage::new(w, h);
    let (wf, hf) = (w as f32, h as f32);
    let cx = wf / 2.0;
    draw_text_centered(&mut img, label, cx, hf * 0.22, hf * 0.17, GREY);
    let (text, color) = if level.muted {
        ("MUTE".to_owned(), MUTED)
    } else {
        (format!("{}%", (level.volume * 100.0).round() as u32), WHITE)
    };
    draw_text_centered(&mut img, &text, cx, hf * 0.66, hf * 0.36, color);

    let margin = (wf * 0.09) as u32;
    let (bar_y, bar_h) = ((hf * 0.79) as u32, ((hf * 0.09) as u32).max(4));
    let bar_w = w - 2 * margin;
    fill_rect(&mut img, margin, bar_y, bar_w, bar_h, TRACK);
    let filled = ((level.volume / max).clamp(0.0, 1.0) * bar_w as f32).round() as u32;
    fill_rect(
        &mut img,
        margin,
        bar_y,
        filled,
        bar_h,
        if level.muted { GREY } else { ACCENT },
    );
    img
}

fn wpctl(args: &[&str]) -> Result<()> {
    let status = Command::new("wpctl")
        .args(args)
        .stdin(Stdio::null())
        .status()
        .context("running wpctl (is WirePlumber installed?)")?;
    if !status.success() {
        bail!("wpctl {} exited with {status}", args.join(" "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> toml::Table {
        toml::from_str(text).unwrap()
    }

    #[test]
    fn settings_validation() {
        assert!(Volume::new(toml::Table::new(), ControlKind::Dial).is_ok());
        assert!(
            Volume::new(
                table("step = 2\nmax = 1.2\nlabel = \"Son\""),
                ControlKind::Dial
            )
            .is_ok()
        );
        assert!(Volume::new(table("step = 0"), ControlKind::Dial).is_err());
        assert!(Volume::new(table("max = 3.0"), ControlKind::Dial).is_err());
        assert!(Volume::new(table("stepp = 2"), ControlKind::Dial).is_err());
    }

    #[test]
    fn parses_wpctl_output() {
        assert_eq!(
            parse_level("Volume: 0.65\n").unwrap(),
            Level {
                volume: 0.65,
                muted: false
            }
        );
        assert_eq!(
            parse_level("Volume: 0.40 [MUTED]\n").unwrap(),
            Level {
                volume: 0.40,
                muted: true
            }
        );
        assert!(parse_level("garbage").is_err());
    }

    #[test]
    fn draws_both_surfaces() {
        for (w, h) in [(200, 128), (112, 112)] {
            let img = draw(
                w,
                h,
                "Volume",
                Level {
                    volume: 0.5,
                    muted: false,
                },
                1.0,
            );
            assert_eq!((img.width(), img.height()), (w, h));
            // Bar is half filled with the accent colour.
            let accent = img.pixels().filter(|p| **p == Rgb([30, 136, 229])).count();
            assert!(accent > 0);
            // RUSTYDECK_PREVIEW=dir writes the renders out for a visual check.
            if let Some(dir) = std::env::var_os("RUSTYDECK_PREVIEW") {
                let dir = std::path::PathBuf::from(dir);
                img.save(dir.join(format!("volume-{w}x{h}.png"))).unwrap();
                draw(
                    w,
                    h,
                    "Volume",
                    Level {
                        volume: 0.4,
                        muted: true,
                    },
                    1.0,
                )
                .save(dir.join(format!("volume-{w}x{h}-muted.png")))
                .unwrap();
            }
        }
    }
}
