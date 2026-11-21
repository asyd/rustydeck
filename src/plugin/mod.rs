//! Plugins: what a key or dial does when it is pressed, released or turned,
//! and optionally what it shows.
//!
//! Every bound control gets its own plugin instance running on its own worker
//! thread, fed through a channel. Events for one control are therefore handled
//! in order, while a slow plugin never blocks the others or input reading.
//!
//! A plugin draws through [`Ctx::set_image`] on its control's surface: the key's
//! LCD for a key, the quarter of the touch strip right above it for a dial.
//! A plugin image takes precedence over the `image` from the config.
//!
//! Built-in plugins are selected by name in the config, with plugin-specific
//! settings:
//!
//! ```toml
//! [[dial]]
//! dial = 1
//! plugin = "volume"
//! settings = { step = 2 }
//! ```
//!
//! The plain `on_press` / `on_release` / `cw` / `ccw` / `press` action fields
//! are themselves served by the built-in [`actions`] plugin.

pub mod actions;
pub mod volume;

use std::{
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Result, bail};
use image::RgbImage;

use crate::{
    protocol::{KEY_IMAGE_SIZE, STRIP_HEIGHT, STRIP_SEGMENT_WIDTH},
    render,
};

/// What happened on the control a plugin is bound to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// Key pushed, or dial pushed.
    Press,
    /// Key released. Dials never send this: the hardware only reports dial pushes.
    Release,
    /// Dial turned by this many detents (positive = clockwise). Consecutive
    /// detents that queued up while the plugin was busy arrive summed.
    Turn(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlKind {
    Key,
    Dial,
}

/// An image produced by a plugin, already in the form its surface needs.
#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    /// Encoded JPEG for a key LCD.
    Key(Vec<u8>),
    /// Raw pixels for a strip segment (the main loop composes the whole strip).
    Segment(RgbImage),
}

/// Handle given to plugins to draw on their control.
pub struct Ctx {
    kind: ControlKind,
    sink: Box<dyn Fn(Option<Frame>) + Send>,
}

impl Ctx {
    pub fn new(kind: ControlKind, sink: impl Fn(Option<Frame>) + Send + 'static) -> Self {
        Self {
            kind,
            sink: Box::new(sink),
        }
    }

    /// Pixel size of this control's surface.
    pub fn size(&self) -> (u32, u32) {
        match self.kind {
            ControlKind::Key => (KEY_IMAGE_SIZE, KEY_IMAGE_SIZE),
            ControlKind::Dial => (STRIP_SEGMENT_WIDTH, STRIP_HEIGHT),
        }
    }

    /// Shows `image` (of [`Ctx::size`]) on this control; `None` gives the surface
    /// back to the config's `image`.
    pub fn set_image(&self, image: Option<RgbImage>) -> Result<()> {
        let frame = match (image, self.kind) {
            (None, _) => None,
            (Some(img), ControlKind::Key) => Some(Frame::Key(render::encode_panel(
                &img,
                render::KEY_MAX_JPEG,
            )?)),
            (Some(img), ControlKind::Dial) => Some(Frame::Segment(img)),
        };
        (self.sink)(frame);
        Ok(())
    }
}

pub trait Plugin: Send + 'static {
    /// Called once when the worker starts (e.g. to draw an initial image).
    fn start(&mut self, _ctx: &Ctx) -> Result<()> {
        Ok(())
    }

    fn handle(&mut self, event: Event, ctx: &Ctx) -> Result<()>;

    /// If set, [`Plugin::tick`] runs at this interval (e.g. to follow external state).
    fn tick_every(&self) -> Option<Duration> {
        None
    }

    fn tick(&mut self, _ctx: &Ctx) -> Result<()> {
        Ok(())
    }
}

/// What a control is bound to, as validated from the config.
#[derive(Debug, Clone, PartialEq)]
pub enum Binding {
    Actions(actions::ActionSet),
    Plugin { name: String, settings: toml::Table },
}

/// Names of the built-in plugins usable with `plugin = "..."`.
pub const BUILTIN: &[&str] = &["volume"];

/// Builds a plugin instance. Also used at config load time to validate settings.
pub fn instantiate(binding: &Binding, kind: ControlKind) -> Result<Box<dyn Plugin>> {
    Ok(match binding {
        Binding::Actions(set) => Box::new(actions::ActionsPlugin::new(set.clone())),
        Binding::Plugin { name, settings } => match name.as_str() {
            "volume" => Box::new(volume::Volume::new(settings.clone(), kind)?),
            other => bail!(
                "unknown plugin {other:?} (built-in plugins: {})",
                BUILTIN.join(", ")
            ),
        },
    })
}

/// Starts a worker thread for `plugin` and returns the sender feeding it.
/// The worker exits once the sender is dropped (e.g. on config reload).
pub fn spawn(label: String, mut plugin: Box<dyn Plugin>, ctx: Ctx) -> Result<Sender<Event>> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name(format!("plugin {label}"))
        .spawn(move || {
            let report = |r: Result<()>| {
                if let Err(e) = r {
                    log::error!("{label}: {e:#}");
                }
            };
            report(plugin.start(&ctx));
            let every = plugin.tick_every();
            let mut next_tick = every.map(|d| Instant::now() + d);
            let mut pending = None;
            loop {
                let event = match (pending.take(), next_tick) {
                    (Some(e), _) => e,
                    (None, None) => match rx.recv() {
                        Ok(e) => e,
                        Err(_) => return,
                    },
                    (None, Some(at)) => {
                        match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                            Ok(e) => e,
                            Err(RecvTimeoutError::Disconnected) => return,
                            Err(RecvTimeoutError::Timeout) => {
                                report(plugin.tick(&ctx));
                                next_tick = every.map(|d| Instant::now() + d);
                                continue;
                            }
                        }
                    }
                };
                let event = coalesce(event, &rx, &mut pending);
                log::debug!("{label}: {event:?}");
                report(plugin.handle(event, &ctx));
            }
        })?;
    Ok(tx)
}

/// Merges turns already queued behind `event` into a single `Turn`, so a fast
/// spin becomes one volume change instead of a backlog of commands.
fn coalesce(event: Event, rx: &Receiver<Event>, pending: &mut Option<Event>) -> Event {
    let Event::Turn(mut total) = event else {
        return event;
    };
    loop {
        match rx.try_recv() {
            Ok(Event::Turn(n)) => total += n,
            Ok(other) => {
                *pending = Some(other);
                break;
            }
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
        }
    }
    Event::Turn(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_turns_but_keeps_order() {
        let (tx, rx) = mpsc::channel();
        for e in [
            Event::Turn(1),
            Event::Turn(1),
            Event::Press,
            Event::Turn(-1),
        ] {
            tx.send(e).unwrap();
        }
        let mut pending = None;
        let first = rx.recv().unwrap();
        assert_eq!(coalesce(first, &rx, &mut pending), Event::Turn(2));
        assert_eq!(pending, Some(Event::Press));
        pending = None;
        let next = rx.recv().unwrap();
        assert_eq!(coalesce(next, &rx, &mut pending), Event::Turn(-1));
    }
}
