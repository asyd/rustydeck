//! `command` plugin: runs a shell command periodically and shows the first line
//! of its output under an icon (a counter, a status, a short value).
//!
//! ```toml
//! settings = {
//!   command = "…",          # run through `sh -c`; first line of stdout is shown
//!   interval = 30,          # seconds between runs, default 30
//!   icon = "mdi:gitlab",    # "mdi:<name>" or an absolute/~ .svg path, optional
//!   color = "#fc6d26",      # icon colour, default white
//!   press = "xdg-open …",   # shell command run on press, optional
//!   timeout = 10,           # seconds before the command is killed, default 10
//! }
//! ```
//!
//! A failing command (non-zero exit, timeout) shows "?" and its stderr is logged.
//! The command is run in the plugin's own worker, so a slow one never blocks
//! other controls; pressing triggers `press` and then an immediate refresh.

use std::{
    io::Read,
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use image::{Rgb, RgbImage, imageops};
use serde::Deserialize;

use super::{ControlKind, Ctx, Event, Plugin};
use crate::{
    actions,
    config::Action,
    icons::{self, Icon, Source},
    render::{draw_text_centered, text_width},
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    command: String,
    #[serde(default = "default_interval")]
    interval: u64,
    icon: Option<String>,
    color: Option<String>,
    press: Option<String>,
    #[serde(default = "default_timeout")]
    timeout: u64,
}

fn default_interval() -> u64 {
    30
}

fn default_timeout() -> u64 {
    10
}

/// What the key shows below the icon.
#[derive(Debug, Clone, PartialEq)]
enum Value {
    Pending,
    Text(String),
    Failed,
}

pub struct CommandPlugin {
    command: String,
    interval: Duration,
    timeout: Duration,
    icon: Option<Icon>,
    press: Option<String>,
    /// Rendered icon, cached for the surface size.
    icon_img: Option<RgbImage>,
    shown: Option<Value>,
    last_error: String,
}

impl CommandPlugin {
    pub fn new(settings: toml::Table, _kind: ControlKind) -> Result<Self> {
        let s: Settings = settings.try_into().context("command settings")?;
        if s.command.trim().is_empty() {
            bail!("command: `command` is empty");
        }
        if !(1..=86400).contains(&s.interval) {
            bail!(
                "command: interval must be 1..=86400 seconds, got {}",
                s.interval
            );
        }
        if !(1..=600).contains(&s.timeout) {
            bail!(
                "command: timeout must be 1..=600 seconds, got {}",
                s.timeout
            );
        }
        let color = s
            .color
            .as_deref()
            .map(icons::parse_color)
            .transpose()?
            .unwrap_or(icons::DEFAULT_COLOR);
        let icon = s
            .icon
            .map(|spec| -> Result<Icon> {
                let source = match spec.strip_prefix("mdi:") {
                    Some(name) => {
                        icons::mdi_path(name)?; // validate now
                        Source::Mdi(name.into())
                    }
                    None if spec.ends_with(".svg") => Source::Svg(expand(&spec)?),
                    None => {
                        bail!("command: icon {spec:?}: expected \"mdi:<name>\" or an .svg path")
                    }
                };
                Ok(Icon {
                    source,
                    color,
                    background: Rgb([0, 0, 0]),
                    padding: 0,
                })
            })
            .transpose()?;
        let press = s.press.filter(|p| !p.trim().is_empty());
        Ok(Self {
            command: s.command,
            interval: Duration::from_secs(s.interval),
            timeout: Duration::from_secs(s.timeout),
            icon,
            press,
            icon_img: None,
            shown: None,
            last_error: String::new(),
        })
    }

    fn show(&mut self, value: Value, ctx: &Ctx) -> Result<()> {
        if self.shown.as_ref() == Some(&value) {
            return Ok(());
        }
        let (w, h) = ctx.size();
        if self.icon_img.is_none()
            && let Some(icon) = &self.icon
        {
            let size = (h as f32 * 0.46) as u32;
            self.icon_img = Some(icons::render(icon, size, size)?);
        }
        ctx.set_image(Some(draw(w, h, self.icon_img.as_ref(), &value)))?;
        self.shown = Some(value);
        Ok(())
    }

    fn refresh(&mut self, ctx: &Ctx) -> Result<()> {
        let value = match run(&self.command, self.timeout) {
            Ok(text) => {
                self.last_error.clear();
                Value::Text(text)
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if msg != self.last_error {
                    log::warn!("command {:?}: {msg}", self.command);
                    self.last_error = msg;
                }
                Value::Failed
            }
        };
        self.show(value, ctx)
    }
}

impl Plugin for CommandPlugin {
    fn start(&mut self, ctx: &Ctx) -> Result<()> {
        self.show(Value::Pending, ctx)?;
        self.refresh(ctx)
    }

    fn handle(&mut self, event: Event, ctx: &Ctx) -> Result<()> {
        if event == Event::Press {
            if let Some(press) = &self.press {
                actions::spawn("press".into(), Action::Shell(press.clone()));
            }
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

fn expand(spec: &str) -> Result<PathBuf> {
    let path = PathBuf::from(spec);
    if let Ok(rest) = path.strip_prefix("~") {
        return Ok(dirs::home_dir().context("no home directory")?.join(rest));
    }
    if path.is_relative() {
        bail!("command: icon path {spec:?} must be absolute or start with ~");
    }
    Ok(path)
}

/// Runs `cmd` through `sh -c`, returning the first non-empty line of stdout.
fn run(cmd: &str, timeout: Duration) -> Result<String> {
    let mut child = Command::new("sh")
        .args(["-c", cmd])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting sh")?;
    // Drain the pipes on threads so a chatty command cannot block on a full pipe.
    let mut stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let out = thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let err = thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("timed out after {}s", timeout.as_secs());
        }
        thread::sleep(Duration::from_millis(50));
    };
    let out = out.join().unwrap_or_default();
    let err = err.join().unwrap_or_default();
    if !status.success() {
        let err = err.trim();
        bail!("{status}{}{err}", if err.is_empty() { "" } else { ": " });
    }
    Ok(out
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_owned())
}

/// Icon on top, the value in big underneath.
fn draw(w: u32, h: u32, icon: Option<&RgbImage>, value: &Value) -> RgbImage {
    const WHITE: Rgb<u8> = Rgb([255, 255, 255]);
    const DIM: Rgb<u8> = Rgb([110, 110, 110]);
    const ERROR: Rgb<u8> = Rgb([229, 57, 53]);

    let mut img = RgbImage::new(w, h);
    let (wf, hf) = (w as f32, h as f32);
    let (text, color) = match value {
        Value::Pending => ("…", DIM),
        Value::Text(t) => (t.as_str(), WHITE),
        Value::Failed => ("?", ERROR),
    };
    let (baseline, mut size) = match icon {
        Some(icon) => {
            let x = w.saturating_sub(icon.width()) / 2;
            imageops::replace(&mut img, icon, x as i64, (hf * 0.07) as i64);
            (hf * 0.88, hf * 0.32)
        }
        None => (hf * 0.64, hf * 0.40),
    };
    let width = text_width(text, size);
    if width > wf * 0.92 {
        size *= wf * 0.92 / width;
    }
    draw_text_centered(&mut img, text, wf / 2.0, baseline, size, color);
    img
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new(t: &str) -> Result<CommandPlugin> {
        CommandPlugin::new(toml::from_str(t).unwrap(), ControlKind::Key)
    }

    #[test]
    fn settings_validation() {
        assert!(new("command = \"echo 1\"").is_ok());
        assert!(
            new("command = \"echo 1\"\ninterval = 5\nicon = \"mdi:gitlab\"\ncolor = \"#fc6d26\"\npress = \"true\"").is_ok()
        );
        assert!(new("").is_err());
        assert!(new("command = \" \"").is_err());
        assert!(new("command = \"x\"\ninterval = 0").is_err());
        assert!(new("command = \"x\"\nicon = \"mdi:no-such-icon-xyz\"").is_err());
        assert!(new("command = \"x\"\nicon = \"rel.svg\"").is_err());
        assert!(new("command = \"x\"\nrefresh = 1").is_err());
    }

    #[test]
    fn runs_commands() {
        let t = Duration::from_secs(5);
        assert_eq!(run("printf '\\n  42 \\nrest'", t).unwrap(), "42");
        assert_eq!(run("true", t).unwrap(), "");
        let e = run("echo oops >&2; exit 3", t).unwrap_err().to_string();
        assert!(e.contains("oops"), "{e}");
        assert!(run("sleep 5", Duration::from_secs(1)).is_err());
    }

    #[test]
    fn draws_values() {
        for v in [Value::Pending, Value::Text("111".into()), Value::Failed] {
            let img = draw(112, 112, None, &v);
            assert!(img.pixels().any(|p| p[0] > 100), "{v:?}");
        }
    }
}
