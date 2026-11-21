//! Wire protocol of the AJAZZ AKP05 family (Streonor S10 Pro, `1500:3007`).
//!
//! Pure functions only: packet builders and input-report decoding. No I/O here,
//! so everything is unit-testable without hardware.
//!
//! Reference: github.com/ambiso/opendeck-akp05 (`src/mappings.rs`, `src/inputs.rs`,
//! `src/device.rs`) and its protocol crate github.com/ambiso/mirajazz
//! (`src/device.rs`), "protocol version 3".

/// HID payload size after the leading report-ID byte.
pub const PACKET_SIZE: usize = 1024;
/// Full output report length written to hidraw: report ID `0x00` + payload.
pub const REPORT_LEN: usize = PACKET_SIZE + 1;
/// Input reports are read into a buffer of this size.
pub const INPUT_LEN: usize = 512;

pub const KEY_COUNT: usize = 10;
pub const DIAL_COUNT: usize = 4;
pub const KEY_COLS: usize = 5;

/// Key LCDs are 112x112 JPEG, mounted upside down (rotate 180° before sending).
pub const KEY_IMAGE_SIZE: u32 = 112;

/// The touch strip above the dials: one 800x128 JPEG (also upside down) sent to
/// image slot 4. Each dial owns the quarter of the strip right above it.
pub const STRIP_WIDTH: u32 = 800;
pub const STRIP_HEIGHT: u32 = 128;
pub const STRIP_SEGMENT_WIDTH: u32 = STRIP_WIDTH / DIAL_COUNT as u32;
pub const STRIP_SLOT: u8 = 4;

/// Full-strip images need firmware `V3.S10.02.017` or later (per ambiso/opendeck-akp05,
/// tested by its contributors). Older firmwares only have four 176x112 segments,
/// which rustydeck does not drive.
pub fn strip_supported(firmware: &str) -> bool {
    let mut parts = firmware.trim_end_matches('\0').rsplitn(3, '.');
    let (Some(build), Some(series)) = (parts.next(), parts.next()) else {
        return false;
    };
    match (series.parse::<u8>(), build.parse::<u16>()) {
        (Ok(series), Ok(build)) => (series, build) >= (2, 17),
        _ => false,
    }
}

/// Usage page of the vendor-defined interface carrying the protocol.
pub const USAGE_PAGE: u16 = 0xFFA0;

/// Every command starts with `CRT\0\0` followed by an ASCII opcode and arguments.
fn command(op_and_args: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(REPORT_LEN);
    buf.push(0x00); // report ID
    buf.extend_from_slice(b"CRT\0\0");
    buf.extend_from_slice(op_and_args);
    buf.resize(REPORT_LEN, 0);
    buf
}

/// Wakes the display up. Sent once after opening the device.
pub fn cmd_init() -> Vec<u8> {
    command(b"DIS")
}

/// Brightness of the key LCDs, 0..=100.
pub fn cmd_brightness(percent: u8) -> Vec<u8> {
    command(&[b'L', b'I', b'G', 0, 0, percent.min(100)])
}

/// Must be sent periodically (every ~10s) or the device drops back to its idle screen.
pub fn cmd_keepalive() -> Vec<u8> {
    command(b"CONNECT")
}

/// Commits pending image uploads / clears to the screens.
pub fn cmd_flush() -> Vec<u8> {
    command(b"STP")
}

/// Clears every screen (needs a [`cmd_flush`] afterwards).
pub fn cmd_clear_all() -> Vec<u8> {
    command(&[b'C', b'L', b'E', 0, 0, 0, 0xFF])
}

/// Clears one image slot (needs a [`cmd_flush`] afterwards).
pub fn cmd_clear_slot(slot: u8) -> Vec<u8> {
    command(&[b'C', b'L', b'E', 0, 0, 0, slot + 1])
}

/// Clear + sleep, sent when the daemon exits so stale icons don't linger.
pub fn cmd_shutdown() -> [Vec<u8>; 2] {
    [
        command(&[b'C', b'L', b'E', 0, 0, b'D', b'C']),
        command(b"HAN"),
    ]
}

/// Image upload: a `BAT` header announcing length and slot, then the JPEG split
/// into zero-padded `PACKET_SIZE` chunks. Needs a [`cmd_flush`] afterwards.
pub fn image_reports(slot: u8, jpeg: &[u8]) -> Vec<Vec<u8>> {
    assert!(
        jpeg.len() <= u16::MAX as usize,
        "image too large for BAT header"
    );
    let len = jpeg.len() as u16;
    let mut reports = vec![command(&[
        b'B',
        b'A',
        b'T',
        0,
        0,
        (len >> 8) as u8,
        len as u8,
        slot + 1,
    ])];
    for chunk in jpeg.chunks(PACKET_SIZE) {
        let mut buf = Vec::with_capacity(REPORT_LEN);
        buf.push(0x00);
        buf.extend_from_slice(chunk);
        buf.resize(REPORT_LEN, 0);
        reports.push(buf);
    }
    reports
}

/// Maps a key index (0..10, row-major from the top-left) to its image slot.
///
/// The firmware numbers screens differently from inputs: the top row lives in
/// slots 10..=14 and the bottom row in slots 5..=9 (slots 0..=4 are the touch strip).
pub fn key_image_slot(key: usize) -> u8 {
    debug_assert!(key < KEY_COUNT);
    if key < KEY_COLS {
        (key + 10) as u8
    } else {
        key as u8
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    /// Key index 0..10, row-major from the top-left.
    KeyDown(usize),
    KeyUp(usize),
    /// Dial index 0..4, left to right.
    DialPress(usize),
    /// `+1` clockwise, `-1` counter-clockwise.
    DialTurn(usize, i8),
    /// Tap on one of the 4 touch-strip segments (not bound in v1).
    Touch(usize),
    /// Swipe on the touch strip (unreliable per upstream, not bound in v1).
    Swipe(u8),
}

/// Decodes an input report. Returns `None` for keep-alive acks and unknown codes.
///
/// Layout: starts with `ACK`, input code at byte 9, state at byte 10
/// (1 = pressed, 0 = released; keys only, dials report press only).
pub fn decode_input(report: &[u8]) -> Option<Input> {
    if report.len() < 11 || !report.starts_with(b"ACK") {
        return None;
    }
    let (code, state) = (report[9], report[10]);
    Some(match code {
        1..=10 => {
            let key = (code - 1) as usize;
            if state != 0 {
                Input::KeyDown(key)
            } else {
                Input::KeyUp(key)
            }
        }
        0xa0 => Input::DialTurn(0, -1),
        0xa1 => Input::DialTurn(0, 1),
        0x50 => Input::DialTurn(1, -1),
        0x51 => Input::DialTurn(1, 1),
        0x90 => Input::DialTurn(2, -1),
        0x91 => Input::DialTurn(2, 1),
        0x70 => Input::DialTurn(3, -1),
        0x71 => Input::DialTurn(3, 1),
        0x37 => Input::DialPress(0),
        0x35 => Input::DialPress(1),
        0x33 => Input::DialPress(2),
        0x36 => Input::DialPress(3),
        0x40..=0x43 => Input::Touch((code - 0x40) as usize),
        0x38 | 0x39 => Input::Swipe(code),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(code: u8, state: u8) -> Vec<u8> {
        let mut r = b"ACK\0\0OK\0\0".to_vec();
        r.push(code);
        r.push(state);
        r.resize(INPUT_LEN, 0);
        r
    }

    #[test]
    fn commands_are_framed_and_padded() {
        let c = cmd_brightness(150);
        assert_eq!(c.len(), REPORT_LEN);
        assert_eq!(&c[..12], b"\0CRT\0\0LIG\0\0\x64");
        assert!(c[12..].iter().all(|&b| b == 0));
        assert_eq!(&cmd_keepalive()[..13], b"\0CRT\0\0CONNECT");
    }

    #[test]
    fn image_is_chunked_with_header() {
        let jpeg: Vec<u8> = (0..2500u32).map(|i| i as u8).collect();
        let reports = image_reports(key_image_slot(0), &jpeg);
        assert_eq!(reports.len(), 1 + 3);
        // 2500 = 0x09C4, slot 10 -> wire 11
        assert_eq!(&reports[0][..14], b"\0CRT\0\0BAT\0\0\x09\xC4\x0B");
        assert!(reports.iter().all(|r| r.len() == REPORT_LEN));
        assert_eq!(reports[1][0], 0);
        assert_eq!(&reports[1][1..], &jpeg[..1024]);
        assert_eq!(&reports[3][1..1 + 452], &jpeg[2048..]);
        assert!(reports[3][1 + 452..].iter().all(|&b| b == 0));
    }

    #[test]
    fn strip_firmware_gate() {
        assert!(strip_supported("V3.S10.02.017"));
        assert!(strip_supported("V3.S10.02.018\0"));
        assert!(strip_supported("V3.S10.03.001"));
        assert!(!strip_supported("V3.S10.02.016"));
        assert!(!strip_supported("garbage"));
        assert!(!strip_supported(""));
    }

    #[test]
    fn key_slots() {
        let slots: Vec<u8> = (0..KEY_COUNT).map(key_image_slot).collect();
        assert_eq!(slots, [10, 11, 12, 13, 14, 5, 6, 7, 8, 9]);
    }

    #[test]
    fn decodes_inputs() {
        assert_eq!(decode_input(&report(1, 1)), Some(Input::KeyDown(0)));
        assert_eq!(decode_input(&report(10, 0)), Some(Input::KeyUp(9)));
        assert_eq!(decode_input(&report(0x51, 0)), Some(Input::DialTurn(1, 1)));
        assert_eq!(decode_input(&report(0x70, 0)), Some(Input::DialTurn(3, -1)));
        assert_eq!(decode_input(&report(0x33, 1)), Some(Input::DialPress(2)));
        assert_eq!(decode_input(&report(0x42, 1)), Some(Input::Touch(2)));
        assert_eq!(decode_input(&report(0xEE, 1)), None);
        assert_eq!(decode_input(b"NOPE\0\0\0\0\0\x01\x01"), None);
    }
}
