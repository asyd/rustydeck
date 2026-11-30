mod actions;
mod appicon;
mod config;
mod device;
mod focus;
mod hass;
mod icons;
mod keys;
mod plugin;
mod preview;
mod protocol;
mod render;

use std::{
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use image::{RgbImage, imageops};
use notify::{EventKind, RecursiveMode, Watcher};

use crate::{
    config::{Config, Key},
    device::Device,
    focus::WmClass,
    plugin::{Binding, ControlKind, Ctx, Frame, Request},
    protocol::{DIAL_COUNT, Input, KEY_COUNT, STRIP_HEIGHT, STRIP_SEGMENT_WIDTH, STRIP_WIDTH},
};

const KEEPALIVE_EVERY: Duration = Duration::from_secs(10);
const RECONNECT_EVERY: Duration = Duration::from_secs(2);
const RELOAD_DEBOUNCE: Duration = Duration::from_millis(300);
/// Focus changes are applied once the focus has settled this long, so quick
/// alt-tabbing does not flash every application's keys.
const FOCUS_DEBOUNCE: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Control {
    Key(usize),
    Dial(usize),
}

enum Event {
    Input {
        session: u64,
        input: Input,
    },
    DeviceLost {
        session: u64,
        error: anyhow::Error,
    },
    /// A plugin drew something. `worker` identifies the plugin instance, so
    /// frames from a worker replaced by a reload are ignored.
    PluginFrame {
        control: Control,
        worker: u64,
        frame: Option<Frame>,
    },
    /// A plugin asked something of the main loop (see [`Request`]).
    PluginRequest {
        control: Control,
        worker: u64,
        request: Request,
    },
    ConfigChanged,
    /// The focused application changed (`None`: no application).
    Focus(Option<WmClass>),
    Shutdown,
}

const USAGE: &str = "\
usage: rustydeck [run] [--config PATH]   drive the keypad (default)
       rustydeck check [--config PATH]   validate the config and exit
       rustydeck probe                   locate the keypad and print its firmware (read-only)
       rustydeck preview [--config PATH] [-o FILE] [--wait SECS]
                                         render what the keypad would show to a PNG
                                         (default preview.png, plugins get 3 s to draw)

Default config: ~/.config/rustydeck/config.toml. Logs: RUST_LOG=debug for raw inputs.";

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let mut args = std::env::args().skip(1);
    let mut cmd = None;
    let mut path = config::default_path();
    let mut output = PathBuf::from("preview.png");
    let mut wait = Duration::from_secs(3);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" | "-c" => {
                path = PathBuf::from(args.next().context("--config needs a path")?)
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            "--output" | "-o" => {
                output = PathBuf::from(args.next().context("--output needs a path")?)
            }
            "--wait" => {
                let secs: f64 = args
                    .next()
                    .context("--wait needs a number of seconds")?
                    .parse()
                    .context("--wait: not a number")?;
                wait = Duration::from_secs_f64(secs.clamp(0.0, 60.0));
            }
            "run" | "check" | "probe" | "preview" if cmd.is_none() => cmd = Some(arg),
            other => bail!("unexpected argument {other:?}\n\n{USAGE}"),
        }
    }

    if cmd.as_deref() == Some("probe") {
        let dev_path = device::find()?;
        let fw = Device::open(&dev_path)?.firmware_version()?;
        let strip = if protocol::strip_supported(&fw) {
            "supported"
        } else {
            "not supported"
        };
        println!(
            "{} (firmware {fw}, touch-strip image {strip})",
            dev_path.display()
        );
        return Ok(());
    }

    let cfg = config::load(&path)?;
    match cmd.as_deref() {
        Some("check") => {
            let keys = cfg
                .keys
                .iter()
                .filter(|k| k.jpeg.is_some() || k.binding.is_some())
                .count();
            let dials = cfg
                .dials
                .iter()
                .filter(|d| d.image.is_some() || d.binding.is_some())
                .count();
            println!(
                "{}: OK ({keys} keys, {dials} dials, {} app profiles configured)",
                path.display(),
                cfg.apps.len()
            );
            Ok(())
        }
        Some("preview") => preview::run(cfg, &output, wait),
        _ => run(path, cfg),
    }
}

fn run(path: PathBuf, cfg: Config) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let shutdown_tx = tx.clone();
    ctrlc::set_handler(move || {
        let _ = shutdown_tx.send(Event::Shutdown);
    })?;
    let _watcher = watch_config(&path, tx.clone())?;
    let focus_tx = tx.clone();
    focus::spawn(move |app| focus_tx.send(Event::Focus(app)).is_ok())?;
    let mut state = State::new(cfg, tx.clone());

    let mut session = 0u64;
    let mut last_error = String::new();
    loop {
        let mut conn = match Connection::open(&state) {
            Ok(conn) => conn,
            Err(e) => {
                let msg = format!("{e:#}");
                if msg != last_error {
                    log::warn!("{msg}; retrying every {}s", RECONNECT_EVERY.as_secs());
                    last_error = msg;
                }
                if !idle(&rx, &path, &mut state) {
                    return Ok(());
                }
                continue;
            }
        };
        last_error.clear();
        session += 1;
        spawn_reader(&conn.dev, session, tx.clone())?;

        match drive(&mut conn, session, &rx, &path, &mut state) {
            Ok(()) => {
                log::info!("shutting down");
                if let Err(e) = conn.dev.shutdown() {
                    log::warn!("clearing device on exit: {e:#}");
                }
                return Ok(());
            }
            Err(e) => log::warn!("device lost: {e:#}"),
        }
    }
}

/// Everything the panels should show at a given moment.
#[derive(Clone, PartialEq)]
struct Screen {
    brightness: u8,
    keys: [Option<Vec<u8>>; KEY_COUNT],
    /// Whole touch strip, or `None` when nothing is drawn on it.
    strip: Option<RgbImage>,
}

/// An open device plus what we last sent to it, so only changes go over USB.
struct Connection {
    dev: Device,
    shown: Screen,
    strip_supported: bool,
}

impl Connection {
    fn open(state: &State) -> Result<Self> {
        let path = device::find()?;
        let mut dev = Device::open(&path)?;
        let strip_supported = match dev.firmware_version() {
            Ok(fw) => {
                let ok = protocol::strip_supported(&fw);
                log::info!("connected to {} (firmware {fw})", path.display());
                if !ok {
                    log::warn!(
                        "firmware {fw} cannot show a full touch-strip image; dial images are disabled"
                    );
                }
                ok
            }
            Err(e) => {
                log::warn!(
                    "connected to {} (firmware unknown: {e:#}); dial images are disabled",
                    path.display()
                );
                false
            }
        };
        if opendeck_running() {
            log::warn!("OpenDeck is running and will fight over the device; quit it first");
        }
        let brightness = state.cfg.brightness;
        dev.init(brightness)?; // also clears every panel
        let mut conn = Self {
            dev,
            shown: Screen {
                brightness,
                keys: Default::default(),
                strip: None,
            },
            strip_supported,
        };
        conn.sync(state)?;
        Ok(conn)
    }

    /// Sends whatever differs between what is shown and what `state` wants.
    fn sync(&mut self, state: &State) -> Result<()> {
        let want = state.screen(self.strip_supported);
        if want == self.shown {
            return Ok(());
        }
        if want.brightness != self.shown.brightness {
            self.dev.set_brightness(want.brightness)?;
        }
        let mut dirty = false;
        for (i, jpeg) in want.keys.iter().enumerate() {
            if *jpeg != self.shown.keys[i] {
                self.dev.set_key_image(i, jpeg.as_deref())?;
                dirty = true;
            }
        }
        if want.strip != self.shown.strip {
            let jpeg = match &want.strip {
                Some(img) => Some(render::encode_panel(img, render::STRIP_MAX_JPEG)?),
                None => None,
            };
            self.dev.set_strip_image(jpeg.as_deref())?;
            dirty = true;
        }
        if dirty {
            self.dev.flush()?;
        }
        self.shown = want;
        Ok(())
    }
}

/// Main loop while a device is connected. `Ok` means a clean shutdown was requested.
fn drive(
    conn: &mut Connection,
    session: u64,
    rx: &Receiver<Event>,
    path: &Path,
    state: &mut State,
) -> Result<()> {
    let mut next_keepalive = Instant::now() + KEEPALIVE_EVERY;
    let mut reload_at: Option<Instant> = None;
    let mut focus_at: Option<(Instant, Option<WmClass>)> = None;
    loop {
        let deadline = [
            reload_at,
            focus_at.as_ref().map(|(at, _)| *at),
            state.overlay_deadline(),
        ]
        .into_iter()
        .flatten()
        .fold(next_keepalive, Instant::min);
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Event::Input { session: s, input }) if s == session => state.dispatch(input),
            Ok(Event::Input { .. }) => {}
            Ok(Event::DeviceLost { session: s, error }) if s == session => return Err(error),
            Ok(Event::DeviceLost { .. }) => {}
            Ok(Event::PluginFrame {
                control,
                worker,
                frame,
            }) => {
                if state.set_frame(control, worker, frame) {
                    conn.sync(state)?;
                }
            }
            Ok(Event::PluginRequest {
                control,
                worker,
                request,
            }) => {
                if state.request(control, worker, request) {
                    conn.sync(state)?;
                }
            }
            Ok(Event::ConfigChanged) => reload_at = Some(Instant::now() + RELOAD_DEBOUNCE),
            Ok(Event::Focus(app)) => focus_at = Some((Instant::now() + FOCUS_DEBOUNCE, app)),
            Ok(Event::Shutdown) | Err(RecvTimeoutError::Disconnected) => return Ok(()),
            Err(RecvTimeoutError::Timeout) => {}
        }
        let now = Instant::now();
        if state.overlay_deadline().is_some_and(|at| now >= at) && state.end_overlay() {
            conn.sync(state)?;
        }
        if focus_at.as_ref().is_some_and(|(at, _)| now >= *at)
            && let Some((_, app)) = focus_at.take()
            && state.set_focus(app)
        {
            conn.sync(state)?;
        }
        if reload_at.is_some_and(|r| now >= r) {
            reload_at = None;
            if let Some(new) = reload(path) {
                state.replace(new);
                conn.sync(state)?;
            }
        }
        if now >= next_keepalive {
            conn.dev.keepalive()?;
            next_keepalive = now + KEEPALIVE_EVERY;
        }
    }
}

/// Waits between reconnection attempts while still honouring reloads, plugin
/// frames and shutdown. Returns `false` when the daemon should exit.
fn idle(rx: &Receiver<Event>, path: &Path, state: &mut State) -> bool {
    let until = Instant::now() + RECONNECT_EVERY;
    let mut reload_pending = false;
    loop {
        match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(Event::Shutdown) | Err(RecvTimeoutError::Disconnected) => return false,
            Ok(Event::ConfigChanged) => reload_pending = true,
            Ok(Event::Focus(app)) => {
                state.set_focus(app);
            }
            Ok(Event::PluginFrame {
                control,
                worker,
                frame,
            }) => {
                state.set_frame(control, worker, frame);
            }
            Ok(Event::PluginRequest {
                control,
                worker,
                request,
            }) => {
                state.request(control, worker, request);
            }
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => break,
        }
    }
    if reload_pending && let Some(new) = reload(path) {
        state.replace(new);
    }
    true
}

fn reload(path: &Path) -> Option<Config> {
    match config::load(path) {
        Ok(cfg) => {
            log::info!("reloaded {}", path.display());
            Some(cfg)
        }
        Err(e) => {
            log::error!("keeping previous config: {e:#}");
            None
        }
    }
}

/// A running plugin instance bound to one control, and its latest image.
#[derive(Default)]
struct Slot {
    /// What the worker was started for, to restart it only when that changes.
    binding: Option<Binding>,
    worker: Option<(u64, plugin::Handle)>,
    frame: Option<Frame>,
}

/// The active config plus one plugin worker per bound control.
struct State {
    cfg: Config,
    /// Focused application, and the index of its `[[app]]` profile if any.
    focus: Option<WmClass>,
    app: Option<usize>,
    keys: Vec<Slot>,
    dials: Vec<Slot>,
    /// Dials temporarily taken by a plugin (see [`Request::TakeDials`]).
    overlay: Option<Overlay>,
    next_worker: u64,
    tx: Sender<Event>,
}

/// Dials lent to a plugin: their own workers keep running (and drawing) behind.
struct Overlay {
    owner: Control,
    owner_worker: u64,
    /// One per dial; a slot without worker leaves that dial to its own binding.
    dials: Vec<Slot>,
    idle: Duration,
    last_used: Instant,
}

impl State {
    fn new(cfg: Config, tx: Sender<Event>) -> Self {
        let mut state = Self {
            cfg: Config::default(),
            focus: None,
            app: None,
            keys: (0..KEY_COUNT).map(|_| Slot::default()).collect(),
            dials: (0..DIAL_COUNT).map(|_| Slot::default()).collect(),
            overlay: None,
            next_worker: 0,
            tx,
        };
        state.replace(cfg);
        state
    }

    /// Swaps in a new config. Only controls whose binding changed get a fresh
    /// plugin; the others keep their worker (and its state and image).
    /// Dropping an old sender stops that worker once it has drained its queue.
    fn replace(&mut self, cfg: Config) {
        self.cfg = cfg;
        self.app = self.cfg.app_for(self.focus.as_ref());
        self.refresh(true);
    }

    /// Switches to the keys of the newly focused application. Returns `true`
    /// if what the keys do or show changed.
    fn set_focus(&mut self, focus: Option<WmClass>) -> bool {
        let app = self.cfg.app_for(focus.as_ref());
        self.focus = focus;
        if app == self.app {
            return false;
        }
        match app {
            Some(a) => log::info!(
                "{} focused: using its keys",
                self.cfg.apps[a].classes.join(", ")
            ),
            None => log::info!("back to the default keys"),
        }
        self.app = app;
        self.refresh(false);
        true
    }

    /// Key `i` as currently in effect: the focused application's, else the default.
    fn key(&self, i: usize) -> &Key {
        self.app
            .and_then(|a| self.cfg.apps[a].keys[i].as_ref())
            .unwrap_or(&self.cfg.keys[i])
    }

    /// Restarts the workers whose binding is no longer the one in effect, and
    /// with `retry_failed` also those that failed to start (a reload may fix them).
    fn refresh(&mut self, retry_failed: bool) {
        let controls = (0..KEY_COUNT)
            .map(Control::Key)
            .chain((0..DIAL_COUNT).map(Control::Dial));
        for control in controls.collect::<Vec<_>>() {
            let want = self.binding(control).0;
            let slot = match control {
                Control::Key(i) => &self.keys[i],
                Control::Dial(i) => &self.dials[i],
            };
            if slot.binding != *want || (retry_failed && slot.worker.is_none()) {
                self.start(control);
            }
        }
    }

    fn binding(&self, control: Control) -> (&Option<Binding>, ControlKind, String) {
        match control {
            Control::Key(i) => (
                &self.key(i).binding,
                ControlKind::Key,
                format!("key {}", i + 1),
            ),
            Control::Dial(i) => (
                &self.cfg.dials[i].binding,
                ControlKind::Dial,
                format!("dial {}", i + 1),
            ),
        }
    }

    fn slot(&mut self, control: Control) -> &mut Slot {
        match control {
            Control::Key(i) => &mut self.keys[i],
            Control::Dial(i) => &mut self.dials[i],
        }
    }

    fn start(&mut self, control: Control) {
        if self.overlay.as_ref().is_some_and(|o| o.owner == control) {
            self.end_overlay();
        }
        let (binding, kind, label) = self.binding(control);
        let binding = binding.clone();
        let worker =
            binding
                .as_ref()
                .and_then(|binding| match plugin::instantiate(binding, kind) {
                    Ok(p) => self.spawn_worker(control, kind, label, p),
                    Err(e) => {
                        log::error!("{label}: {e:#}");
                        None
                    }
                });
        *self.slot(control) = Slot {
            binding,
            worker,
            frame: None,
        };
    }

    /// Runs `plugin` on a new worker whose frames and requests are tagged
    /// with `control` and a fresh worker id.
    fn spawn_worker(
        &mut self,
        control: Control,
        kind: ControlKind,
        label: String,
        plugin: Box<dyn plugin::Plugin>,
    ) -> Option<(u64, plugin::Handle)> {
        self.next_worker += 1;
        let worker = self.next_worker;
        let (frames, requests) = (self.tx.clone(), self.tx.clone());
        let ctx = Ctx::new(kind, move |frame| {
            let _ = frames.send(Event::PluginFrame {
                control,
                worker,
                frame,
            });
        })
        .on_request(move |request| {
            let _ = requests.send(Event::PluginRequest {
                control,
                worker,
                request,
            });
        });
        match plugin::spawn(label.clone(), plugin, ctx) {
            Ok(handle) => Some((worker, handle)),
            Err(e) => {
                log::error!("{label}: {e:#}");
                None
            }
        }
    }

    fn is_current(&self, control: Control, worker: u64) -> bool {
        let slot = match control {
            Control::Key(i) => &self.keys[i],
            Control::Dial(i) => &self.dials[i],
        };
        slot.worker.as_ref().map(|(id, _)| *id) == Some(worker)
    }

    /// Records a plugin image. Returns `true` if it is current (not from a stale worker).
    fn set_frame(&mut self, control: Control, worker: u64, frame: Option<Frame>) -> bool {
        if let (Control::Dial(i), Some(overlay)) = (control, &mut self.overlay) {
            let slot = &mut overlay.dials[i];
            if slot.worker.as_ref().map(|(id, _)| *id) == Some(worker) {
                slot.frame = frame;
                return true;
            }
        }
        if !self.is_current(control, worker) {
            return false;
        }
        self.slot(control).frame = frame;
        true
    }

    /// Handles a plugin request. Returns `true` if what is shown may have changed.
    fn request(&mut self, control: Control, worker: u64, request: Request) -> bool {
        if !self.is_current(control, worker) {
            return false; // from a worker that a reload replaced, or from a lent dial
        }
        match request {
            Request::TakeDials { plugins, idle } => {
                self.end_overlay();
                let mut dials: Vec<Slot> = (0..DIAL_COUNT).map(|_| Slot::default()).collect();
                for (i, p) in plugins.into_iter().enumerate().take(DIAL_COUNT) {
                    if let Some(p) = p {
                        let label = format!("dial {} (lent)", i + 1);
                        dials[i].worker =
                            self.spawn_worker(Control::Dial(i), ControlKind::Dial, label, p);
                    }
                }
                log::info!(
                    "dials lent to {control:?} (idle timeout {}s)",
                    idle.as_secs()
                );
                self.overlay = Some(Overlay {
                    owner: control,
                    owner_worker: worker,
                    dials,
                    idle,
                    last_used: Instant::now(),
                });
                true
            }
            Request::ReleaseDials => {
                self.overlay.as_ref().is_some_and(|o| o.owner == control) && self.end_overlay()
            }
        }
    }

    /// When the lent dials go back, if nothing uses them before.
    fn overlay_deadline(&self) -> Option<Instant> {
        self.overlay.as_ref().map(|o| o.last_used + o.idle)
    }

    /// Gives the lent dials back (stopping their workers) and tells their
    /// borrower. Returns `false` if no dial was lent.
    fn end_overlay(&mut self) -> bool {
        let Some(overlay) = self.overlay.take() else {
            return false;
        };
        log::info!("dials back from {:?}", overlay.owner);
        if self.is_current(overlay.owner, overlay.owner_worker)
            && let Some((_, handle)) = &self.slot(overlay.owner).worker
        {
            handle.send(plugin::Event::DialsReleased);
        }
        true
    }

    /// What the panels should show: plugin images win over config images.
    fn screen(&self, strip_supported: bool) -> Screen {
        let keys = std::array::from_fn(|i| match &self.keys[i].frame {
            Some(Frame::Key(jpeg)) => Some(jpeg.clone()),
            _ => self.key(i).jpeg.clone(),
        });
        let segments: Vec<Option<&RgbImage>> = (0..DIAL_COUNT)
            .map(|i| match self.lent(i) {
                Some(slot) => match &slot.frame {
                    Some(Frame::Segment(img)) => Some(img),
                    _ => None,
                },
                None => match &self.dials[i].frame {
                    Some(Frame::Segment(img)) => Some(img),
                    _ => self.cfg.dials[i].image.as_ref(),
                },
            })
            .collect();
        let strip = (strip_supported && segments.iter().any(Option::is_some)).then(|| {
            let mut strip = RgbImage::new(STRIP_WIDTH, STRIP_HEIGHT);
            for (i, seg) in segments.iter().enumerate() {
                if let Some(seg) = seg {
                    imageops::replace(&mut strip, *seg, (i as u32 * STRIP_SEGMENT_WIDTH) as i64, 0);
                }
            }
            strip
        });
        Screen {
            brightness: self.cfg.brightness,
            keys,
            strip,
        }
    }

    /// The lent slot of dial `i`, if that dial is currently lent.
    fn lent(&self, i: usize) -> Option<&Slot> {
        self.overlay
            .as_ref()
            .map(|o| &o.dials[i])
            .filter(|s| s.worker.is_some())
    }

    /// Sends an input to the plugin it belongs to (a lent dial's borrower first).
    fn dispatch(&mut self, input: Input) {
        log::debug!("input: {input:?}");
        let (slot, event) = match input {
            Input::KeyDown(k) => (&self.keys[k], plugin::Event::Press),
            Input::KeyUp(k) => (&self.keys[k], plugin::Event::Release),
            Input::DialPress(d) | Input::DialTurn(d, _) => {
                let event = match input {
                    Input::DialTurn(_, n) => plugin::Event::Turn(n.into()),
                    _ => plugin::Event::Press,
                };
                match self.lent(d) {
                    Some(slot) => {
                        if let Some((_, handle)) = &slot.worker {
                            handle.send(event);
                        }
                        if let Some(o) = &mut self.overlay {
                            o.last_used = Instant::now();
                        }
                        return;
                    }
                    None => (&self.dials[d], event),
                }
            }
            Input::Touch(_) | Input::Swipe(_) => return,
        };
        if let Some((_, handle)) = &slot.worker {
            handle.send(event);
        }
    }
}

fn spawn_reader(dev: &Device, session: u64, tx: Sender<Event>) -> Result<()> {
    let mut reader = dev.reader()?;
    thread::Builder::new()
        .name("hid reader".into())
        .spawn(move || {
            loop {
                match reader.read() {
                    Ok(report) => {
                        log::trace!("raw input: {:02x?}", &report[..report.len().min(16)]);
                        if let Some(input) = protocol::decode_input(&report)
                            && tx.send(Event::Input { session, input }).is_err()
                        {
                            return;
                        }
                    }
                    Err(error) => {
                        let _ = tx.send(Event::DeviceLost { session, error });
                        return;
                    }
                }
            }
        })?;
    Ok(())
}

/// Watches the config file's directory (recursively, so icons next to it count too).
fn watch_config(path: &Path, tx: Sender<Event>) -> Result<notify::RecommendedWatcher> {
    let dir = path
        .parent()
        .context("config path has no parent directory")?
        .to_owned();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(ev) = res
            && matches!(
                ev.kind,
                EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
            )
        {
            let _ = tx.send(Event::ConfigChanged);
        }
    })?;
    watcher
        .watch(&dir, RecursiveMode::Recursive)
        .with_context(|| format!("watching {}", dir.display()))?;
    Ok(watcher)
}

fn opendeck_running() -> bool {
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            std::fs::read_to_string(e.path().join("comm")).is_ok_and(|c| c.trim() == "opendeck")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Forwards every event it gets.
    struct Recorder(Sender<plugin::Event>);

    impl plugin::Plugin for Recorder {
        fn handle(&mut self, event: plugin::Event, _: &Ctx) -> Result<()> {
            let _ = self.0.send(event);
            Ok(())
        }
    }

    fn recv(rx: &Receiver<plugin::Event>) -> plugin::Event {
        rx.recv_timeout(Duration::from_secs(2)).expect("an event")
    }

    #[test]
    fn lends_dials_and_takes_them_back() {
        let (tx, _rx) = mpsc::channel();
        let mut state = State::new(Config::default(), tx);
        let (owner_tx, owner_rx) = mpsc::channel();
        let key = Control::Key(0);
        let worker = state
            .spawn_worker(
                key,
                ControlKind::Key,
                "key".into(),
                Box::new(Recorder(owner_tx)),
            )
            .unwrap();
        let owner = worker.0;
        state.keys[0].worker = Some(worker);

        let (dial_tx, dial_rx) = mpsc::channel();
        let take = Request::TakeDials {
            plugins: vec![None, Some(Box::new(Recorder(dial_tx)))],
            idle: Duration::from_secs(10),
        };
        // A stale worker cannot take the dials.
        assert!(!state.request(key, owner + 100, Request::ReleaseDials));
        assert!(state.request(key, owner, take));
        assert!(state.overlay_deadline().is_some());
        assert!(state.lent(0).is_none() && state.lent(1).is_some());

        state.dispatch(Input::DialTurn(1, 3));
        assert_eq!(recv(&dial_rx), plugin::Event::Turn(3));

        assert!(state.request(key, owner, Request::ReleaseDials));
        assert_eq!(recv(&owner_rx), plugin::Event::DialsReleased);
        assert!(state.overlay_deadline().is_none() && state.lent(1).is_none());
        assert!(!state.end_overlay());
    }
}
