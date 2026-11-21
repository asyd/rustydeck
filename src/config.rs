//! TOML configuration: one image + one action per key, three actions per dial.
//!
//! ```toml
//! brightness = 70
//!
//! [[key]]
//! key = 1                       # 1..=10, row-major from the top-left
//! image = "icons/switch.png"    # relative to this file's directory; ~ allowed
//! action = { keys = "alt+F1" }
//!
//! [[dial]]
//! dial = 1                      # 1..=4, left to right
//! cw = { shell = "wpctl set-volume @DEFAULT_AUDIO_SINK@ 5%+" }
//! ccw = { shell = "wpctl set-volume @DEFAULT_AUDIO_SINK@ 5%-" }
//! press = { shell = "playerctl play-pause" }
//! ```
//!
//! Actions: `{ shell = "..." }`, `{ keys = "ctrl+c" }`, `{ sleep_ms = 200 }`,
//! `{ sequence = [ action, ... ] }`.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::{
    keys,
    protocol::{DIAL_COUNT, KEY_COUNT},
    render,
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default = "default_brightness")]
    brightness: u8,
    #[serde(default)]
    key: Vec<RawKey>,
    #[serde(default)]
    dial: Vec<RawDial>,
}

fn default_brightness() -> u8 {
    70
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawKey {
    key: usize,
    image: Option<PathBuf>,
    action: Option<RawAction>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDial {
    dial: usize,
    cw: Option<RawAction>,
    ccw: Option<RawAction>,
    press: Option<RawAction>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum RawAction {
    Shell(String),
    Keys(String),
    SleepMs(u64),
    Sequence(Vec<RawAction>),
}

/// A validated, ready-to-run action (key specs already parsed).
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Shell(String),
    Keys { spec: String, combos: Vec<keys::Combo> },
    SleepMs(u64),
    Sequence(Vec<Action>),
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Key {
    /// Ready-to-upload JPEG.
    pub jpeg: Option<Vec<u8>>,
    pub action: Option<Action>,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Dial {
    pub cw: Option<Action>,
    pub ccw: Option<Action>,
    pub press: Option<Action>,
}

/// Fully resolved configuration: images rendered, actions validated.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub brightness: u8,
    pub keys: [Key; KEY_COUNT],
    pub dials: [Dial; DIAL_COUNT],
}

impl Default for Config {
    fn default() -> Self {
        Self {
            brightness: default_brightness(),
            keys: Default::default(),
            dials: Default::default(),
        }
    }
}

pub fn default_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("~/.config"))
        .join("rustydeck/config.toml")
}

pub fn load(path: &Path) -> Result<Config> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let base = path.parent().unwrap_or(Path::new("."));
    parse(&text, base).with_context(|| format!("in {}", path.display()))
}

pub fn parse(text: &str, base: &Path) -> Result<Config> {
    let raw: RawConfig = toml::from_str(text)?;
    if raw.brightness > 100 {
        bail!("brightness must be 0..=100, got {}", raw.brightness);
    }
    let mut cfg = Config { brightness: raw.brightness, ..Default::default() };

    let mut seen = [false; KEY_COUNT];
    for k in raw.key {
        if !(1..=KEY_COUNT).contains(&k.key) {
            bail!("key = {} is out of range 1..={KEY_COUNT}", k.key);
        }
        let i = k.key - 1;
        if std::mem::replace(&mut seen[i], true) {
            bail!("key = {} is defined twice", k.key);
        }
        let jpeg = match k.image {
            Some(p) => {
                let p = resolve(base, &p);
                Some(render::key_image(&p).with_context(|| format!("key {}: image", k.key))?)
            }
            None => None,
        };
        let action = k
            .action
            .map(validate)
            .transpose()
            .with_context(|| format!("key {}: action", k.key))?;
        cfg.keys[i] = Key { jpeg, action };
    }

    let mut seen = [false; DIAL_COUNT];
    for d in raw.dial {
        if !(1..=DIAL_COUNT).contains(&d.dial) {
            bail!("dial = {} is out of range 1..={DIAL_COUNT}", d.dial);
        }
        let i = d.dial - 1;
        if std::mem::replace(&mut seen[i], true) {
            bail!("dial = {} is defined twice", d.dial);
        }
        let ctx = |what: &str| format!("dial {}: {what}", d.dial);
        cfg.dials[i] = Dial {
            cw: d.cw.map(validate).transpose().with_context(|| ctx("cw"))?,
            ccw: d.ccw.map(validate).transpose().with_context(|| ctx("ccw"))?,
            press: d.press.map(validate).transpose().with_context(|| ctx("press"))?,
        };
    }
    Ok(cfg)
}

fn validate(raw: RawAction) -> Result<Action> {
    Ok(match raw {
        RawAction::Shell(cmd) => {
            if cmd.trim().is_empty() {
                bail!("empty shell command");
            }
            Action::Shell(cmd)
        }
        RawAction::Keys(spec) => {
            let combos = keys::parse(&spec)?;
            Action::Keys { spec, combos }
        }
        RawAction::SleepMs(ms) => Action::SleepMs(ms),
        RawAction::Sequence(steps) => {
            if steps.is_empty() {
                bail!("empty sequence");
            }
            Action::Sequence(steps.into_iter().map(validate).collect::<Result<_>>()?)
        }
    })
}

fn resolve(base: &Path, p: &Path) -> PathBuf {
    if let Ok(rest) = p.strip_prefix("~")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    base.join(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_example() {
        let cfg = parse(
            r#"
            brightness = 40

            [[key]]
            key = 1
            action = { keys = "alt+F1" }

            [[key]]
            key = 10
            action = { sequence = [ { keys = "ctrl+c" }, { sleep_ms = 50 }, { shell = "notify-send hi" } ] }

            [[dial]]
            dial = 4
            cw = { shell = "wpctl set-volume @DEFAULT_AUDIO_SINK@ 5%+" }
            press = { shell = "playerctl play-pause" }
            "#,
            Path::new("."),
        )
        .unwrap();
        assert_eq!(cfg.brightness, 40);
        assert!(matches!(cfg.keys[0].action, Some(Action::Keys { .. })));
        assert!(cfg.keys[1].action.is_none());
        assert!(matches!(&cfg.keys[9].action, Some(Action::Sequence(s)) if s.len() == 3));
        assert!(cfg.dials[3].cw.is_some() && cfg.dials[3].ccw.is_none());
    }

    #[test]
    fn rejects_bad_configs() {
        let bad = [
            "[[key]]\nkey = 11",
            "[[key]]\nkey = 0",
            "[[key]]\nkey = 1\n[[key]]\nkey = 1",
            "[[key]]\nkey = 1\naction = { keys = \"ctrl+bogus\" }",
            "[[key]]\nkey = 1\naction = { launch = \"x\" }",
            "[[dial]]\ndial = 5",
            "brightness = 101",
            "colour = 1",
        ];
        for text in bad {
            assert!(parse(text, Path::new(".")).is_err(), "should reject: {text}");
        }
    }
}
