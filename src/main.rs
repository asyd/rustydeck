mod actions;
mod config;
mod device;
mod keys;
mod protocol;
mod render;

use std::{
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use notify::{EventKind, RecursiveMode, Watcher};

use crate::{config::Config, device::Device, protocol::Input};

const KEEPALIVE_EVERY: Duration = Duration::from_secs(10);
const RECONNECT_EVERY: Duration = Duration::from_secs(2);
const RELOAD_DEBOUNCE: Duration = Duration::from_millis(300);

enum Event {
    Input { session: u64, input: Input },
    DeviceLost { session: u64, error: anyhow::Error },
    ConfigChanged,
    Shutdown,
}

const USAGE: &str = "\
usage: rustydeck [run] [--config PATH]   drive the keypad (default)
       rustydeck check [--config PATH]   validate the config and exit
       rustydeck probe                   locate the keypad and print its firmware (read-only)

Default config: ~/.config/rustydeck/config.toml. Logs: RUST_LOG=debug for raw inputs.";

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let mut args = std::env::args().skip(1);
    let mut cmd = None;
    let mut path = config::default_path();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" | "-c" => path = PathBuf::from(args.next().context("--config needs a path")?),
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            "run" | "check" | "probe" if cmd.is_none() => cmd = Some(arg),
            other => bail!("unexpected argument {other:?}\n\n{USAGE}"),
        }
    }

    if cmd.as_deref() == Some("probe") {
        let dev_path = device::find()?;
        let fw = Device::open(&dev_path)?.firmware_version()?;
        println!("{} (firmware {fw})", dev_path.display());
        return Ok(());
    }

    let cfg = config::load(&path)?;
    match cmd.as_deref() {
        Some("check") => {
            let keys = cfg.keys.iter().filter(|k| k.jpeg.is_some() || k.action.is_some()).count();
            let dials = cfg.dials.iter().filter(|d| **d != Default::default()).count();
            println!("{}: OK ({keys} keys, {dials} dials configured)", path.display());
            Ok(())
        }
        _ => run(path, cfg),
    }
}

fn run(path: PathBuf, mut cfg: Config) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let shutdown_tx = tx.clone();
    ctrlc::set_handler(move || {
        let _ = shutdown_tx.send(Event::Shutdown);
    })?;
    let _watcher = watch_config(&path, tx.clone())?;

    let mut session = 0u64;
    let mut last_error = String::new();
    loop {
        let mut dev = match connect(&cfg) {
            Ok(dev) => dev,
            Err(e) => {
                let msg = format!("{e:#}");
                if msg != last_error {
                    log::warn!("{msg}; retrying every {}s", RECONNECT_EVERY.as_secs());
                    last_error = msg;
                }
                if !idle(&rx, &path, &mut cfg) {
                    return Ok(());
                }
                continue;
            }
        };
        last_error.clear();
        session += 1;
        spawn_reader(&dev, session, tx.clone())?;

        match drive(&mut dev, session, &rx, &path, &mut cfg) {
            Ok(()) => {
                log::info!("shutting down");
                if let Err(e) = dev.shutdown() {
                    log::warn!("clearing device on exit: {e:#}");
                }
                return Ok(());
            }
            Err(e) => log::warn!("device lost: {e:#}"),
        }
    }
}

fn connect(cfg: &Config) -> Result<Device> {
    let path = device::find()?;
    let mut dev = Device::open(&path)?;
    match dev.firmware_version() {
        Ok(fw) => log::info!("connected to {} (firmware {fw})", path.display()),
        Err(e) => log::info!("connected to {} (firmware unknown: {e:#})", path.display()),
    }
    if opendeck_running() {
        log::warn!("OpenDeck is running and will fight over the device; quit it first");
    }
    dev.init(cfg.brightness)?;
    apply(&mut dev, None, cfg)?;
    Ok(dev)
}

/// Pushes what differs between `old` and `new` to the device.
fn apply(dev: &mut Device, old: Option<&Config>, new: &Config) -> Result<()> {
    if old.is_some_and(|o| o.brightness != new.brightness) {
        dev.set_brightness(new.brightness)?;
    }
    let mut dirty = false;
    for (i, key) in new.keys.iter().enumerate() {
        let before = old.map(|o| &o.keys[i].jpeg);
        if before == Some(&key.jpeg) || (before.is_none() && key.jpeg.is_none()) {
            continue;
        }
        dev.set_key_image(i, key.jpeg.as_deref())?;
        dirty = true;
    }
    if dirty {
        dev.flush()?;
    }
    Ok(())
}

/// Main loop while a device is connected. `Ok` means a clean shutdown was requested.
fn drive(
    dev: &mut Device,
    session: u64,
    rx: &Receiver<Event>,
    path: &Path,
    cfg: &mut Config,
) -> Result<()> {
    let mut next_keepalive = Instant::now() + KEEPALIVE_EVERY;
    let mut reload_at: Option<Instant> = None;
    loop {
        let deadline = reload_at.map_or(next_keepalive, |r| r.min(next_keepalive));
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Event::Input { session: s, input }) if s == session => dispatch(cfg, input),
            Ok(Event::Input { .. }) => {}
            Ok(Event::DeviceLost { session: s, error }) if s == session => return Err(error),
            Ok(Event::DeviceLost { .. }) => {}
            Ok(Event::ConfigChanged) => reload_at = Some(Instant::now() + RELOAD_DEBOUNCE),
            Ok(Event::Shutdown) => return Ok(()),
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
            Err(RecvTimeoutError::Timeout) => {}
        }
        let now = Instant::now();
        if reload_at.is_some_and(|r| now >= r) {
            reload_at = None;
            if let Some(new) = reload(path) {
                apply(dev, Some(cfg), &new)?;
                *cfg = new;
            }
        }
        if now >= next_keepalive {
            dev.keepalive()?;
            next_keepalive = now + KEEPALIVE_EVERY;
        }
    }
}

/// Waits between reconnection attempts while still honouring reloads and shutdown.
/// Returns `false` when the daemon should exit.
fn idle(rx: &Receiver<Event>, path: &Path, cfg: &mut Config) -> bool {
    let until = Instant::now() + RECONNECT_EVERY;
    let mut reload_pending = false;
    loop {
        match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(Event::Shutdown) | Err(RecvTimeoutError::Disconnected) => return false,
            Ok(Event::ConfigChanged) => reload_pending = true,
            Ok(_) => {}
            Err(RecvTimeoutError::Timeout) => break,
        }
    }
    if reload_pending && let Some(new) = reload(path) {
        *cfg = new;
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

fn dispatch(cfg: &Config, input: Input) {
    log::debug!("input: {input:?}");
    let (label, action) = match input {
        Input::KeyDown(k) => (format!("key {}", k + 1), &cfg.keys[k].action),
        Input::DialTurn(d, 1) => (format!("dial {} cw", d + 1), &cfg.dials[d].cw),
        Input::DialTurn(d, _) => (format!("dial {} ccw", d + 1), &cfg.dials[d].ccw),
        Input::DialPress(d) => (format!("dial {} press", d + 1), &cfg.dials[d].press),
        Input::KeyUp(_) | Input::Touch(_) | Input::Swipe(_) => return,
    };
    match action {
        Some(action) => actions::spawn(label, action.clone()),
        None => log::debug!("{label}: no action bound"),
    }
}

fn spawn_reader(dev: &Device, session: u64, tx: Sender<Event>) -> Result<()> {
    let mut reader = dev.reader()?;
    thread::Builder::new().name("hid reader".into()).spawn(move || {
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
    let dir = path.parent().context("config path has no parent directory")?.to_owned();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(ev) = res
            && matches!(ev.kind, EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_))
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
    std::fs::read_dir("/proc").into_iter().flatten().flatten().any(|e| {
        std::fs::read_to_string(e.path().join("comm")).is_ok_and(|c| c.trim() == "opendeck")
    })
}
