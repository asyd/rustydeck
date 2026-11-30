//! Light edit mode: a long press on a `homeassistant` key holding a dimmable
//! light lends it the dials, each set to one of the light's parameters:
//!
//! | Dial | Parameter                | Turn               | Push                  |
//! |------|--------------------------|--------------------|-----------------------|
//! | 1    | brightness               | ±`step` % (5)      | toggle                |
//! | 2    | white temperature        | ±100 K             | neutral white, 4000 K |
//! | 3    | hue                      | ±10°, wraps around | back to white         |
//! | 4    | saturation               | ±5 %               | back to white         |
//!
//! Dials 2 to 4 only exist when the light supports them (its
//! `supported_color_modes`); the others keep their own binding. Each lent dial
//! follows the light live and draws its value over a gradient bar.

use std::time::{Duration, Instant};

use anyhow::Result;
use image::{Rgb, RgbImage};
use serde_json::{Value, json};

use super::{AMBER, DIM, GREY, TRACK, WHITE, text_fit};
use crate::{
    hass::{Client, EntityState, ServiceCall, View},
    plugin::{Ctx, Event, Plugin},
    render::fill_rect,
};

const PENDING_FOR: Duration = Duration::from_secs(2);
const NEUTRAL_KELVIN: f64 = 4000.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Param {
    Brightness,
    Kelvin,
    Hue,
    Saturation,
}

const COLOR_MODES: &[&str] = &["hs", "xy", "rgb", "rgbw", "rgbww"];

fn modes(st: &EntityState) -> Vec<&str> {
    st.attributes
        .get("supported_color_modes")
        .and_then(Value::as_array)
        .map(|m| m.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

/// A light with at least a brightness to set.
pub(super) fn editable(st: &EntityState) -> bool {
    modes(st).iter().any(|m| *m != "onoff")
}

/// What each dial sets, left to right (`None`: the dial is not lent).
pub(super) fn layout(st: &EntityState) -> [Option<Param>; 4] {
    let modes = modes(st);
    let color = modes.iter().any(|m| COLOR_MODES.contains(m));
    [
        Some(Param::Brightness),
        modes.contains(&"color_temp").then_some(Param::Kelvin),
        color.then_some(Param::Hue),
        color.then_some(Param::Saturation),
    ]
}

/// The plugins to lend the dials to.
pub(super) fn dial_plugins(
    client: &'static Client,
    entity: &str,
    st: &EntityState,
    brightness_step: Option<f64>,
) -> Vec<Option<Box<dyn Plugin>>> {
    layout(st)
        .into_iter()
        .map(|param| {
            param.map(|param| {
                Box::new(LightDial {
                    client,
                    entity: entity.to_owned(),
                    param,
                    brightness_step: brightness_step.unwrap_or(5.0),
                    pending: None,
                    shown: None,
                }) as Box<dyn Plugin>
            })
        })
        .collect()
}

struct LightDial {
    client: &'static Client,
    entity: String,
    param: Param,
    brightness_step: f64,
    /// Value sent by the last turn, and when: the base for the next detents.
    pending: Option<(f64, Instant)>,
    shown: Option<DialLook>,
}

/// Range, step, and whether the value wraps around (hue).
fn range(param: Param, st: &EntityState, brightness_step: f64) -> (f64, f64, f64, bool) {
    match param {
        Param::Brightness => (0.0, 100.0, brightness_step, false),
        Param::Kelvin => (
            st.attr_f64("min_color_temp_kelvin").unwrap_or(2000.0),
            st.attr_f64("max_color_temp_kelvin").unwrap_or(6500.0),
            100.0,
            false,
        ),
        Param::Hue => (0.0, 360.0, 10.0, true),
        Param::Saturation => (0.0, 100.0, 5.0, false),
    }
}

fn hs(st: &EntityState) -> Option<(f64, f64)> {
    let hs = st.attributes.get("hs_color")?.as_array()?;
    Some((hs.first()?.as_f64()?, hs.get(1)?.as_f64()?))
}

/// The parameter's value as the light reports it (`None`: unknown, e.g. the
/// light is off, or in a colour mode for the white temperature).
fn current(param: Param, st: &EntityState) -> Option<f64> {
    let on = st.state == "on";
    match param {
        Param::Brightness if on => Some(st.attr_f64("brightness").unwrap_or(255.0) / 255.0 * 100.0),
        Param::Brightness => Some(0.0),
        Param::Kelvin if on && st.attr_str("color_mode") == Some("color_temp") => {
            st.attr_f64("color_temp_kelvin")
        }
        Param::Kelvin => None,
        Param::Hue if on => hs(st).map(|(h, _)| h),
        Param::Saturation if on => hs(st).map(|(_, s)| s),
        Param::Hue | Param::Saturation => None,
    }
}

/// Where turning starts from when the value is unknown.
fn fallback(param: Param, min: f64, max: f64) -> f64 {
    match param {
        Param::Brightness | Param::Hue => 0.0,
        Param::Kelvin => NEUTRAL_KELVIN.clamp(min, max),
        Param::Saturation => 100.0,
    }
}

/// `base` moved by `n` steps, on the step grid, clamped (or wrapped).
fn stepped(base: f64, n: i32, (min, max, step, wraps): (f64, f64, f64, bool)) -> f64 {
    let v = ((base + step * n as f64) / step).round() * step;
    if wraps {
        v.rem_euclid(max - min) + min
    } else {
        v.clamp(min, max)
    }
}

fn light_call(entity: &str, service: &str, data: Value) -> ServiceCall {
    let Value::Object(data) = data else {
        unreachable!("service data is an object")
    };
    ServiceCall {
        domain: "light".into(),
        service: service.into(),
        entity_id: entity.into(),
        data,
    }
}

/// The service call that sets `param` to `value`.
fn set_call(entity: &str, param: Param, value: f64, st: &EntityState) -> ServiceCall {
    let (hue, sat) = hs(st).unwrap_or((0.0, 100.0));
    let data = match param {
        // brightness_pct 0 turns the light off.
        Param::Brightness => json!({"brightness_pct": value.round()}),
        Param::Kelvin => json!({"color_temp_kelvin": value.round()}),
        Param::Hue => json!({"hs_color": [value, sat]}),
        Param::Saturation => json!({"hs_color": [hue, value]}),
    };
    light_call(entity, "turn_on", data)
}

/// Pushing a dial: toggle for brightness, back to neutral white otherwise.
fn push_call(entity: &str, param: Param, st: &EntityState) -> ServiceCall {
    if param == Param::Brightness {
        return light_call(entity, "toggle", json!({}));
    }
    if modes(st).contains(&"color_temp") {
        let (min, max, ..) = range(Param::Kelvin, st, 1.0);
        light_call(
            entity,
            "turn_on",
            json!({"color_temp_kelvin": NEUTRAL_KELVIN.clamp(min, max)}),
        )
    } else {
        light_call(entity, "turn_on", json!({"hs_color": [0, 0]}))
    }
}

impl LightDial {
    fn pending_value(&self) -> Option<f64> {
        self.pending
            .filter(|(_, at)| at.elapsed() < PENDING_FOR)
            .map(|(v, _)| v)
    }

    fn state(&self) -> Option<EntityState> {
        match self.client.view(&self.entity) {
            View::Entity(st) => Some(st),
            _ => None,
        }
    }

    fn refresh(&mut self, ctx: &Ctx) -> Result<()> {
        let look = match self.state() {
            None => DialLook {
                param: self.param,
                value: None,
                on: false,
                available: false,
                hue: 0.0,
                range: (0.0, 1.0),
            },
            Some(st) => {
                let (min, max, ..) = range(self.param, &st, self.brightness_step);
                DialLook {
                    param: self.param,
                    value: self.pending_value().or_else(|| current(self.param, &st)),
                    on: st.state == "on",
                    available: !matches!(st.state.as_str(), "unavailable" | "unknown"),
                    hue: hs(&st).map_or(0.0, |(h, _)| h),
                    range: (min, max),
                }
            }
        };
        if self.shown.as_ref() == Some(&look) {
            return Ok(());
        }
        let (w, h) = ctx.size();
        ctx.set_image(Some(draw(w, h, &look)))?;
        self.shown = Some(look);
        Ok(())
    }
}

impl Plugin for LightDial {
    fn start(&mut self, ctx: &Ctx) -> Result<()> {
        let waker = ctx.waker();
        self.client.watch(&self.entity, move || waker.wake());
        self.refresh(ctx)
    }

    fn handle(&mut self, event: Event, ctx: &Ctx) -> Result<()> {
        let Some(st) = self.state() else {
            return Ok(());
        };
        match event {
            Event::Press => self.client.call(push_call(&self.entity, self.param, &st)),
            Event::Turn(n) if n != 0 => {
                let r = range(self.param, &st, self.brightness_step);
                let base = self
                    .pending_value()
                    .or_else(|| current(self.param, &st))
                    .unwrap_or_else(|| fallback(self.param, r.0, r.1));
                let target = stepped(base, n, r);
                if (target - base).abs() > 1e-9 {
                    self.client
                        .call(set_call(&self.entity, self.param, target, &st));
                    self.pending = Some((target, Instant::now()));
                }
            }
            _ => return Ok(()),
        }
        self.refresh(ctx)
    }

    fn tick(&mut self, ctx: &Ctx) -> Result<()> {
        self.refresh(ctx)
    }
}

#[derive(Debug, Clone, PartialEq)]
struct DialLook {
    param: Param,
    value: Option<f64>,
    on: bool,
    available: bool,
    /// Current hue, to draw the saturation gradient.
    hue: f64,
    range: (f64, f64),
}

/// HSV (h in degrees, s and v in 0..=1) to RGB.
fn hsv(h: f64, s: f64, v: f64) -> Rgb<u8> {
    let h = h.rem_euclid(360.0) / 60.0;
    let c = v * s;
    let x = c * (1.0 - (h % 2.0 - 1.0).abs());
    let (r, g, b) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = v - c;
    let to = |f: f64| ((f + m) * 255.0).round() as u8;
    Rgb([to(r), to(g), to(b)])
}

/// Rough colour of white light at `k` kelvin, from candle to daylight.
fn kelvin_rgb(k: f64) -> Rgb<u8> {
    const STOPS: [(f64, [f64; 3]); 4] = [
        (2000.0, [255.0, 137.0, 14.0]),
        (3000.0, [255.0, 180.0, 107.0]),
        (4500.0, [255.0, 219.0, 186.0]),
        (6500.0, [255.0, 249.0, 253.0]),
    ];
    let k = k.clamp(STOPS[0].0, STOPS[3].0);
    let i = STOPS.iter().rposition(|(s, _)| *s <= k).unwrap_or(0).min(2);
    let ((k0, c0), (k1, c1)) = (STOPS[i], STOPS[i + 1]);
    let t = (k - k0) / (k1 - k0);
    Rgb(std::array::from_fn(|j| {
        (c0[j] + (c1[j] - c0[j]) * t).round() as u8
    }))
}

fn dim(c: Rgb<u8>) -> Rgb<u8> {
    Rgb(c.0.map(|v| (v as u16 * 2 / 5) as u8))
}

fn draw(w: u32, h: u32, look: &DialLook) -> RgbImage {
    let mut img = RgbImage::new(w, h);
    let (wf, hf) = (w as f32, h as f32);
    let (min, max) = look.range;
    let label = match look.param {
        Param::Brightness => "Brightness",
        Param::Kelvin => "White",
        Param::Hue => "Hue",
        Param::Saturation => "Saturation",
    };
    let lit = look.available && look.on;
    text_fit(
        &mut img,
        label,
        hf * 0.22,
        hf * 0.17,
        if look.available { GREY } else { DIM },
    );

    let text = match (look.param, look.value) {
        _ if !look.available => "—".to_owned(),
        (Param::Brightness, Some(v)) if v <= 0.0 => "Off".to_owned(),
        (Param::Brightness | Param::Saturation, Some(v)) => format!("{}%", v.round()),
        (Param::Kelvin, Some(v)) => format!("{}K", v.round()),
        (Param::Hue, Some(v)) => format!("{}°", v.round()),
        (_, None) => "—".to_owned(),
    };
    text_fit(
        &mut img,
        &text,
        hf * 0.64,
        hf * 0.27,
        if lit { WHITE } else { GREY },
    );

    // Gradient bar with a marker at the value.
    let margin = (wf * 0.09) as u32;
    let (bar_y, bar_h) = ((hf * 0.76) as u32, ((hf * 0.12) as u32).max(6));
    let bar_w = w - 2 * margin;
    let fraction = |v: f64| {
        if max > min {
            ((v - min) / (max - min)).clamp(0.0, 1.0)
        } else {
            0.0
        }
    };
    for x in 0..bar_w {
        let t = (x as f64 + 0.5) / bar_w as f64;
        let v = min + t * (max - min);
        let color = match look.param {
            Param::Brightness => {
                let filled = look.value.is_some_and(|value| t <= fraction(value));
                if filled { AMBER } else { TRACK }
            }
            Param::Kelvin => kelvin_rgb(v),
            Param::Hue => hsv(v, 1.0, 1.0),
            Param::Saturation => hsv(look.hue, v / 100.0, 1.0),
        };
        let color = if lit { color } else { dim(color) };
        fill_rect(&mut img, margin + x, bar_y, 1, bar_h, color);
    }
    if look.param != Param::Brightness
        && look.available
        && let Some(v) = look.value
    {
        let x = margin + (fraction(v) * (bar_w - 1) as f64).round() as u32;
        let (top, height) = (bar_y.saturating_sub(4), bar_h + 8);
        fill_rect(
            &mut img,
            x.saturating_sub(2),
            top,
            5,
            height,
            Rgb([0, 0, 0]),
        );
        fill_rect(&mut img, x.saturating_sub(1), top + 1, 3, height - 2, WHITE);
    }
    img
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(s: &str, attrs: Value) -> EntityState {
        EntityState {
            state: s.into(),
            attributes: attrs.as_object().unwrap().clone(),
        }
    }

    #[test]
    fn layout_follows_color_modes() {
        let l = |modes: Value| layout(&state("on", json!({"supported_color_modes": modes})));
        use Param::*;
        assert_eq!(
            l(json!(["brightness"])),
            [Some(Brightness), None, None, None]
        );
        assert_eq!(
            l(json!(["color_temp"])),
            [Some(Brightness), Some(Kelvin), None, None]
        );
        assert_eq!(
            l(json!(["color_temp", "xy"])),
            [Some(Brightness), Some(Kelvin), Some(Hue), Some(Saturation)]
        );
        assert_eq!(
            l(json!(["hs"])),
            [Some(Brightness), None, Some(Hue), Some(Saturation)]
        );
        assert!(!editable(&state(
            "on",
            json!({"supported_color_modes": ["onoff"]})
        )));
        assert!(!editable(&state("on", json!({}))));
        assert!(editable(&state(
            "off",
            json!({"supported_color_modes": ["xy"]})
        )));
    }

    #[test]
    fn steps_clamp_and_wrap() {
        assert_eq!(stepped(352.0, 1, (0.0, 360.0, 10.0, true)), 0.0);
        assert_eq!(stepped(0.0, -1, (0.0, 360.0, 10.0, true)), 350.0);
        assert_eq!(stepped(6400.0, 3, (2000.0, 6500.0, 100.0, false)), 6500.0);
        assert_eq!(stepped(37.0, 1, (0.0, 100.0, 5.0, false)), 40.0);
        assert_eq!(stepped(3.0, -1, (0.0, 100.0, 5.0, false)), 0.0);
    }

    #[test]
    fn reads_and_sets_values() {
        let st = state(
            "on",
            json!({"supported_color_modes": ["color_temp", "xy"], "color_mode": "color_temp",
                   "brightness": 255, "color_temp_kelvin": 2700, "hs_color": [30.0, 60.0]}),
        );
        assert_eq!(current(Param::Brightness, &st), Some(100.0));
        assert_eq!(current(Param::Kelvin, &st), Some(2700.0));
        assert_eq!(current(Param::Saturation, &st), Some(60.0));
        let xy = state("on", json!({"color_mode": "xy", "color_temp_kelvin": 2700}));
        assert_eq!(current(Param::Kelvin, &xy), None);
        assert_eq!(current(Param::Hue, &state("off", json!({}))), None);

        let c = set_call("light.a", Param::Hue, 200.0, &st);
        assert_eq!(c.data["hs_color"], json!([200.0, 60.0]));
        let c = set_call("light.a", Param::Saturation, 80.0, &st);
        assert_eq!(c.data["hs_color"], json!([30.0, 80.0]));
        assert_eq!(
            push_call("light.a", Param::Brightness, &st).service,
            "toggle"
        );
        assert_eq!(
            push_call("light.a", Param::Hue, &st).data["color_temp_kelvin"],
            json!(4000.0)
        );
        let hs_only = state("on", json!({"supported_color_modes": ["hs"]}));
        assert_eq!(
            push_call("light.a", Param::Hue, &hs_only).data["hs_color"],
            json!([0, 0])
        );
    }

    #[test]
    fn colors() {
        assert_eq!(hsv(0.0, 1.0, 1.0), Rgb([255, 0, 0]));
        assert_eq!(hsv(120.0, 1.0, 1.0), Rgb([0, 255, 0]));
        assert_eq!(hsv(240.0, 0.0, 1.0), Rgb([255, 255, 255]));
        assert_eq!(kelvin_rgb(1000.0), Rgb([255, 137, 14]));
        assert_eq!(kelvin_rgb(9000.0), Rgb([255, 249, 253]));
        let mid = kelvin_rgb(3750.0);
        assert!(mid[2] > 107 && mid[2] < 186, "{mid:?}");
    }

    #[test]
    fn draws_every_param() {
        for param in [
            Param::Brightness,
            Param::Kelvin,
            Param::Hue,
            Param::Saturation,
        ] {
            for (value, on, available) in [
                (Some(50.0), true, true),
                (None, false, true),
                (None, false, false),
            ] {
                let look = DialLook {
                    param,
                    value,
                    on,
                    available,
                    hue: 200.0,
                    range: (0.0, 100.0),
                };
                let img = draw(200, 128, &look);
                assert!(img.pixels().any(|p| p[0] > 40), "{look:?}");
            }
        }
    }
}
