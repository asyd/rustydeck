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
pub mod command;
pub mod homeassistant;
pub mod memory;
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
    /// The dials this plugin took with [`Request::TakeDials`] went back to
    /// their own bindings (released, timed out, or taken by another plugin).
    DialsReleased,
}

/// What a plugin can ask of the main loop, through [`Ctx::request`].
pub enum Request {
    /// Binds dial `i` to `plugins[i]` (`None`: the dial keeps its own binding)
    /// until [`Request::ReleaseDials`], or until no taken dial has been used for
    /// `idle`. The taking plugin then gets [`Event::DialsReleased`].
    TakeDials {
        plugins: Vec<Option<Box<dyn Plugin>>>,
        idle: Duration,
    },
    ReleaseDials,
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
    requests: Box<dyn Fn(Request) + Send>,
    waker: Option<Waker>,
}

/// Lets a plugin's own background thread (e.g. an event subscription) ask the
/// worker to run [`Plugin::tick`] now. Bursts of wakes are merged.
#[derive(Clone)]
pub struct Waker(Sender<Msg>);

impl Waker {
    /// Returns `false` once the plugin is gone, so watcher threads can exit.
    pub fn wake(&self) -> bool {
        self.0.send(Msg::Wake).is_ok()
    }
}

/// What the main loop holds for a running plugin. Dropping it stops the worker
/// (after it has drained its queue), even if the plugin's own threads still
/// hold a [`Waker`].
pub struct Handle(Sender<Msg>);

impl Handle {
    pub fn send(&self, event: Event) {
        let _ = self.0.send(Msg::Event(event));
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = self.0.send(Msg::Stop);
    }
}

enum Msg {
    Event(Event),
    Wake,
    Stop,
}

impl Ctx {
    pub fn new(kind: ControlKind, sink: impl Fn(Option<Frame>) + Send + 'static) -> Self {
        Self {
            kind,
            sink: Box::new(sink),
            requests: Box::new(|_| log::warn!("plugin request ignored: nothing handles them here")),
            waker: None,
        }
    }

    /// Where [`Ctx::request`] goes (the main loop).
    pub fn on_request(mut self, f: impl Fn(Request) + Send + 'static) -> Self {
        self.requests = Box::new(f);
        self
    }

    pub fn request(&self, request: Request) {
        (self.requests)(request);
    }

    /// A waker for this plugin's worker (see [`Waker`]).
    pub fn waker(&self) -> Waker {
        self.waker
            .clone()
            .expect("Ctx is always given a waker by spawn()")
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
    /// Asked once, right after [`Plugin::start`].
    fn tick_every(&self) -> Option<Duration> {
        None
    }

    /// Periodic refresh, also run when a [`Waker`] fires.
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
pub const BUILTIN: &[&str] = &["command", "homeassistant", "memory", "volume"];

/// Builds a plugin instance. Also used at config load time to validate settings.
pub fn instantiate(binding: &Binding, kind: ControlKind) -> Result<Box<dyn Plugin>> {
    Ok(match binding {
        Binding::Actions(set) => Box::new(actions::ActionsPlugin::new(set.clone())),
        Binding::Plugin { name, settings } => match name.as_str() {
            "command" => Box::new(command::CommandPlugin::new(settings.clone(), kind)?),
            "homeassistant" => Box::new(homeassistant::HomeAssistant::new(settings.clone(), kind)?),
            "memory" => Box::new(memory::Memory::new(settings.clone(), kind)?),
            "volume" => Box::new(volume::Volume::new(settings.clone(), kind)?),
            other => bail!(
                "unknown plugin {other:?} (built-in plugins: {})",
                BUILTIN.join(", ")
            ),
        },
    })
}

/// Starts a worker thread for `plugin` and returns the handle feeding it.
pub fn spawn(label: String, mut plugin: Box<dyn Plugin>, mut ctx: Ctx) -> Result<Handle> {
    let (tx, rx) = mpsc::channel();
    ctx.waker = Some(Waker(tx.clone()));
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
                let msg = match (pending.take(), next_tick) {
                    (Some(m), _) => m,
                    (None, None) => match rx.recv() {
                        Ok(m) => m,
                        Err(_) => return,
                    },
                    (None, Some(at)) => {
                        match rx.recv_timeout(at.saturating_duration_since(Instant::now())) {
                            Ok(m) => m,
                            Err(RecvTimeoutError::Disconnected) => return,
                            Err(RecvTimeoutError::Timeout) => Msg::Wake,
                        }
                    }
                };
                match coalesce(msg, &rx, &mut pending) {
                    Msg::Stop => return,
                    Msg::Wake => {
                        report(plugin.tick(&ctx));
                        next_tick = every.map(|d| Instant::now() + d);
                    }
                    Msg::Event(event) => {
                        log::debug!("{label}: {event:?}");
                        report(plugin.handle(event, &ctx));
                    }
                }
            }
        })?;
    Ok(Handle(tx))
}

/// Merges what is already queued behind `msg`: consecutive turns into one
/// `Turn` (a fast spin becomes one volume change, not a backlog of commands),
/// consecutive wakes into one. The first message that does not merge is kept
/// in `pending`, so order is preserved.
fn coalesce(msg: Msg, rx: &Receiver<Msg>, pending: &mut Option<Msg>) -> Msg {
    match msg {
        Msg::Event(Event::Turn(mut total)) => {
            loop {
                match rx.try_recv() {
                    Ok(Msg::Event(Event::Turn(n))) => total += n,
                    Ok(other) => {
                        *pending = Some(other);
                        break;
                    }
                    Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
                }
            }
            Msg::Event(Event::Turn(total))
        }
        Msg::Wake => {
            loop {
                match rx.try_recv() {
                    Ok(Msg::Wake) => {}
                    Ok(other) => {
                        *pending = Some(other);
                        break;
                    }
                    Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
                }
            }
            Msg::Wake
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(m: &Msg) -> Option<i32> {
        match m {
            Msg::Event(Event::Turn(n)) => Some(*n),
            _ => None,
        }
    }

    #[test]
    fn coalesces_turns_and_wakes_but_keeps_order() {
        let (tx, rx) = mpsc::channel();
        for m in [
            Msg::Event(Event::Turn(1)),
            Msg::Event(Event::Turn(1)),
            Msg::Wake,
            Msg::Wake,
            Msg::Event(Event::Turn(-1)),
        ] {
            tx.send(m).unwrap();
        }
        let mut pending = None;
        let first = rx.recv().unwrap();
        assert_eq!(turn(&coalesce(first, &rx, &mut pending)), Some(2));
        let wake = pending.take().unwrap();
        assert!(matches!(coalesce(wake, &rx, &mut pending), Msg::Wake));
        assert_eq!(turn(pending.as_ref().unwrap()), Some(-1));
    }

    /// Ticks on every wake, and hands its waker out on start.
    struct Probe(Sender<Waker>, Sender<()>);

    impl Plugin for Probe {
        fn start(&mut self, ctx: &Ctx) -> Result<()> {
            self.0.send(ctx.waker()).unwrap();
            Ok(())
        }
        fn handle(&mut self, _: Event, _: &Ctx) -> Result<()> {
            Ok(())
        }
        fn tick(&mut self, _: &Ctx) -> Result<()> {
            let _ = self.1.send(());
            Ok(())
        }
    }

    #[test]
    fn waker_runs_tick_and_dropping_handle_stops_worker() {
        let (wtx, wrx) = mpsc::channel();
        let (ttx, trx) = mpsc::channel();
        let ctx = Ctx::new(ControlKind::Dial, |_| {});
        let handle = spawn("test".into(), Box::new(Probe(wtx, ttx)), ctx).unwrap();
        let waker = wrx.recv().unwrap();
        assert!(waker.wake());
        trx.recv_timeout(Duration::from_secs(2))
            .expect("wake runs tick");
        drop(handle);
        // The worker exits on Stop even though `waker` still holds a sender.
        let deadline = Instant::now() + Duration::from_secs(2);
        while waker.wake() {
            assert!(Instant::now() < deadline, "worker did not stop");
            thread::sleep(Duration::from_millis(10));
        }
    }
}
