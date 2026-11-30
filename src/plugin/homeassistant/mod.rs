//! `homeassistant` plugin: shows a Home Assistant entity live and acts on it.
//!
//! ```toml
//! settings = {
//!   entity = "light.living_room",      # required
//!   press = "light.toggle",      # service called on press (key, or dial push), or "none";
//!                                # default per domain, see below
//!   data = { transition = 1 },   # extra service data for `press`, optional
//!   step = 5,                    # dial: change per detent, in the entity's unit (% for
//!                                # lights, volume, covers and fans; degrees for climate);
//!                                # default per domain
//!   label = "Living room",             # default: the entity's friendly name
//!   icon = "mdi:lamp",           # "mdi:<name>" or an absolute/~ .svg path; default: the
//!                                # entity's own icon, else one per domain
//!   color = "#ffc107",           # icon colour while the entity is on/active (default amber)
//!   attribute = "temperature",   # show this attribute instead of the state, optional
//!   period = "day",              # show a statistic instead of the state, like the
//!                                # Lovelace statistic card: "day"/"week"/"month"/"year"
//!                                # (current), { calendar = "day", offset = -1 }, or a
//!                                # sliding window "24h"; see [`period`]
//!   stat = "change",             # with `period`: change (default), mean, min, max
//!   unit = "€",                  # unit shown, default: the entity's
//!   precision = 2,               # decimals; default 2 for currencies, else 0 or 1
//!   edit_dials = true,           # lights on a key: long press lends the dials (default true)
//!   edit_timeout = 10,           # seconds without using the dials before they go back
//! }
//! ```
//!
//! Lights (on a key, when dimmable): a short press runs `press` on release, a
//! long press lends the four dials to the light (brightness, white temperature,
//! hue, saturation, see [`light`]) until the key is pressed again or the dials
//! sit unused for `edit_timeout` seconds. The key is framed meanwhile.
//!
//! Default press per domain: toggle for light, switch, fan, cover, input_boolean,
//! automation, siren and humidifier; play/pause for media_player; turn_on for scene
//! and script; press for button and input_button; lock/unlock for lock.
//!
//! Turning a dial sets, per domain: light brightness, media_player volume, cover
//! position, fan speed, climate target temperature, number/input_number value.
//! The new value is computed from the current state and sent as an absolute value.
//! Detents that come before Home Assistant confirms build on the value just sent,
//! which is also shown right away.
//!
//! The display follows the entity live (see [`crate::hass`] for the connection
//! and the credentials): the icon is coloured while the entity is on, grey when
//! off, dimmed when unavailable or offline (`?` in red when the connection fails).

mod light;
mod period;

use std::{
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use image::{Rgb, RgbImage, imageops};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{ControlKind, Ctx, Event, Plugin, Request};
use crate::{
    hass::{self, Client, EntityState, ServiceCall, View},
    icons::{self, Icon, Source},
    render::{draw_text_centered, fill_rect, text_width},
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    entity: String,
    press: Option<String>,
    data: Option<toml::Table>,
    step: Option<f64>,
    #[serde(alias = "name")]
    label: Option<String>,
    icon: Option<String>,
    color: Option<String>,
    attribute: Option<String>,
    period: Option<period::RawPeriod>,
    #[serde(alias = "stat_type")]
    stat: Option<String>,
    unit: Option<String>,
    precision: Option<usize>,
    #[serde(default = "yes")]
    edit_dials: bool,
    #[serde(default = "default_edit_timeout")]
    edit_timeout: u64,
}

fn yes() -> bool {
    true
}

fn default_edit_timeout() -> u64 {
    10
}

#[derive(Debug, Clone, PartialEq)]
enum Press {
    Default,
    Nothing,
    Service { domain: String, service: String },
}

/// How long a value sent by a turn stays the reference for the next detents.
const PENDING_FOR: Duration = Duration::from_secs(2);
/// Safety-net redraw, and retry while credentials are missing.
const TICK: Duration = Duration::from_secs(30);
/// Held this long, a key lends the dials to its light.
const LONG_PRESS: Duration = Duration::from_millis(500);

const WHITE: Rgb<u8> = Rgb([255, 255, 255]);
const GREY: Rgb<u8> = Rgb([150, 150, 150]);
const DIM: Rgb<u8> = Rgb([90, 90, 90]);
const TRACK: Rgb<u8> = Rgb([50, 50, 50]);
const ERROR: Rgb<u8> = Rgb([229, 57, 53]);
const AMBER: Rgb<u8> = Rgb([255, 193, 7]);

pub struct HomeAssistant {
    entity: String,
    domain: String,
    press: Press,
    data: Map<String, Value>,
    step: Option<f64>,
    label: Option<String>,
    icon: Option<Source>,
    color: Rgb<u8>,
    attribute: Option<String>,
    period: Option<period::Period>,
    unit: Option<String>,
    precision: Option<usize>,
    client: Option<&'static Client>,
    client_error: Option<String>,
    /// Value sent by the last turn, and when.
    pending: Option<(f64, Instant)>,
    /// White rendering of the last icon drawn, with its source and size.
    icon_cache: Option<(Source, u32, RgbImage)>,
    shown: Option<Look>,
    kind: ControlKind,
    edit_dials: bool,
    edit_timeout: Duration,
    /// When the key went down, while it is held and the press may become long.
    pressed_at: Option<Instant>,
    /// The current press already counted as long.
    long_fired: bool,
    /// The dials are lent to this light.
    editing: bool,
}

impl HomeAssistant {
    pub fn new(settings: toml::Table, kind: ControlKind) -> Result<Self> {
        let s: Settings = settings.try_into().context("homeassistant settings")?;
        let domain = match s.entity.split_once('.') {
            Some((d, o)) if ident(d) && ident(o) => d.to_owned(),
            _ => bail!(
                "homeassistant: entity {:?}: expected \"domain.object_id\" (e.g. light.living_room)",
                s.entity
            ),
        };
        let press = match s.press.as_deref() {
            None => Press::Default,
            Some("none") => Press::Nothing,
            Some(p) => match p.split_once('.') {
                Some((d, sv)) if ident(d) && ident(sv) => Press::Service {
                    domain: d.into(),
                    service: sv.into(),
                },
                _ => bail!("homeassistant: press {p:?}: expected \"domain.service\" or \"none\""),
            },
        };
        let data = match s.data {
            None => Map::new(),
            Some(t) => match serde_json::to_value(t).context("homeassistant: data")? {
                Value::Object(m) => m,
                _ => unreachable!("a TOML table serializes to an object"),
            },
        };
        if let Some(step) = s.step
            && !(step.is_finite() && step > 0.0)
        {
            bail!("homeassistant: step must be > 0, got {step}");
        }
        if !(1..=300).contains(&s.edit_timeout) {
            bail!(
                "homeassistant: edit_timeout must be 1..=300 seconds, got {}",
                s.edit_timeout
            );
        }
        let period = match (&s.period, s.stat.as_deref()) {
            (None, None) => None,
            (None, Some(_)) => bail!("homeassistant: `stat` needs a `period`"),
            (Some(_), _) if s.attribute.is_some() => {
                bail!("homeassistant: `period` and `attribute` cannot be combined")
            }
            (Some(raw), stat) => Some(period::Period::new(
                period::Window::parse(raw)?,
                period::Stat::parse(stat.unwrap_or("change"))?,
            )),
        };
        if s.precision.is_some_and(|p| p > 6) {
            bail!("homeassistant: precision must be 0..=6");
        }
        let icon = s.icon.as_deref().map(parse_icon).transpose()?;
        let color = s
            .color
            .as_deref()
            .map(icons::parse_color)
            .transpose()?
            .unwrap_or(AMBER);
        Ok(Self {
            entity: s.entity,
            domain,
            press,
            data,
            step: s.step,
            label: s.label.filter(|l| !l.trim().is_empty()),
            icon,
            color,
            attribute: s.attribute,
            period,
            unit: s.unit,
            precision: s.precision,
            client: None,
            client_error: None,
            pending: None,
            icon_cache: None,
            shown: None,
            kind,
            edit_dials: s.edit_dials,
            edit_timeout: Duration::from_secs(s.edit_timeout),
            pressed_at: None,
            long_fired: false,
            editing: false,
        })
    }

    /// Whether a long press on this control lends the dials to the entity.
    fn has_edit_mode(&self, st: &EntityState) -> bool {
        self.edit_dials
            && self.kind == ControlKind::Key
            && self.domain == "light"
            && light::editable(st)
    }

    /// Runs on every wake: turns a press held long enough into the edit mode.
    fn check_long_press(&mut self, ctx: &Ctx) {
        let held = self.pressed_at.is_some_and(|at| at.elapsed() >= LONG_PRESS);
        if !held || self.long_fired || self.editing {
            return;
        }
        self.long_fired = true;
        let Some(client) = self.client else {
            return;
        };
        let View::Entity(st) = client.view(&self.entity) else {
            return;
        };
        let plugins = light::dial_plugins(client, &self.entity, &st, self.step);
        ctx.request(Request::TakeDials {
            plugins,
            idle: self.edit_timeout,
        });
        self.editing = true;
    }

    /// The shared client, started on first use; watches our entity once.
    fn connect(&mut self, ctx: &Ctx) -> Option<&'static Client> {
        if self.client.is_none() {
            match hass::shared() {
                Ok(client) => {
                    let waker = ctx.waker();
                    client.watch(&self.entity, move || waker.wake());
                    self.client = Some(client);
                    self.client_error = None;
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    if self.client_error.as_ref() != Some(&msg) {
                        log::error!("homeassistant: {msg}");
                    }
                    self.client_error = Some(msg);
                }
            }
        }
        self.client
    }

    fn pending_value(&self) -> Option<f64> {
        self.pending
            .filter(|(_, at)| at.elapsed() < PENDING_FOR)
            .map(|(v, _)| v)
    }

    fn press_call(&self, st: &EntityState) -> Option<ServiceCall> {
        let (domain, service) = match &self.press {
            Press::Nothing => return None,
            Press::Service { domain, service } => (domain.clone(), service.clone()),
            Press::Default => {
                let service = match self.domain.as_str() {
                    "light" | "switch" | "fan" | "cover" | "input_boolean" | "automation"
                    | "siren" | "humidifier" => "toggle",
                    "media_player" => "media_play_pause",
                    "scene" | "script" => "turn_on",
                    "button" | "input_button" => "press",
                    "lock" if st.state == "locked" => "unlock",
                    "lock" => "lock",
                    _ => {
                        log::info!(
                            "homeassistant: {}: no default press for this domain, set `press`",
                            self.entity
                        );
                        return None;
                    }
                };
                (self.domain.clone(), service.to_owned())
            }
        };
        Some(ServiceCall {
            domain,
            service,
            entity_id: self.entity.clone(),
            data: self.data.clone(),
        })
    }

    fn turn(&mut self, client: &Client, st: &EntityState, n: i32) {
        let Some(mut knob) = knob(&self.domain, st) else {
            log::debug!("homeassistant: {}: nothing to turn", self.entity);
            return;
        };
        if let Some(step) = self.step {
            knob.step = step;
        }
        let base = self.pending_value().unwrap_or(knob.value);
        let target = knob.snap(base + knob.step * n as f64);
        if (target - base).abs() < 1e-9 {
            return;
        }
        client.call(turn_call(&self.domain, &self.entity, target));
        self.pending = Some((target, Instant::now()));
    }

    fn label(&self, st: Option<&EntityState>) -> String {
        self.label
            .clone()
            .or_else(|| st.and_then(|s| s.attr_str("friendly_name")).map(Into::into))
            .unwrap_or_else(|| {
                let object = self.entity.split_once('.').map_or("", |(_, o)| o);
                humanize(object)
            })
    }

    /// Configured icon, else the entity's own `mdi:` icon, else one per domain.
    fn icon_for(&self, st: Option<&EntityState>) -> Source {
        if let Some(icon) = &self.icon {
            return icon.clone();
        }
        let own = st
            .and_then(|s| s.attr_str("icon"))
            .and_then(|i| i.strip_prefix("mdi:"))
            .filter(|name| icons::mdi_path(name).is_ok());
        Source::Mdi(own.unwrap_or_else(|| default_icon(&self.domain, st)).into())
    }

    fn look(&self, view: Option<View>) -> Look {
        let st = match &view {
            Some(View::Entity(st)) => Some(st),
            _ => None,
        };
        let label = self.label(st);
        let top = Top::Icon(self.icon_for(st));
        let offline = |main: &str, color| Look {
            top: top.clone(),
            tint: Tint::Dim,
            main: main.into(),
            main_color: color,
            sub: Some(label.clone()),
            level: None,
            editing: false,
        };
        let st = match view {
            None if self.client_error.is_some() => return offline("?", ERROR),
            Some(View::Offline(Some(_))) => return offline("?", ERROR),
            None | Some(View::Offline(None)) | Some(View::Missing) => return offline("…", DIM),
            Some(View::Entity(st)) => st,
        };
        if let Some(period) = &self.period {
            let main = match period.value() {
                None => "…".into(),
                Some(None) => "—".into(),
                Some(Some(v)) => {
                    let unit = self
                        .unit
                        .as_deref()
                        .or_else(|| st.attr_str("unit_of_measurement"));
                    let precision = self.precision.or(match unit {
                        Some("€" | "$" | "£" | "EUR" | "USD" | "GBP" | "CHF") => Some(2),
                        _ => None,
                    });
                    let value = match precision {
                        Some(p) => format!("{v:.p$}"),
                        None => format_number(v),
                    };
                    with_unit(value, unit)
                }
            };
            return Look {
                top,
                tint: if main == "…" || main == "—" {
                    Tint::Dim
                } else {
                    Tint::Color
                },
                main,
                main_color: WHITE,
                sub: Some(format!("{label} · {}", period.tag())),
                level: None,
                editing: false,
            };
        }
        if matches!(st.state.as_str(), "unavailable" | "unknown") {
            return offline("—", DIM);
        }
        let stateless = matches!(self.domain.as_str(), "scene" | "button" | "input_button");
        let tint = if stateless || is_active(&st.state) {
            Tint::Color
        } else {
            Tint::Grey
        };
        let base = Look {
            top,
            tint,
            main: String::new(),
            main_color: WHITE,
            sub: None,
            level: None,
            editing: false,
        };
        if let Some(attr) = &self.attribute {
            let main = st
                .attributes
                .get(attr)
                .map_or_else(|| "—".into(), format_json);
            return Look {
                main,
                sub: Some(label),
                ..base
            };
        }
        if let Some(mut knob) = knob(&self.domain, &st) {
            if let Some(v) = self.pending_value() {
                knob.value = v;
            }
            let off = matches!(self.domain.as_str(), "light" | "fan") && knob.value <= 0.0;
            return Look {
                // An explicit label names the control better than a generic icon.
                top: match &self.label {
                    Some(l) if self.icon.is_none() => Top::Text(l.clone()),
                    _ => base.top.clone(),
                },
                main: if off { "Off".into() } else { knob.format(&st) },
                main_color: if off { GREY } else { WHITE },
                level: Some(knob.fraction()),
                ..base
            };
        }
        if stateless || is_binary(&st.state) {
            return Look {
                main: label,
                ..base
            };
        }
        Look {
            main: format_state(&st),
            sub: Some(label),
            ..base
        }
    }

    fn refresh(&mut self, ctx: &Ctx) -> Result<()> {
        if let (Some(period), Some(client)) = (&mut self.period, self.client) {
            period.update(client, &self.entity, ctx);
        }
        let view = self.client.map(|c| c.view(&self.entity));
        let mut look = self.look(view);
        look.editing = self.editing;
        if self.shown.as_ref() == Some(&look) {
            return Ok(());
        }
        let (w, h) = ctx.size();
        let icon = match &look.top {
            Top::Icon(source) => self.icon_image(source, (h as f32 * 0.40) as u32),
            Top::Text(_) => None,
        };
        ctx.set_image(Some(draw(w, h, icon.as_ref(), &look, self.color)))?;
        self.shown = Some(look);
        Ok(())
    }

    fn icon_image(&mut self, source: &Source, size: u32) -> Option<RgbImage> {
        if let Some((s, sz, img)) = &self.icon_cache
            && s == source
            && *sz == size
        {
            return Some(img.clone());
        }
        let icon = Icon {
            source: source.clone(),
            color: WHITE,
            background: icons::DEFAULT_BACKGROUND,
            padding: 0,
        };
        match icons::render(&icon, size, size) {
            Ok(img) => {
                self.icon_cache = Some((source.clone(), size, img.clone()));
                Some(img)
            }
            Err(e) => {
                log::warn!("homeassistant: icon: {e:#}");
                None
            }
        }
    }
}

impl Plugin for HomeAssistant {
    fn start(&mut self, ctx: &Ctx) -> Result<()> {
        self.connect(ctx);
        self.refresh(ctx)
    }

    fn handle(&mut self, event: Event, ctx: &Ctx) -> Result<()> {
        match event {
            Event::DialsReleased => {
                self.editing = false;
                return self.refresh(ctx);
            }
            // A pending press (see below) is decided on release: short = the
            // press action, or leaving the edit mode; long = already handled.
            Event::Release => {
                if self.pressed_at.take().is_none() || self.long_fired {
                    return Ok(());
                }
                if self.editing {
                    ctx.request(Request::ReleaseDials);
                    return Ok(());
                }
            }
            _ => {}
        }
        let Some(client) = self.connect(ctx) else {
            return Ok(());
        };
        let View::Entity(st) = client.view(&self.entity) else {
            log::info!(
                "homeassistant: {} not available, ignoring {event:?}",
                self.entity
            );
            return Ok(());
        };
        match event {
            // Keys with an edit mode wait for the release, or for LONG_PRESS.
            Event::Press if self.editing || self.has_edit_mode(&st) => {
                self.pressed_at = Some(Instant::now());
                self.long_fired = false;
                let waker = ctx.waker();
                thread::spawn(move || {
                    thread::sleep(LONG_PRESS);
                    waker.wake();
                });
                return Ok(());
            }
            Event::Press | Event::Release => {
                if let Some(call) = self.press_call(&st) {
                    client.call(call);
                }
            }
            Event::Turn(n) if n != 0 => self.turn(client, &st, n),
            _ => return Ok(()),
        }
        self.refresh(ctx)
    }

    fn tick_every(&self) -> Option<Duration> {
        Some(TICK)
    }

    fn tick(&mut self, ctx: &Ctx) -> Result<()> {
        self.connect(ctx);
        self.check_long_press(ctx);
        self.refresh(ctx)
    }
}

/// Lowercase letters, digits and `_`, as in entity and service names.
fn ident(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

fn parse_icon(spec: &str) -> Result<Source> {
    if let Some(name) = spec.strip_prefix("mdi:") {
        icons::mdi_path(name)?;
        return Ok(Source::Mdi(name.into()));
    }
    if !spec.ends_with(".svg") {
        bail!("homeassistant: icon {spec:?}: expected \"mdi:<name>\" or an .svg path");
    }
    let path = PathBuf::from(spec);
    if let Ok(rest) = path.strip_prefix("~") {
        return Ok(Source::Svg(
            dirs::home_dir().context("no home directory")?.join(rest),
        ));
    }
    if path.is_relative() {
        bail!("homeassistant: icon path {spec:?} must be absolute or start with ~");
    }
    Ok(Source::Svg(path))
}

/// A value a dial can turn.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Knob {
    value: f64,
    min: f64,
    max: f64,
    step: f64,
    unit: Unit,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Unit {
    Percent,
    Degrees,
    /// The entity's `unit_of_measurement`, if any.
    Own,
}

impl Knob {
    /// Rounds `v` to the step grid (from `min`) and clamps it to the range.
    fn snap(&self, v: f64) -> f64 {
        let snapped = self.min + ((v - self.min) / self.step).round() * self.step;
        snapped.clamp(self.min, self.max)
    }

    fn fraction(&self) -> f64 {
        if self.max > self.min {
            ((self.value - self.min) / (self.max - self.min)).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    fn format(&self, st: &EntityState) -> String {
        match self.unit {
            Unit::Percent => format!("{}%", self.value.round()),
            Unit::Degrees => format!("{}°", format_number(self.value)),
            Unit::Own => with_unit(
                format_number(self.value),
                st.attr_str("unit_of_measurement"),
            ),
        }
    }
}

fn knob(domain: &str, st: &EntityState) -> Option<Knob> {
    let on = st.state == "on";
    let percent = |value| Knob {
        value,
        min: 0.0,
        max: 100.0,
        step: 5.0,
        unit: Unit::Percent,
    };
    Some(match domain {
        "light" => {
            // A light that can only switch on and off has no brightness to turn.
            let modes = st.attributes.get("supported_color_modes")?.as_array()?;
            if modes.iter().all(|m| m == "onoff") {
                return None;
            }
            let brightness = st.attr_f64("brightness").unwrap_or(255.0);
            percent(if on { brightness / 255.0 * 100.0 } else { 0.0 })
        }
        "media_player" => Knob {
            step: 2.0,
            ..percent(st.attr_f64("volume_level")? * 100.0)
        },
        "cover" => percent(st.attr_f64("current_position")?),
        "fan" => {
            st.attributes.get("percentage")?;
            Knob {
                step: st.attr_f64("percentage_step").unwrap_or(10.0),
                ..percent(if on {
                    st.attr_f64("percentage").unwrap_or(0.0)
                } else {
                    0.0
                })
            }
        }
        "climate" => Knob {
            value: st.attr_f64("temperature")?,
            min: st.attr_f64("min_temp").unwrap_or(7.0),
            max: st.attr_f64("max_temp").unwrap_or(35.0),
            step: st.attr_f64("target_temp_step").unwrap_or(0.5),
            unit: Unit::Degrees,
        },
        "number" | "input_number" => Knob {
            value: st.state.parse().ok()?,
            min: st.attr_f64("min")?,
            max: st.attr_f64("max")?,
            step: st.attr_f64("step").filter(|s| *s > 0.0).unwrap_or(1.0),
            unit: Unit::Own,
        },
        _ => return None,
    })
}

fn turn_call(domain: &str, entity: &str, value: f64) -> ServiceCall {
    let (service, data) = match domain {
        // brightness_pct 0 turns the light off.
        "light" => ("turn_on", json!({"brightness_pct": value.round()})),
        "media_player" => ("volume_set", json!({"volume_level": value / 100.0})),
        "cover" => ("set_cover_position", json!({"position": value.round()})),
        "fan" => ("set_percentage", json!({"percentage": value.round()})),
        "climate" => ("set_temperature", json!({"temperature": value})),
        _ => ("set_value", json!({"value": value})),
    };
    let Value::Object(data) = data else {
        unreachable!()
    };
    ServiceCall {
        domain: domain.into(),
        service: service.into(),
        entity_id: entity.into(),
        data,
    }
}

fn is_active(state: &str) -> bool {
    !matches!(
        state,
        "off"
            | "closed"
            | "locked"
            | "idle"
            | "paused"
            | "standby"
            | "not_home"
            | "unavailable"
            | "unknown"
            | ""
    )
}

/// States that the icon's colour already tells: the key shows the label instead.
fn is_binary(state: &str) -> bool {
    matches!(
        state,
        "on" | "off"
            | "open"
            | "opening"
            | "closed"
            | "closing"
            | "locked"
            | "unlocked"
            | "locking"
            | "unlocking"
            | "jammed"
    )
}

fn default_icon(domain: &str, st: Option<&EntityState>) -> &'static str {
    let active = st.is_none_or(|s| is_active(&s.state));
    let pick = |on, off| if active { on } else { off };
    let class = st.and_then(|s| s.attr_str("device_class")).unwrap_or("");
    match domain {
        "light" => pick("lightbulb", "lightbulb-outline"),
        "switch" | "input_boolean" => pick("toggle-switch", "toggle-switch-off-outline"),
        "fan" => pick("fan", "fan-off"),
        "cover" => pick("window-shutter-open", "window-shutter"),
        "media_player" => "speaker",
        "climate" => "thermostat",
        "lock" => pick("lock-open-variant", "lock"),
        "scene" => "palette",
        "script" => "script-text",
        "automation" => "robot",
        "button" | "input_button" => "gesture-tap-button",
        "number" | "input_number" => "ray-vertex",
        "person" | "device_tracker" => "account",
        "sun" => "white-balance-sunny",
        "weather" => "weather-partly-cloudy",
        "vacuum" => "robot-vacuum",
        "binary_sensor" => match class {
            "door" | "garage_door" => pick("door-open", "door-closed"),
            "window" => pick("window-open", "window-closed"),
            "motion" | "occupancy" | "presence" => pick("motion-sensor", "motion-sensor-off"),
            _ => pick("checkbox-marked-circle", "checkbox-blank-circle-outline"),
        },
        "sensor" => match class {
            "temperature" => "thermometer",
            "humidity" => "water-percent",
            "power" => "flash",
            "energy" => "lightning-bolt",
            "battery" => "battery",
            "illuminance" => "brightness-5",
            "pressure" => "gauge",
            "carbon_dioxide" => "molecule-co2",
            _ => "eye",
        },
        _ => "home-assistant",
    }
}

/// `21.0` → "21", `21.456` → "21.5".
fn format_number(v: f64) -> String {
    if (v - v.round()).abs() < 1e-9 {
        format!("{}", v.round())
    } else {
        format!("{v:.1}")
    }
}

fn with_unit(value: String, unit: Option<&str>) -> String {
    match unit {
        None | Some("") => value,
        Some(u) if u.starts_with('°') || u == "%" => format!("{value}{u}"),
        Some(u) => format!("{value} {u}"),
    }
}

fn humanize(s: &str) -> String {
    let s = s.replace('_', " ");
    let mut chars = s.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

fn format_state(st: &EntityState) -> String {
    match st.state.parse::<f64>() {
        Ok(v) if v.is_finite() => with_unit(format_number(v), st.attr_str("unit_of_measurement")),
        _ => humanize(&st.state),
    }
}

fn format_json(v: &Value) -> String {
    match v {
        Value::Number(n) => n.as_f64().map_or_else(|| n.to_string(), format_number),
        Value::String(s) => humanize(s),
        Value::Bool(b) => if *b { "Yes" } else { "No" }.into(),
        Value::Null => "—".into(),
        other => other.to_string(),
    }
}

/// Everything that is drawn, to skip redraws when nothing changed.
#[derive(Debug, Clone, PartialEq)]
struct Look {
    top: Top,
    tint: Tint,
    main: String,
    main_color: Rgb<u8>,
    /// Small line at the bottom (when there is no level bar).
    sub: Option<String>,
    /// Level bar, 0..=1.
    level: Option<f64>,
    /// Framed: the dials are lent to this entity.
    editing: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum Top {
    Icon(Source),
    Text(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Tint {
    Color,
    Grey,
    Dim,
}

/// Draws `text` centred, shrunk if needed to fit 92% of the width.
fn text_fit(img: &mut RgbImage, text: &str, baseline: f32, size: f32, color: Rgb<u8>) {
    let wf = img.width() as f32;
    let width = text_width(text, size);
    let size = if width > wf * 0.92 {
        size * wf * 0.92 / width
    } else {
        size
    };
    draw_text_centered(img, text, wf / 2.0, baseline, size, color);
}

/// Icon (or label) on top, the main text in big, then a level bar or a small
/// label line; the same layout as the `volume` plugin.
fn draw(w: u32, h: u32, icon: Option<&RgbImage>, look: &Look, color: Rgb<u8>) -> RgbImage {
    let mut img = RgbImage::new(w, h);
    let (wf, hf) = (w as f32, h as f32);
    let tint = match look.tint {
        Tint::Color => color,
        Tint::Grey => GREY,
        Tint::Dim => DIM,
    };
    match (&look.top, icon) {
        (Top::Icon(_), Some(icon)) => {
            let mut icon = icon.clone();
            for px in icon.pixels_mut() {
                for i in 0..3 {
                    px[i] = (px[i] as u16 * tint[i] as u16 / 255) as u8;
                }
            }
            let x = w.saturating_sub(icon.width()) / 2;
            imageops::replace(&mut img, &icon, x as i64, (hf * 0.04) as i64);
        }
        (Top::Text(text), _) => text_fit(&mut img, text, hf * 0.22, hf * 0.17, tint),
        (Top::Icon(_), None) => {}
    }
    let main_color = if look.tint == Tint::Dim && look.main_color == WHITE {
        DIM
    } else {
        look.main_color
    };
    match (look.level, &look.sub) {
        (Some(level), _) => {
            text_fit(&mut img, &look.main, hf * 0.73, hf * 0.27, main_color);
            let margin = (wf * 0.09) as u32;
            let (bar_y, bar_h) = ((hf * 0.80) as u32, ((hf * 0.08) as u32).max(4));
            let bar_w = w - 2 * margin;
            fill_rect(&mut img, margin, bar_y, bar_w, bar_h, TRACK);
            let filled = (level * bar_w as f64).round() as u32;
            let bar = if look.tint == Tint::Color {
                color
            } else {
                GREY
            };
            fill_rect(&mut img, margin, bar_y, filled, bar_h, bar);
        }
        (None, Some(sub)) => {
            text_fit(&mut img, &look.main, hf * 0.72, hf * 0.25, main_color);
            text_fit(&mut img, sub, hf * 0.93, hf * 0.14, GREY);
        }
        (None, None) => text_fit(&mut img, &look.main, hf * 0.82, hf * 0.20, main_color),
    }
    if look.editing {
        let t = (wf * 0.04).max(3.0) as u32;
        fill_rect(&mut img, 0, 0, w, t, color);
        fill_rect(&mut img, 0, h - t, w, t, color);
        fill_rect(&mut img, 0, 0, t, h, color);
        fill_rect(&mut img, w - t, 0, t, h, color);
    }
    img
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin(t: &str) -> Result<HomeAssistant> {
        HomeAssistant::new(toml::from_str(t).unwrap(), ControlKind::Dial)
    }

    fn state(s: &str, attrs: Value) -> EntityState {
        EntityState {
            state: s.into(),
            attributes: attrs.as_object().unwrap().clone(),
        }
    }

    #[test]
    fn settings_validation() {
        assert!(plugin("entity = \"light.living_room\"").is_ok());
        assert!(
            plugin(
                "entity = \"light.living_room\"\npress = \"homeassistant.toggle\"\ndata = { transition = 1 }\n\
                 step = 10\nlabel = \"Living room\"\nicon = \"mdi:lamp\"\ncolor = \"#ffcc00\"\nattribute = \"brightness\""
            )
            .is_ok()
        );
        assert!(plugin("entity = \"scene.evening\"\npress = \"none\"").is_ok());
        assert!(plugin("").is_err());
        assert!(plugin("entity = \"living_room\"").is_err());
        assert!(plugin("entity = \"Light.Living_Room\"").is_err());
        assert!(plugin("entity = \"light.living_room\"\npress = \"toggle\"").is_err());
        assert!(plugin("entity = \"light.living_room\"\nstep = 0").is_err());
        assert!(plugin("entity = \"light.living_room\"\nicon = \"mdi:no-such-icon-xyz\"").is_err());
        assert!(plugin("entity = \"light.living_room\"\nicon = \"rel.svg\"").is_err());
        assert!(plugin("entity = \"light.living_room\"\nentity_id = \"x\"").is_err());
    }

    #[test]
    fn default_icons_exist() {
        let domains = [
            "light",
            "switch",
            "input_boolean",
            "fan",
            "cover",
            "media_player",
            "climate",
            "lock",
            "scene",
            "script",
            "automation",
            "button",
            "number",
            "person",
            "sun",
            "weather",
            "vacuum",
            "binary_sensor",
            "sensor",
            "other",
        ];
        let classes = [
            "",
            "door",
            "window",
            "motion",
            "temperature",
            "humidity",
            "power",
            "energy",
            "battery",
            "illuminance",
            "pressure",
            "carbon_dioxide",
        ];
        for d in domains {
            for c in classes {
                for s in ["on", "off"] {
                    let st = state(s, json!({"device_class": c}));
                    let name = default_icon(d, Some(&st));
                    assert!(icons::mdi_path(name).is_ok(), "{d}/{c}/{s}: {name}");
                }
            }
        }
    }

    #[test]
    fn default_press_per_domain() {
        let call = |entity: &str, s: &str| {
            let p = plugin(&format!("entity = \"{entity}\"")).unwrap();
            p.press_call(&state(s, json!({})))
                .map(|c| format!("{}.{}", c.domain, c.service))
        };
        assert_eq!(call("light.a", "on").as_deref(), Some("light.toggle"));
        assert_eq!(
            call("media_player.a", "playing").as_deref(),
            Some("media_player.media_play_pause")
        );
        assert_eq!(
            call("scene.a", "2026-01-01").as_deref(),
            Some("scene.turn_on")
        );
        assert_eq!(call("lock.a", "locked").as_deref(), Some("lock.unlock"));
        assert_eq!(call("lock.a", "unlocked").as_deref(), Some("lock.lock"));
        assert_eq!(call("sensor.a", "21"), None);

        let p = plugin(
            "entity = \"light.a\"\npress = \"light.turn_on\"\ndata = { brightness_pct = 100 }",
        )
        .unwrap();
        let c = p.press_call(&state("off", json!({}))).unwrap();
        assert_eq!(
            (c.service.as_str(), &c.data["brightness_pct"]),
            ("turn_on", &json!(100))
        );
        assert_eq!(c.entity_id, "light.a");
        assert!(
            plugin("entity = \"light.a\"\npress = \"none\"")
                .unwrap()
                .press_call(&state("on", json!({})))
                .is_none()
        );
    }

    #[test]
    fn knobs() {
        let dimmable = json!({"supported_color_modes": ["brightness"], "brightness": 128});
        let k = knob("light", &state("on", dimmable.clone())).unwrap();
        assert!((k.value - 50.2).abs() < 0.1);
        assert_eq!(k.snap(k.value + 5.0), 55.0);
        assert_eq!(k.snap(-10.0), 0.0);
        assert_eq!(knob("light", &state("off", dimmable)).unwrap().value, 0.0);
        assert!(
            knob(
                "light",
                &state("on", json!({"supported_color_modes": ["onoff"]}))
            )
            .is_none()
        );

        let k = knob(
            "climate",
            &state(
                "heat",
                json!({"temperature": 20.5, "min_temp": 7, "max_temp": 22}),
            ),
        )
        .unwrap();
        assert_eq!(k.snap(k.value + 0.5 * 3.0), 22.0);
        assert_eq!(k.format(&state("heat", json!({}))), "20.5°");

        let k = knob(
            "input_number",
            &state(
                "3",
                json!({"min": 0, "max": 10, "step": 1, "unit_of_measurement": "dB"}),
            ),
        )
        .unwrap();
        assert_eq!(k.fraction(), 0.3);
        assert_eq!(
            k.format(&state("3", json!({"unit_of_measurement": "dB"}))),
            "3 dB"
        );

        assert!(knob("media_player", &state("off", json!({}))).is_none());
        assert!(knob("switch", &state("on", json!({}))).is_none());

        let c = turn_call("media_player", "media_player.living_room", 42.0);
        assert_eq!(
            (c.service.as_str(), c.data["volume_level"].as_f64()),
            ("volume_set", Some(0.42))
        );
    }

    #[test]
    fn turning_builds_on_pending_value() {
        let mut p = plugin("entity = \"light.living_room\"").unwrap();
        let st = state(
            "on",
            json!({"supported_color_modes": ["brightness"], "brightness": 255}),
        );
        let k = knob("light", &st).unwrap();
        let base = p.pending_value().unwrap_or(k.value);
        assert_eq!(k.snap(base - 5.0), 95.0);
        p.pending = Some((95.0, Instant::now()));
        assert_eq!(p.pending_value(), Some(95.0));
        p.pending = Some((95.0, Instant::now() - PENDING_FOR));
        assert_eq!(p.pending_value(), None);
    }

    #[test]
    fn looks() {
        let p = plugin("entity = \"sensor.living_room_temperature\"").unwrap();
        let st = state(
            "21.456",
            json!({"unit_of_measurement": "°C", "friendly_name": "Living room", "device_class": "temperature"}),
        );
        let look = p.look(Some(View::Entity(st)));
        assert_eq!(look.main, "21.5°C");
        assert_eq!(look.sub.as_deref(), Some("Living room"));
        assert_eq!(look.top, Top::Icon(Source::Mdi("thermometer".into())));

        let p = plugin("entity = \"switch.desk_plug\"").unwrap();
        let look = p.look(Some(View::Entity(state("off", json!({})))));
        assert_eq!((look.main.as_str(), look.tint), ("Desk plug", Tint::Grey));

        let look = p.look(Some(View::Entity(state("unavailable", json!({})))));
        assert_eq!((look.main.as_str(), look.tint), ("—", Tint::Dim));
        assert_eq!(
            p.look(Some(View::Offline(Some("refused".into())))).main,
            "?"
        );
        assert_eq!(p.look(Some(View::Missing)).main, "…");

        let p = plugin("entity = \"light.living_room\"\nlabel = \"Living room\"").unwrap();
        let st = state("off", json!({"supported_color_modes": ["brightness"]}));
        let look = p.look(Some(View::Entity(st)));
        assert_eq!((look.main.as_str(), look.level), ("Off", Some(0.0)));
        assert_eq!(look.top, Top::Text("Living room".into()));
    }

    #[test]
    fn period_looks() {
        let ok = |t: &str| plugin(&format!("entity = \"sensor.t\"\n{t}"));
        assert!(ok("period = \"24h\"\nstat = \"max\"").is_ok());
        assert!(ok("period = 3600").is_ok());
        assert!(ok("period = { calendar = \"day\", offset = -1 }").is_ok());
        assert!(ok("stat = \"max\"").is_err());
        assert!(ok("period = \"1h\"\nstat = \"median\"").is_err());
        assert!(ok("period = \"1h\"\nattribute = \"x\"").is_err());
        assert!(ok("period = { calendar = \"hour\" }").is_err());

        // The Lovelace statistic card's settings, as they are.
        let mut p = ok(
            "period = \"day\"\nstat_type = \"change\"\nname = \"Electricity\"\n\
                        icon = \"mdi:lightning-bolt\"\nunit = \"€\"",
        )
        .unwrap();
        let st = || View::Entity(state("1234.5", json!({"unit_of_measurement": "EUR"})));
        assert_eq!(p.look(Some(st())).main, "…");
        p.period.as_mut().unwrap().set_value(Some(2.456));
        let look = p.look(Some(st()));
        assert_eq!(look.main, "2.46 €");
        assert_eq!(look.sub.as_deref(), Some("Electricity · today"));
        p.period.as_mut().unwrap().set_value(None);
        assert_eq!(p.look(Some(st())).main, "—");
    }

    #[test]
    fn draws_every_layout() {
        let p = plugin("entity = \"light.living_room\"").unwrap();
        for (w, h) in [(112, 112), (200, 128)] {
            for look in [
                p.look(Some(View::Entity(state(
                    "on",
                    json!({"supported_color_modes": ["brightness"], "brightness": 200}),
                )))),
                p.look(Some(View::Missing)),
                plugin("entity = \"sensor.t\"")
                    .unwrap()
                    .look(Some(View::Entity(state("20", json!({}))))),
                plugin("entity = \"switch.t\"")
                    .unwrap()
                    .look(Some(View::Entity(state("on", json!({}))))),
            ] {
                let img = draw(w, h, None, &look, AMBER);
                assert!(img.pixels().any(|px| px[0] > 60), "{look:?}");
            }
        }
    }
}
