//! Mirabox's family of decks, which all speak its "CRT" protocol:
//!
//! - the N1 (sold as the ActionRing stream dock): 15 LCD keys in five rows of
//!   three, a strip of screen above them, a knob, two side buttons;
//! - the Soomfon 15-key controller: the N1's panel turned on its side, three
//!   rows of five with the strip down the right-hand side;
//! - the Soomfon 10: 10 keys in two rows of five, a long screen under them in
//!   four segments, and four knobs under that.
//!
//! The protocol runs over the vendor HID interface (usage page 0xFFA0):
//! 1024-byte output reports, each command starting `CRT\0\0`. Out of the box
//! a deck runs as a number pad with its own pictures; mode 3 hands the keys to
//! the PC. It drops off USB unless it hears from the PC every few seconds, so
//! the caller sends [`N1::keep_alive`] regularly. What differs between the
//! models (where each picture goes, which way up, what each input is) is in
//! [`Model`].

use std::{io::Cursor, thread, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use hidapi::{HidApi, HidDevice};
use image::{DynamicImage, codecs::jpeg::JpegEncoder};

/// Which deck of the family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Model {
    /// Upright: five rows of three keys, the strip along the top.
    N1,
    /// Soomfon's 15-key: the N1's panel turned a quarter left, so three rows
    /// of five keys and the strip down the right.
    Soomfon,
    /// Soomfon's 10-key: two rows of five keys, a long screen in four
    /// segments under them, four knobs under that. Its panel is upside down.
    Soomfon10,
}

impl Model {
    /// USB ids: the ActionRing N1, Mirabox's and Ajazz's; the Soomfons.
    fn ids(self) -> &'static [(u16, u16)] {
        match self {
            Model::N1 => &[(0x5548, 0x1002), (0x6603, 0x1000), (0x0300, 0x3007)],
            Model::Soomfon => &[(0x1500, 0x3003)],
            Model::Soomfon10 => &[(0x1500, 0x3002)],
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Model::N1 => "N1",
            Model::Soomfon => "Soomfon",
            Model::Soomfon10 => "Soomfon 10",
        }
    }

    pub fn keys(self) -> u8 {
        match self {
            Model::N1 | Model::Soomfon => 15,
            Model::Soomfon10 => 10,
        }
    }

    /// A key's picture size on the panel's own screen (wide, tall).
    fn panel_key_size(self) -> (u32, u32) {
        match self {
            Model::N1 | Model::Soomfon => (108, 104),
            Model::Soomfon10 => (112, 112),
        }
    }

    /// A key's picture size as it is seen, the deck sitting the way it is
    /// meant to.
    pub fn key_size(self) -> (u32, u32) {
        let (w, h) = self.panel_key_size();
        match self {
            Model::Soomfon => (h, w),
            _ => (w, h),
        }
    }

    pub fn strip_segments(self) -> u8 {
        match self {
            Model::N1 | Model::Soomfon => 3,
            Model::Soomfon10 => 4,
        }
    }

    /// A strip segment's picture size (square on the N1s, so the same seen
    /// or on the panel).
    pub fn strip_size(self) -> (u32, u32) {
        match self {
            Model::N1 | Model::Soomfon => (80, 80),
            Model::Soomfon10 => (176, 112),
        }
    }

    /// The panel's number (1-based, as `BAT` takes it) for key `key`,
    /// counted left to right, top to bottom as the deck is seen.
    fn key_slot(self, key: u8) -> u8 {
        let (r, c) = (key / 5, key % 5);
        match self {
            Model::N1 => key + 1,
            // Seen row r, column c sits at panel row 4 - c, column r.
            Model::Soomfon => (4 - c) * 3 + r + 1,
            // Upside down, the top row is the panel's last: 11..15, then 6..10.
            Model::Soomfon10 => 11 + c - 5 * r,
        }
    }

    /// The panel's number for strip segment `n` (left to right, or top to
    /// bottom on the Soomfon).
    fn strip_slot(self, n: u8) -> u8 {
        match self {
            Model::N1 | Model::Soomfon => 16 + n,
            Model::Soomfon10 => 1 + n,
        }
    }

    /// A picture turned the way the panel sits.
    fn to_panel(self, img: &DynamicImage) -> DynamicImage {
        match self {
            Model::N1 => img.clone(),
            Model::Soomfon => img.rotate270(),
            Model::Soomfon10 => img.rotate180(),
        }
    }

    /// What an input report's code (byte 9) and state (byte 10) mean.
    fn input(self, code: u8, state: u8) -> Option<Input> {
        let down = state == 1;
        let key = |k: u8| Some(if down { Input::KeyDown(k) } else { Input::KeyUp(k) });
        match self {
            Model::N1 | Model::Soomfon => match code {
                1..=15 => {
                    let slot = code - 1;
                    key(if self == Model::Soomfon { (slot % 3) * 5 + (4 - slot / 3) } else { slot })
                }
                0x32 => Some(Input::KnobLeft),
                0x33 => Some(Input::KnobRight),
                0x23 if state == 2 => None,
                0x23 if down => Some(Input::KnobDown),
                0x23 => Some(Input::KnobUp),
                0x1E if down => Some(Input::ButtonDown(Side::A)),
                0x1E => Some(Input::ButtonUp(Side::A)),
                0x1F if down => Some(Input::ButtonDown(Side::B)),
                0x1F => Some(Input::ButtonUp(Side::B)),
                _ => None,
            },
            // Its keys report in the order they are seen. Each knob click
            // turned is one report; a push is one report (no release).
            Model::Soomfon10 => match code {
                1..=10 => key(code - 1),
                0xA0 => Some(Input::DialLeft(0)),
                0xA1 => Some(Input::DialRight(0)),
                0x50 => Some(Input::DialLeft(1)),
                0x51 => Some(Input::DialRight(1)),
                0x90 => Some(Input::DialLeft(2)),
                0x91 => Some(Input::DialRight(2)),
                0x70 => Some(Input::DialLeft(3)),
                0x71 => Some(Input::DialRight(3)),
                0x37 => Some(Input::DialPress(0)),
                0x35 => Some(Input::DialPress(1)),
                0x33 => Some(Input::DialPress(2)),
                0x36 => Some(Input::DialPress(3)),
                0x40..=0x43 => Some(Input::Touch(code - 0x40)),
                _ => None,
            },
        }
    }
}

/// One output report: the report id (0) and 1024 bytes.
const REPORT: usize = 1025;
const USAGE_PAGE: u16 = 0xFFA0;
/// How often the deck needs to hear from the PC.
pub const KEEP_ALIVE: Duration = Duration::from_secs(2);

/// Something pressed or turned on the deck. Keys count from 0 as the deck
/// is seen; so do the Soomfon 10's knobs (dials) and strip segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    KeyDown(u8),
    KeyUp(u8),
    KnobLeft,
    KnobRight,
    KnobDown,
    KnobUp,
    ButtonDown(Side),
    ButtonUp(Side),
    DialLeft(u8),
    DialRight(u8),
    DialPress(u8),
    /// A tap on a segment of the Soomfon 10's screen.
    Touch(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    A,
    B,
}

pub struct N1 {
    dev: HidDevice,
    model: Model,
}

impl N1 {
    /// The first deck of this model plugged in, switched into PC mode and blanked.
    pub fn connect(api: &HidApi, model: Model, brightness: u8) -> Result<N1> {
        let info = api
            .device_list()
            .find(|d| d.usage_page() == USAGE_PAGE && model.ids().contains(&(d.vendor_id(), d.product_id())))
            .ok_or_else(|| anyhow!("no {} found", model.name()))?;
        let dev = info.open_device(api).with_context(|| format!("opening the {}", model.name()))?;
        let deck = N1 { dev, model };
        deck.command(b"DIS", &[])?;
        deck.set_brightness(brightness)?;
        // Into PC mode after waking it: the deck takes images and reports keys.
        deck.command(b"MOD", &[0, 0, b'3'])?;
        thread::sleep(Duration::from_millis(100));
        deck.clear_all()?;
        Ok(deck)
    }

    fn write(&self, payload: &[u8]) -> Result<()> {
        let mut buf = [0u8; REPORT];
        let n = payload.len().min(REPORT);
        buf[..n].copy_from_slice(&payload[..n]);
        self.dev.write(&buf).with_context(|| format!("writing to the {}", self.model.name()))?;
        Ok(())
    }

    /// `CRT\0\0` + command + its bytes.
    fn command(&self, name: &[u8], args: &[u8]) -> Result<()> {
        let mut p = vec![0u8, b'C', b'R', b'T', 0, 0];
        p.extend_from_slice(name);
        p.extend_from_slice(args);
        self.write(&p)
    }

    /// 0..=100.
    pub fn set_brightness(&self, percent: u8) -> Result<()> {
        self.command(b"LIG", &[0, 0, percent.min(100)])
    }

    /// Blanks every key (shows after [`N1::flush`], which this does).
    pub fn clear_all(&self) -> Result<()> {
        self.command(b"CLE", &[0, 0, 0, 0xFF])?;
        self.flush()
    }

    /// Puts a picture on a key; it shows after [`N1::flush`]. The picture is
    /// drawn at [`Model::key_size`] and turned to suit the panel.
    pub fn set_key_image(&self, key: u8, img: &DynamicImage) -> Result<()> {
        if key >= self.model.keys() {
            bail!("the {} has no key {key}", self.model.name());
        }
        let (w, h) = self.model.panel_key_size();
        self.send_picture(self.model.key_slot(key), &encode(&self.model.to_panel(img), w, h)?)
    }

    /// Puts a picture on a segment of the screen strip (the N1's above the
    /// keys, left to right; the Soomfon's beside them, top to bottom; the
    /// Soomfon 10's under them, left to right); it shows after [`N1::flush`].
    pub fn set_strip_image(&self, segment: u8, img: &DynamicImage) -> Result<()> {
        if segment >= self.model.strip_segments() {
            bail!("the {}'s strip has no segment {segment}", self.model.name());
        }
        let (w, h) = self.model.strip_size();
        self.send_picture(self.model.strip_slot(segment), &encode(&self.model.to_panel(img), w, h)?)
    }

    /// `BAT` with the picture's length and the panel's number for where it
    /// goes, then the JPEG itself.
    fn send_picture(&self, at: u8, jpeg: &[u8]) -> Result<()> {
        let len = u16::try_from(jpeg.len()).context("picture too big")?;
        self.command(b"BAT", &[0, 0, (len >> 8) as u8, len as u8, at])?;
        for chunk in jpeg.chunks(REPORT - 1) {
            let mut p = Vec::with_capacity(REPORT);
            p.push(0);
            p.extend_from_slice(chunk);
            self.write(&p)?;
        }
        Ok(())
    }

    /// Shows the pictures sent since the last flush.
    pub fn flush(&self) -> Result<()> {
        self.command(b"STP", &[])
    }

    pub fn keep_alive(&self) -> Result<()> {
        self.command(b"CONNECT", &[])
    }

    /// Waits up to `timeout` for the deck to report something.
    pub fn read(&self, timeout: Duration) -> Result<Option<Input>> {
        let mut buf = [0u8; 512];
        let n = self
            .dev
            .read_timeout(&mut buf, timeout.as_millis() as i32)
            .with_context(|| format!("reading the {}", self.model.name()))?;
        Ok(if n == 0 { None } else { decode(self.model, &buf[..n]) })
    }
}

/// A picture as the deck wants it: a JPEG of the screen's size.
fn encode(img: &DynamicImage, w: u32, h: u32) -> Result<Vec<u8>> {
    let rgb = img.resize_exact(w, h, image::imageops::FilterType::Lanczos3).to_rgb8();
    let mut out = Cursor::new(Vec::new());
    JpegEncoder::new_with_quality(&mut out, 90).encode_image(&rgb)?;
    Ok(out.into_inner())
}

/// One input report: `ACK\0\0OK\0\0`, then what (byte 9) and its state
/// (byte 10: 1 down, 0 up). Anything else (the hello on switching mode) is None.
pub fn decode(model: Model, r: &[u8]) -> Option<Input> {
    if r.len() < 11 || &r[..3] != b"ACK" {
        return None;
    }
    model.input(r[9], r[10])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(code: u8, state: u8) -> Vec<u8> {
        let mut r = b"ACK\0\0OK\0\0".to_vec();
        r.extend([code, state, 0, 0]);
        r
    }

    #[test]
    fn n1_reports_decode_to_inputs() {
        let d = |c, s| decode(Model::N1, &report(c, s));
        assert_eq!(d(1, 1), Some(Input::KeyDown(0)));
        assert_eq!(d(15, 0), Some(Input::KeyUp(14)));
        assert_eq!(d(0x32, 0), Some(Input::KnobLeft));
        assert_eq!(d(0x33, 0), Some(Input::KnobRight));
        assert_eq!(d(0x23, 1), Some(Input::KnobDown));
        assert_eq!(d(0x23, 0), Some(Input::KnobUp));
        assert_eq!(d(0x1E, 1), Some(Input::ButtonDown(Side::A)));
        assert_eq!(d(0x1F, 0), Some(Input::ButtonUp(Side::B)));
        // The hello on switching mode, and anything not an ACK.
        assert_eq!(d(0xAA, 0xFF), None);
        assert_eq!(d(0x23, 2), None);
        assert_eq!(decode(Model::N1, b"NAK\0\0\0\0\0\0\x01\x01"), None);
    }

    /// The Soomfon's panel counts down its side: seen from the front its top
    /// row is slots 13, 10, 7, 4, 1, as checked on the deck; it reports keys
    /// by the same slots.
    #[test]
    fn soomfon_keys_map_to_panel_slots_and_back() {
        let m = Model::Soomfon;
        let seen: Vec<u8> = (0..m.keys()).map(|k| m.key_slot(k)).collect();
        assert_eq!(seen, [13, 10, 7, 4, 1, 14, 11, 8, 5, 2, 15, 12, 9, 6, 3]);
        for k in 0..m.keys() {
            assert_eq!(m.input(m.key_slot(k), 1), Some(Input::KeyDown(k)));
            assert_eq!(Model::N1.input(Model::N1.key_slot(k), 0), Some(Input::KeyUp(k)));
        }
        // Its keys are drawn tall and turned onto the panel's wide screens.
        let (w, h) = m.key_size();
        let turned = m.to_panel(&DynamicImage::new_rgb8(w, h));
        assert_eq!((turned.width(), turned.height()), m.panel_key_size());
    }

    /// The Soomfon 10 is upside down: its top row is slots 11..15 left to
    /// right, the screen 1..4; but it reports keys in the order they're seen.
    #[test]
    fn soomfon10_slots_and_inputs() {
        let m = Model::Soomfon10;
        let seen: Vec<u8> = (0..m.keys()).map(|k| m.key_slot(k)).collect();
        assert_eq!(seen, [11, 12, 13, 14, 15, 6, 7, 8, 9, 10]);
        assert_eq!((0..4).map(|n| m.strip_slot(n)).collect::<Vec<u8>>(), [1, 2, 3, 4]);
        let d = |c, s| decode(m, &report(c, s));
        assert_eq!(d(1, 1), Some(Input::KeyDown(0)));
        assert_eq!(d(10, 0), Some(Input::KeyUp(9)));
        // Turned left (anticlockwise) a knob sends its even code.
        assert_eq!(d(0xA0, 0), Some(Input::DialLeft(0)));
        assert_eq!(d(0x51, 0), Some(Input::DialRight(1)));
        assert_eq!(d(0x90, 0), Some(Input::DialLeft(2)));
        assert_eq!(d(0x71, 0), Some(Input::DialRight(3)));
        assert_eq!(d(0x37, 1), Some(Input::DialPress(0)));
        assert_eq!(d(0x33, 1), Some(Input::DialPress(2)));
        assert_eq!(d(0x36, 1), Some(Input::DialPress(3)));
        assert_eq!(d(0x42, 0), Some(Input::Touch(2)));
        // 0x33 is the N1's knob, not a press.
        assert_eq!(decode(Model::N1, &report(0x33, 1)), Some(Input::KnobRight));
    }

    #[test]
    fn key_pictures_are_jpegs_that_fit_one_command() {
        let img = DynamicImage::new_rgba8(72, 72);
        for m in [Model::N1, Model::Soomfon10] {
            let (w, h) = m.panel_key_size();
            let j = encode(&img, w, h).unwrap();
            assert_eq!(&j[..2], &[0xFF, 0xD8]);
            assert!(j.len() < u16::MAX as usize);
            let back = image::load_from_memory(&j).unwrap();
            assert_eq!((back.width(), back.height()), (w, h));
        }
    }
}
