//! Follows which application has the focus, through the window manager's
//! `_NET_ACTIVE_WINDOW` (EWMH) on the X11 root window.
//!
//! Applications are identified by `WM_CLASS` (e.g. `"pianoglow"`, `"firefox"`),
//! which is stable, unlike window titles. Short-lived non-application windows
//! (panels, popups, launchers, notifications) are ignored, so the previous
//! application stays current while they hold the focus.

use std::{thread, time::Duration};

use anyhow::{Context, Result};
use x11rb::{
    connection::Connection,
    errors::ReplyError,
    protocol::{
        Event,
        xproto::{
            Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask,
            GetPropertyReply, Window,
        },
    },
    rust_connection::RustConnection,
};

const RETRY_EVERY: Duration = Duration::from_secs(5);

/// The two halves of `WM_CLASS`: instance name and class name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WmClass {
    pub instance: String,
    pub class: String,
}

impl WmClass {
    /// Case-insensitive match against either half, as `xdotool` users expect.
    pub fn matches(&self, name: &str) -> bool {
        self.instance.eq_ignore_ascii_case(name) || self.class.eq_ignore_ascii_case(name)
    }
}

impl std::fmt::Display for WmClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.instance == self.class {
            write!(f, "{}", self.class)
        } else {
            write!(f, "{}/{}", self.instance, self.class)
        }
    }
}

/// Starts a thread calling `on_change` with the focused application (`None`:
/// no application, e.g. the desktop) each time it changes, starting with the
/// current one. Without an X server it keeps retrying quietly.
pub fn spawn(on_change: impl Fn(Option<WmClass>) -> bool + Send + 'static) -> Result<()> {
    thread::Builder::new()
        .name("focus watcher".into())
        .spawn(move || {
            let mut last_error = String::new();
            loop {
                match watch(&on_change) {
                    Ok(()) => return, // receiver gone: daemon exiting
                    Err(e) => {
                        let msg = format!("{e:#}");
                        if msg != last_error {
                            log::warn!(
                                "focus tracking unavailable: {msg}; retrying every {}s",
                                RETRY_EVERY.as_secs()
                            );
                            last_error = msg;
                        }
                    }
                }
                thread::sleep(RETRY_EVERY);
            }
        })?;
    Ok(())
}

struct Atoms {
    active: Atom,
    wtype: Atom,
    normal: Atom,
    dialog: Atom,
    desktop: Atom,
}

/// What the newly active window means for the current application.
#[derive(Debug, PartialEq)]
enum Seen {
    App(Option<WmClass>),
    /// A transient helper window: keep the previous application.
    Ignore,
}

fn watch(on_change: &impl Fn(Option<WmClass>) -> bool) -> Result<()> {
    let (conn, screen) = x11rb::connect(None).context("connecting to X11 display")?;
    let root = conn.setup().roots[screen].root;
    let atom = |name: &str| -> Result<Atom> {
        Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
    };
    let atoms = Atoms {
        active: atom("_NET_ACTIVE_WINDOW")?,
        wtype: atom("_NET_WM_WINDOW_TYPE")?,
        normal: atom("_NET_WM_WINDOW_TYPE_NORMAL")?,
        dialog: atom("_NET_WM_WINDOW_TYPE_DIALOG")?,
        desktop: atom("_NET_WM_WINDOW_TYPE_DESKTOP")?,
    };
    conn.change_window_attributes(
        root,
        &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )?
    .check()?;
    log::info!("following the focused application");

    let mut last = None;
    let mut report = |seen: Seen| -> bool {
        match seen {
            Seen::App(app) if last.as_ref() != Some(&app) => {
                log::debug!(
                    "focus: {}",
                    app.as_ref().map_or("-".into(), |a| a.to_string())
                );
                last = Some(app.clone());
                on_change(app)
            }
            _ => true,
        }
    };
    if !report(active(&conn, root, &atoms)?) {
        return Ok(());
    }
    loop {
        if let Event::PropertyNotify(e) = conn.wait_for_event()?
            && e.window == root
            && e.atom == atoms.active
            && !report(active(&conn, root, &atoms)?)
        {
            return Ok(());
        }
    }
}

fn active(conn: &RustConnection, root: Window, atoms: &Atoms) -> Result<Seen> {
    let Some(reply) = property(conn, root, atoms.active, AtomEnum::WINDOW.into())? else {
        return Ok(Seen::App(None));
    };
    let win = reply.value32().and_then(|mut v| v.next()).unwrap_or(0);
    if win == 0 {
        return Ok(Seen::App(None));
    }
    // The window may be gone already (closed right after being focused).
    let Some(types) = property(conn, win, atoms.wtype, AtomEnum::ATOM.into())? else {
        return Ok(Seen::Ignore);
    };
    let types: Vec<Atom> = types.value32().map(Iterator::collect).unwrap_or_default();
    if types.contains(&atoms.desktop) {
        return Ok(Seen::App(None));
    }
    if !types.is_empty()
        && !types
            .iter()
            .any(|t| *t == atoms.normal || *t == atoms.dialog)
    {
        return Ok(Seen::Ignore);
    }
    let Some(class) = property(
        conn,
        win,
        AtomEnum::WM_CLASS.into(),
        AtomEnum::STRING.into(),
    )?
    else {
        return Ok(Seen::Ignore);
    };
    Ok(Seen::App(parse_wm_class(&class.value)))
}

/// Reads a property; `None` when the window no longer exists.
fn property(
    conn: &RustConnection,
    win: Window,
    prop: Atom,
    ty: Atom,
) -> Result<Option<GetPropertyReply>> {
    match conn.get_property(false, win, prop, ty, 0, 1024)?.reply() {
        Ok(reply) => Ok(Some(reply)),
        Err(ReplyError::X11Error(_)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// `WM_CLASS` is two NUL-terminated strings: instance then class.
fn parse_wm_class(raw: &[u8]) -> Option<WmClass> {
    let mut parts = raw
        .split(|b| *b == 0)
        .map(|s| String::from_utf8_lossy(s).into_owned());
    let instance = parts.next().filter(|s| !s.is_empty())?;
    let class = parts
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| instance.clone());
    Some(WmClass { instance, class })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_matches_wm_class() {
        let c = parse_wm_class(b"Navigator\0firefox\0").unwrap();
        assert_eq!(
            (c.instance.as_str(), c.class.as_str()),
            ("Navigator", "firefox")
        );
        assert!(c.matches("Firefox") && c.matches("navigator") && !c.matches("fire"));
        assert_eq!(parse_wm_class(b"pianoglow\0").unwrap().class, "pianoglow");
        assert_eq!(parse_wm_class(b""), None);
    }
}
