//! Leila's mod menu (`VICTORY_LEILA_MENU=1`; with it off nothing of it runs: no key thread, nothing
//! drawn). F4 opens and closes it while the game's window has the focus; Up and Down pick a line, Enter
//! does it, Backspace goes back a page (closes it on the first). While it is open the game sees no
//! keyboard (`crate::LEILA_MENU_OPEN`).
//!
//! Its look is its own: a box in the top-left corner, a rose header with the name, a dark body, the line
//! picked on a lighter band with a rose bar beside it, toggles with ON / OFF, and a line at the bottom
//! with what the last action said. Painted on the CPU when it changes and copied onto the picture, as the
//! settings menu is.
//!
//! The actions are the game's own (its cheat table, its wanted level, clock and weather functions),
//! done on the game's own thread at its next update: the engine lends the menu a function that queues
//! them ([`provide`]).

use crate::shared_memory::Purpose;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_BACK, VK_DOWN, VK_F4, VK_LEFT, VK_RETURN, VK_RIGHT, VK_UP};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

use super::{Host, HostList, transition};

/// What the menu asks the game to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ask {
    Heal,
    ClearWanted,
    SetWanted(i32),
    NeverWanted(bool),
    Vehicle(u32),
    SetTime(i32, i32),
    ClockPaused(bool),
    /// A weather by its place in [`WEATHERS`].
    Weather(usize),
    WeatherFreeze,
    WeatherFree,
    SavePosition,
    TeleportSaved,
    TeleportForward(i32),
}

/// What the game shows the menu, as last read on its thread.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub position: Option<[f32; 3]>,
    pub clock: Option<(i32, i32)>,
    pub weather: Option<String>,
    pub wanted: Option<i32>,
}

/// What the engine lends the menu: a function that queues an [`Ask`] for the game's thread, one that
/// says what the last one did, and one that gives what the game shows.
#[derive(Clone, Copy)]
pub struct Actions {
    pub ask: fn(Ask),
    pub last: fn() -> String,
    pub status: fn() -> Status,
}

/// The weathers the menu offers, in the engine's order of names.
pub const WEATHERS: [&str; 9] = ["Extra sunny", "Clear", "Clouds", "Overcast", "Foggy", "Rain", "Thunder", "Smog", "Windy"];

static ACTIONS: OnceLock<Actions> = OnceLock::new();

/// The engine lends the menu its actions (once, at start, when the game's code was found).
pub fn provide(actions: Actions) {
    let _ = ACTIONS.set(actions);
}

/// `VICTORY_LEILA_MENU=1`.
pub fn wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LEILA_MENU").is_some_and(|v| v == "1"))
}

/// The box's sizes at a 1080-line picture, in pixels; `scale` is thousandths of that.
const WIDTH: u32 = 400;
const HEADER: u32 = 74;
const ROW: u32 = 36;
const ROWS: u32 = 10;
const FOOTER: u32 = 44;
const PAD: u32 = 18;
const UPLOADS: usize = 4;

const fn size(scale: u32) -> (u32, u32) {
    (WIDTH * scale / 1000, (HEADER + 10 + ROWS * ROW + FOOTER) * scale / 1000)
}

/// The menu's colours, as RGB.
const ROSE: [u8; 3] = [0xF0, 0x4A, 0x7E];
const VIOLET: [u8; 3] = [0x74, 0x4C, 0xF0];
const BODY_TOP: [u8; 3] = [0x18, 0x12, 0x22];
const BODY_LOW: [u8; 3] = [0x0E, 0x0B, 0x14];
const TEXT: [u8; 3] = [0xF4, 0xF0, 0xF8];
const DIM: [u8; 3] = [0x9C, 0x92, 0xAE];
const ON: [u8; 3] = [0x4E, 0xD8, 0x8C];
const OFF: [u8; 3] = [0x4A, 0x42, 0x58];

/// A colour as the swap chain's format holds it.
fn pixel(format: DXGI_FORMAT, rgb: [u8; 3]) -> Option<Vec<u8>> {
    let [r, g, b] = rgb;
    Some(match format {
        DXGI_FORMAT_R8G8B8A8_UNORM => vec![r, g, b, 0xFF],
        DXGI_FORMAT_B8G8R8A8_UNORM => vec![b, g, r, 0xFF],
        DXGI_FORMAT_R10G10B10A2_UNORM => {
            let c = |v: u8| u32::from(v) * 1023 / 255;
            (c(r) | c(g) << 10 | c(b) << 20 | 3 << 30).to_le_bytes().to_vec()
        }
        DXGI_FORMAT_R16G16B16A16_FLOAT => {
            let h = |v: u8| half(f32::from(v) / 255.0);
            [h(r), h(g), h(b), half(1.0)].iter().flat_map(|v| v.to_le_bytes()).collect()
        }
        _ => return None,
    })
}

/// A float in [0, 1] as a half.
fn half(v: f32) -> u16 {
    if v <= 0.0 {
        return 0;
    }
    let bits = v.to_bits();
    let exp = ((bits >> 23) & 0xff) as i32 - 127 + 15;
    if exp <= 0 {
        return 0;
    }
    ((exp as u16) << 10) | ((bits >> 13) & 0x3ff) as u16
}

/// A switch the menu keeps.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flag {
    NeverWanted,
    ClockPaused,
    Fps,
}

/// A number the menu keeps and Left / Right change.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Slider {
    Wanted,
    Hour,
    Weather,
}

/// Something of the game shown live.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Readout {
    Position,
    Clock,
    Weather,
    Wanted,
    Fps,
}

/// One line of a page.
#[derive(Clone, Copy)]
enum Line {
    /// Opens a page.
    Page(&'static str, usize),
    /// Does an action.
    Do(&'static str, Ask),
    Toggle(&'static str, Flag),
    Slider(&'static str, Slider),
    Show(&'static str, Readout),
}

impl Line {
    #[cfg(test)]
    fn label(&self) -> &'static str {
        match *self {
            Line::Page(l, _) | Line::Do(l, _) | Line::Toggle(l, _) | Line::Slider(l, _) | Line::Show(l, _) => l,
        }
    }
}

const PLAYER: usize = 1;
const WORLD: usize = 3;

/// The pages: a title and its lines. The first is the main page.
const PAGES: &[(&str, &[Line])] = &[
    (
        "Leila",
        &[
            Line::Page("Player", PLAYER),
            Line::Page("Vehicles", 2),
            Line::Page("World", WORLD),
            Line::Page("Teleport", 4),
            Line::Page("Info", 5),
            Line::Page("Settings", 6),
        ],
    ),
    (
        "Player",
        &[
            Line::Do("Heal and armour", Ask::Heal),
            Line::Slider("Wanted level", Slider::Wanted),
            Line::Do("Clear wanted level", Ask::ClearWanted),
            Line::Toggle("Never wanted", Flag::NeverWanted),
        ],
    ),
    (
        "Vehicles",
        &[
            Line::Do("Vehicle 1", Ask::Vehicle(0)),
            Line::Do("Vehicle 2", Ask::Vehicle(1)),
            Line::Do("Vehicle 3", Ask::Vehicle(2)),
            Line::Do("Vehicle 4", Ask::Vehicle(3)),
            Line::Do("Vehicle 5", Ask::Vehicle(4)),
            Line::Do("Vehicle 6", Ask::Vehicle(5)),
            Line::Do("Vehicle 7", Ask::Vehicle(6)),
            Line::Do("Vehicle 8", Ask::Vehicle(7)),
            Line::Do("Vehicle 9", Ask::Vehicle(8)),
        ],
    ),
    (
        "World",
        &[
            Line::Slider("Hour", Slider::Hour),
            Line::Do("Sunrise", Ask::SetTime(6, 0)),
            Line::Do("Noon", Ask::SetTime(12, 0)),
            Line::Do("Sunset", Ask::SetTime(19, 0)),
            Line::Do("Midnight", Ask::SetTime(0, 0)),
            Line::Toggle("Freeze time", Flag::ClockPaused),
            Line::Slider("Weather", Slider::Weather),
            Line::Do("Freeze weather", Ask::WeatherFreeze),
            Line::Do("Normal weather", Ask::WeatherFree),
        ],
    ),
    (
        "Teleport",
        &[
            Line::Do("Save position", Ask::SavePosition),
            Line::Do("Back to saved position", Ask::TeleportSaved),
            Line::Do("10 m ahead", Ask::TeleportForward(10)),
            Line::Do("50 m ahead", Ask::TeleportForward(50)),
        ],
    ),
    (
        "Info",
        &[
            Line::Show("Position", Readout::Position),
            Line::Show("Time", Readout::Clock),
            Line::Show("Weather", Readout::Weather),
            Line::Show("Wanted level", Readout::Wanted),
            Line::Show("Frame rate", Readout::Fps),
        ],
    ),
    ("Settings", &[Line::Toggle("Frame rate counter", Flag::Fps)]),
];

/// Keys pressed, gathered on a thread of their own every 10 ms (a frame can last longer than a press).
fn keys() -> &'static Mutex<Vec<u16>> {
    static KEYS: OnceLock<Mutex<Vec<u16>>> = OnceLock::new();
    KEYS.get_or_init(|| {
        let _ = std::thread::Builder::new().name("leila menu keys".into()).spawn(|| {
            const WATCHED: [u16; 7] = [VK_F4, VK_UP, VK_DOWN, VK_LEFT, VK_RIGHT, VK_RETURN, VK_BACK];
            let mut was = [false; WATCHED.len()];
            loop {
                std::thread::sleep(Duration::from_millis(10));
                let mut process = 0;
                // SAFETY: plain queries; room for the answer.
                unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
                let ours = process == std::process::id();
                for (i, &vk) in WATCHED.iter().enumerate() {
                    // SAFETY: a plain query.
                    let down = ours && unsafe { GetAsyncKeyState(i32::from(vk)) } < 0;
                    if down && !was[i] {
                        keys().lock().unwrap_or_else(|e| e.into_inner()).push(vk);
                    }
                    was[i] = down;
                }
            }
        });
        Mutex::new(Vec::new())
    })
}

struct Buffers {
    format: DXGI_FORMAT,
    scale: u32,
    pitch: u32,
    uploads: Vec<(ID3D12Resource, *mut u8)>,
    card: ID3D12Resource,
    turn: usize,
    fresh: bool,
    used: bool,
}

// SAFETY: free-threaded resources, and memory only written under the presenter's lock.
unsafe impl Send for Buffers {}

impl Buffers {
    fn new(host: &Host, format: DXGI_FORMAT, scale: u32) -> Option<Buffers> {
        let (width, height) = size(scale);
        let pitch = (width * pixel(format, TEXT)?.len() as u32).next_multiple_of(256);
        let bytes = u64::from(pitch) * u64::from(height);
        let uploads = (0..UPLOADS).map(|_| host.upload_buffer(bytes, Purpose::Other)).collect::<Option<Vec<_>>>()?;
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut card: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a buffer.
        unsafe {
            host.device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut card)
                .ok()?;
        }
        Some(Buffers { format, scale, pitch, uploads, card: card?, turn: 0, fresh: false, used: false })
    }
}

/// What is shown at a line's right.
#[derive(Clone, PartialEq)]
enum Right {
    Nothing,
    Page,
    Toggle(bool),
    /// A slider's value, with arrows while picked.
    Value(String),
    /// A readout of the game.
    Shown(String),
}

/// What is painted: the page's title, its lines, the line picked and what the last action said.
#[derive(Clone, PartialEq)]
struct View {
    title: &'static str,
    lines: Vec<(&'static str, Right)>,
    at: usize,
    footer: Option<String>,
}

/// A canvas of RGB in [0, 1], `w` by `h`.
struct Canvas {
    w: u32,
    h: u32,
    px: Vec<[f32; 3]>,
}

fn rgb(c: [u8; 3]) -> [f32; 3] {
    c.map(|v| f32::from(v) / 255.0)
}

fn mix(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * t)
}

impl Canvas {
    fn blend(&mut self, x: i32, y: i32, c: [f32; 3], a: f32) {
        if x < 0 || y < 0 || x >= self.w as i32 || y >= self.h as i32 || a <= 0.0 {
            return;
        }
        let p = &mut self.px[(y as u32 * self.w + x as u32) as usize];
        *p = mix(*p, c, a.min(1.0));
    }

    /// A rectangle with corners rounded by `r`, its edges smoothed, at opacity `a`.
    #[allow(clippy::too_many_arguments)]
    fn round_rect(&mut self, x0: f32, y0: f32, w: f32, h: f32, r: f32, c: [f32; 3], a: f32) {
        for y in y0.floor() as i32..(y0 + h).ceil() as i32 {
            for x in x0.floor() as i32..(x0 + w).ceil() as i32 {
                let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                let dx = (x0 + r - px).max(px - (x0 + w - r)).max(0.0);
                let dy = (y0 + r - py).max(py - (y0 + h - r)).max(0.0);
                let d = (dx * dx + dy * dy).sqrt() - r;
                let inside = (0.5 - d).clamp(0.0, 1.0);
                let edge = (x0 - px + 0.5).max(px - (x0 + w) + 0.5).max(y0 - py + 0.5).max(py - (y0 + h) + 0.5);
                let cover = inside * (1.0 - edge.clamp(0.0, 1.0));
                self.blend(x, y, c, cover * a);
            }
        }
    }
}

/// Text drawn by Windows (anti-aliased, in the system's Segoe UI) and blended onto a canvas in the
/// colour given: white on black into a bitmap of the canvas's size, its grey taken as cover.
struct Pen {
    dc: windows::Win32::Graphics::Gdi::HDC,
    bitmap: windows::Win32::Graphics::Gdi::HBITMAP,
    bits: *mut u8,
    w: u32,
    h: u32,
}

/// What a line of text is: where, how big and in what.
struct Words<'a> {
    text: &'a str,
    x: i32,
    y: i32,
    px: i32,
    bold: bool,
    colour: [f32; 3],
    alpha: f32,
    /// `x` is where it ends.
    right: bool,
}

impl Pen {
    fn new(w: u32, h: u32) -> Option<Pen> {
        use windows::Win32::Graphics::Gdi::*;
        // SAFETY: a memory DC and a top-down 32-bit DIB section of that size, ours until dropped.
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return None;
            }
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let Ok(bitmap) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
                let _ = DeleteDC(dc);
                return None;
            };
            SelectObject(dc, bitmap.into());
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, windows::Win32::Foundation::COLORREF(0x00FF_FFFF));
            Some(Pen { dc, bitmap, bits: bits.cast(), w, h })
        }
    }

    /// Writes `words` onto `canvas`; gives their width.
    fn write(&self, canvas: &mut Canvas, words: Words) -> i32 {
        use windows::Win32::Graphics::Gdi::*;
        let wide: Vec<u16> = words.text.encode_utf16().collect();
        let face: Vec<u16> = if words.bold { "Segoe UI Semibold" } else { "Segoe UI" }.encode_utf16().chain(Some(0)).collect();
        // SAFETY: our DC and bitmap; the font is made, used and deleted here.
        unsafe {
            let font = CreateFontW(
                -words.px,
                0,
                0,
                0,
                if words.bold { 600 } else { 400 },
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                ANTIALIASED_QUALITY,
                0,
                windows::core::PCWSTR(face.as_ptr()),
            );
            let old = SelectObject(self.dc, font.into());
            let mut extent = windows::Win32::Foundation::SIZE::default();
            let _ = GetTextExtentPoint32W(self.dc, &wide, &mut extent);
            let x = if words.right { words.x - extent.cx } else { words.x };
            std::ptr::write_bytes(self.bits, 0, (self.w * self.h * 4) as usize);
            let _ = TextOutW(self.dc, x, words.y, &wide);
            let _ = GdiFlush();
            let pixels = std::slice::from_raw_parts(self.bits, (self.w * self.h * 4) as usize);
            let (y0, y1) = (words.y.max(0) as u32, ((words.y + words.px * 2).max(0) as u32).min(self.h));
            let (x0, x1) = (x.max(0) as u32, ((x + extent.cx + 2).max(0) as u32).min(self.w));
            for py in y0..y1 {
                for qx in x0..x1 {
                    let i = ((py * self.w + qx) * 4) as usize;
                    let cover = f32::from(pixels[i + 1]) / 255.0;
                    canvas.blend(qx as i32, py as i32, words.colour, cover * words.alpha);
                }
            }
            SelectObject(self.dc, old);
            let _ = DeleteObject(font.into());
            extent.cx
        }
    }
}

impl Drop for Pen {
    fn drop(&mut self) {
        // SAFETY: ours, made in `new`.
        unsafe {
            let _ = windows::Win32::Graphics::Gdi::DeleteObject(self.bitmap.into());
            let _ = windows::Win32::Graphics::Gdi::DeleteDC(self.dc);
        }
    }
}

/// The box painted in the format's bytes, `pitch` bytes a row; `scale` in thousandths of 1080 lines.
fn paint(view: &View, format: DXGI_FORMAT, scale: u32, pitch: usize) -> Option<Vec<u8>> {
    let (w, h) = size(scale);
    let bytes = pixel(format, TEXT)?.len();
    let k = scale as f32 / 1000.0;
    let s = |v: u32| (v as f32 * k) as i32;
    let mut c = Canvas { w, h, px: vec![rgb(BODY_LOW); (w * h) as usize] };
    // Body: a dark gradient top to bottom.
    for y in 0..h {
        let row = mix(rgb(BODY_TOP), rgb(BODY_LOW), y as f32 / h as f32);
        for x in 0..w {
            c.px[(y * w + x) as usize] = row;
        }
    }
    // Header: rose into violet, left to right, a light sheen on its top half.
    let header = (s(HEADER) as u32).min(h);
    for y in 0..header {
        let sheen = (1.0 - y as f32 / header as f32 * 2.0).max(0.0) * 0.12;
        for x in 0..w {
            let p = mix(rgb(ROSE), rgb(VIOLET), x as f32 / w as f32);
            c.px[(y * w + x) as usize] = mix(p, [1.0; 3], sheen);
        }
    }
    let pen = Pen::new(w, h)?;
    let white = [1.0; 3];
    let say = |c: &mut Canvas, text: &str, x: i32, y: i32, px: i32, bold: bool, colour: [f32; 3], alpha: f32, right: bool| {
        pen.write(c, Words { text, x, y, px, bold, colour, alpha, right })
    };
    say(&mut c, "Leila", s(PAD), s(13), s(34), true, white, 1.0, false);
    if view.title != "Leila" {
        say(&mut c, view.title, s(WIDTH - PAD), s(22), s(19), true, white, 0.95, true);
    }
    // Lines.
    let top = header as i32 + s(10);
    let first = view.at.saturating_sub(ROWS as usize - 1);
    for (n, (label, right_side)) in view.lines.iter().enumerate().skip(first).take(ROWS as usize) {
        let y = top + (n - first) as i32 * s(ROW);
        let picked = n == view.at;
        if picked {
            // A glow band, strongest on the left, and the rose bar.
            for yy in y..y + s(ROW) {
                for x in 0..w as i32 {
                    c.blend(x, yy, rgb(ROSE), 0.30 * (1.0 - x as f32 / w as f32) + 0.06);
                }
            }
            c.round_rect(s(6) as f32, (y + s(7)) as f32, s(4) as f32, (s(ROW) - s(14)) as f32, s(2) as f32, rgb(ROSE), 1.0);
        }
        let colour = if picked { rgb(TEXT) } else { rgb(DIM) };
        say(&mut c, label, s(PAD + 8), y + s(7), s(18), picked, colour, 1.0, false);
        let right = s(WIDTH - PAD);
        match right_side {
            Right::Toggle(on) => {
                let (pw, ph) = (s(46) as f32, s(22) as f32);
                c.round_rect(right as f32 - pw, (y + s(7)) as f32, pw, ph, ph / 2.0, if *on { rgb(ON) } else { rgb(OFF) }, 1.0);
                let tag = if *on { "ON" } else { "OFF" };
                let ink = if *on { rgb(BODY_LOW) } else { rgb(DIM) };
                say(&mut c, tag, right - s(if *on { 14 } else { 11 }), y + s(10), s(12), true, ink, 1.0, true);
            }
            Right::Page => {
                say(&mut c, "\u{203a}", right, y + s(2), s(26), false, colour, 1.0, true);
            }
            Right::Value(v) => {
                if picked {
                    say(&mut c, "\u{203a}", right, y + s(4), s(22), false, rgb(ROSE), 1.0, true);
                    let width = say(&mut c, v, right - s(16), y + s(8), s(16), true, rgb(TEXT), 1.0, true);
                    say(&mut c, "\u{2039}", right - s(24) - width, y + s(4), s(22), false, rgb(ROSE), 1.0, true);
                } else {
                    say(&mut c, v, right, y + s(8), s(16), false, rgb(DIM), 1.0, true);
                }
            }
            Right::Shown(v) => {
                say(&mut c, v, right, y + s(8), s(16), true, rgb(TEXT), 1.0, true);
            }
            Right::Nothing => {}
        }
    }
    // Footer: what the last action said, for a few seconds after it.
    if let Some(footer) = &view.footer {
        let foot = top + ROWS as i32 * s(ROW) + s(6);
        let span = (w as i32 - 2 * s(PAD)).max(1);
        for x in s(PAD)..(w as i32 - s(PAD)) {
            c.blend(x, foot, mix(rgb(ROSE), rgb(VIOLET), (x - s(PAD)) as f32 / span as f32), 0.7);
        }
        say(&mut c, footer, s(PAD), foot + s(11), s(15), false, rgb(DIM), 1.0, false);
    }
    // In the format's bytes.
    let mut out = vec![0u8; pitch * h as usize];
    for y in 0..h {
        for x in 0..w {
            let p = c.px[(y * w + x) as usize].map(|v| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
            let at = y as usize * pitch + x as usize * bytes;
            out[at..at + bytes].copy_from_slice(&pixel(format, p)?);
        }
    }
    Some(out)
}

/// The menu of a presenter.
pub(super) struct Leila {
    page: usize,
    at: usize,
    back: Vec<(usize, usize)>,
    never_wanted: bool,
    clock_paused: bool,
    wanted: i32,
    hour: i32,
    weather: usize,
    /// The last action's words and when they changed: shown for a few seconds.
    said: (String, Option<Instant>),
    painted: Option<View>,
    buffers: Option<Buffers>,
    failed: bool,
}

/// How long what an action said is shown.
const SAID_FOR: Duration = Duration::from_secs(4);

impl Leila {
    pub(super) fn new() -> Leila {
        if wanted() {
            // F4 must be seen while the menu is closed.
            let _ = keys();
        }
        Leila {
            page: 0,
            at: 0,
            back: Vec::new(),
            never_wanted: false,
            clock_paused: false,
            wanted: 0,
            hour: 12,
            weather: 0,
            said: (String::new(), None),
            painted: None,
            buffers: None,
            failed: false,
        }
    }

    fn open() -> bool {
        crate::LEILA_MENU_OPEN.load(Ordering::Relaxed)
    }

    fn status() -> Status {
        ACTIONS.get().map(|a| (a.status)()).unwrap_or_default()
    }

    fn ask(ask: Ask) {
        if let Some(a) = ACTIONS.get() {
            (a.ask)(ask);
        }
    }

    fn flag(&self, flag: Flag) -> bool {
        match flag {
            Flag::NeverWanted => self.never_wanted,
            Flag::ClockPaused => self.clock_paused,
            Flag::Fps => super::menu::fps_line_on().load(Ordering::Relaxed),
        }
    }

    fn slider(&self, slider: Slider) -> String {
        match slider {
            Slider::Wanted => format!("{}", self.wanted),
            Slider::Hour => format!("{:02}:00", self.hour),
            Slider::Weather => WEATHERS[self.weather].to_owned(),
        }
    }

    fn readout(status: &Status, what: Readout) -> String {
        let dash = || "\u{2014}".to_owned();
        match what {
            Readout::Position => status.position.map_or_else(dash, |p| format!("{:.0}, {:.0}, {:.0}", p[0], p[1], p[2])),
            Readout::Clock => status.clock.map_or_else(dash, |(h, m)| format!("{h:02}:{m:02}")),
            Readout::Weather => status.weather.as_ref().map_or_else(dash, |w| {
                let w = w.to_ascii_lowercase();
                let mut c = w.chars();
                c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
            }),
            Readout::Wanted => status.wanted.map_or_else(dash, |w| w.to_string()),
            Readout::Fps => {
                let fps = f64::from(super::METER_FPS_TENTHS.load(Ordering::Relaxed)) / 10.0;
                if fps > 0.0 { format!("{fps:.1}") } else { dash() }
            }
        }
    }

    fn view(&mut self) -> View {
        let (title, lines) = PAGES[self.page];
        // What the last action said, while it is new.
        if let Some(a) = ACTIONS.get() {
            let last = (a.last)();
            if last != self.said.0 {
                self.said = (last, Some(Instant::now()));
            }
        }
        let footer = match self.said {
            (ref text, Some(when)) if !text.is_empty() && when.elapsed() < SAID_FOR => {
                let mut c = text.chars();
                Some(c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default())
            }
            _ => None,
        };
        let status = if lines.iter().any(|l| matches!(l, Line::Show(..))) { Self::status() } else { Status::default() };
        View {
            title,
            lines: lines
                .iter()
                .map(|l| match *l {
                    Line::Page(label, _) => (label, Right::Page),
                    Line::Do(label, _) => (label, Right::Nothing),
                    Line::Toggle(label, f) => (label, Right::Toggle(self.flag(f))),
                    Line::Slider(label, s) => (label, Right::Value(self.slider(s))),
                    Line::Show(label, r) => (label, Right::Shown(Self::readout(&status, r))),
                })
                .collect(),
            at: self.at,
            footer,
        }
    }

    /// Left (-1) or Right (+1) on a slider: its value moved and the game asked at once.
    fn slide(&mut self, slider: Slider, by: i32) {
        match slider {
            Slider::Wanted => {
                self.wanted = (self.wanted + by).clamp(0, 5);
                Self::ask(Ask::SetWanted(self.wanted));
            }
            Slider::Hour => {
                self.hour = (self.hour + by).rem_euclid(24);
                Self::ask(Ask::SetTime(self.hour, 0));
            }
            Slider::Weather => {
                self.weather = (self.weather as i32 + by).rem_euclid(WEATHERS.len() as i32) as usize;
                Self::ask(Ask::Weather(self.weather));
            }
        }
    }

    /// A page opened: its sliders start where the game is.
    fn enter(&mut self, page: usize) {
        let status = Self::status();
        match page {
            PLAYER => self.wanted = status.wanted.unwrap_or(self.wanted).clamp(0, 5),
            WORLD => self.hour = status.clock.map_or(self.hour, |(h, _)| h),
            _ => {}
        }
        self.back.push((self.page, self.at));
        (self.page, self.at) = (page, 0);
    }

    /// Keys taken once a frame.
    pub(super) fn frame(&mut self) {
        if !wanted() {
            return;
        }
        let pressed = std::mem::take(&mut *keys().lock().unwrap_or_else(|e| e.into_inner()));
        for vk in pressed {
            let open = Self::open();
            if vk == VK_F4 {
                crate::LEILA_MENU_OPEN.store(!open, Ordering::Relaxed);
                continue;
            }
            if !open {
                continue;
            }
            let lines = PAGES[self.page].1;
            let line = lines[self.at];
            match vk {
                VK_UP => self.at = (self.at + lines.len() - 1) % lines.len(),
                VK_DOWN => self.at = (self.at + 1) % lines.len(),
                VK_LEFT | VK_RIGHT => {
                    if let Line::Slider(_, s) = line {
                        self.slide(s, if vk == VK_LEFT { -1 } else { 1 });
                    }
                }
                VK_BACK => match self.back.pop() {
                    Some((page, at)) => (self.page, self.at) = (page, at),
                    None => crate::LEILA_MENU_OPEN.store(false, Ordering::Relaxed),
                },
                VK_RETURN => match line {
                    Line::Page(_, to) => self.enter(to),
                    Line::Do(_, ask) => Self::ask(ask),
                    Line::Slider(_, s) => self.slide(s, 0),
                    Line::Toggle(_, f) => match f {
                        Flag::NeverWanted => {
                            self.never_wanted = !self.never_wanted;
                            Self::ask(Ask::NeverWanted(self.never_wanted));
                        }
                        Flag::ClockPaused => {
                            self.clock_paused = !self.clock_paused;
                            Self::ask(Ask::ClockPaused(self.clock_paused));
                        }
                        Flag::Fps => {
                            let on = super::menu::fps_line_on();
                            on.store(!on.load(Ordering::Relaxed), Ordering::Relaxed);
                        }
                    },
                    Line::Show(..) => {}
                },
                _ => {}
            }
        }
    }

    pub(super) fn draw(&mut self, host: &Host, list: &HostList, back: &ID3D12Resource, (width, height): (u32, u32), format: DXGI_FORMAT) {
        if self.failed || !wanted() || !Self::open() {
            return;
        }
        #[cfg(feature = "diagnostics")]
        let _ours = crate::replay::record::unrecorded();
        let scale = (height * 1000 / 1080).clamp(600, 3000);
        if self.buffers.as_ref().is_none_or(|b| (b.format, b.scale) != (format, scale)) {
            std::mem::forget(self.buffers.take());
            self.buffers = Buffers::new(host, format, scale);
            self.failed = self.buffers.is_none();
            self.painted = None;
        }
        let view = self.view();
        let Some(buffers) = &mut self.buffers else { return };
        if self.painted.as_ref() != Some(&view) {
            let Some(picture) = paint(&view, format, scale, buffers.pitch as usize) else {
                self.failed = true;
                return;
            };
            buffers.turn = (buffers.turn + 1) % UPLOADS;
            // SAFETY: a mapped upload buffer of the picture's size, which the card read frames ago.
            unsafe { std::ptr::copy_nonoverlapping(picture.as_ptr(), buffers.uploads[buffers.turn].1, picture.len()) };
            buffers.fresh = true;
            self.painted = Some(view);
        }
        let (w, h) = size(scale);
        let margin = 24 * scale / 1000;
        let (w, h) = (w.min(width.saturating_sub(margin)), h.min(height.saturating_sub(margin)));
        let list = &list.list;
        // SAFETY: an open list and live resources; the box lies within both.
        unsafe {
            if std::mem::take(&mut buffers.fresh) {
                if std::mem::replace(&mut buffers.used, true) {
                    list.ResourceBarrier(&[transition(&buffers.card, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST)]);
                }
                list.CopyResource(&buffers.card, &buffers.uploads[buffers.turn].0);
                list.ResourceBarrier(&[transition(&buffers.card, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            }
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&buffers.card),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: format, Width: size(scale).0, Height: size(scale).1, Depth: 1, RowPitch: buffers.pitch },
                    },
                },
            };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(back),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            let part = D3D12_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
            list.CopyTextureRegion(&to, margin, margin, 0, &from, Some(&part));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every page a line opens is there, every line fits, and a view paints in each format.
    #[test]
    fn pages_hold_together_and_paint() {
        for (_, lines) in PAGES {
            assert!(lines.len() <= ROWS as usize);
            for l in *lines {
                assert!(l.label().len() <= 26, "{}", l.label());
                if let Line::Page(_, to) = l {
                    assert!(*to < PAGES.len());
                }
            }
        }
        let view = View {
            title: "Player",
            lines: vec![("Heal", Right::Nothing), ("Wanted level", Right::Value("2".into())), ("Never wanted", Right::Toggle(true)), ("Time", Right::Shown("12:00".into()))],
            at: 1,
            footer: Some("Wanted level 2".into()),
        };
        for format in [DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT] {
            let (w, h) = size(1000);
            let bytes = pixel(format, TEXT).unwrap().len();
            let pitch = (w as usize * bytes).next_multiple_of(256);
            let out = paint(&view, format, 1000, pitch).unwrap();
            assert_eq!(out.len(), pitch * h as usize);
        }
        assert_eq!(half(1.0), 0x3C00);
    }
    /// A preview of the menu as a picture (`cargo test -p victory-gpu leila_preview -- --ignored`), written
    /// where `VICTORY_LEILA_PREVIEW` says, as a BMP.
    #[test]
    #[ignore]
    fn leila_preview() {
        let Some(path) = std::env::var_os("VICTORY_LEILA_PREVIEW") else { return };
        let lines = vec![
            ("Heal and armour", Right::Nothing),
            ("Wanted level", Right::Value("2".into())),
            ("Clear wanted level", Right::Nothing),
            ("Never wanted", Right::Toggle(true)),
        ];
        let view = View { title: "Player", lines, at: 1, footer: Some("Wanted level 2".into()) };
        let (w, h) = size(1000);
        let pitch = (w as usize * 4).next_multiple_of(256);
        let out = paint(&view, DXGI_FORMAT_B8G8R8A8_UNORM, 1000, pitch).unwrap();
        let mut bmp = Vec::new();
        let row = w as usize * 4;
        let size = 54 + row * h as usize;
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&(size as u32).to_le_bytes());
        bmp.extend_from_slice(&[0; 4]);
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&(w as i32).to_le_bytes());
        bmp.extend_from_slice(&(-(h as i32)).to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&32u16.to_le_bytes());
        bmp.extend_from_slice(&[0; 24]);
        for y in 0..h as usize {
            bmp.extend_from_slice(&out[y * pitch..y * pitch + row]);
        }
        std::fs::write(path, bmp).unwrap();
    }

}
