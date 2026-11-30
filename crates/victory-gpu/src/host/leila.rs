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

use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_BACK, VK_DOWN, VK_F4, VK_RETURN, VK_UP};
use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

use super::{Host, HostList, transition};

/// What the menu asks the game to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ask {
    Heal,
    WantedUp,
    WantedDown,
    ClearWanted,
    NeverWanted(bool),
    Vehicle(u32),
    HourForward,
    HourBack,
    ClockPaused(bool),
    WeatherNext,
    WeatherFree,
}

/// What the engine lends the menu: a function that queues an [`Ask`] for the game's thread, and one that
/// says what the last one did.
#[derive(Clone, Copy)]
pub struct Actions {
    pub ask: fn(Ask),
    pub last: fn() -> String,
}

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

/// One line of a page.
#[derive(Clone, Copy)]
enum Line {
    /// Opens a page.
    Page(&'static str, usize),
    /// Does an action.
    Do(&'static str, Ask),
    /// A toggle: its index in the menu's toggles.
    Toggle(&'static str, usize),
}

impl Line {
    #[cfg(test)]
    fn label(&self) -> &'static str {
        match *self {
            Line::Page(l, _) | Line::Do(l, _) | Line::Toggle(l, _) => l,
        }
    }
}

const NEVER_WANTED: usize = 0;
const CLOCK_PAUSED: usize = 1;

/// The pages: a title and its lines. The first is the main page.
const PAGES: &[(&str, &[Line])] = &[
    ("Leila", &[Line::Page("Player", 1), Line::Page("Vehicles", 2), Line::Page("World", 3)]),
    (
        "Player",
        &[
            Line::Do("Heal and armour", Ask::Heal),
            Line::Do("Clear wanted level", Ask::ClearWanted),
            Line::Do("Wanted level up", Ask::WantedUp),
            Line::Do("Wanted level down", Ask::WantedDown),
            Line::Toggle("Never wanted", NEVER_WANTED),
        ],
    ),
    (
        "Vehicles",
        &[
            Line::Do("Spawn vehicle 1", Ask::Vehicle(0)),
            Line::Do("Spawn vehicle 2", Ask::Vehicle(1)),
            Line::Do("Spawn vehicle 3", Ask::Vehicle(2)),
            Line::Do("Spawn vehicle 4", Ask::Vehicle(3)),
            Line::Do("Spawn vehicle 5", Ask::Vehicle(4)),
            Line::Do("Spawn vehicle 6", Ask::Vehicle(5)),
            Line::Do("Spawn vehicle 7", Ask::Vehicle(6)),
            Line::Do("Spawn vehicle 8", Ask::Vehicle(7)),
            Line::Do("Spawn vehicle 9", Ask::Vehicle(8)),
        ],
    ),
    (
        "World",
        &[
            Line::Do("Time: one hour on", Ask::HourForward),
            Line::Do("Time: one hour back", Ask::HourBack),
            Line::Toggle("Stop the clock", CLOCK_PAUSED),
            Line::Do("Next weather", Ask::WeatherNext),
            Line::Do("Weather back to normal", Ask::WeatherFree),
        ],
    ),
];

/// Keys pressed, gathered on a thread of their own every 10 ms (a frame can last longer than a press).
fn keys() -> &'static Mutex<Vec<u16>> {
    static KEYS: OnceLock<Mutex<Vec<u16>>> = OnceLock::new();
    KEYS.get_or_init(|| {
        let _ = std::thread::Builder::new().name("leila menu keys".into()).spawn(|| {
            const WATCHED: [u16; 5] = [VK_F4, VK_UP, VK_DOWN, VK_RETURN, VK_BACK];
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
        let uploads = (0..UPLOADS).map(|_| host.upload_buffer(bytes)).collect::<Option<Vec<_>>>()?;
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

/// What is painted: the page's title, its lines (label, toggle state), the line picked and the footer.
#[derive(Clone, PartialEq)]
struct View {
    title: &'static str,
    lines: Vec<(&'static str, Option<bool>, bool)>,
    at: usize,
    footer: String,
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
    say(&mut c, "Leila", s(PAD), s(10), s(34), true, white, 1.0, false);
    let sub = if view.title == "Leila" { "Mod menu" } else { view.title };
    say(&mut c, sub, s(WIDTH - PAD), s(14), s(17), true, white, 0.92, true);
    say(&mut c, "F4 close  \u{b7}  Backspace back", s(WIDTH - PAD), s(42), s(13), false, white, 0.78, true);
    // Lines.
    let top = header as i32 + s(10);
    let first = view.at.saturating_sub(ROWS as usize - 1);
    for (n, (label, toggle, page)) in view.lines.iter().enumerate().skip(first).take(ROWS as usize) {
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
        match toggle {
            Some(on) => {
                let (pw, ph) = (s(46) as f32, s(22) as f32);
                c.round_rect(right as f32 - pw, (y + s(7)) as f32, pw, ph, ph / 2.0, if *on { rgb(ON) } else { rgb(OFF) }, 1.0);
                let tag = if *on { "ON" } else { "OFF" };
                let ink = if *on { rgb(BODY_LOW) } else { rgb(DIM) };
                say(&mut c, tag, right - s(if *on { 14 } else { 11 }), y + s(10), s(12), true, ink, 1.0, true);
            }
            None if *page => {
                say(&mut c, "\u{203a}", right, y + s(2), s(26), false, colour, 1.0, true);
            }
            None => {}
        }
    }
    // Footer: a thin rule and what the last action said.
    let foot = top + ROWS as i32 * s(ROW) + s(6);
    let span = (w as i32 - 2 * s(PAD)).max(1);
    for x in s(PAD)..(w as i32 - s(PAD)) {
        c.blend(x, foot, mix(rgb(ROSE), rgb(VIOLET), (x - s(PAD)) as f32 / span as f32), 0.7);
    }
    c.round_rect(s(PAD) as f32, (foot + s(17)) as f32, s(8) as f32, s(8) as f32, s(4) as f32, rgb(ON), 1.0);
    say(&mut c, &view.footer, s(PAD + 16), foot + s(11), s(14), false, rgb(DIM), 1.0, false);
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
    toggles: [bool; 2],
    painted: Option<View>,
    buffers: Option<Buffers>,
    failed: bool,
}

impl Leila {
    pub(super) fn new() -> Leila {
        if wanted() {
            // F4 must be seen while the menu is closed.
            let _ = keys();
        }
        Leila { page: 0, at: 0, back: Vec::new(), toggles: [false; 2], painted: None, buffers: None, failed: false }
    }

    fn open() -> bool {
        crate::LEILA_MENU_OPEN.load(Ordering::Relaxed)
    }

    fn view(&self) -> View {
        let (title, lines) = PAGES[self.page];
        let footer = match ACTIONS.get() {
            None => "Game actions not found in this build".to_owned(),
            Some(a) => {
                let last = (a.last)();
                if last.is_empty() { "Ready".to_owned() } else { let mut ch = last.chars(); ch.next().map(|f| f.to_uppercase().chain(ch).collect()).unwrap_or_default() }
            }
        };
        View {
            title,
            lines: lines
                .iter()
                .map(|l| match *l {
                    Line::Toggle(label, i) => (label, Some(self.toggles[i]), false),
                    Line::Page(label, _) => (label, None, true),
                    Line::Do(label, _) => (label, None, false),
                })
                .collect(),
            at: self.at,
            footer,
        }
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
            match vk {
                VK_UP => self.at = (self.at + lines.len() - 1) % lines.len(),
                VK_DOWN => self.at = (self.at + 1) % lines.len(),
                VK_BACK => match self.back.pop() {
                    Some((page, at)) => (self.page, self.at) = (page, at),
                    None => crate::LEILA_MENU_OPEN.store(false, Ordering::Relaxed),
                },
                VK_RETURN => match lines[self.at] {
                    Line::Page(_, to) => {
                        self.back.push((self.page, self.at));
                        (self.page, self.at) = (to, 0);
                    }
                    Line::Do(_, ask) => {
                        if let Some(a) = ACTIONS.get() {
                            (a.ask)(ask);
                        }
                    }
                    Line::Toggle(_, i) => {
                        self.toggles[i] = !self.toggles[i];
                        let ask = match i {
                            NEVER_WANTED => Ask::NeverWanted(self.toggles[i]),
                            _ => Ask::ClockPaused(self.toggles[i]),
                        };
                        if let Some(a) = ACTIONS.get() {
                            (a.ask)(ask);
                        }
                    }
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
        let view = View { title: "Player", lines: vec![("Heal", None, false), ("Never wanted", Some(true), false)], at: 1, footer: "Ready".into() };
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
        let mut toggles = [true, false];
        toggles[1] = false;
        let lines: Vec<(&str, Option<bool>, bool)> = PAGES[1].1.iter().map(|l| match *l {
            Line::Toggle(label, i) => (label, Some(toggles[i]), false),
            Line::Page(label, _) => (label, None, true),
            Line::Do(label, _) => (label, None, false),
        }).collect();
        let view = View { title: PAGES[1].0, lines, at: 1, footer: "Wanted level 0".into() };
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
