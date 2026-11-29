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

use super::font::glyph;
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

/// Dots: 5x7 letters in cells of 6x10, the box's sizes in dots (scaled with the picture).
const CELL: (u32, u32) = (6, 10);
const COLUMNS: u32 = 34;
const PAD: u32 = 6;
const HEADER: u32 = 22;
const ROWS: u32 = 12;
const FOOTER: u32 = 14;
const UPLOADS: usize = 4;

const fn size(scale: u32) -> (u32, u32) {
    ((COLUMNS * CELL.0 + 2 * PAD) * scale, (HEADER + ROWS * CELL.1 + FOOTER + 2 * PAD) * scale)
}

/// The menu's colours, as RGB.
const ROSE: [u8; 3] = [0xE8, 0x4A, 0x7A];
const BODY: [u8; 3] = [0x16, 0x12, 0x1C];
const BAND: [u8; 3] = [0x3A, 0x2A, 0x40];
const TEXT: [u8; 3] = [0xEE, 0xEA, 0xF2];
const DIM: [u8; 3] = [0x9A, 0x90, 0xA6];
const ON: [u8; 3] = [0x6E, 0xE0, 0x9A];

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
    ("LEILA", &[Line::Page("PLAYER", 1), Line::Page("VEHICLES", 2), Line::Page("WORLD", 3)]),
    (
        "PLAYER",
        &[
            Line::Do("HEAL AND ARMOUR", Ask::Heal),
            Line::Do("CLEAR WANTED LEVEL", Ask::ClearWanted),
            Line::Do("WANTED LEVEL UP", Ask::WantedUp),
            Line::Do("WANTED LEVEL DOWN", Ask::WantedDown),
            Line::Toggle("NEVER WANTED", NEVER_WANTED),
        ],
    ),
    (
        "VEHICLES",
        &[
            Line::Do("SPAWN VEHICLE 1", Ask::Vehicle(0)),
            Line::Do("SPAWN VEHICLE 2", Ask::Vehicle(1)),
            Line::Do("SPAWN VEHICLE 3", Ask::Vehicle(2)),
            Line::Do("SPAWN VEHICLE 4", Ask::Vehicle(3)),
            Line::Do("SPAWN VEHICLE 5", Ask::Vehicle(4)),
            Line::Do("SPAWN VEHICLE 6", Ask::Vehicle(5)),
            Line::Do("SPAWN VEHICLE 7", Ask::Vehicle(6)),
            Line::Do("SPAWN VEHICLE 8", Ask::Vehicle(7)),
            Line::Do("SPAWN VEHICLE 9", Ask::Vehicle(8)),
        ],
    ),
    (
        "WORLD",
        &[
            Line::Do("TIME: ONE HOUR ON", Ask::HourForward),
            Line::Do("TIME: ONE HOUR BACK", Ask::HourBack),
            Line::Toggle("STOP THE CLOCK", CLOCK_PAUSED),
            Line::Do("NEXT WEATHER", Ask::WeatherNext),
            Line::Do("WEATHER RUNS AGAIN", Ask::WeatherFree),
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
        let pitch = (width * pixel(format, BODY)?.len() as u32).next_multiple_of(256);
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

/// The box painted in the format's bytes, `pitch` bytes a row.
fn paint(view: &View, format: DXGI_FORMAT, scale: u32, pitch: usize) -> Option<Vec<u8>> {
    let (width, height) = size(1);
    let colours = [ROSE, BODY, BAND, TEXT, DIM, ON].map(|c| pixel(format, c));
    let [rose, body, band, text, dim, on] = colours.map(|c| c.unwrap_or_default());
    if body.is_empty() {
        return None;
    }
    let bytes = body.len();
    // The picture in dots, a colour index each, then scaled up.
    let mut dots = vec![1u8; (width * height) as usize];
    let fill = |x0: u32, y0: u32, w: u32, h: u32, c: u8, dots: &mut Vec<u8>| {
        for y in y0..(y0 + h).min(height) {
            for x in x0..(x0 + w).min(width) {
                dots[(y * width + x) as usize] = c;
            }
        }
    };
    let write = |x0: u32, y0: u32, s: &str, c: u8, dots: &mut Vec<u8>| {
        for (i, ch) in s.bytes().enumerate() {
            let g = glyph(ch.to_ascii_uppercase());
            for (row, bits) in g.iter().enumerate() {
                for col in 0..5u32 {
                    if bits >> (4 - col) & 1 != 0 {
                        let (x, y) = (x0 + i as u32 * CELL.0 + col, y0 + row as u32);
                        if x < width && y < height {
                            dots[(y * width + x) as usize] = c;
                        }
                    }
                }
            }
        }
    };
    // Header: rose, the name and the page.
    fill(0, 0, width, HEADER, 0, &mut dots);
    write(PAD, 4, "LEILA", 3, &mut dots);
    if view.title != "LEILA" {
        write(PAD + 7 * CELL.0, 4, view.title, 3, &mut dots);
    }
    write(PAD, 13, "F4 CLOSE  BACKSPACE BACK", 1, &mut dots);
    // Lines.
    let top = HEADER + PAD;
    let first = view.at.saturating_sub(ROWS as usize - 1);
    for (k, (label, toggle, page)) in view.lines.iter().enumerate().skip(first).take(ROWS as usize) {
        let y = top + (k - first) as u32 * CELL.1;
        let picked = k == view.at;
        if picked {
            fill(0, y - 2, width, CELL.1, 2, &mut dots);
            fill(0, y - 2, 2, CELL.1, 0, &mut dots);
        }
        write(PAD + 4, y, label, if picked { 3 } else { 4 }, &mut dots);
        let right = width - PAD - 4;
        match toggle {
            Some(true) => write(right - 2 * CELL.0, y, "ON", 5, &mut dots),
            Some(false) => write(right - 3 * CELL.0, y, "OFF", 4, &mut dots),
            None if *page => write(right - CELL.0, y, ">", if picked { 3 } else { 4 }, &mut dots),
            None => {}
        }
    }
    // Footer: what the last action said.
    let foot = top + ROWS * CELL.1 + 2;
    fill(PAD, foot - 3, width - 2 * PAD, 1, 2, &mut dots);
    let footer: String = view.footer.chars().take(COLUMNS as usize).collect();
    write(PAD, foot, &footer, 4, &mut dots);
    // Scaled, in the format's bytes.
    let palette = [rose, body, band, text, dim, on];
    let mut out = vec![0u8; pitch * (height * scale) as usize];
    for y in 0..height {
        let row = pitch * (y * scale) as usize;
        for x in 0..width {
            let c = &palette[usize::from(dots[(y * width + x) as usize])];
            for i in 0..scale as usize {
                let at = row + (x as usize * scale as usize + i) * bytes;
                out[at..at + bytes].copy_from_slice(c);
            }
        }
        for i in 1..scale as usize {
            out.copy_within(row..row + pitch, row + i * pitch);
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
            None => "GAME ACTIONS NOT FOUND IN THIS BUILD".to_owned(),
            Some(a) => {
                let last = (a.last)();
                if last.is_empty() { "READY".to_owned() } else { last.to_ascii_uppercase() }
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
        let scale = (height / 540).max(1);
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
        let (w, h) = (w.min(width.saturating_sub(16 * scale)), h.min(height.saturating_sub(16 * scale)));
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
            list.CopyTextureRegion(&to, 16 * scale, 16 * scale, 0, &from, Some(&part));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every page a line opens is there, every label fits the box, and a view paints.
    #[test]
    fn pages_hold_together_and_paint() {
        for (title, lines) in PAGES {
            assert!(title.len() < COLUMNS as usize - 8);
            for l in *lines {
                assert!(l.label().len() <= COLUMNS as usize - 6, "{}", l.label());
                if let Line::Page(_, to) = l {
                    assert!(*to < PAGES.len());
                }
            }
        }
        let view = View { title: "PLAYER", lines: vec![("HEAL", None, false), ("NEVER", Some(true), false)], at: 1, footer: "READY".into() };
        let (w, h) = size(2);
        let pitch = (w as usize * 4).next_multiple_of(256);
        let out = paint(&view, DXGI_FORMAT_B8G8R8A8_UNORM, 2, pitch).unwrap();
        assert_eq!(out.len(), pitch * h as usize);
        // The header's first dot is rose (B, G, R, A).
        assert_eq!(&out[..4], &[ROSE[2], ROSE[1], ROSE[0], 0xFF]);
        assert_eq!(half(1.0), 0x3C00);
    }
}
