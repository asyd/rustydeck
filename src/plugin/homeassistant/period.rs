//! `period = "day"`: shows a long-term statistic of the entity instead of its
//! state, like the Lovelace `statistic` card. Home Assistant computes it
//! (`recorder/statistic_during_period`), so the value matches the card's; the
//! entity needs a `state_class` for Home Assistant to keep statistics.
//!
//! ```toml
//! period = "day"                           # today; also "week", "month", "year"
//! period = { calendar = "day", offset = -1 }   # yesterday
//! period = "24h"                           # sliding window: "30m", "24h", "7d", or seconds
//! stat = "change"                          # change (default), mean, min or max
//! ```
//!
//! The value is asked again every [`REFRESH`], and soon after the entity's
//! state changes.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use super::Ctx;
use crate::hass::{Client, View};

const REFRESH: Duration = Duration::from_secs(60);
/// Minimum delay between two requests triggered by state changes.
const MIN_GAP: Duration = Duration::from_secs(10);
const MIN_WINDOW: u64 = 60;
const MAX_WINDOW: u64 = 365 * 86_400;

/// `period` as written in the settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum RawPeriod {
    Text(String),
    Seconds(u64),
    Calendar {
        calendar: String,
        #[serde(default)]
        offset: i32,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Window {
    /// The current calendar `day`/`week`/`month`/`year`, shifted by `offset`.
    Calendar { unit: String, offset: i32 },
    /// The last `n` seconds.
    Rolling(u64),
}

impl Window {
    pub fn parse(raw: &RawPeriod) -> Result<Self> {
        let calendar = |unit: &str, offset| {
            if !matches!(unit, "day" | "week" | "month" | "year") {
                bail!("homeassistant: calendar period {unit:?}: expected day, week, month or year")
            }
            Ok(Self::Calendar {
                unit: unit.into(),
                offset,
            })
        };
        let secs = match raw {
            RawPeriod::Calendar {
                calendar: c,
                offset,
            } => return calendar(c, *offset),
            RawPeriod::Seconds(s) => *s,
            RawPeriod::Text(t) => {
                let t = t.trim();
                if t.starts_with(|c: char| c.is_ascii_alphabetic()) {
                    return calendar(t, 0);
                }
                let split = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
                let (n, unit) = t.split_at(split);
                let unit_secs = match unit.trim() {
                    "" | "s" => 1,
                    "m" | "min" => 60,
                    "h" => 3600,
                    "d" => 86_400,
                    "w" => 7 * 86_400,
                    _ => bail!(
                        "homeassistant: period {t:?}: expected \"day\", \"week\", \"month\", \
                         \"year\" or a duration such as \"30m\", \"24h\", \"7d\""
                    ),
                };
                n.parse::<u64>()
                    .map_err(|_| anyhow::anyhow!("homeassistant: period {t:?}: missing number"))?
                    * unit_secs
            }
        };
        if !(MIN_WINDOW..=MAX_WINDOW).contains(&secs) {
            bail!("homeassistant: period must be between 1 minute and 365 days, got {secs} s");
        }
        Ok(Self::Rolling(secs))
    }

    /// The period part of the request.
    fn request(&self) -> (&'static str, Value) {
        match self {
            Self::Calendar { unit, offset } => {
                ("calendar", json!({"period": unit, "offset": offset}))
            }
            Self::Rolling(secs) => ("rolling_window", json!({"duration": {"seconds": secs}})),
        }
    }

    /// `today`, `last month`, `24h`…
    fn tag(&self) -> String {
        match self {
            Self::Calendar { unit, offset } => match (unit.as_str(), offset) {
                ("day", 0) => "today".into(),
                ("day", -1) => "yesterday".into(),
                (u, 0) => format!("this {u}"),
                (u, -1) => format!("last {u}"),
                (u, n) => format!("{u} {n:+}"),
            },
            Self::Rolling(secs) => {
                for (unit, n) in [("w", 7 * 86_400), ("d", 86_400), ("h", 3600), ("m", 60)] {
                    // Up to two days, hours read better: "24h", "36h".
                    if secs % n == 0 && (n < 86_400 || *secs > 2 * 86_400) {
                        return format!("{}{unit}", secs / n);
                    }
                }
                format!("{secs}s")
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Stat {
    Change,
    Mean,
    Min,
    Max,
}

impl Stat {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "change" => Self::Change,
            "mean" => Self::Mean,
            "min" => Self::Min,
            "max" => Self::Max,
            _ => bail!("homeassistant: stat {s:?}: expected change, mean, min or max"),
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Change => "change",
            Self::Mean => "mean",
            Self::Min => "min",
            Self::Max => "max",
        }
    }
}

/// What a request hands back to the plugin thread.
type Slot = Arc<Mutex<Option<Result<Value>>>>;

pub struct Period {
    pub window: Window,
    pub stat: Stat,
    /// `None` until the first answer; then `Some(None)` when there is no data.
    value: Option<Option<f64>>,
    /// A request is in flight; its answer lands here.
    fetch: Option<Slot>,
    asked_at: Option<Instant>,
    /// Entity state at the last request, to ask again when it changes.
    asked_state: Option<String>,
}

impl Period {
    pub fn new(window: Window, stat: Stat) -> Self {
        Self {
            window,
            stat,
            value: None,
            fetch: None,
            asked_at: None,
            asked_state: None,
        }
    }

    /// The small line under the value: `today`, or `avg 24h` for a mean.
    pub fn tag(&self) -> String {
        match self.stat {
            Stat::Change => self.window.tag(),
            Stat::Mean => format!("avg {}", self.window.tag()),
            s => format!("{} {}", s.name(), self.window.tag()),
        }
    }

    /// Takes in the answer of the last request, and asks again when due.
    /// Called on every wake of the plugin.
    pub fn update(&mut self, client: &Client, entity: &str, ctx: &Ctx) {
        if let Some(slot) = &self.fetch {
            let done = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(result) = done {
                self.fetch = None;
                match result {
                    Ok(v) => self.value = Some(v[self.stat.name()].as_f64()),
                    Err(e) => {
                        log::warn!("homeassistant: {entity}: statistic: {e:#}");
                        self.value.get_or_insert(None);
                    }
                }
            }
        }
        let View::Entity(st) = client.view(entity) else {
            // Ask again once back online.
            self.asked_at = None;
            return;
        };
        if self.fetch.is_some() {
            return;
        }
        let due = match self.asked_at {
            None => true,
            Some(at) => {
                at.elapsed() >= REFRESH
                    || (at.elapsed() >= MIN_GAP
                        && self.asked_state.as_deref() != Some(st.state.as_str()))
            }
        };
        if !due {
            return;
        }
        let (key, period) = self.window.request();
        let mut msg = json!({
            "type": "recorder/statistic_during_period",
            "statistic_id": entity,
            "types": [self.stat.name()],
        });
        msg[key] = period;
        let slot: Slot = Arc::default();
        let (out, waker) = (slot.clone(), ctx.waker());
        client.request(msg, move |r| {
            *out.lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
            waker.wake();
        });
        self.fetch = Some(slot);
        self.asked_at = Some(Instant::now());
        self.asked_state = Some(st.state);
    }

    /// `None` until the first answer; `Some(None)` without data.
    pub fn value(&self) -> Option<Option<f64>> {
        self.value
    }

    #[cfg(test)]
    pub fn set_value(&mut self, v: Option<f64>) {
        self.value = Some(v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(s: &str) -> Result<Window> {
        Window::parse(&RawPeriod::Text(s.into()))
    }

    #[test]
    fn windows() {
        assert_eq!(window("24h").unwrap(), Window::Rolling(86_400));
        assert_eq!(window("30min").unwrap(), Window::Rolling(1800));
        assert_eq!(window("2w").unwrap(), Window::Rolling(1_209_600));
        assert_eq!(
            Window::parse(&RawPeriod::Seconds(3600)).unwrap(),
            Window::Rolling(3600)
        );
        assert!(window("10s").is_err());
        assert!(window("3y").is_err());
        assert!(window("400d").is_err());
        assert!(window("decade").is_err());
        assert_eq!(window("day").unwrap().tag(), "today");
        assert_eq!(window("month").unwrap().tag(), "this month");
        let yesterday = Window::parse(&RawPeriod::Calendar {
            calendar: "day".into(),
            offset: -1,
        })
        .unwrap();
        assert_eq!(yesterday.tag(), "yesterday");
        assert_eq!(window("90m").unwrap().tag(), "90m");
        assert!(Stat::parse("median").is_err());
    }

    #[test]
    fn requests() {
        assert_eq!(
            window("day").unwrap().request(),
            ("calendar", json!({"period": "day", "offset": 0}))
        );
        assert_eq!(
            window("1h").unwrap().request(),
            ("rolling_window", json!({"duration": {"seconds": 3600}}))
        );
        let p = Period::new(window("24h").unwrap(), Stat::Mean);
        assert_eq!(p.tag(), "avg 24h");
        let p = Period::new(window("day").unwrap(), Stat::Change);
        assert_eq!(p.tag(), "today");
    }
}
