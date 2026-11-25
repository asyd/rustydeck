//! `volume` plugin: PipeWire volume of an output device, or of one application
//! (the per-application volume the desktop mixer shows).
//!
//! On a dial: turning changes the volume by `step` % per detent, pushing toggles
//! mute; the level is shown on the touch-strip segment above the dial.
//! On a key: pressing toggles mute; the level is shown on the key.
//!
//! ```toml
//! settings = {
//!   target = "@DEFAULT_AUDIO_SINK@",  # device mode (default): wpctl target,
//!                                     # "@DEFAULT_AUDIO_SOURCE@" = microphone, or a node id
//!   app = "deezer",                   # app mode instead: the application's audio streams,
//!                                     # matched (case-insensitive substring) against its
//!                                     # binary, Flatpak app id, application name or node name
//!   step = 5,                         # percent per detent, default 5
//!   max = 1.0,                        # volume ceiling, 1.0 = 100% (default), up to 1.5
//!   unmute_on_change = true,          # turning the dial also unmutes (default true)
//!   label = "Volume",                 # drawn above the level when there is no icon
//!                                     # (app mode: the app's name)
//!   icon = "mdi:music",               # drawn instead of the label: "mdi:<name>" or an
//!                                     # absolute/~ path to an .svg/.png. In app mode it
//!                                     # defaults to the app's own icon (from its .desktop file).
//!   display = true,                   # draw at all (default true)
//! }
//! ```
//!
//! Device mode drives `wpctl`; app mode drives `pactl` (pipewire-pulse), whose
//! per-application streams ("sink inputs") are what the mixer lists. A stream
//! only exists while the app plays: in between, the icon is greyed out and turns
//! do nothing, just like the app disappears from the mixer.
//!
//! The display is two-way and live: a `pactl subscribe` watcher wakes the plugin
//! whenever the mixer changes, so changes made elsewhere show up immediately.
//! (A slow poll remains as a safety net, and becomes 1 s if the watcher fails.)

use std::{
    io::{BufRead, BufReader},
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use image::{Rgb, RgbImage, imageops};
use serde::Deserialize;

use super::{ControlKind, Ctx, Event, Plugin, Waker};
use crate::{
    appicon,
    icons::{self, Icon, Source},
    render::{self, draw_text_centered, fill_rect},
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    target: Option<String>,
    app: Option<String>,
    step: u32,
    max: f32,
    unmute_on_change: bool,
    label: Option<String>,
    icon: Option<String>,
    display: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            target: None,
            app: None,
            step: 5,
            max: 1.0,
            unmute_on_change: true,
            label: None,
            icon: None,
            display: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Backend {
    /// A device (or any node) through wpctl.
    Device(String),
    /// Every output stream of a matching application, through pactl.
    App(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Level {
    volume: f32,
    muted: bool,
}

/// Where the icon comes from.
#[derive(Debug, Clone, PartialEq)]
enum IconChoice {
    None,
    Configured(IconFile),
    /// App mode: looked up from desktop files at start, else from the stream's
    /// own properties once it shows up.
    FromApp(Option<IconFile>),
}

#[derive(Debug, Clone, PartialEq)]
enum IconFile {
    Mdi(String),
    Svg(PathBuf),
    Raster(PathBuf),
}

/// Safety-net poll when the `pactl subscribe` watcher runs, and fallback poll
/// when it does not.
const POLL_WITH_WATCHER: Duration = Duration::from_secs(30);
const POLL_WITHOUT_WATCHER: Duration = Duration::from_secs(1);

pub struct Volume {
    backend: Backend,
    step: u32,
    max: f32,
    unmute_on_change: bool,
    label: String,
    display: bool,
    icon: IconChoice,
    /// App mode: the stream's icon names were already tried.
    tried_stream_icon: bool,
    /// Rendered icon, cached for the current surface size.
    icon_img: Option<RgbImage>,
    /// What is on screen: `Some(None)` = drawn as "app absent".
    shown: Option<Option<Level>>,
    shown_icon: Option<IconChoice>,
    /// The `pactl subscribe` process; killed when the plugin is dropped.
    watcher: Option<Child>,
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
        let backend = match (s.target, s.app) {
            (Some(_), Some(_)) => bail!("volume: give either `target` or `app`, not both"),
            (_, Some(app)) => Backend::App(nonempty(app, "app")?.to_lowercase()),
            (Some(t), None) => Backend::Device(nonempty(t, "target")?),
            (None, None) => Backend::Device("@DEFAULT_AUDIO_SINK@".into()),
        };
        let icon = match (&s.icon, &backend) {
            (Some(spec), _) => IconChoice::Configured(parse_icon_setting(spec)?),
            (None, Backend::App(_)) => IconChoice::FromApp(None),
            (None, Backend::Device(_)) => IconChoice::None,
        };
        let label = s.label.unwrap_or_else(|| match &backend {
            Backend::App(app) => capitalize(app),
            Backend::Device(_) => "Volume".into(),
        });
        Ok(Self {
            backend,
            step: s.step,
            max: s.max,
            unmute_on_change: s.unmute_on_change,
            label,
            display: s.display,
            icon,
            tried_stream_icon: false,
            icon_img: None,
            shown: None,
            shown_icon: None,
            watcher: None,
        })
    }

    /// Reads the current level and redraws if anything visible changed.
    fn refresh(&mut self, ctx: &Ctx) -> Result<()> {
        if !self.display {
            return Ok(());
        }
        let level = match &self.backend {
            Backend::Device(target) => Some(read_device_level(target)?),
            Backend::App(pattern) => {
                let streams = list_app_streams(pattern)?;
                if let (IconChoice::FromApp(found @ None), Some(first), false) =
                    (&mut self.icon, streams.first(), self.tried_stream_icon)
                {
                    self.tried_stream_icon = true;
                    *found = appicon::find_by_names(&first.icon_names).map(icon_file);
                    log::info!("volume: icon for app {pattern:?} from its stream: {found:?}");
                }
                streams.first().map(|s| s.level)
            }
        };
        if self.shown == Some(level) && self.shown_icon.as_ref() == Some(&self.icon) {
            return Ok(());
        }
        let (w, h) = ctx.size();
        if self.shown_icon.as_ref() != Some(&self.icon) {
            self.icon_img = self.render_icon(icon_size(h));
        }
        ctx.set_image(Some(draw(
            w,
            h,
            &self.label,
            self.icon_img.as_ref(),
            level,
            self.max,
        )))?;
        self.shown = Some(level);
        self.shown_icon = Some(self.icon.clone());
        Ok(())
    }

    fn render_icon(&self, size: u32) -> Option<RgbImage> {
        let file = match &self.icon {
            IconChoice::Configured(f) | IconChoice::FromApp(Some(f)) => f,
            _ => return None,
        };
        let rendered = match file {
            IconFile::Mdi(name) => {
                icons::render(&plain_icon(Source::Mdi(name.clone())), size, size)
            }
            IconFile::Svg(path) => {
                icons::render(&plain_icon(Source::Svg(path.clone())), size, size)
            }
            IconFile::Raster(path) => render::load(path).map(|img| render::fit(&img, size, size)),
        };
        rendered
            .inspect_err(|e| log::warn!("volume: icon: {e:#}"))
            .ok()
    }

    fn change(&self, n: i32) -> Result<()> {
        match &self.backend {
            Backend::Device(target) => {
                if self.unmute_on_change {
                    run("wpctl", &["set-mute", target, "0"])?;
                }
                let delta = format!(
                    "{}%{}",
                    self.step * n.unsigned_abs(),
                    if n > 0 { '+' } else { '-' }
                );
                let limit = self.max.to_string();
                run("wpctl", &["set-volume", "-l", &limit, target, &delta])
            }
            Backend::App(pattern) => {
                let streams = list_app_streams(pattern)?;
                if streams.is_empty() {
                    log::debug!("volume: no stream for app {pattern:?}");
                }
                for s in streams {
                    let idx = s.index.to_string();
                    if self.unmute_on_change && s.level.muted {
                        run("pactl", &["set-sink-input-mute", &idx, "0"])?;
                    }
                    let target =
                        (s.level.volume + n as f32 * self.step as f32 / 100.0).clamp(0.0, self.max);
                    let raw = ((target * PA_VOLUME_NORM).round() as u32).to_string();
                    run("pactl", &["set-sink-input-volume", &idx, &raw])?;
                }
                Ok(())
            }
        }
    }

    fn toggle_mute(&self) -> Result<()> {
        match &self.backend {
            Backend::Device(target) => run("wpctl", &["set-mute", target, "toggle"]),
            Backend::App(pattern) => {
                for s in list_app_streams(pattern)? {
                    let idx = s.index.to_string();
                    run("pactl", &["set-sink-input-mute", &idx, "toggle"])?;
                }
                Ok(())
            }
        }
    }
}

impl Plugin for Volume {
    fn start(&mut self, ctx: &Ctx) -> Result<()> {
        if !self.display {
            return Ok(());
        }
        if let (IconChoice::FromApp(found), Backend::App(pattern)) = (&mut self.icon, &self.backend)
        {
            *found = appicon::find_matching(pattern).map(icon_file);
            log::info!("volume: icon for app {pattern:?} from desktop files: {found:?}");
        }
        match watch(&self.backend, ctx.waker()) {
            Ok(child) => self.watcher = Some(child),
            Err(e) => log::warn!("volume: no live updates, polling every second: {e:#}"),
        }
        self.refresh(ctx)
    }

    fn handle(&mut self, event: Event, ctx: &Ctx) -> Result<()> {
        match event {
            Event::Press => self.toggle_mute()?,
            Event::Release | Event::Turn(0) | Event::DialsReleased => return Ok(()),
            Event::Turn(n) => self.change(n)?,
        }
        self.refresh(ctx)
    }

    fn tick_every(&self) -> Option<Duration> {
        if !self.display {
            return None;
        }
        Some(if self.watcher.is_some() {
            POLL_WITH_WATCHER
        } else {
            POLL_WITHOUT_WATCHER
        })
    }

    fn tick(&mut self, ctx: &Ctx) -> Result<()> {
        self.refresh(ctx)
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        if let Some(mut child) = self.watcher.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Starts `pactl subscribe` and wakes the plugin on every relevant event.
/// The reader thread ends when pactl dies (killed in `Drop`) or the plugin is gone.
fn watch(backend: &Backend, waker: Waker) -> Result<Child> {
    let mut child = command("pactl")
        .arg("subscribe")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("starting pactl subscribe")?;
    let stdout = child
        .stdout
        .take()
        .context("pactl subscribe has no stdout")?;
    let backend = backend.clone();
    thread::Builder::new()
        .name("volume watcher".into())
        .spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if relevant(&backend, &line) && !waker.wake() {
                    break;
                }
            }
        })?;
    Ok(child)
}

/// Lines look like `Event 'change' on sink-input #123` (forced to English via
/// `LC_ALL=C`). Our own wpctl/pactl calls show up as `client` events, which are
/// ignored, so there is no feedback loop.
fn relevant(backend: &Backend, line: &str) -> bool {
    match backend {
        Backend::App(_) => line.contains(" on sink-input #"),
        // `server` covers a change of default device.
        Backend::Device(_) => {
            line.contains(" on sink #")
                || line.contains(" on source #")
                || line.contains(" on server")
        }
    }
}

/// `PA_VOLUME_NORM`: raw PulseAudio volume for 100%.
const PA_VOLUME_NORM: f32 = 65536.0;

fn nonempty(s: String, what: &str) -> Result<String> {
    if s.trim().is_empty() {
        bail!("volume: empty {what}");
    }
    Ok(s)
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

fn plain_icon(source: Source) -> Icon {
    Icon {
        source,
        color: icons::DEFAULT_COLOR,
        background: icons::DEFAULT_BACKGROUND,
        padding: 0,
    }
}

fn parse_icon_setting(spec: &str) -> Result<IconFile> {
    if let Some(name) = spec.strip_prefix("mdi:") {
        icons::mdi_path(name)?;
        return Ok(IconFile::Mdi(name.into()));
    }
    let path = match spec.strip_prefix("~/") {
        Some(rest) => dirs::home_dir().context("no home directory")?.join(rest),
        None => PathBuf::from(spec),
    };
    if !path.is_absolute() {
        bail!("volume: icon {spec:?} must be \"mdi:<name>\" or an absolute or ~/ path");
    }
    if !path.is_file() {
        bail!("volume: icon file {} not found", path.display());
    }
    Ok(icon_file(path))
}

fn icon_file(path: PathBuf) -> IconFile {
    if path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
    {
        IconFile::Svg(path)
    } else {
        IconFile::Raster(path)
    }
}

/// Audio CLIs with a stable, untranslated output.
fn command(cmd: &str) -> Command {
    let mut c = Command::new(cmd);
    c.env("LC_ALL", "C");
    c
}

fn run(cmd: &str, args: &[&str]) -> Result<()> {
    let status = command(cmd)
        .args(args)
        .stdin(Stdio::null())
        .status()
        .with_context(|| format!("running {cmd}"))?;
    if !status.success() {
        bail!("{cmd} {} exited with {status}", args.join(" "));
    }
    Ok(())
}

fn output(cmd: &str, args: &[&str]) -> Result<String> {
    let out = command(cmd)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running {cmd}"))?;
    if !out.status.success() {
        bail!("{cmd} {} exited with {}", args.join(" "), out.status);
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn read_device_level(target: &str) -> Result<Level> {
    parse_wpctl_level(&output("wpctl", &["get-volume", target])?)
}

/// Parses `Volume: 0.65` / `Volume: 0.65 [MUTED]`.
fn parse_wpctl_level(text: &str) -> Result<Level> {
    let rest = text
        .trim()
        .strip_prefix("Volume:")
        .context("unexpected wpctl output")?;
    let mut parts = rest.split_whitespace();
    let volume = parts.next().context("no volume in wpctl output")?.parse()?;
    let muted = parts.any(|p| p == "[MUTED]");
    Ok(Level { volume, muted })
}

/// One application output stream (a pipewire-pulse "sink input").
#[derive(Debug, Clone, PartialEq)]
struct Stream {
    index: u32,
    level: Level,
    /// Candidate icon names, best first: Flatpak app id, advertised icon, binary.
    icon_names: Vec<String>,
}

#[derive(Deserialize)]
struct SinkInput {
    index: u32,
    mute: bool,
    volume: std::collections::BTreeMap<String, ChannelVolume>,
    properties: std::collections::BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct ChannelVolume {
    value: u32,
}

fn list_app_streams(pattern: &str) -> Result<Vec<Stream>> {
    parse_sink_inputs(
        &output("pactl", &["-f", "json", "list", "sink-inputs"])?,
        pattern,
    )
}

const MATCH_PROPS: &[&str] = &[
    "application.process.binary",
    "pipewire.access.portal.app_id",
    "application.id",
    "application.name",
    "node.name",
];

/// Icon name candidates, best first. The Flatpak app id comes first because
/// sandboxed apps often advertise a wrong icon (Electron's Deezer says "chromium-browser").
const ICON_PROPS: &[&str] = &[
    "pipewire.access.portal.app_id",
    "application.icon-name",
    "application.process.binary",
];

fn parse_sink_inputs(json: &str, pattern: &str) -> Result<Vec<Stream>> {
    let inputs: Vec<SinkInput> = serde_json::from_str(json).context("parsing pactl JSON")?;
    let prop = |i: &SinkInput, k: &str| {
        i.properties
            .get(k)
            .and_then(|v| v.as_str())
            .map(str::to_owned)
    };
    Ok(inputs
        .into_iter()
        .filter(|i| {
            MATCH_PROPS
                .iter()
                .filter_map(|k| prop(i, k))
                .any(|v| v.to_lowercase().contains(pattern))
        })
        .map(|i| {
            let n = i.volume.len().max(1) as f32;
            let volume =
                i.volume.values().map(|c| c.value as f32).sum::<f32>() / n / PA_VOLUME_NORM;
            let icon_names = ICON_PROPS.iter().filter_map(|k| prop(&i, k)).collect();
            Stream {
                index: i.index,
                level: Level {
                    volume,
                    muted: i.mute,
                },
                icon_names,
            }
        })
        .collect())
}

fn icon_size(h: u32) -> u32 {
    (h as f32 * 0.40) as u32
}

/// Icon (or label) on top, big percentage (or MUTE), and a level bar relative
/// to `max`. `level == None` means the app is not playing: greyed out.
fn draw(
    w: u32,
    h: u32,
    label: &str,
    icon: Option<&RgbImage>,
    level: Option<Level>,
    max: f32,
) -> RgbImage {
    const WHITE: Rgb<u8> = Rgb([255, 255, 255]);
    const GREY: Rgb<u8> = Rgb([150, 150, 150]);
    const DIM: Rgb<u8> = Rgb([90, 90, 90]);
    const TRACK: Rgb<u8> = Rgb([50, 50, 50]);
    const ACCENT: Rgb<u8> = Rgb([30, 136, 229]);
    const MUTED: Rgb<u8> = Rgb([229, 57, 53]);

    let mut img = RgbImage::new(w, h);
    let (wf, hf) = (w as f32, h as f32);
    let cx = wf / 2.0;

    let (text_baseline, text_size) = match icon {
        Some(icon) => {
            let mut icon = icon.clone();
            if level.is_none() {
                for px in icon.pixels_mut() {
                    px.0 = px.0.map(|c| (c as f32 * 0.35) as u8);
                }
            }
            let x = w.saturating_sub(icon.width()) / 2;
            imageops::replace(&mut img, &icon, x as i64, (hf * 0.04) as i64);
            (hf * 0.73, hf * 0.27)
        }
        None => {
            draw_text_centered(&mut img, label, cx, hf * 0.22, hf * 0.17, GREY);
            (hf * 0.66, hf * 0.36)
        }
    };
    let (text, color) = match level {
        None => ("—".to_owned(), DIM),
        Some(l) if l.muted => ("MUTE".to_owned(), MUTED),
        Some(l) => (format!("{}%", (l.volume * 100.0).round() as u32), WHITE),
    };
    draw_text_centered(&mut img, &text, cx, text_baseline, text_size, color);

    let margin = (wf * 0.09) as u32;
    let (bar_y, bar_h) = ((hf * 0.80) as u32, ((hf * 0.08) as u32).max(4));
    let bar_w = w - 2 * margin;
    fill_rect(&mut img, margin, bar_y, bar_w, bar_h, TRACK);
    if let Some(l) = level {
        let filled = ((l.volume / max).clamp(0.0, 1.0) * bar_w as f32).round() as u32;
        let color = if l.muted { GREY } else { ACCENT };
        fill_rect(&mut img, margin, bar_y, filled, bar_h, color);
    }
    img
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> toml::Table {
        toml::from_str(text).unwrap()
    }

    #[test]
    fn settings_validation() {
        let ok = |t: &str| Volume::new(table(t), ControlKind::Dial).is_ok();
        assert!(ok(""));
        assert!(ok("step = 2\nmax = 1.2\nlabel = \"Son\""));
        assert!(ok("app = \"deezer\""));
        assert!(ok("app = \"deezer\"\nicon = \"mdi:music\""));
        assert!(!ok("step = 0"));
        assert!(!ok("max = 3.0"));
        assert!(!ok("stepp = 2"));
        assert!(!ok("app = \"deezer\"\ntarget = \"@DEFAULT_AUDIO_SINK@\""));
        assert!(!ok("app = \"\""));
        assert!(!ok("player = \"deezer\""));
        assert!(!ok("icon = \"mdi:no-such-icon-xyz\""));
        assert!(!ok("icon = \"relative.svg\""));
    }

    #[test]
    fn filters_subscribe_events() {
        let app = Backend::App("deezer".into());
        let dev = Backend::Device("@DEFAULT_AUDIO_SINK@".into());
        assert!(relevant(&app, "Event 'change' on sink-input #117"));
        assert!(relevant(&app, "Event 'remove' on sink-input #117"));
        assert!(!relevant(&app, "Event 'change' on sink #56"));
        assert!(!relevant(&app, "Event 'new' on client #11850"));
        assert!(relevant(&dev, "Event 'change' on sink #56"));
        assert!(relevant(&dev, "Event 'change' on server #-1"));
        assert!(!relevant(&dev, "Event 'change' on sink-input #117"));
        assert!(!relevant(&dev, "Event 'remove' on client #11850"));
    }

    #[test]
    fn parses_wpctl_output() {
        let level = |v, m| Level {
            volume: v,
            muted: m,
        };
        assert_eq!(
            parse_wpctl_level("Volume: 0.65\n").unwrap(),
            level(0.65, false)
        );
        assert_eq!(
            parse_wpctl_level("Volume: 0.40 [MUTED]\n").unwrap(),
            level(0.40, true)
        );
        assert!(parse_wpctl_level("garbage").is_err());
    }

    #[test]
    fn parses_and_filters_sink_inputs() {
        let json = r#"[
          {"index": 102, "mute": false,
           "volume": {"front-left": {"value": 65536}, "front-right": {"value": 65536}},
           "properties": {"application.name": "PianoGlow.bin", "application.process.binary": "PianoGlow.bin"}},
          {"index": 117, "mute": true,
           "volume": {"front-left": {"value": 32768}, "front-right": {"value": 32768}},
           "properties": {"application.name": "Chromium", "application.process.binary": "deezer-desktop",
                          "application.icon-name": "chromium-browser",
                          "pipewire.access.portal.app_id": "dev.aunetx.deezer", "object.serial": 42}}
        ]"#;
        let streams = parse_sink_inputs(json, "deezer").unwrap();
        assert_eq!(streams.len(), 1);
        assert_eq!(streams[0].index, 117);
        assert_eq!(
            streams[0].level,
            Level {
                volume: 0.5,
                muted: true
            }
        );
        assert_eq!(
            streams[0].icon_names,
            ["dev.aunetx.deezer", "chromium-browser", "deezer-desktop"]
        );
        assert!(parse_sink_inputs(json, "spotify").unwrap().is_empty());
    }

    #[test]
    fn draws_all_states() {
        let icon = RgbImage::from_pixel(51, 51, Rgb([200, 0, 200]));
        let playing_level = Some(Level {
            volume: 0.5,
            muted: false,
        });
        for (w, h) in [(200, 128), (112, 112)] {
            let playing = draw(w, h, "Volume", None, playing_level, 1.0);
            assert_eq!((playing.width(), playing.height()), (w, h));
            assert!(playing.pixels().any(|p| *p == Rgb([30, 136, 229])));
            let absent = draw(w, h, "Volume", Some(&icon), None, 1.0);
            assert!(!absent.pixels().any(|p| *p == Rgb([30, 136, 229])));
            // RUSTYDECK_PREVIEW=dir writes the renders out for a visual check.
            if let Some(dir) = std::env::var_os("RUSTYDECK_PREVIEW") {
                let dir = PathBuf::from(dir);
                playing
                    .save(dir.join(format!("volume-{w}x{h}.png")))
                    .unwrap();
                absent
                    .save(dir.join(format!("volume-{w}x{h}-absent.png")))
                    .unwrap();
            }
        }
    }
}
