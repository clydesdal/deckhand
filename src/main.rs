//! DeckHand – drives an Elgato Stream Deck, a Mirabox N1 (ActionRing) and
//! Soomfon's 15-key and 10-key controllers, without their makers' software.
//!
//! Lives in the system tray. Reads `config.toml`, draws an icon on each key,
//! and fires keyboard shortcuts / commands when keys are pressed (and, on the
//! N1, when its knob turns or its side buttons are pressed). Edit config.toml
//! while it is running and the decks reload automatically. Both decks can be
//! plugged in at once: each has its own thread and its own part of the config.

// Release builds are a GUI app (no console window). Debug builds keep the console.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod live;
mod n1;

use std::{
    collections::HashMap,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use ab_glyph::{FontVec, PxScale};
use anyhow::{Context, Result, anyhow, bail};
use elgato_streamdeck::{DeviceStateUpdate, StreamDeck, list_devices, new_hidapi};
use enigo::{Direction, Enigo, Key, Keyboard, Settings};
use image::{DynamicImage, Rgba, RgbaImage, imageops::FilterType};
use imageproc::drawing::{draw_text_mut, text_size};
use serde::Deserialize;
use tray_icon::{
    Icon, TrayIconBuilder,
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};

const APP_NAME: &str = "DeckHand";
const KEY_PX: u32 = 72;
const DEFAULT_CONFIG: &str = include_str!("../config.toml");
const ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");

static QUIT: AtomicBool = AtomicBool::new(false);
static RELOAD: AtomicBool = AtomicBool::new(false);
/// true = release the deck so another program can use it
static PAUSED: AtomicBool = AtomicBool::new(false);
/// manual-reset event, signalled while the deck is released (handle as usize)
static PAUSED_ACK: OnceLock<usize> = OnceLock::new();
/// How many deck threads have let go of their deck while paused.
static PAUSED_WORKERS: AtomicU8 = AtomicU8::new(0);
/// The deck threads: the Stream Deck's, the N1's and the two Soomfons'.
const WORKERS: u8 = 4;

// Names other programs use to control a running instance (see CONTROL.md).
const MUTEX_NAME: &str = r"Local\DeckHand.SingleInstance";
const EV_QUIT: &str = r"Local\DeckHand.Quit";
const EV_PAUSE: &str = r"Local\DeckHand.Pause";
const EV_RESUME: &str = r"Local\DeckHand.Resume";
const EV_PAUSED: &str = r"Local\DeckHand.Paused";
static BRIGHTNESS: AtomicU8 = AtomicU8::new(60);
static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();

fn log(msg: impl AsRef<str>) {
    let msg = msg.as_ref();
    eprintln!("{msg}");
    if let Some(p) = LOG_PATH.get() {
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(p) {
            let t = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let _ = writeln!(f, "[{t}] {msg}");
        }
    }
}

// ---------------------------------------------------------------- config ----

#[derive(Deserialize)]
struct Config {
    #[serde(default = "default_brightness")]
    brightness: u8,
    /// The Stream Deck's keys.
    #[serde(default, rename = "button")]
    buttons: Vec<Button>,
    /// The N1's keys, strip, knob and side buttons.
    #[serde(default)]
    n1: N1Config,
    /// The Soomfon's keys and strip (it has no knob or side buttons).
    #[serde(default)]
    soomfon: N1Config,
    /// The Soomfon 10's keys, screen and four knobs.
    #[serde(default)]
    soomfon10: N1Config,
    /// Where the weather on a strip segment is for.
    #[serde(default)]
    weather: live::WeatherConfig,
}

#[derive(Deserialize, Default, Clone)]
struct N1Config {
    /// Its own brightness; the Stream Deck's if not given.
    brightness: Option<u8>,
    #[serde(default, rename = "button")]
    buttons: Vec<Button>,
    /// Pictures for the strip above the keys, in place of the ones it draws
    /// for the side buttons and the knob.
    #[serde(default)]
    strip: Vec<StripSegment>,
    #[serde(default)]
    knob: Knob,
    /// The two buttons on the side.
    #[serde(default)]
    side: SideButtons,
    /// The Soomfon 10's knobs, each with the screen segment over it.
    #[serde(default, rename = "dial")]
    dials: Vec<Dial>,
}

/// One of the Soomfon 10's knobs: `dial = 0..3` left to right, and the same
/// settings as the N1's knob. Its segment of the screen shows it; a tap on
/// the segment does what pressing the knob does.
#[derive(Deserialize, Clone)]
struct Dial {
    dial: u8,
    #[serde(flatten)]
    knob: Knob,
}

/// One segment of the N1's strip given its own picture, in place of the
/// side button's or knob's under it.
#[derive(Deserialize, Clone)]
struct StripSegment {
    /// 0 left, 1 middle, 2 right
    segment: u8,
    #[serde(default)]
    label: String,
    #[serde(default = "default_color")]
    color: String,
    icon: Option<String>,
    glyph: Option<String>,
    /// "clock", "date" or "weather": the segment shows that, kept up to date.
    show: Option<String>,
    /// strftime for the clock's or the date's big line, e.g. "%H:%M".
    format: Option<String>,
}

/// The knob, and how its segment of the strip (the right one) looks.
#[derive(Deserialize, Default, Clone)]
struct Knob {
    /// each click turned to the left
    left: Option<Action>,
    /// each click turned to the right
    right: Option<Action>,
    press: Option<Action>,
    #[serde(default)]
    label: String,
    color: Option<String>,
    icon: Option<String>,
    glyph: Option<String>,
}

#[derive(Deserialize, Default, Clone)]
struct SideButtons {
    a: Option<SideButton>,
    b: Option<SideButton>,
}

/// A side button: its action alone (`a = { type = "hotkey", keys = "alt+tab" }`),
/// or a table with the action and how its segment of the strip looks.
#[derive(Deserialize, Clone)]
#[serde(untagged)]
enum SideButton {
    Bare(Action),
    Full(SideFace),
}

#[derive(Deserialize, Clone)]
struct SideFace {
    #[serde(default)]
    label: String,
    color: Option<String>,
    icon: Option<String>,
    glyph: Option<String>,
    action: Option<Action>,
}

impl SideButton {
    fn action(&self) -> Option<&Action> {
        match self {
            SideButton::Bare(a) => Some(a),
            SideButton::Full(f) => f.action.as_ref(),
        }
    }
}

/// The strip's colour where none is given.
const STRIP_COLOR: &str = "#34495e";

/// A face for a strip segment: what's given, with the label from the action
/// where there's none.
fn segment_face(label: &str, color: Option<&String>, icon: Option<&String>, glyph: Option<&String>, what: String) -> Button {
    Button {
        key: 0,
        label: if label.is_empty() { what } else { label.to_string() },
        color: color.cloned().unwrap_or_else(|| STRIP_COLOR.into()),
        icon: icon.cloned(),
        glyph: glyph.cloned(),
        action: Action::Text { text: String::new() },
    }
}

impl N1Config {
    fn dial(&self, n: u8) -> Option<&Dial> {
        self.dials.iter().find(|d| d.dial == n)
    }

    /// What a strip segment shows: its own picture if the config gives one,
    /// otherwise the side button's (0, 1) or the knob's (2) under it.
    fn segment(&self, n: u8) -> Option<Button> {
        if let Some(s) = self.strip.iter().find(|s| s.segment == n) {
            return Some(strip_face(s));
        }
        if let Some(d) = self.dial(n) {
            let k = &d.knob;
            return Some(segment_face(&k.label, k.color.as_ref(), k.icon.as_ref(), k.glyph.as_ref(), describe_knob(k)));
        }
        match n {
            0 | 1 => {
                let side = if n == 0 { self.side.a.as_ref() } else { self.side.b.as_ref() }?;
                let what = side.action().map(describe).unwrap_or_default();
                Some(match side {
                    SideButton::Bare(_) => segment_face("", None, None, None, what),
                    SideButton::Full(f) => segment_face(&f.label, f.color.as_ref(), f.icon.as_ref(), f.glyph.as_ref(), what),
                })
            }
            2 => {
                let k = &self.knob;
                if k.left.is_none() && k.right.is_none() && k.press.is_none() && k.label.is_empty() {
                    return None;
                }
                Some(segment_face(&k.label, k.color.as_ref(), k.icon.as_ref(), k.glyph.as_ref(), describe_knob(k)))
            }
            _ => None,
        }
    }
}

/// A short name for what an action does, for a segment with no label of its
/// own: "Alt+Tab", "Vol +", "Calc", "“hello”".
fn describe(a: &Action) -> String {
    match a {
        Action::Hotkey { keys } => keys
            .split('+')
            .map(|k| {
                let k = k.trim().to_ascii_lowercase();
                match k.as_str() {
                    "ctrl" | "control" => "Ctrl".into(),
                    "win" | "meta" | "super" | "cmd" => "Win".into(),
                    "volumeup" => "Vol +".into(),
                    "volumedown" => "Vol −".into(),
                    "mute" | "volumemute" => "Mute".into(),
                    "playpause" => "Play/Pause".into(),
                    "nexttrack" => "Next".into(),
                    "prevtrack" => "Previous".into(),
                    "printscreen" | "prtsc" | "print" => "PrtSc".into(),
                    "esc" | "escape" => "Esc".into(),
                    _ => capitalised(&k),
                }
            })
            .collect::<Vec<String>>()
            .join("+"),
        Action::Run { command } => {
            let last = command.trim_end_matches(['\\', '/']).rsplit(['\\', '/']).next().unwrap_or(command);
            capitalised(Path::new(last).file_stem().and_then(|s| s.to_str()).unwrap_or(last))
        }
        Action::Text { text } => {
            let short: String = text.chars().take(10).collect();
            format!("“{short}{}”", if text.chars().count() > 10 { "…" } else { "" })
        }
    }
}

/// The knob's: "Volume" for volume down and up, else what its turns do.
fn describe_knob(k: &Knob) -> String {
    let hotkey = |a: &Option<Action>| match a {
        Some(Action::Hotkey { keys }) => Some(keys.trim().to_ascii_lowercase()),
        _ => None,
    };
    if hotkey(&k.left).as_deref() == Some("volumedown") && hotkey(&k.right).as_deref() == Some("volumeup") {
        return "Volume".into();
    }
    match (&k.left, &k.right, &k.press) {
        (Some(l), Some(r), _) => format!("{} / {}", describe(l), describe(r)),
        (Some(a), None, _) | (None, Some(a), _) | (None, None, Some(a)) => describe(a),
        (None, None, None) => String::new(),
    }
}

fn capitalised(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

fn default_brightness() -> u8 {
    60
}

#[derive(Deserialize, Clone)]
struct Button {
    /// 0..=14, left-to-right, top-to-bottom
    key: u8,
    #[serde(default)]
    label: String,
    /// background colour, "#rrggbb"
    #[serde(default = "default_color")]
    color: String,
    /// path to a PNG/JPG icon (relative to config.toml)
    icon: Option<String>,
    /// hex codepoint from the "Segoe Fluent Icons" font, e.g. "E8C6"
    glyph: Option<String>,
    action: Action,
}

fn default_color() -> String {
    "#2c3e50".into()
}

#[derive(Deserialize, Clone)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Action {
    /// e.g. keys = "ctrl+shift+v" or "win+shift+s"
    Hotkey { keys: String },
    /// types out text
    Text { text: String },
    /// launches a program / file / URL via `start`
    Run { command: String },
}

fn load_config(path: &Path) -> Result<Config> {
    let txt = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let cfg: Config = toml::from_str(&txt).context("parsing config.toml")?;
    BRIGHTNESS.store(cfg.brightness, Ordering::Relaxed);
    Ok(cfg)
}

fn by_key(buttons: &[Button]) -> HashMap<u8, Button> {
    buttons.iter().map(|b| (b.key, b.clone())).collect()
}

/// Finds config.toml: command-line arg, then next to the exe (or a parent of
/// it, so `target\release` finds the project's config), then the current dir.
/// If none exists, writes the default next to the exe.
fn find_config() -> Result<PathBuf> {
    if let Some(arg) = std::env::args().skip(1).find(|a| !a.starts_with("--")) {
        return Ok(PathBuf::from(arg));
    }
    let exe_dir = std::env::current_exe()?
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    for dir in exe_dir.ancestors().take(3) {
        let p = dir.join("config.toml");
        if p.exists() {
            return Ok(p);
        }
    }
    let cwd = std::env::current_dir()?.join("config.toml");
    if cwd.exists() {
        return Ok(cwd);
    }
    let p = exe_dir.join("config.toml");
    fs::write(&p, DEFAULT_CONFIG)?;
    let _ = fs::create_dir_all(exe_dir.join("icons"));
    Ok(p)
}

// ------------------------------------------------------------- rendering ----

struct Fonts {
    text: FontVec,
    icons: Option<FontVec>,
}

impl Fonts {
    fn load() -> Result<Self> {
        let win = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
        let fonts = Path::new(&win).join("Fonts");
        let text = load_font(&[fonts.join("segoeuib.ttf"), fonts.join("arialbd.ttf")])
            .context("no text font found")?;
        let icons = load_font(&[fonts.join("SegoeIcons.ttf"), fonts.join("segmdl2.ttf")]);
        if icons.is_none() {
            log("warning: Segoe Fluent Icons font not found – glyph icons disabled");
        }
        Ok(Self { text, icons })
    }
}

fn load_font(candidates: &[PathBuf]) -> Option<FontVec> {
    candidates
        .iter()
        .find_map(|p| fs::read(p).ok().and_then(|b| FontVec::try_from_vec(b).ok()))
}

fn parse_color(s: &str) -> Rgba<u8> {
    let h = s.trim_start_matches('#');
    let v = u32::from_str_radix(h, 16).unwrap_or(0x2c3e50);
    Rgba([(v >> 16) as u8, (v >> 8) as u8, v as u8, 255])
}

/// The Stream Deck's key picture.
fn render_button(b: &Button, base_dir: &Path, fonts: &Fonts, pressed: bool) -> DynamicImage {
    render_face(b, base_dir, fonts, pressed, KEY_PX, KEY_PX)
}

/// A key's picture at `w`×`h`: the colour all over, the icon and the label
/// laid out as on a 72-pixel key and scaled to the smaller side.
fn render_face(b: &Button, base_dir: &Path, fonts: &Fonts, pressed: bool, w: u32, h: u32) -> DynamicImage {
    let k = w.min(h) as f32 / KEY_PX as f32;
    let px = |v: f32| (v * k).round();
    let (wi, hi) = (w as i32, h as i32);
    let mut bg = parse_color(&b.color);
    if pressed {
        for c in &mut bg.0[..3] {
            *c = c.saturating_add(70);
        }
    }
    let mut img = RgbaImage::from_pixel(w, h, bg);
    let has_label = !b.label.is_empty();
    let icon_area = px(if has_label { 48.0 } else { 64.0 }) as u32;
    let white = Rgba([255, 255, 255, 255]);

    let mut drew_icon = false;

    // 1. user-supplied image icon
    if let Some(icon) = &b.icon {
        match image::open(base_dir.join(icon)) {
            Ok(i) => {
                let i = i.resize(icon_area, icon_area, FilterType::Lanczos3).to_rgba8();
                let x = (w - i.width()) / 2;
                let y = if has_label { px(4.0) as u32 } else { (h - i.height()) / 2 };
                image::imageops::overlay(&mut img, &i, x as i64, y as i64);
                drew_icon = true;
            }
            Err(e) => log(format!("key {}: can't load icon {icon}: {e}", b.key)),
        }
    }

    // 2. glyph from the Windows icon font
    if !drew_icon {
        if let (Some(g), Some(font)) = (&b.glyph, &fonts.icons) {
            if let Some(ch) = u32::from_str_radix(g, 16).ok().and_then(char::from_u32) {
                let s = ch.to_string();
                let scale = PxScale::from(px(if has_label { 36.0 } else { 46.0 }));
                let (tw, th) = text_size(scale, font, &s);
                let x = (wi - tw as i32) / 2;
                let y = if has_label { px(8.0) as i32 } else { (hi - th as i32) / 2 };
                draw_text_mut(&mut img, white, x, y, scale, font, &s);
                drew_icon = true;
            }
        }
    }

    // 3. label (bottom if there is an icon, centred otherwise)
    if has_label {
        let mut size = px(if drew_icon { 15.0 } else { 20.0 });
        let mut scale = PxScale::from(size);
        while text_size(scale, &fonts.text, &b.label).0 as i32 > wi - 4 && size > 8.0 {
            size -= 1.0;
            scale = PxScale::from(size);
        }
        let (tw, th) = text_size(scale, &fonts.text, &b.label);
        let x = (wi - tw as i32) / 2;
        let y = if drew_icon {
            hi - th as i32 - px(6.0) as i32
        } else {
            (hi - th as i32) / 2
        };
        draw_text_mut(&mut img, white, x, y, scale, &fonts.text, &b.label);
    }

    DynamicImage::ImageRgba8(img)
}

// --------------------------------------------------------------- actions ----

fn parse_key(name: &str) -> Result<Key> {
    let n = name.trim().to_ascii_lowercase();
    Ok(match n.as_str() {
        "ctrl" | "control" => Key::Control,
        "shift" => Key::Shift,
        "alt" => Key::Alt,
        "win" | "meta" | "super" | "cmd" => Key::Meta,
        "enter" | "return" => Key::Return,
        "tab" => Key::Tab,
        "esc" | "escape" => Key::Escape,
        "space" => Key::Space,
        "backspace" => Key::Backspace,
        "delete" | "del" => Key::Delete,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" => Key::PageUp,
        "pagedown" => Key::PageDown,
        "up" => Key::UpArrow,
        "down" => Key::DownArrow,
        "left" => Key::LeftArrow,
        "right" => Key::RightArrow,
        "printscreen" | "prtsc" | "print" => Key::Other(0x2C), // VK_SNAPSHOT
        "volumeup" => Key::VolumeUp,
        "volumedown" => Key::VolumeDown,
        "mute" | "volumemute" => Key::VolumeMute,
        "playpause" => Key::MediaPlayPause,
        "nexttrack" => Key::MediaNextTrack,
        "prevtrack" => Key::MediaPrevTrack,
        "stop" | "mediastop" => Key::MediaStop,
        f if f.starts_with('f') && f.len() > 1 && f[1..].parse::<u32>().is_ok() => {
            let num: u32 = f[1..].parse()?;
            if !(1..=24).contains(&num) {
                bail!("bad function key {name}");
            }
            Key::Other(0x70 + num - 1) // VK_F1..
        }
        c if c.len() == 1 => {
            let ch = c.chars().next().unwrap().to_ascii_uppercase();
            if ch.is_ascii_alphanumeric() {
                // Use the virtual-key code so apps see a real shortcut (Ctrl+C etc.)
                Key::Other(ch as u32)
            } else {
                Key::Unicode(ch)
            }
        }
        _ => bail!("unknown key '{name}'"),
    })
}

fn run_action(enigo: &mut Enigo, action: &Action) -> Result<()> {
    match action {
        Action::Hotkey { keys } => {
            let parsed: Vec<Key> = keys.split('+').map(parse_key).collect::<Result<_>>()?;
            for k in &parsed {
                enigo.key(*k, Direction::Press).map_err(|e| anyhow!("{e:?}"))?;
            }
            for k in parsed.iter().rev() {
                enigo.key(*k, Direction::Release).map_err(|e| anyhow!("{e:?}"))?;
            }
        }
        Action::Text { text } => enigo.text(text).map_err(|e| anyhow!("{e:?}"))?,
        Action::Run { command } => spawn_start(command)?,
    }
    Ok(())
}

/// `cmd /C start "" <target>` – opens programs, folders, files and URLs.
fn spawn_start(target: &str) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    Command::new("cmd")
        .args(["/C", "start", "", target])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    Ok(())
}

// ----------------------------------------------------------- deck worker ----

fn draw_all(deck: &StreamDeck, buttons: &HashMap<u8, Button>, base: &Path, fonts: &Fonts) -> Result<()> {
    deck.set_brightness(BRIGHTNESS.load(Ordering::Relaxed))?;
    deck.clear_all_button_images()?;
    for b in buttons.values() {
        if b.key < deck.kind().key_count() {
            deck.set_button_image(b.key, render_button(b, base, fonts, false))?;
        }
    }
    deck.flush()?;
    Ok(())
}

fn mtime(p: &Path) -> Option<SystemTime> {
    fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// Each deck thread's line in the tray's status (empty: nothing to say).
type Status = Arc<Mutex<Vec<String>>>;

fn set_status_line(status: &Status, slot: usize, s: String) {
    if !s.is_empty() {
        log(&s);
    }
    status.lock().unwrap()[slot] = s;
}

/// A deck thread has let go of its deck for the pause (or taken it back);
/// the pause is acknowledged once every thread has.
fn worker_paused(on: bool) {
    let n = if on {
        PAUSED_WORKERS.fetch_add(1, Ordering::SeqCst) + 1
    } else {
        PAUSED_WORKERS.fetch_sub(1, Ordering::SeqCst) - 1
    };
    set_paused_ack(n >= WORKERS);
}

/// Waits out a pause, with the deck already let go.
fn sit_out_pause() {
    worker_paused(true);
    while PAUSED.load(Ordering::Relaxed) && !QUIT.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(100));
    }
    worker_paused(false);
}

/// Sleeps about two seconds between looks for a deck; false if quitting.
fn wait_to_retry() -> bool {
    for _ in 0..20 {
        if QUIT.load(Ordering::Relaxed) {
            return false;
        }
        if PAUSED.load(Ordering::Relaxed) {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    true
}

/// Runs forever (until QUIT): connects to a Stream Deck, serves key presses,
/// reconnects if the deck is unplugged.
fn elgato_worker(config_path: PathBuf, status: Status, slot: usize) {
    let set_status = |s: String| set_status_line(&status, slot, s);
    let base_dir = config_path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));

    let fonts = match Fonts::load() {
        Ok(f) => f,
        Err(e) => {
            set_status(format!("Error: {e:#}"));
            return;
        }
    };
    let mut enigo = match Enigo::new(&Settings::default()) {
        Ok(e) => e,
        Err(e) => {
            set_status(format!("Error: keyboard init failed: {e:?}"));
            return;
        }
    };

    let mut buttons = match load_config(&config_path) {
        Ok(c) => by_key(&c.buttons),
        Err(e) => {
            set_status(format!("Config error: {e:#}"));
            HashMap::new()
        }
    };
    let mut last_mtime = mtime(&config_path);
    let mut waiting_logged = false;

    while !QUIT.load(Ordering::Relaxed) {
        // ---- paused: deck is released for another program ----
        if PAUSED.load(Ordering::Relaxed) {
            set_status("Paused – deck released for other programs".into());
            sit_out_pause();
            waiting_logged = false;
            continue;
        }

        // ---- connect ----
        let deck = match (|| -> Result<Arc<StreamDeck>> {
            let hid = new_hidapi()?;
            let (kind, serial) = list_devices(&hid)
                .into_iter()
                .next()
                .ok_or_else(|| anyhow!("no Stream Deck found"))?;
            let deck = StreamDeck::connect(&hid, kind, &serial)?;
            Ok(Arc::new(deck))
        })() {
            Ok(d) => d,
            Err(_) => {
                if !waiting_logged {
                    set_status("Waiting for Stream Deck… (is the Elgato app running?)".into());
                    waiting_logged = true;
                }
                if !wait_to_retry() {
                    return;
                }
                continue;
            }
        };
        waiting_logged = false;
        set_status(format!("Connected: {:?} ({} keys)", deck.kind(), deck.kind().key_count()));

        // ---- serve ----
        let result = (|| -> Result<()> {
            draw_all(&deck, &buttons, &base_dir, &fonts)?;
            let reader = deck.get_reader();
            while !QUIT.load(Ordering::Relaxed) && !PAUSED.load(Ordering::Relaxed) {
                for update in reader.read(Some(Duration::from_millis(200)))? {
                    match update {
                        DeviceStateUpdate::ButtonDown(k) => {
                            if let Some(b) = buttons.get(&k) {
                                deck.set_button_image(k, render_button(b, &base_dir, &fonts, true))?;
                                deck.flush()?;
                                log(format!("key {k}: {}", b.label));
                                if let Err(e) = run_action(&mut enigo, &b.action) {
                                    log(format!("key {k}: action failed: {e}"));
                                }
                            }
                        }
                        DeviceStateUpdate::ButtonUp(k) => {
                            if let Some(b) = buttons.get(&k) {
                                deck.set_button_image(k, render_button(b, &base_dir, &fonts, false))?;
                                deck.flush()?;
                            }
                        }
                        _ => {}
                    }
                }

                // hot-reload config (file changed or "Reload" clicked in tray)
                let m = mtime(&config_path);
                if m != last_mtime || RELOAD.swap(false, Ordering::Relaxed) {
                    last_mtime = m;
                    match load_config(&config_path) {
                        Ok(c) => {
                            buttons = by_key(&c.buttons);
                            draw_all(&deck, &buttons, &base_dir, &fonts)?;
                            log("config reloaded");
                        }
                        Err(e) => log(format!("config error (keeping old layout): {e:#}")),
                    }
                }
            }
            // quitting / pausing: blank the keys so the deck doesn't show stale
            // buttons. The deck handle is closed when `deck` drops at the end
            // of this loop iteration, before the pause is acknowledged.
            deck.clear_all_button_images()?;
            deck.flush()?;
            Ok(())
        })();

        if let Err(e) = result {
            set_status(format!("Disconnected ({e}) – retrying…"));
            thread::sleep(Duration::from_secs(1));
        }
    }
}

// -------------------------------------------------------------- N1 worker ----

/// A strip segment drawn as a key face.
fn strip_face(s: &StripSegment) -> Button {
    Button {
        key: s.segment,
        label: s.label.clone(),
        color: s.color.clone(),
        icon: s.icon.clone(),
        glyph: s.glyph.clone(),
        action: Action::Text { text: String::new() },
    }
}

fn draw_n1_key(deck: &n1::N1, model: n1::Model, b: &Button, base: &Path, fonts: &Fonts, pressed: bool) -> Result<()> {
    let (w, h) = model.key_size();
    deck.set_key_image(b.key, &render_face(b, base, fonts, pressed, w, h))
}

/// Every key and strip segment of the N1 drawn afresh.
fn draw_n1(deck: &n1::N1, model: n1::Model, cfg: &N1Config, brightness: u8, base: &Path, fonts: &Fonts) -> Result<()> {
    deck.set_brightness(brightness)?;
    deck.clear_all()?;
    for b in cfg.buttons.iter().filter(|b| b.key < model.keys()) {
        draw_n1_key(deck, model, b, base, fonts, false)?;
        // The deck takes pictures best with a breath between them.
        thread::sleep(Duration::from_millis(10));
    }
    for n in 0..model.strip_segments() {
        draw_n1_segment(deck, model, cfg, n, base, fonts, false)?;
        thread::sleep(Duration::from_millis(10));
    }
    deck.flush()
}

/// A live segment (clock, date, weather): a big line over a small one.
fn render_live(s: &StripSegment, fonts: &Fonts, w: u32, h: u32) -> Option<DynamicImage> {
    let (big, small, color) = live::face(s.show.as_deref()?, s.format.as_deref(), &s.color)?;
    let mut img = RgbaImage::from_pixel(w, h, parse_color(&color));
    let white = Rgba([255, 255, 255, 255]);
    let fit = |text: &str, mut size: f32| {
        while text_size(PxScale::from(size), &fonts.text, text).0 as i32 > w as i32 - 6 && size > 8.0 {
            size -= 1.0;
        }
        PxScale::from(size)
    };
    let k = w.min(h) as f32 / 80.0;
    let (bs, ss) = (fit(&big, 30.0 * k), fit(&small, 15.0 * k));
    let ((bw, bh), (sw, sh)) = (text_size(bs, &fonts.text, &big), text_size(ss, &fonts.text, &small));
    let gap = (6.0 * k) as i32;
    let top = (h as i32 - bh as i32 - gap - sh as i32) / 2;
    draw_text_mut(&mut img, white, (w as i32 - bw as i32) / 2, top, bs, &fonts.text, &big);
    draw_text_mut(&mut img, white, (w as i32 - sw as i32) / 2, top + bh as i32 + gap, ss, &fonts.text, &small);
    Some(DynamicImage::ImageRgba8(img))
}

/// The strip segments that show something live.
fn live_segments(model: n1::Model, cfg: &N1Config) -> Vec<u8> {
    cfg.strip.iter().filter(|s| s.show.is_some() && s.segment < model.strip_segments()).map(|s| s.segment).collect()
}

/// A strip segment: lit while its side button or the knob is held down.
fn draw_n1_segment(deck: &n1::N1, model: n1::Model, cfg: &N1Config, n: u8, base: &Path, fonts: &Fonts, pressed: bool) -> Result<()> {
    let (w, h) = model.strip_size();
    if let Some(img) = cfg.strip.iter().find(|s| s.segment == n).and_then(|s| render_live(s, fonts, w, h)) {
        return deck.set_strip_image(n, &img);
    }
    match cfg.segment(n) {
        Some(face) => deck.set_strip_image(n, &render_face(&face, base, fonts, pressed, w, h)),
        None => Ok(()),
    }
}

fn act(enigo: &mut Enigo, model: n1::Model, action: Option<&Action>, what: &str) {
    if let Some(a) = action {
        let name = model.name();
        log(format!("{name} {what}"));
        if let Err(e) = run_action(enigo, a) {
            log(format!("{name} {what}: action failed: {e}"));
        }
    }
}

/// Runs forever (until QUIT): connects to a deck of this model when there is
/// one, keeps it in PC mode with its keep-alive, serves its keys, knob and
/// side buttons from its part of the config ([n1], [soomfon] or [soomfon10]).
fn n1_worker(model: n1::Model, config_path: PathBuf, status: Status, slot: usize) {
    use n1::{Input, Model, Side};
    let name = model.name();
    let part = move |c: Config| match model {
        Model::N1 => c.n1,
        Model::Soomfon => c.soomfon,
        Model::Soomfon10 => c.soomfon10,
    };
    let set_status = |s: String| set_status_line(&status, slot, s);
    let base_dir = config_path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    let Ok(fonts) = Fonts::load() else { return };
    let Ok(mut enigo) = Enigo::new(&Settings::default()) else { return };
    let load = || load_config(&config_path).map(|c| (c.brightness, part(c))).map(|(b, p)| (p.brightness.unwrap_or(b), p));
    let (mut brightness, mut cfg) = load().unwrap_or_else(|_| (default_brightness(), N1Config::default()));
    let mut last_mtime = mtime(&config_path);

    while !QUIT.load(Ordering::Relaxed) {
        if PAUSED.load(Ordering::Relaxed) {
            set_status(String::new());
            sit_out_pause();
            continue;
        }
        let connected = hidapi::HidApi::new()
            .map_err(anyhow::Error::from)
            .and_then(|api| n1::N1::connect(&api, model, brightness));
        let deck = match connected {
            Ok(d) => d,
            Err(_) => {
                if !wait_to_retry() {
                    return;
                }
                continue;
            }
        };
        set_status(match model {
            Model::N1 => "Connected: Mirabox N1 (15 keys, knob)".into(),
            Model::Soomfon => "Connected: Soomfon (15 keys)".into(),
            Model::Soomfon10 => "Connected: Soomfon 10 (10 keys, 4 knobs)".into(),
        });

        let result = (|| -> Result<()> {
            draw_n1(&deck, model, &cfg, brightness, &base_dir, &fonts)?;
            let mut keys = by_key(&cfg.buttons);
            let mut alive = Instant::now();
            let mut drawn_at = live::stamp();
            while !QUIT.load(Ordering::Relaxed) && !PAUSED.load(Ordering::Relaxed) {
                if let Some(input) = deck.read(Duration::from_millis(200))? {
                    match input {
                        Input::KeyDown(k) => {
                            if let Some(b) = keys.get(&k) {
                                draw_n1_key(&deck, model, b, &base_dir, &fonts, true)?;
                                deck.flush()?;
                                act(&mut enigo, model, Some(&b.action), &format!("key {k}: {}", b.label));
                            }
                        }
                        Input::KeyUp(k) => {
                            if let Some(b) = keys.get(&k) {
                                draw_n1_key(&deck, model, b, &base_dir, &fonts, false)?;
                                deck.flush()?;
                            }
                        }
                        Input::KnobLeft => act(&mut enigo, model, cfg.knob.left.as_ref(), "knob left"),
                        Input::KnobRight => act(&mut enigo, model, cfg.knob.right.as_ref(), "knob right"),
                        Input::KnobDown | Input::ButtonDown(_) => {
                            let (n, action, what) = match input {
                                Input::ButtonDown(Side::A) => (0, cfg.side.a.as_ref().and_then(SideButton::action), "side button A"),
                                Input::ButtonDown(Side::B) => (1, cfg.side.b.as_ref().and_then(SideButton::action), "side button B"),
                                _ => (2, cfg.knob.press.as_ref(), "knob press"),
                            };
                            draw_n1_segment(&deck, model, &cfg, n, &base_dir, &fonts, true)?;
                            deck.flush()?;
                            act(&mut enigo, model, action, what);
                        }
                        Input::KnobUp | Input::ButtonUp(_) => {
                            let n = match input {
                                Input::ButtonUp(Side::A) => 0,
                                Input::ButtonUp(Side::B) => 1,
                                _ => 2,
                            };
                            draw_n1_segment(&deck, model, &cfg, n, &base_dir, &fonts, false)?;
                            deck.flush()?;
                        }
                        Input::DialLeft(n) => act(&mut enigo, model, cfg.dial(n).and_then(|d| d.knob.left.as_ref()), &format!("knob {n} left")),
                        Input::DialRight(n) => act(&mut enigo, model, cfg.dial(n).and_then(|d| d.knob.right.as_ref()), &format!("knob {n} right")),
                        Input::DialPress(n) | Input::Touch(n) => {
                            let what = if matches!(input, Input::Touch(_)) { "tap on segment" } else { "knob press" };
                            log(format!("{name} {what} {n}"));
                            // No release comes, so the segment flashes.
                            draw_n1_segment(&deck, model, &cfg, n, &base_dir, &fonts, true)?;
                            deck.flush()?;
                            act(&mut enigo, model, cfg.dial(n).and_then(|d| d.knob.press.as_ref()), &format!("knob {n} press"));
                            thread::sleep(Duration::from_millis(120));
                            draw_n1_segment(&deck, model, &cfg, n, &base_dir, &fonts, false)?;
                            deck.flush()?;
                        }
                    }
                }
                // the clock ticked over, or new weather came in
                let now = live::stamp();
                if now != drawn_at {
                    drawn_at = now;
                    let live = live_segments(model, &cfg);
                    for &n in &live {
                        draw_n1_segment(&deck, model, &cfg, n, &base_dir, &fonts, false)?;
                    }
                    if !live.is_empty() {
                        deck.flush()?;
                    }
                }
                if alive.elapsed() >= n1::KEEP_ALIVE {
                    deck.keep_alive()?;
                    alive = Instant::now();
                }
                // hot-reload: the file changed, or "Reload" (which the
                // Stream Deck's thread clears) was clicked
                let m = mtime(&config_path);
                if m != last_mtime || RELOAD.load(Ordering::Relaxed) {
                    last_mtime = m;
                    match load() {
                        Ok((b, c)) => {
                            (brightness, cfg) = (b, c);
                            keys = by_key(&cfg.buttons);
                            draw_n1(&deck, model, &cfg, brightness, &base_dir, &fonts)?;
                            log(format!("{name}: config reloaded"));
                        }
                        Err(e) => log(format!("{name}: config error (keeping old layout): {e:#}")),
                    }
                }
            }
            // Blank it; with no keep-alive it goes back to its own mode.
            deck.clear_all()?;
            Ok(())
        })();
        if let Err(e) = result {
            set_status(format!("{name} disconnected ({e}) – retrying…"));
            thread::sleep(Duration::from_secs(1));
        }
    }
}

// ------------------------------------------------------------------ tray ----

fn error_box(msg: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    let w = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (text, title) = (w(msg), w(APP_NAME));
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR) };
}

/// Returns false if another copy is already running (it would fight over the deck).
fn single_instance() -> bool {
    use windows_sys::Win32::{
        Foundation::{ERROR_ALREADY_EXISTS, GetLastError},
        System::Threading::CreateMutexW,
    };
    let name = wide(MUTEX_NAME);
    unsafe {
        let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        // handle intentionally leaked: held for the lifetime of the process
        !h.is_null() && GetLastError() != ERROR_ALREADY_EXISTS
    }
}

// ------------------------------------------------ external control -------
// A running instance owns these named events. Another program (or
// `DeckHand.exe --quit` etc.) opens one and signals it.

const SYNCHRONIZE: u32 = 0x0010_0000;
const EVENT_MODIFY_STATE: u32 = 0x0002;

/// Creates a named event owned by this (primary) instance. Handle leaked on purpose.
fn create_event(name: &str, manual_reset: bool) -> usize {
    use windows_sys::Win32::System::Threading::CreateEventW;
    let n = wide(name);
    unsafe { CreateEventW(std::ptr::null(), manual_reset as i32, 0, n.as_ptr()) as usize }
}

/// Non-blocking check; consumes the signal for auto-reset events.
fn event_fired(h: usize) -> bool {
    use windows_sys::Win32::{Foundation::WAIT_OBJECT_0, System::Threading::WaitForSingleObject};
    h != 0 && unsafe { WaitForSingleObject(h as _, 0) } == WAIT_OBJECT_0
}

fn set_paused_ack(on: bool) {
    use windows_sys::Win32::System::Threading::{ResetEvent, SetEvent};
    if let Some(&h) = PAUSED_ACK.get() {
        unsafe {
            if on {
                SetEvent(h as _);
            } else {
                ResetEvent(h as _);
            }
        }
    }
}

/// Client side: `--quit`, `--pause`, `--resume`, `--status`.
/// Exit codes: 0 = done / running, 1 = not running, 2 = timed out, 3 = paused (status), 64 = bad arg.
fn control_command(cmd: &str) -> i32 {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, WAIT_OBJECT_0},
        System::Threading::{OpenEventW, OpenMutexW, SetEvent, WaitForSingleObject},
    };
    let open_event = |name: &str, access: u32| unsafe { OpenEventW(access, 0, wide(name).as_ptr()) };
    let running = || unsafe {
        let m = OpenMutexW(SYNCHRONIZE, 0, wide(MUTEX_NAME).as_ptr());
        if m.is_null() {
            false
        } else {
            CloseHandle(m);
            true
        }
    };
    let signal = |name: &str| -> bool {
        let h = open_event(name, EVENT_MODIFY_STATE);
        if h.is_null() {
            return false;
        }
        unsafe {
            SetEvent(h);
            CloseHandle(h);
        }
        true
    };
    // waits up to 5 s for the instance to confirm the deck is released
    let wait_paused = |ms: u32| -> bool {
        let h = open_event(EV_PAUSED, SYNCHRONIZE);
        if h.is_null() {
            return false;
        }
        let r = unsafe { WaitForSingleObject(h, ms) };
        unsafe { CloseHandle(h) };
        r == WAIT_OBJECT_0
    };

    match cmd {
        "--status" => match (running(), wait_paused(0)) {
            (false, _) => 1,
            (true, true) => 3,
            (true, false) => 0,
        },
        "--quit" => {
            if !signal(EV_QUIT) {
                return 1;
            }
            // wait for the process to exit (its mutex disappears with it)
            for _ in 0..100 {
                if !running() {
                    return 0;
                }
                thread::sleep(Duration::from_millis(50));
            }
            2
        }
        "--pause" => {
            if !signal(EV_PAUSE) {
                return 1;
            }
            if wait_paused(5000) { 0 } else { 2 }
        }
        "--resume" => {
            if signal(EV_RESUME) { 0 } else { 1 }
        }
        _ => 64,
    }
}

// ------------------------------------------------- start with Windows ----
// Uses HKCU\Software\Microsoft\Windows\CurrentVersion\Run (per-user, no admin).

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "DeckHand";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn autostart_enabled() -> bool {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
    let (key, val) = (wide(RUN_KEY), wide(RUN_VALUE));
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            val.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        ) == 0
    }
}

fn set_autostart(enable: bool) -> Result<()> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegDeleteKeyValueW, RegSetKeyValueW};
    let (key, val) = (wide(RUN_KEY), wide(RUN_VALUE));
    let rc = unsafe {
        if enable {
            let exe = std::env::current_exe()?;
            let data = wide(&format!("\"{}\"", exe.display()));
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                val.as_ptr(),
                REG_SZ,
                data.as_ptr().cast(),
                (data.len() * 2) as u32,
            )
        } else {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), val.as_ptr())
        }
    };
    if rc != 0 && !(rc == 2 && !enable) {
        // 2 = ERROR_FILE_NOT_FOUND, fine when removing something already gone
        bail!("registry error {rc}");
    }
    log(format!("start with Windows: {}", if enable { "on" } else { "off" }));
    Ok(())
}

fn tray_icon_image() -> Result<Icon> {
    let img = image::load_from_memory(ICON_PNG)?
        .resize_exact(32, 32, FilterType::Lanczos3)
        .to_rgba8();
    let (w, h) = img.dimensions();
    Ok(Icon::from_rgba(img.into_raw(), w, h)?)
}

fn run() -> Result<()> {
    if !single_instance() {
        error_box("DeckHand is already running – look for it in the system tray.");
        return Ok(());
    }

    let config_path = find_config()?;
    let base_dir = config_path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    let _ = LOG_PATH.set(base_dir.join("deckhand.log"));
    log(format!("starting, config: {}", config_path.display()));

    // external control events (see CONTROL.md)
    let ev_quit = create_event(EV_QUIT, false);
    let ev_pause = create_event(EV_PAUSE, false);
    let ev_resume = create_event(EV_RESUME, false);
    let _ = PAUSED_ACK.set(create_event(EV_PAUSED, true));

    // ---- deck thread ----
    let status: Status = Arc::new(Mutex::new(vec![String::from("Starting…"), String::new(), String::new(), String::new()]));
    let workers = [
        {
            let (p, s) = (config_path.clone(), status.clone());
            thread::spawn(move || elgato_worker(p, s, 0))
        },
        {
            let (p, s) = (config_path.clone(), status.clone());
            thread::spawn(move || n1_worker(n1::Model::N1, p, s, 1))
        },
        {
            let (p, s) = (config_path.clone(), status.clone());
            thread::spawn(move || n1_worker(n1::Model::Soomfon, p, s, 2))
        },
        {
            let (p, s) = (config_path.clone(), status.clone());
            thread::spawn(move || n1_worker(n1::Model::Soomfon10, p, s, 3))
        },
    ];
    {
        let p = config_path.clone();
        thread::spawn(move || live::weather_worker(|| load_config(&p).ok().map(|c| c.weather)));
    }

    // ---- tray menu ----
    let title = MenuItem::new(APP_NAME, false, None);
    let status_item = MenuItem::new("Starting…", false, None);
    let edit = MenuItem::new("Edit config", true, None);
    let icons = MenuItem::new("Open icons folder", true, None);
    let reload = MenuItem::new("Reload config", true, None);
    let open_log = MenuItem::new("View log", true, None);
    let pause = CheckMenuItem::new("Pause (release deck)", true, false, None);
    let autostart = CheckMenuItem::new("Start with Windows", true, autostart_enabled(), None);
    let quit = MenuItem::new("Quit", true, None);

    let menu = Menu::new();
    menu.append_items(&[
        &title,
        &status_item,
        &PredefinedMenuItem::separator(),
        &edit,
        &icons,
        &reload,
        &open_log,
        &PredefinedMenuItem::separator(),
        &pause,
        &autostart,
        &PredefinedMenuItem::separator(),
        &quit,
    ])?;

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip(APP_NAME)
        .with_icon(tray_icon_image()?)
        .build()?;

    // ---- Win32 message loop (the tray needs it on this thread) ----
    use windows_sys::Win32::UI::WindowsAndMessaging::{DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage};
    let mut last_status = String::new();
    loop {
        unsafe {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            let id = ev.id();
            if id == quit.id() {
                QUIT.store(true, Ordering::Relaxed);
            } else if id == edit.id() {
                let _ = Command::new("notepad").arg(&config_path).spawn();
            } else if id == icons.id() {
                let dir = base_dir.join("icons");
                let _ = fs::create_dir_all(&dir);
                let _ = Command::new("explorer").arg(&dir).spawn();
            } else if id == pause.id() {
                PAUSED.store(pause.is_checked(), Ordering::Relaxed);
            } else if id == autostart.id() {
                // the menu has already toggled the tick; make the registry match it
                let want = autostart.is_checked();
                if let Err(e) = set_autostart(want) {
                    log(format!("start with Windows failed: {e:#}"));
                    error_box(&format!("Couldn't change start-up setting: {e:#}"));
                    autostart.set_checked(!want);
                }
            } else if id == reload.id() {
                RELOAD.store(true, Ordering::Relaxed);
            } else if id == open_log.id() {
                if let Some(p) = LOG_PATH.get() {
                    let _ = Command::new("notepad").arg(p).spawn();
                }
            }
        }

        // signals from other programs
        if event_fired(ev_quit) {
            log("quit requested by another program");
            QUIT.store(true, Ordering::Relaxed);
        }
        if event_fired(ev_pause) {
            log("pause requested by another program");
            PAUSED.store(true, Ordering::Relaxed);
        }
        if event_fired(ev_resume) {
            log("resume requested by another program");
            PAUSED.store(false, Ordering::Relaxed);
        }
        let paused = PAUSED.load(Ordering::Relaxed);
        if pause.is_checked() != paused {
            pause.set_checked(paused);
        }

        let lines: Vec<String> = status.lock().unwrap().iter().filter(|l| !l.is_empty()).cloned().collect();
        let s = lines.join("\n");
        if s != last_status {
            status_item.set_text(lines.join(" · "));
            let _ = tray.set_tooltip(Some(format!("{APP_NAME}\n{s}")));
            last_status = s;
        }

        if QUIT.load(Ordering::Relaxed) {
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }

    for w in workers {
        let _ = w.join();
    }
    drop(tray);
    log("quit");
    Ok(())
}

fn main() {
    if let Some(cmd) = std::env::args().skip(1).find(|a| a.starts_with("--")) {
        std::process::exit(control_command(&cmd));
    }
    if let Err(e) = run() {
        log(format!("fatal: {e:#}"));
        error_box(&format!("{e:#}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The config shipped with DeckHand reads, with its N1 section.
    #[test]
    fn the_default_config_reads_with_its_n1_part() {
        let cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        assert!(!cfg.buttons.is_empty());
        assert_eq!(cfg.n1.buttons.len(), 15);
        assert!(cfg.n1.buttons.iter().all(|b| b.key < n1::Model::N1.keys()));
        assert!(cfg.n1.knob.left.is_some() && cfg.n1.knob.right.is_some() && cfg.n1.knob.press.is_some());
        assert!(cfg.n1.side.a.is_some() && cfg.n1.side.b.is_some());
        // The strip shows the side buttons' and the knob's own labels.
        let labels: Vec<String> = (0..3).map(|n| cfg.n1.segment(n).unwrap().label).collect();
        assert_eq!(labels, ["Switch", "Desktop", "Volume"]);
        // The media keys it names are ones DeckHand knows.
        for k in ["volumeup", "volumedown", "mute", "playpause", "nexttrack", "prevtrack"] {
            parse_key(k).unwrap();
        }
    }

    /// The strip shows what the side buttons and the knob do: from their own
    /// labels, or worked out from their actions; a [[n1.strip]] entry wins.
    #[test]
    fn strip_segments_show_what_the_side_buttons_do() {
        let cfg: Config = toml::from_str(
            r##"
            [n1.side]
            a = { type = "hotkey", keys = "alt+tab" }
            [n1.side.b]
            label = "Desk"
            color = "#112233"
            glyph = "E7F4"
            action = { type = "run", command = "C:\\Tools\\calc.exe" }
            [n1.knob]
            left = { type = "hotkey", keys = "ctrl+-" }
            right = { type = "hotkey", keys = "ctrl+=" }
            "##,
        )
        .unwrap();
        let n1 = &cfg.n1;
        let a = n1.segment(0).unwrap();
        assert_eq!((a.label.as_str(), a.color.as_str()), ("Alt+Tab", STRIP_COLOR));
        let b = n1.segment(1).unwrap();
        assert_eq!((b.label.as_str(), b.color.as_str(), b.glyph.as_deref()), ("Desk", "#112233", Some("E7F4")));
        assert!(matches!(n1.side.b.as_ref().unwrap().action(), Some(Action::Run { .. })));
        assert_eq!(n1.segment(2).unwrap().label, "Ctrl+- / Ctrl+=");
        // Run's label is the program's name; volume on the knob is "Volume".
        assert_eq!(describe(&Action::Run { command: r"C:\Tools\calc.exe".into() }), "Calc");
        let vol: Config = toml::from_str("[n1.knob]\nleft = { type = \"hotkey\", keys = \"volumedown\" }\nright = { type = \"hotkey\", keys = \"volumeup\" }\n").unwrap();
        assert_eq!(vol.n1.segment(2).unwrap().label, "Volume");
        // Nothing on a side button: nothing drawn over it.
        assert!(vol.n1.segment(0).is_none());
        // A strip entry of its own wins.
        let own: Config = toml::from_str("[n1.side]\na = { type = \"hotkey\", keys = \"alt+tab\" }\n[[n1.strip]]\nsegment = 0\nlabel = \"Mine\"\n").unwrap();
        assert_eq!(own.n1.segment(0).unwrap().label, "Mine");
    }

    /// The shipped config has a full Soomfon layout too.
    #[test]
    fn the_default_config_has_a_soomfon_part() {
        let cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        let mut keys: Vec<u8> = cfg.soomfon.buttons.iter().map(|b| b.key).collect();
        keys.sort();
        assert_eq!(keys, (0..15).collect::<Vec<u8>>());
    }

    /// The shipped config fills the Soomfon 10: ten keys, four knobs, each
    /// knob's segment named after what it does.
    #[test]
    fn the_default_config_has_a_soomfon10_part() {
        let cfg: Config = toml::from_str(DEFAULT_CONFIG).unwrap();
        let s = &cfg.soomfon10;
        let mut keys: Vec<u8> = s.buttons.iter().map(|b| b.key).collect();
        keys.sort();
        assert_eq!(keys, (0..10).collect::<Vec<u8>>());
        for n in 0..4 {
            let d = s.dial(n).unwrap();
            assert!(d.knob.left.is_some() && d.knob.right.is_some() && d.knob.press.is_some());
            assert!(!s.segment(n).unwrap().label.is_empty());
        }
        assert_eq!(s.segment(0).unwrap().label, "Volume");
    }

    /// A config with no N1 part still reads (the N1 then has nothing on it).
    #[test]
    fn a_config_without_an_n1_part_reads() {
        let cfg: Config = toml::from_str("brightness = 50\n").unwrap();
        assert!(cfg.n1.buttons.is_empty() && cfg.n1.knob.left.is_none());
    }

    /// Key pictures are drawn at the size asked for: the N1's keys are wider than tall.
    #[test]
    fn faces_are_drawn_at_the_deck_size() {
        let fonts = Fonts::load().unwrap();
        let b = Button { key: 0, label: "Copy".into(), color: "#2980b9".into(), icon: None, glyph: Some("E8C8".into()), action: Action::Text { text: String::new() } };
        let (w, h) = n1::Model::N1.key_size();
        let img = render_face(&b, Path::new("."), &fonts, false, w, h);
        assert_eq!((img.width(), img.height()), (w, h));
        assert_eq!((render_button(&b, Path::new("."), &fonts, false).width()), KEY_PX);
    }
}
