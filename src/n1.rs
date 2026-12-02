//! Mirabox N1 (sold as the ActionRing stream dock): 15 LCD keys in five rows
//! of three, a knob that turns and presses, and two side buttons. Also the
//! Soomfon 15-key controller: the same panel turned on its side, so three rows
//! of five with the strip down the right-hand side (see [`Model`]).
//!
//! It speaks Mirabox's "CRT" protocol over its vendor HID interface (usage
//! page 0xFFA0): 1024-byte output reports, each command starting `CRT\0\0`.
//! Out of the box it runs as a number pad with its own pictures; mode 3 hands
//! the keys to the PC. It drops off USB unless it hears from the PC every few
//! seconds, so the caller sends [`N1::keep_alive`] regularly.

use std::{io::Cursor, thread, time::Duration};

use anyhow::{Context, Result, anyhow, bail};
use hidapi::{HidApi, HidDevice};
use image::{DynamicImage, codecs::jpeg::JpegEncoder};

/// Which deck of the family: they speak alike but sit differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Model {
    /// Upright: five rows of three keys, the strip along the top.
    N1,
    /// Soomfon's: the N1's panel turned a quarter left, so three rows of five
    /// keys and the strip down the right. Its pictures are turned to match.
    Soomfon,
}

impl Model {
    /// USB ids: the ActionRing N1, Mirabox's and Ajazz's; the Soomfon.
    fn ids(self) -> &'static [(u16, u16)] {
        match self {
            Model::N1 => &[(0x5548, 0x1002), (0x6603, 0x1000), (0x0300, 0x3007)],
            Model::Soomfon => &[(0x1500, 0x3003)],
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Model::N1 => "N1",
            Model::Soomfon => "Soomfon",
        }
    }

    /// A key's picture size as it is seen (wide, tall), the deck sitting
    /// the way it is meant to.
    pub fn key_size(self) -> (u32, u32) {
        match self {
            Model::N1 => (KEY_W, KEY_H),
            Model::Soomfon => (KEY_H, KEY_W),
        }
    }

    /// Where key `key` (counted left to right, top to bottom as the deck is
    /// seen) is on the panel, which counts its own way (0-based).
    fn panel_slot(self, key: u8) -> u8 {
        match self {
            Model::N1 => key,
            // Seen row r, column c sits at panel row 4 - c, column r.
            Model::Soomfon => (4 - key % 5) * 3 + key / 5,
        }
    }

    /// The key at panel slot `slot`: the other way round from [`Model::panel_slot`].
    fn key_at(self, slot: u8) -> u8 {
        match self {
            Model::N1 => slot,
            Model::Soomfon => (slot % 3) * 5 + (4 - slot / 3),
        }
    }

    /// A picture turned the way the panel sits.
    fn to_panel(self, img: &DynamicImage) -> DynamicImage {
        match self {
            Model::N1 => img.clone(),
            Model::Soomfon => img.rotate270(),
        }
    }
}

const USAGE_PAGE: u16 = 0xFFA0;
/// One output report: the report id (0) and 1024 bytes.
const REPORT: usize = 1025;

pub const KEYS: u8 = 15;
/// A key's screen, in pixels (wider than tall).
pub const KEY_W: u32 = 108;
pub const KEY_H: u32 = 104;
/// The screen strip above the keys: three square segments.
pub const STRIP_SEGMENTS: u8 = 3;
pub const STRIP_PX: u32 = 80;
/// How often the deck needs to hear from the PC.
pub const KEEP_ALIVE: Duration = Duration::from_secs(2);

/// Something pressed or turned on the deck. Keys count from 0.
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

    /// Puts a picture on a key (0..15); it shows after [`N1::flush`]. The
    /// picture is fitted to the key's screen ([`Model::key_size`]).
    pub fn set_key_image(&self, key: u8, img: &DynamicImage) -> Result<()> {
        if key >= KEYS {
            bail!("the {} has no key {key}", self.model.name());
        }
        let img = self.model.to_panel(img);
        self.send_picture(self.model.panel_slot(key) + 1, &encode(&img, KEY_W, KEY_H)?)
    }

    /// Puts a picture on one of the three segments of the screen strip
    /// (the N1's above the keys, 0 left .. 2 right; the Soomfon's beside them,
    /// 0 top .. 2 bottom); it shows after [`N1::flush`]. The strip takes
    /// pictures as keys 16 to 18 do, each fitted to 80×80.
    pub fn set_strip_image(&self, segment: u8, img: &DynamicImage) -> Result<()> {
        if segment >= STRIP_SEGMENTS {
            bail!("the {}'s strip has no segment {segment}", self.model.name());
        }
        let img = self.model.to_panel(img);
        self.send_picture(KEYS + 1 + segment, &encode(&img, STRIP_PX, STRIP_PX)?)
    }

    /// `BAT` with the picture's length and the deck's number for where it
    /// goes (keys 1..15, the strip 16..18), then the JPEG itself.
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
        Ok(if n == 0 { None } else { decode(&buf[..n]) }.map(|i| match i {
            Input::KeyDown(slot) => Input::KeyDown(self.model.key_at(slot)),
            Input::KeyUp(slot) => Input::KeyUp(self.model.key_at(slot)),
            other => other,
        }))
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
/// Keys come out as panel slots; [`N1::read`] turns them into keys.
pub fn decode(r: &[u8]) -> Option<Input> {
    if r.len() < 11 || &r[..3] != b"ACK" {
        return None;
    }
    let (code, down) = (r[9], r[10] == 1);
    Some(match code {
        1..=15 if down => Input::KeyDown(code - 1),
        1..=15 => Input::KeyUp(code - 1),
        0x32 => Input::KnobLeft,
        0x33 => Input::KnobRight,
        0x23 if r[10] == 2 => return None,
        0x23 if down => Input::KnobDown,
        0x23 => Input::KnobUp,
        0x1E if down => Input::ButtonDown(Side::A),
        0x1E => Input::ButtonUp(Side::A),
        0x1F if down => Input::ButtonDown(Side::B),
        0x1F => Input::ButtonUp(Side::B),
        _ => return None,
    })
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
    fn reports_decode_to_inputs() {
        assert_eq!(decode(&report(1, 1)), Some(Input::KeyDown(0)));
        assert_eq!(decode(&report(15, 0)), Some(Input::KeyUp(14)));
        assert_eq!(decode(&report(0x32, 0)), Some(Input::KnobLeft));
        assert_eq!(decode(&report(0x33, 0)), Some(Input::KnobRight));
        assert_eq!(decode(&report(0x23, 1)), Some(Input::KnobDown));
        assert_eq!(decode(&report(0x23, 0)), Some(Input::KnobUp));
        assert_eq!(decode(&report(0x1E, 1)), Some(Input::ButtonDown(Side::A)));
        assert_eq!(decode(&report(0x1F, 0)), Some(Input::ButtonUp(Side::B)));
        // The hello on switching mode, and anything not an ACK.
        assert_eq!(decode(&report(0xAA, 0xFF)), None);
        assert_eq!(decode(&report(0x23, 2)), None);
        assert_eq!(decode(b"NAK\0\0\0\0\0\0\x01\x01"), None);
    }

    /// The Soomfon's panel counts down its side: seen from the front its top
    /// row is slots 13, 10, 7, 4, 1 (1-based), as checked on the deck.
    #[test]
    fn soomfon_keys_map_to_panel_slots_and_back() {
        let seen: Vec<u8> = (0..KEYS).map(|k| Model::Soomfon.panel_slot(k) + 1).collect();
        assert_eq!(seen, [13, 10, 7, 4, 1, 14, 11, 8, 5, 2, 15, 12, 9, 6, 3]);
        for m in [Model::N1, Model::Soomfon] {
            for k in 0..KEYS {
                assert_eq!(m.key_at(m.panel_slot(k)), k);
            }
        }
        assert_eq!(Model::N1.panel_slot(7), 7);
        // Its keys are drawn tall and turned onto the panel's wide screens.
        let (w, h) = Model::Soomfon.key_size();
        let turned = Model::Soomfon.to_panel(&DynamicImage::new_rgb8(w, h));
        assert_eq!((turned.width(), turned.height()), (KEY_W, KEY_H));
    }

    #[test]
    fn key_pictures_are_jpegs_that_fit_one_command() {
        let img = DynamicImage::new_rgba8(72, 72);
        let j = encode(&img, KEY_W, KEY_H).unwrap();
        assert_eq!(&j[..2], &[0xFF, 0xD8]);
        assert!(j.len() < u16::MAX as usize);
        let back = image::load_from_memory(&j).unwrap();
        assert_eq!((back.width(), back.height()), (KEY_W, KEY_H));
    }
}
