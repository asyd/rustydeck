//! Native key-combo injection through the X11 XTEST extension (via x11rb,
//! pure-Rust protocol, no libXtst needed). This is what xdotool does, and it
//! deliberately avoids the XDG RemoteDesktop portal, which KWin only offers on Wayland.
//!
//! Syntax (xdotool-like): combos separated by spaces, keys within a combo joined
//! by `+`, e.g. `"alt+F1"`, `"ctrl+shift+t"`, `"ctrl+c ctrl+v"`, `"XF86AudioPlay"`.

use std::{sync::OnceLock, thread, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use x11rb::{
    connection::{Connection, RequestConnection},
    protocol::{
        xproto::{ConnectionExt as _, KEY_PRESS_EVENT, KEY_RELEASE_EVENT},
        xtest::ConnectionExt as _,
    },
    wrapper::ConnectionExt as _,
};
use xkeysym::Keysym;

pub type Combo = Vec<Keysym>;

/// Parses and validates a key spec without touching the X server.
pub fn parse(spec: &str) -> Result<Vec<Combo>> {
    let combos: Vec<Combo> = spec
        .split_whitespace()
        .map(|combo| {
            combo
                .split('+')
                .map(|name| {
                    keysym_from_name(name).ok_or_else(|| anyhow!("unknown key name {name:?}"))
                })
                .collect()
        })
        .collect::<Result<_>>()?;
    if combos.is_empty() {
        bail!("empty key spec");
    }
    Ok(combos)
}

fn keysym_from_name(name: &str) -> Option<Keysym> {
    if name.is_empty() {
        return None;
    }
    let alias = match name.to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Some("Control_L"),
        "alt" => Some("Alt_L"),
        "shift" => Some("Shift_L"),
        "super" | "win" | "meta" | "logo" => Some("Super_L"),
        "altgr" => Some("ISO_Level3_Shift"),
        "enter" | "return" => Some("Return"),
        "esc" | "escape" => Some("Escape"),
        "del" | "delete" => Some("Delete"),
        "backspace" => Some("BackSpace"),
        "pgup" | "pageup" => Some("Prior"),
        "pgdn" | "pgdown" | "pagedown" => Some("Next"),
        "space" => Some("space"),
        "tab" => Some("Tab"),
        "up" => Some("Up"),
        "down" => Some("Down"),
        "left" => Some("Left"),
        "right" => Some("Right"),
        "home" => Some("Home"),
        "end" => Some("End"),
        "insert" | "ins" => Some("Insert"),
        "print" | "printscreen" => Some("Print"),
        "menu" => Some("Menu"),
        _ => None,
    };
    let table = name_table();
    let lookup = |n: &str| table.iter().find(|(k, _)| k == n).map(|(_, v)| *v);
    if let Some(sym) = alias.and_then(lookup).or_else(|| lookup(name)) {
        return Some(sym);
    }
    // Case-insensitive fallback ("f1", "xf86audioplay"), then single characters.
    if let Some((_, sym)) = table.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)) {
        return Some(*sym);
    }
    let mut chars = name.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Some(Keysym::from_char(c)),
        _ => None,
    }
}

/// X keysym names (`F1`, `Return`, `XF86AudioPlay`, …) built once from xkeysym's
/// keysym→name table, since the crate has no reverse lookup.
fn name_table() -> &'static [(String, Keysym)] {
    static TABLE: OnceLock<Vec<(String, Keysym)>> = OnceLock::new();
    TABLE.get_or_init(|| {
        (0..=0xFFFFu32)
            .chain(0x1008_0000..=0x1008_FFFF) // XF86 vendor keysyms
            .filter_map(|raw| {
                let sym = Keysym::new(raw);
                // "XK_F1" -> "F1", "XF86XK_AudioPlay" -> "XF86AudioPlay"
                sym.name().map(|n| (n.replacen("XK_", "", 1), sym))
            })
            .collect()
    })
}

/// Types the combos into the focused X11 window.
pub fn send(combos: &[Combo]) -> Result<()> {
    let (conn, screen_num) = x11rb::connect(None).context("connecting to X11 display")?;
    conn.extension_information(x11rb::protocol::xtest::X11_EXTENSION_NAME)?
        .ok_or_else(|| anyhow!("X server has no XTEST extension"))?;
    let root = conn.setup().roots[screen_num].root;

    let (min, max) = (conn.setup().min_keycode, conn.setup().max_keycode);
    let mapping = conn.get_keyboard_mapping(min, max - min + 1)?.reply()?;
    let per = mapping.keysyms_per_keycode as usize;
    // Returns (keycode, needs_shift).
    let find = |sym: Keysym| -> Option<(u8, bool)> {
        for column in 0..per.min(2) {
            for (i, codes) in mapping.keysyms.chunks(per).enumerate() {
                if codes.get(column) == Some(&sym.raw()) {
                    return Some((min + i as u8, column == 1));
                }
            }
        }
        None
    };
    let shift = find(Keysym::Shift_L).map(|(code, _)| code);

    let fake = |kind: u8, code: u8| -> Result<()> {
        conn.xtest_fake_input(kind, code, x11rb::CURRENT_TIME, root, 0, 0, 0)?;
        Ok(())
    };

    for combo in combos {
        let mut codes = Vec::new();
        for &sym in combo {
            let (code, needs_shift) = find(sym).ok_or_else(|| {
                anyhow!("no keycode for keysym {:?} in current layout", sym.name())
            })?;
            if needs_shift {
                let shift = shift.ok_or_else(|| anyhow!("no Shift key in layout"))?;
                if !codes.contains(&shift) {
                    codes.insert(0, shift);
                }
            }
            if !codes.contains(&code) {
                codes.push(code);
            }
        }
        for &code in &codes {
            fake(KEY_PRESS_EVENT, code)?;
        }
        conn.sync()?;
        thread::sleep(Duration::from_millis(12));
        for &code in codes.iter().rev() {
            fake(KEY_RELEASE_EVENT, code)?;
        }
        conn.sync()?;
        thread::sleep(Duration::from_millis(12));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_combos() {
        let combos = parse("alt+F1  ctrl+shift+t XF86AudioPlay a").unwrap();
        assert_eq!(combos[0], vec![Keysym::Alt_L, Keysym::F1]);
        assert_eq!(
            combos[1],
            vec![Keysym::Control_L, Keysym::Shift_L, Keysym::t]
        );
        assert_eq!(combos[2], vec![Keysym::XF86_AudioPlay]);
        assert_eq!(combos[3], vec![Keysym::a]);
        assert_eq!(parse("f1").unwrap()[0], vec![Keysym::F1]);
        assert_eq!(parse("Return").unwrap()[0], vec![Keysym::Return]);
    }

    #[test]
    fn rejects_unknown() {
        assert!(parse("ctrl+nosuchkey").is_err());
        assert!(parse("ctrl+").is_err());
        assert!(parse("   ").is_err());
    }
}
