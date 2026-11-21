//! Raw hidraw access to the keypad. No hidapi/libudev: discovery walks sysfs,
//! I/O is plain read()/write() on `/dev/hidrawN`.

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, bail};

use crate::protocol::{self, INPUT_LEN, USAGE_PAGE};

pub const VID: u16 = 0x1500;
pub const PID: u16 = 0x3007;

/// Finds the hidraw node of the vendor interface (usage page 0xFFA0).
/// The keypad also exposes a keyboard interface on the same VID:PID, which we skip.
pub fn find() -> Result<PathBuf> {
    let wanted_id = format!("HID_ID=0003:{VID:08X}:{PID:08X}");
    for entry in fs::read_dir("/sys/class/hidraw").context("reading /sys/class/hidraw")? {
        let sys = entry?.path();
        let Ok(uevent) = fs::read_to_string(sys.join("device/uevent")) else {
            continue;
        };
        if !uevent.lines().any(|l| l.eq_ignore_ascii_case(&wanted_id)) {
            continue;
        }
        let Ok(desc) = fs::read(sys.join("device/report_descriptor")) else {
            continue;
        };
        if first_usage_page(&desc) == Some(USAGE_PAGE) {
            let name = sys.file_name().unwrap();
            return Ok(Path::new("/dev").join(name));
        }
    }
    bail!("no {VID:04x}:{PID:04x} keypad found (vendor interface)")
}

/// Reads the first Usage Page item of a HID report descriptor.
fn first_usage_page(desc: &[u8]) -> Option<u16> {
    match desc {
        [0x05, p, ..] => Some(*p as u16),
        [0x06, lo, hi, ..] => Some(u16::from_le_bytes([*lo, *hi])),
        _ => None,
    }
}

pub struct Device {
    file: File,
}

impl Device {
    pub fn open(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        Ok(Self { file })
    }

    /// A second handle for the blocking reader thread.
    pub fn reader(&self) -> Result<Reader> {
        Ok(Reader {
            file: self.file.try_clone()?,
        })
    }

    /// Firmware string such as `V3.S10.02.017`, read from feature report 1.
    pub fn firmware_version(&self) -> Result<String> {
        const LEN: usize = 64;
        // HIDIOCGFEATURE(len) = _IOC(_IOC_READ|_IOC_WRITE, 'H', 0x07, len)
        const HIDIOCGFEATURE: libc::c_ulong =
            (3 << 30) | ((LEN as libc::c_ulong) << 16) | ((b'H' as libc::c_ulong) << 8) | 0x07;
        let mut buf = [0u8; LEN];
        buf[0] = 0x01;
        // SAFETY: buf is LEN bytes long, matching the size encoded in the ioctl number.
        let n = unsafe { libc::ioctl(self.file.as_raw_fd(), HIDIOCGFEATURE, buf.as_mut_ptr()) };
        if n < 0 {
            return Err(std::io::Error::last_os_error()).context("HIDIOCGFEATURE");
        }
        let s = String::from_utf8_lossy(&buf[..n as usize]);
        // The kernel keeps the report ID as the first byte.
        Ok(s.trim_start_matches('\u{1}')
            .trim_end_matches('\0')
            .trim()
            .to_owned())
    }

    fn write(&mut self, report: &[u8]) -> Result<()> {
        let n = self.file.write(report)?;
        if n != report.len() {
            bail!("short write to hidraw: {n}/{}", report.len());
        }
        Ok(())
    }

    pub fn init(&mut self, brightness: u8) -> Result<()> {
        self.write(&protocol::cmd_init())?;
        self.set_brightness(brightness)?;
        self.write(&protocol::cmd_clear_all())?;
        self.write(&protocol::cmd_flush())
    }

    pub fn set_brightness(&mut self, percent: u8) -> Result<()> {
        self.write(&protocol::cmd_brightness(percent))
    }

    pub fn keepalive(&mut self) -> Result<()> {
        self.write(&protocol::cmd_keepalive())
    }

    /// Sets or clears one key image. Call [`Device::flush`] once after a batch.
    pub fn set_key_image(&mut self, key: usize, jpeg: Option<&[u8]>) -> Result<()> {
        self.set_slot_image(protocol::key_image_slot(key), jpeg)
    }

    /// Sets or clears the whole touch strip (800x128). Call [`Device::flush`] afterwards.
    pub fn set_strip_image(&mut self, jpeg: Option<&[u8]>) -> Result<()> {
        self.set_slot_image(protocol::STRIP_SLOT, jpeg)
    }

    fn set_slot_image(&mut self, slot: u8, jpeg: Option<&[u8]>) -> Result<()> {
        match jpeg {
            Some(jpeg) => {
                for report in protocol::image_reports(slot, jpeg) {
                    self.write(&report)?;
                }
                Ok(())
            }
            None => self.write(&protocol::cmd_clear_slot(slot)),
        }
    }

    pub fn flush(&mut self) -> Result<()> {
        self.write(&protocol::cmd_flush())
    }

    pub fn shutdown(&mut self) -> Result<()> {
        for report in protocol::cmd_shutdown() {
            self.write(&report)?;
        }
        Ok(())
    }
}

pub struct Reader {
    file: File,
}

impl Reader {
    /// Blocks until the next input report. Errors when the device goes away.
    pub fn read(&mut self) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; INPUT_LEN];
        let n = self.file.read(&mut buf)?;
        if n == 0 {
            return Err(anyhow!("hidraw returned EOF"));
        }
        buf.truncate(n);
        Ok(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::first_usage_page;

    #[test]
    fn usage_page_parsing() {
        assert_eq!(
            first_usage_page(&[0x06, 0xa0, 0xff, 0x09, 0x01]),
            Some(0xFFA0)
        );
        assert_eq!(first_usage_page(&[0x05, 0x01, 0x09, 0x06]), Some(0x01));
        assert_eq!(first_usage_page(&[]), None);
    }
}
