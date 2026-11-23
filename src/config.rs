//! TOML configuration: an image and a binding per key, a binding per dial.
//!
//! ```toml
//! brightness = 70
//!
//! [[key]]
//! key = 1                       # 1..=10, row-major from the top-left
//! image = "icons/switch.png"    # relative to this file's directory; ~ allowed
//! # or a vector icon instead of `image`, see `icons`:
//! # icon = "mdi:play-pause"  /  icon = { mdi = "volume-high", background = "#1e88e5" }
//! on_press = { keys = "alt+F1" }    # `action` is accepted as an alias
//! on_release = { shell = "..." }
//!
//! [[dial]]
//! dial = 1                      # 1..=4, left to right
//! image = "icons/vol.png"       # optional, shown on the touch strip above the dial
//! plugin = "volume"             # a built-in plugin…
//! settings = { step = 2 }
//!
//! [[dial]]
//! dial = 2                      # …or plain actions
//! cw = { shell = "playerctl next" }
//! ccw = { shell = "playerctl previous" }
//! press = { shell = "playerctl play-pause" }
//! ```
//!
//! Per-application keys, used while that application has the focus
//! (`WM_CLASS`, see `focus`); keys not listed keep their default:
//!
//! ```toml
//! [[app]]
//! class = "pianoglow"           # or a list: ["firefox", "chromium"]
//! [[app.key]]
//! key = 6
//! icon = "mdi:sync"
//! on_press = { keys = "alt+F1" }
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
    focus::WmClass,
    icons::{self, Icon, Source},
    keys,
    plugin::{self, Binding, ControlKind, actions::ActionSet},
    protocol::{DIAL_COUNT, KEY_COUNT, KEY_IMAGE_SIZE, STRIP_HEIGHT, STRIP_SEGMENT_WIDTH},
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
    #[serde(default)]
    app: Vec<RawApp>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawApp {
    class: OneOrMany,
    #[serde(default)]
    key: Vec<RawKey>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

fn default_brightness() -> u8 {
    70
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawKey {
    key: usize,
    image: Option<PathBuf>,
    icon: Option<RawIcon>,
    #[serde(alias = "action")]
    on_press: Option<RawAction>,
    on_release: Option<RawAction>,
    plugin: Option<String>,
    settings: Option<toml::Table>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDial {
    dial: usize,
    image: Option<PathBuf>,
    icon: Option<RawIcon>,
    cw: Option<RawAction>,
    ccw: Option<RawAction>,
    press: Option<RawAction>,
    plugin: Option<String>,
    settings: Option<toml::Table>,
}

/// `icon = "mdi:name"` / `icon = "file.svg"`, or the table form with colors.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawIcon {
    Short(String),
    Full(RawIconTable),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawIconTable {
    mdi: Option<String>,
    svg: Option<PathBuf>,
    color: Option<String>,
    background: Option<String>,
    padding: Option<u32>,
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
    Keys {
        spec: String,
        combos: Vec<keys::Combo>,
    },
    SleepMs(u64),
    Sequence(Vec<Action>),
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Key {
    /// Ready-to-upload JPEG.
    pub jpeg: Option<Vec<u8>>,
    pub binding: Option<Binding>,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Dial {
    /// Touch-strip segment above the dial, already fitted to its size.
    pub image: Option<image::RgbImage>,
    pub binding: Option<Binding>,
}

/// Keys replaced while one of `classes` has the focus.
#[derive(Debug, Clone, PartialEq)]
pub struct App {
    /// `WM_CLASS` names (instance or class, case-insensitive).
    pub classes: Vec<String>,
    /// `None` keeps the default key.
    pub keys: [Option<Key>; KEY_COUNT],
}

/// Fully resolved configuration: images rendered, bindings validated.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub brightness: u8,
    pub keys: [Key; KEY_COUNT],
    pub dials: [Dial; DIAL_COUNT],
    pub apps: Vec<App>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            brightness: default_brightness(),
            keys: Default::default(),
            dials: Default::default(),
            apps: Vec::new(),
        }
    }
}

impl Config {
    /// Index in `apps` of the first entry matching the focused application.
    pub fn app_for(&self, focus: Option<&WmClass>) -> Option<usize> {
        let focus = focus?;
        self.apps
            .iter()
            .position(|app| app.classes.iter().any(|c| focus.matches(c)))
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
    let mut cfg = Config {
        brightness: raw.brightness,
        ..Default::default()
    };

    for (i, key) in parse_keys(base, raw.key)?.into_iter().enumerate() {
        if let Some(key) = key {
            cfg.keys[i] = key;
        }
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
        let ctx = || format!("dial {}", d.dial);
        let actions = ActionSet {
            cw: d.cw.map(validate).transpose().with_context(ctx)?,
            ccw: d.ccw.map(validate).transpose().with_context(ctx)?,
            press: d.press.map(validate).transpose().with_context(ctx)?,
            ..Default::default()
        };
        let binding =
            binding(actions, d.plugin, d.settings, ControlKind::Dial).with_context(ctx)?;
        let image =
            visual(base, d.image, d.icon, STRIP_SEGMENT_WIDTH, STRIP_HEIGHT).with_context(ctx)?;
        cfg.dials[i] = Dial { image, binding };
    }

    for app in raw.app {
        let classes = match app.class {
            OneOrMany::One(c) => vec![c],
            OneOrMany::Many(cs) => cs,
        };
        if classes.is_empty() || classes.iter().any(|c| c.trim().is_empty()) {
            bail!("[[app]]: `class` must name at least one non-empty WM_CLASS");
        }
        let keys = parse_keys(base, app.key)
            .with_context(|| format!("[[app]] class = {:?}", classes.join(", ")))?;
        cfg.apps.push(App { classes, keys });
    }
    Ok(cfg)
}

/// Validates a `[[key]]` list; the result is indexed by key slot.
fn parse_keys(base: &Path, raw: Vec<RawKey>) -> Result<[Option<Key>; KEY_COUNT]> {
    let mut keys: [Option<Key>; KEY_COUNT] = Default::default();
    for k in raw {
        if !(1..=KEY_COUNT).contains(&k.key) {
            bail!("key = {} is out of range 1..={KEY_COUNT}", k.key);
        }
        let i = k.key - 1;
        if keys[i].is_some() {
            bail!("key = {} is defined twice", k.key);
        }
        let ctx = || format!("key {}", k.key);
        let jpeg = visual(base, k.image, k.icon, KEY_IMAGE_SIZE, KEY_IMAGE_SIZE)
            .and_then(|img| {
                img.map(|img| render::encode_panel(&img, render::KEY_MAX_JPEG))
                    .transpose()
            })
            .with_context(ctx)?;
        let actions = ActionSet {
            press: k.on_press.map(validate).transpose().with_context(ctx)?,
            release: k.on_release.map(validate).transpose().with_context(ctx)?,
            ..Default::default()
        };
        let binding = binding(actions, k.plugin, k.settings, ControlKind::Key).with_context(ctx)?;
        keys[i] = Some(Key { jpeg, binding });
    }
    Ok(keys)
}

/// Renders a control's `image` (raster file) or `icon` (vector) at `w`x`h`.
fn visual(
    base: &Path,
    image: Option<PathBuf>,
    icon: Option<RawIcon>,
    w: u32,
    h: u32,
) -> Result<Option<image::RgbImage>> {
    match (image, icon) {
        (Some(_), Some(_)) => bail!("`image` and `icon` cannot be used together"),
        (Some(p), None) => Ok(Some(render::fit(&render::load(&resolve(base, &p))?, w, h))),
        (None, Some(raw)) => {
            let icon = parse_icon(base, raw).context("icon")?;
            Ok(Some(icons::render(&icon, w, h).context("icon")?))
        }
        (None, None) => Ok(None),
    }
}

fn parse_icon(base: &Path, raw: RawIcon) -> Result<Icon> {
    let table = match raw {
        RawIcon::Short(s) => match s.strip_prefix("mdi:") {
            Some(name) => RawIconTable {
                mdi: Some(name.into()),
                svg: None,
                color: None,
                background: None,
                padding: None,
            },
            None if s.ends_with(".svg") => RawIconTable {
                mdi: None,
                svg: Some(s.into()),
                color: None,
                background: None,
                padding: None,
            },
            None => bail!("{s:?}: expected \"mdi:<name>\" or a path to an .svg file"),
        },
        RawIcon::Full(t) => t,
    };
    let source = match (table.mdi, table.svg) {
        (Some(name), None) => Source::Mdi(name),
        (None, Some(path)) => Source::Svg(resolve(base, &path)),
        _ => bail!("give exactly one of `mdi` or `svg`"),
    };
    let color = |c: Option<String>, default| c.map_or(Ok(default), |c| icons::parse_color(&c));
    Ok(Icon {
        source,
        color: color(table.color, icons::DEFAULT_COLOR)?,
        background: color(table.background, icons::DEFAULT_BACKGROUND)?,
        padding: table.padding.unwrap_or(icons::DEFAULT_PADDING),
    })
}

/// A control is bound either to a plugin or to plain actions, never both.
fn binding(
    actions: ActionSet,
    plugin: Option<String>,
    settings: Option<toml::Table>,
    kind: ControlKind,
) -> Result<Option<Binding>> {
    let has_actions = actions != ActionSet::default();
    let binding = match (plugin, settings) {
        (Some(_), _) if has_actions => {
            bail!("`plugin` cannot be combined with action fields on the same control")
        }
        (Some(name), settings) => Binding::Plugin {
            name,
            settings: settings.unwrap_or_default(),
        },
        (None, Some(_)) => bail!("`settings` given without a `plugin`"),
        (None, None) if has_actions => Binding::Actions(actions),
        (None, None) => return Ok(None),
    };
    // Build once to validate the plugin name and its settings now, not on first press.
    plugin::instantiate(&binding, kind)?;
    Ok(Some(binding))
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

    fn actions(b: &Option<Binding>) -> &ActionSet {
        match b {
            Some(Binding::Actions(set)) => set,
            other => panic!("expected actions, got {other:?}"),
        }
    }

    #[test]
    fn parses_full_example() {
        let cfg = parse(
            r##"
            brightness = 40

            [[key]]
            key = 1
            action = { keys = "alt+F1" }
            on_release = { shell = "true" }

            [[key]]
            key = 10
            on_press = { sequence = [ { keys = "ctrl+c" }, { sleep_ms = 50 }, { shell = "notify-send hi" } ] }

            [[key]]
            key = 5
            icon = { mdi = "play-pause", background = "#1e88e5", padding = 10 }

            [[key]]
            key = 6
            icon = "mdi:volume-high"

            [[dial]]
            dial = 1
            plugin = "volume"
            settings = { step = 2, target = "@DEFAULT_AUDIO_SOURCE@" }

            [[dial]]
            dial = 4
            cw = { shell = "playerctl next" }
            press = { shell = "playerctl play-pause" }
            "##,
            Path::new("."),
        )
        .unwrap();
        assert_eq!(cfg.brightness, 40);
        let k1 = actions(&cfg.keys[0].binding);
        assert!(matches!(k1.press, Some(Action::Keys { .. })) && k1.release.is_some());
        assert!(cfg.keys[1].binding.is_none());
        assert!(cfg.keys[4].jpeg.is_some() && cfg.keys[5].jpeg.is_some());
        assert!(
            matches!(&actions(&cfg.keys[9].binding).press, Some(Action::Sequence(s)) if s.len() == 3)
        );
        assert!(
            matches!(&cfg.dials[0].binding, Some(Binding::Plugin { name, .. }) if name == "volume")
        );
        let d4 = actions(&cfg.dials[3].binding);
        assert!(d4.cw.is_some() && d4.ccw.is_none() && d4.press.is_some());
    }

    #[test]
    fn app_keys_override_by_wm_class() {
        let cfg = parse(
            r#"
            [[key]]
            key = 6
            on_press = { keys = "a" }

            [[app]]
            class = ["pianoglow", "Other"]
            [[app.key]]
            key = 6
            icon = "mdi:sync"
            on_press = { keys = "alt+F1" }
            [[app.key]]
            key = 7
            on_press = { keys = "[" }
            "#,
            Path::new("."),
        )
        .unwrap();
        let wm = |c: &str| WmClass {
            instance: c.into(),
            class: c.into(),
        };
        assert_eq!(cfg.app_for(Some(&wm("PianoGlow"))), Some(0));
        assert_eq!(cfg.app_for(Some(&wm("other"))), Some(0));
        assert_eq!(cfg.app_for(Some(&wm("firefox"))), None);
        assert_eq!(cfg.app_for(None), None);
        let app = &cfg.apps[0];
        assert!(app.keys[5].as_ref().is_some_and(|k| k.jpeg.is_some()));
        assert!(app.keys[6].is_some() && app.keys[7].is_none());
    }

    #[test]
    fn rejects_bad_configs() {
        let bad = [
            "[[key]]\nkey = 11",
            "[[key]]\nkey = 0",
            "[[key]]\nkey = 1\n[[key]]\nkey = 1",
            "[[key]]\nkey = 1\naction = { keys = \"ctrl+bogus\" }",
            "[[key]]\nkey = 1\naction = { launch = \"x\" }",
            "[[key]]\nkey = 1\naction = { shell = \"a\" }\non_press = { shell = \"b\" }",
            "[[dial]]\ndial = 5",
            "[[dial]]\ndial = 1\nplugin = \"nope\"",
            "[[dial]]\ndial = 1\nplugin = \"volume\"\nsettings = { step = 0 }",
            "[[dial]]\ndial = 1\nplugin = \"volume\"\npress = { shell = \"x\" }",
            "[[dial]]\ndial = 1\nsettings = { step = 2 }",
            "[[key]]\nkey = 1\nicon = \"mdi:no-such-icon-xyz\"",
            "[[key]]\nkey = 1\nicon = \"play\"",
            "[[key]]\nkey = 1\nicon = { mdi = \"play\", svg = \"a.svg\" }",
            "[[key]]\nkey = 1\nicon = { mdi = \"play\", color = \"red\" }",
            "[[key]]\nkey = 1\nicon = \"mdi:play\"\nimage = \"a.png\"",
            "brightness = 101",
            "[[app]]\nclass = []",
            "[[app]]\nclass = \"x\"\n[[app.key]]\nkey = 11",
            "[[app]]\nclass = \"x\"\n[[app.dial]]\ndial = 1",
            "colour = 1",
        ];
        for text in bad {
            assert!(
                parse(text, Path::new(".")).is_err(),
                "should reject: {text}"
            );
        }
    }
}
