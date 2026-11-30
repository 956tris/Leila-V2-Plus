//! Renderer port #1: the title's 32-bit graphics heap as the card's own
//! memory (`VICTORY_PORT_CONSTANTS`, off by default).
//!
//! What the title does (game_scarlett_master.exe, the routine at image
//! +0x1e86440, reached at its start): one `XMemVirtualAlloc` of the five
//! sizes it is given together (kind 0x42000: a reservation of 64 KiB
//! pages, flags 7: graphics memory below 4 GiB, 185 MB at 0x34310000 in
//! every run so far), split into five placeholders (`VirtualFree` with
//! `MEM_PRESERVE_PLACEHOLDER`), each turned into graphics memory of its own
//! protection (`XMemVirtualAlloc`, kind 0x20406000, flags 0x27); then ONE
//! `XMemAllocatePhysicalPages` for all their pages and five
//! `XMemMapPhysicalPages`, in order, each from the next page of that one
//! array. `xmem` makes one section of all the pages, so the whole
//! reservation is one stretch of one section: views that follow one
//! another in memory and in the section alike. The title's 174 MB buffer at
//! 0x34e10000 (where its ring of constants lies, and what the skinning
//! passes write through one view of all of it) is in it; it is never
//! tile-mapped (`CopyPageMappings` maps the GPU heap's pages, not these).
//!
//! What the layer did with it: a host copy in the card's memory, the title's
//! writes found and sent up (17 MB a frame in ~600 pieces), what shaders
//! wrote fetched back and merged, and every constant buffer read out of it
//! (~6,000 fills a frame) either waited for flights or done on the card
//! from the copy.
//!
//! What is done here instead: the stretch is mapped once more, at an
//! address of ours (a view of the same section: the same physical pages),
//! and opened as a host heap there (`OpenExistingHeapFromAddress1`); title
//! buffers and windows of title memory in it are buffers placed in that
//! heap ([`crate::shadow::Shadow`]'s in-place form): the card reads and
//! writes the title's bytes where the title wrote them. Nothing is tracked,
//! sent up, fetched back or compared for it, and no compare or hash pass
//! of ours ever runs over it (they are for copies in the card's memory:
//! one such pass over memory shared with the PC removed the device on
//! another tree). No tile mapping is ever made into this heap (that removes
//! the device).
//!
//! Why our own view: a heap opened from an address holds the pages it was
//! opened on: the title could not unmap, decommit or protect them while it
//! stands. Opened on our view, the title's own views stay free to change: a
//! section page's commit is shared by its views and survives unmapping one of
//! them, and the test reprotects a title view and unmaps another under the
//! heap while the placed buffer still reads the section's pages. When the
//! title maps other pages at such an address, what is in place there is let go
//! (`crate::inplace::title_memory_freeing`) and the region forgotten; our view
//! itself goes when its last placed buffer and heap do (`SectionView`).
//!
//! What it assumes: the CPU steps of ours that read this memory at
//! submission (fills of constant buffers, the title's buffer copies done on
//! the CPU) read what the title's CPU wrote, not what a submission still in
//! the air writes there: in place nothing tells the flights' writes, so
//! nothing waits for them. The title's constants are its CPU's; how many
//! such steps there are is on the frame-rate line ([`log`]).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::*;

use crate::inplace::{Placed, cover, native_stretch};

const K64: u64 = 64 << 10;

/// The ported memory lies below this: the title's graphics memory for
/// 32-bit addresses, which only that heap is.
const LOW: u64 = 1 << 32;

/// The most bytes of one region: its pages are locked into the PC's memory
/// while the heap stands.
const MOST: u64 = 512 << 20;

/// `VICTORY_PORT_CONSTANTS`: `1` turns renderer port #1 on (title buffers
/// and windows of title memory in the title's 32-bit graphics memory, view
/// memory that is one stretch of a section, used in place); unset or
/// anything else: off, everything as before.
fn parse_mode(raw: Option<&str>) -> Option<bool> {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("1" | "true" | "on") => Some(true),
        Some("0" | "false" | "off") => Some(false),
        _ => None,
    }
}

fn is_ampere_adapter_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.contains("rtx 30") || lower.contains("cmp ") || lower.contains("a100") || lower.contains("a40") || lower.contains("a6000") || lower.contains("a10") {
        return true;
    }
    if lower.contains("nvidia") {
        for token in ["ga102", "ga103", "ga104", "ga106", "ga107"] {
            if lower.contains(token) {
                return true;
            }
        }
    }
    false
}

fn resolve_port_mode(raw: Option<&str>, adapter_name: Option<&str>) -> bool {
    match parse_mode(raw) {
        Some(explicit) => explicit,
        None => !adapter_name.is_some_and(is_ampere_adapter_name),
    }
}

pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // Read once, here: the switch of renderer port #1.
    *ON.get_or_init(|| {
        let raw = std::env::var("VICTORY_PORT_CONSTANTS").ok();
        let adapter_name = victory_shader::emit::host::hardware_adapter().map(|(_, name, _)| name);
        resolve_port_mode(raw.as_deref(), adapter_name.as_deref())
    })
}

/// A stretch of title memory opened as a heap through a view of ours.
struct Region {
    start: u64,
    end: u64,
    /// The section the stretch is a run of (the runtime's handle number, for a section close).
    section: usize,
    heap: ID3D12Heap,
    /// Our own view of the stretch; the heap was opened on it and every placed buffer keeps it
    /// alive, so the title's own views of the same pages stay free to change.
    view: std::sync::Arc<crate::inplace::SectionView>,
}

// SAFETY: D3D12 heaps are free-threaded.
unsafe impl Send for Region {}

static REGIONS: Mutex<Vec<Region>> = Mutex::new(Vec::new());

/// The lowest start and highest end of every region (both 0: none), for a
/// quick look on the paths that run thousands of times a frame.
static BOUNDS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Since the start: regions opened, their bytes; title buffers and windows
/// placed; refused because the memory is not one stretch of a section,
/// not committed, refused by the host; regions forgotten because the title
/// mapped other pages there. Then, since the last line: fills read out of
/// ported memory on the CPU, their bytes, buffer copies on the CPU that
/// touch it, their bytes.
static STATS: [AtomicU64; 13] = [const { AtomicU64::new(0) }; 13];

/// Whether `[at, at + len)` may be ported: in the title's 32-bit graphics
/// memory.
pub(crate) fn wanted(at: u64, len: u64) -> bool {
    on() && at.checked_add(len).is_some_and(|end| end <= LOW && len > 0)
}

/// Title memory `[start, start + len)` in place, if [`wanted`] and the
/// memory is one stretch of a section: a buffer placed in the region's
/// heap. `None` leaves the caller to do what it did before.
pub(crate) fn place_for(start: u64, len: u64, window: bool) -> Option<Placed> {
    if !wanted(start, len) {
        return None;
    }
    let host = crate::host::host()?;
    match place_in(&host.device, start, len) {
        Ok(placed) => {
            crate::inplace::counted(window, len);
            let n = STATS[2].fetch_add(1, Ordering::Relaxed) + 1;
            if n <= 32 || n.is_power_of_two() {
                tracing::info!(
                    start = format_args!("{start:#x}"),
                    len,
                    window,
                    "renderer port 1: title memory in place, read and written by the card where the title has it"
                );
            }
            Some(placed)
        }
        Err((at, why)) => {
            let reason = match at {
                3 | 4 => crate::residency::NoDirect::NotOpenable,
                5 | 6 => crate::residency::NoDirect::HostRefused,
                _ => crate::residency::NoDirect::HostUnavailable,
            };
            crate::residency::direct_refused(len, reason);
            let n = STATS[at].fetch_add(1, Ordering::Relaxed) + 1;
            if n <= 8 || n.is_power_of_two() {
                tracing::warn!(start = format_args!("{start:#x}"), len, window, why, "renderer port 1: title memory not in place, a copy as before");
            }
            None
        }
    }
}

/// [`place_for`]'s work: the region holding the pages of `[start, start +
/// len)`, opened if none does, and a buffer placed in it. `Err` with the
/// statistic to count and why.
pub(crate) fn place_in(device: &ID3D12Device, start: u64, len: u64) -> Result<Placed, (usize, String)> {
    let at = start & !(K64 - 1);
    let end = (start + len.max(1)).next_multiple_of(K64);
    let mut regions = REGIONS.lock().unwrap_or_else(|e| e.into_inner());
    let i = match regions.iter().position(|r| r.start <= at && end <= r.end) {
        Some(i) => i,
        None => {
            let region = open_region(device, at, end)?;
            regions.push(region);
            let n = regions.len() - 1;
            let r = &regions[n];
            STATS[0].fetch_add(1, Ordering::Relaxed);
            STATS[1].fetch_add(r.end - r.start, Ordering::Relaxed);
            bounds(&regions);
            n
        }
    };
    let region = &regions[i];
    let buffer = crate::inplace::place(device, &region.heap, at - region.start, end - at).map_err(|e| (6, format!("no buffer placed in the region: {e}")))?;
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() } + (start - at);
    Ok(Placed { buffer, heap: region.heap.clone(), gpu, bias: start - at, keep: Some(region.view.clone()) })
}

/// Opens the stretch around `[at, end)` (64 KiB aligned) as a heap through
/// a view of ours of the same pages.
fn open_region(device: &ID3D12Device, at: u64, end: u64) -> Result<Region, (usize, String)> {
    let Some(stretch) = native_stretch(at as usize, (end - at) as usize) else {
        let c = cover(at as usize, (end - at) as usize);
        if c == crate::inplace::Cover::Scattered {
            tracing::info!(layout = %crate::inplace::cover_layout(at as usize, (end - at) as usize), "renderer port 1: the scattered stretch's views");
        }
        return Err((3, format!("not one native-import-eligible stretch of a section: {c:?}")));
    };
    // The whole stretch, kept to what may be ported: the next buffer in it
    // finds the region made.
    let (mut first, mut bytes, mut offset) = (stretch.first as u64, stretch.bytes as u64, stretch.offset);
    if first < LOW && first + bytes > LOW {
        bytes = LOW.saturating_sub(first);
    }
    if bytes > MOST {
        // Only what was asked for.
        offset += at - first;
        (first, bytes) = (at, end - at);
    }
    if bytes > MOST {
        return Err((3, format!("{bytes:#x} bytes, over the most of a region")));
    }
    if first > at || first + bytes < end || offset % K64 != 0 {
        return Err((3, format!("the stretch {first:#x}+{bytes:#x} does not hold it")));
    }
    let section = stretch.section as usize;
    // Our own view of the stretch (a view of the section the runtime made; its handle stays open
    // while the title has a view of it). The view is unmapped when the last placed buffer that
    // holds it goes, not before.
    let Some(view) = crate::inplace::SectionView::map(section, offset, bytes as usize) else {
        return Err((5, format!("no view of the stretch: {bytes:#x} bytes at offset {offset:#x}")));
    };
    if !crate::inplace::committed(view.base(), bytes as usize) {
        return Err((4, "pages of the stretch are not committed".to_owned()));
    }
    match crate::inplace::open(device, crate::inplace::From::Part(view.base(), bytes as usize)) {
        Ok(heap) => {
            tracing::info!(
                start = format_args!("{first:#x}"),
                bytes,
                section = format_args!("{:p}", stretch.section),
                offset = format_args!("{offset:#x}"),
                view = format_args!("{:#x}", view.base()),
                "renderer port 1: a stretch of the title's graphics memory opened as a host heap through a view of ours"
            );
            Ok(Region { start: first, end: first + bytes, section, heap, view })
        }
        Err(e) => Err((5, format!("refused by the host: {e}"))),
    }
}

/// `VICTORY_PORT_WINDOWS=1` (off by default): windows of title memory
/// outside buffers anywhere in the title's page pool, not only in its 32-bit
/// graphics memory, are used in place ([`place_window`]) instead of being
/// copied.
///
/// Why: a window the card has no room for (`VICTORY_CARD_WINDOWS_MB`) is
/// copied into upload memory in the PC and the card reads that copy over
/// the bus (`crate::shadow::loose`). Measured on a 16 GB PC (RX 6700 XT,
/// the opening cutscene): 7.7 GB of such copies made in two minutes and
/// 10 GB of write-combined memory of ours at once beside the title's own
/// 11 GB, the PC out of memory and the title paged out to 1 GB. In place the
/// card reads the same bytes over the same bus from the title's own pages:
/// nothing copied, sent up, compared or fetched back, and no memory of ours.
///
/// How: the window's pages, one run of a section, are opened as a host heap
/// of their own on our view of the whole section (`crate::inplace::beside`,
/// mapped once per section and kept), so nothing new is mapped per window
/// and the title's own views stay free to change. The heap holds the pages
/// in the PC's memory while the window lives; it goes with the window (when
/// the window idles, or when the title maps other pages there:
/// `crate::inplace::title_memory_freeing`), after the lists that name it.
/// At most `VICTORY_PORT_WINDOWS_MB` (3,072) bytes of windows are in place
/// at once (with `VICTORY_INPLACE`'s); past it, or if the memory is not one
/// committed run of a section or the host refuses, a copy as before.
///
/// What it assumes is what renderer port 1 assumes (see the module's head):
/// the CPU steps of ours that read such memory read what the title's CPU
/// wrote. Title buffers are left as they were (`VICTORY_INPLACE=2`, which
/// puts them in place too, broke the picture under the relay).
pub(crate) fn windows_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_PORT_WINDOWS").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!(most_mb = windows_most() >> 20, "windows of the title's page pool used in place (VICTORY_PORT_WINDOWS)");
        }
        on
    })
}

/// `VICTORY_PORT_WINDOWS_MB` in bytes (3,072 MB; 64 to 12,288).
fn windows_most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        std::env::var("VICTORY_PORT_WINDOWS_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map_or(3072, |mb| mb.clamp(64, 12_288))
            << 20
    })
}

/// Since the start ([`place_window`]): windows placed, their bytes; turned
/// down because not one run of a section (or no view of ours of it), not
/// committed, refused by the host, no buffer, over [`windows_most`].
static WINDOWS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// A window of title memory `[start, start + len)` in place, if
/// [`windows_on`] and it fits ([`windows_most`]): a buffer placed in a heap
/// opened on its pages. `None` leaves the caller to make a copy, as before.
/// Memory renderer port 1 takes ([`wanted`]) is left to [`place_for`].
pub(crate) fn place_window(start: u64, len: u64) -> Option<Placed> {
    if !windows_on() || len == 0 || wanted(start, len) {
        return None;
    }
    if crate::inplace::windows_live_bytes() + len > windows_most() {
        WINDOWS[6].fetch_add(1, Ordering::Relaxed);
        return None;
    }
    let host = crate::host::host()?;
    match place_window_in(&host.device, start, len) {
        Ok(placed) => {
            crate::inplace::counted(true, len);
            let n = WINDOWS[0].fetch_add(1, Ordering::Relaxed) + 1;
            WINDOWS[1].fetch_add(len, Ordering::Relaxed);
            if n <= 8 || n.is_power_of_two() {
                tracing::info!(start = format_args!("{start:#x}"), len, n, "a window of the title's page pool in place (VICTORY_PORT_WINDOWS)");
            }
            Some(placed)
        }
        Err((at, why)) => {
            let n = WINDOWS[at].fetch_add(1, Ordering::Relaxed) + 1;
            if n <= 4 || n.is_power_of_two() {
                tracing::debug!(start = format_args!("{start:#x}"), len, why, "a window of the title's page pool not in place: a copy as before");
            }
            None
        }
    }
}

/// [`place_window`]'s work: the 64 KiB pages holding `[start, start + len)`
/// opened as a heap on our view of their section, and one buffer over them.
/// `Err` with the [`WINDOWS`] statistic to count and why.
pub(crate) fn place_window_in(device: &ID3D12Device, start: u64, len: u64) -> Result<Placed, (usize, String)> {
    let at = start & !(K64 - 1);
    let end = (start + len.max(1)).next_multiple_of(K64);
    let bytes = (end - at) as usize;
    // Our address of the same pages, if all of them are one run of one
    // section (`None`: scattered pages, holes, private memory, no view).
    let Some(ours) = crate::inplace::beside(at as usize, bytes) else {
        return Err((2, format!("not one run of a section: {:?}", cover(at as usize, bytes))));
    };
    if ours % K64 as usize != 0 {
        return Err((2, format!("our view of the pages at {ours:#x} is not on a 64 KiB page")));
    }
    if !crate::inplace::committed(ours, bytes) {
        return Err((3, "pages of the window are not committed".to_owned()));
    }
    let heap = crate::inplace::open(device, crate::inplace::From::Part(ours, bytes)).map_err(|e| (4, format!("refused by the host: {e}")))?;
    let buffer = crate::inplace::place(device, &heap, 0, bytes as u64).map_err(|e| (5, format!("no buffer placed: {e}")))?;
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() } + (start - at);
    Ok(Placed { buffer, heap, gpu, bias: start - at, keep: None })
}

/// Whether a window in place over `[start, start + len)` is one of
/// [`place_window`]'s (with [`windows_on`], outside renderer port 1's
/// memory), whose shader writes are noted ([`windows_written`]).
pub(crate) fn is_window_in_place(start: u64, len: u64) -> bool {
    windows_on() && !wanted(start, len)
}

/// Since the last frame-rate line: ranges of windows in place that shaders
/// wrote, noted after their lists ran, and their bytes.
static WRITTEN: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The 4 KiB pages (by number) of `ranges` (start, end), in order, each
/// once; and the ranges joined where they touch.
fn pages_of(ranges: &[(usize, usize)]) -> (Vec<usize>, Vec<(usize, usize)>) {
    let mut sorted: Vec<(usize, usize)> = ranges.iter().copied().filter(|r| r.1 > r.0).collect();
    sorted.sort_unstable();
    let mut joined: Vec<(usize, usize)> = Vec::with_capacity(sorted.len());
    for (a, b) in sorted {
        match joined.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => joined.push((a, b)),
        }
    }
    let mut pages = Vec::new();
    for &(a, b) in &joined {
        for page in a / 4096..b.div_ceil(4096) {
            if pages.last() != Some(&page) {
                pages.push(page);
            }
        }
    }
    (pages, joined.into_iter().map(|(a, b)| (a, b - a)).collect())
}

/// After a list ran: what its shaders wrote of title memory through windows
/// in place ([`crate::host::HostList::defer_in_place_write`]) is noted as
/// written beside the guards, as the landing of a copy's fetched bytes is
/// (`crate::watch::landed_beside`): copies of the same bytes elsewhere (a
/// title buffer, a texture, the same pages at another address) take them
/// again, and placed textures there are looked at again. The whole declared
/// range counts as written: what in it changed is not known.
pub(crate) fn windows_written(ranges: &[(usize, usize)]) {
    let (pages, spans) = pages_of(ranges);
    if pages.is_empty() {
        return;
    }
    WRITTEN[0].fetch_add(spans.len() as u64, Ordering::Relaxed);
    WRITTEN[1].fetch_add(spans.iter().map(|s| s.1 as u64).sum(), Ordering::Relaxed);
    crate::watch::landed_beside(&pages, &spans);
}

/// For the frame-rate line, with [`windows_on`].
fn log_windows() {
    let written = [WRITTEN[0].swap(0, Ordering::Relaxed), WRITTEN[1].swap(0, Ordering::Relaxed)];
    tracing::info!(
        ranges = written[0],
        mb = written[1] >> 20,
        "windows of the title's page pool in place: shader writes noted since the last line (VICTORY_PORT_WINDOWS)"
    );
    let s: Vec<u64> = WINDOWS.iter().map(|s| s.load(Ordering::Relaxed)).collect();
    tracing::info!(
        "windows of the title's page pool in place (VICTORY_PORT_WINDOWS): {} MB now (of at most {} MB, with VICTORY_INPLACE's); since the start {} placed \
         ({} MB); turned down, copied as before: {} not one run of a section, {} not committed, {} by the host, {} no buffer, {} over the most",
        crate::inplace::windows_live_bytes() >> 20,
        windows_most() >> 20,
        s[0],
        s[1] >> 20,
        s[2],
        s[3],
        s[4],
        s[5],
        s[6],
    );
}

fn bounds(regions: &[Region]) {
    let lo = regions.iter().map(|r| r.start).min().unwrap_or(0);
    let hi = regions.iter().map(|r| r.end).max().unwrap_or(0);
    BOUNDS[0].store(lo, Ordering::Relaxed);
    BOUNDS[1].store(hi, Ordering::Relaxed);
}

/// The title maps other pages at `[at, at + len)`: the regions over it are
/// forgotten (what is placed in them is let go by the caller).
pub(crate) fn forget(at: usize, len: usize) {
    let (at, end) = (at as u64, (at as u64).saturating_add(len as u64));
    if BOUNDS[1].load(Ordering::Relaxed) <= at || BOUNDS[0].load(Ordering::Relaxed) >= end {
        return;
    }
    let mut regions = REGIONS.lock().unwrap_or_else(|e| e.into_inner());
    let before = regions.len();
    regions.retain(|r| r.end <= at || r.start >= end);
    STATS[7].fetch_add((before - regions.len()) as u64, Ordering::Relaxed);
    bounds(&regions);
}

/// Whether any region is ported at all (a quick look).
pub(crate) fn holds_any() -> bool {
    BOUNDS[1].load(Ordering::Relaxed) != 0
}

/// The runtime let go of `section`: the regions over it are forgotten, so no heap or view of
/// ours outlives the section it came from. What is placed there is let go by the caller
/// (`crate::inplace::title_memory_section_gone`).
pub(crate) fn section_gone(section: usize) {
    let mut regions = REGIONS.lock().unwrap_or_else(|e| e.into_inner());
    let before = regions.len();
    regions.retain(|r| r.section != section);
    STATS[7].fetch_add((before - regions.len()) as u64, Ordering::Relaxed);
    bounds(&regions);
}
/// Whether `[at, at + len)` touches ported memory (a quick look).
fn touches(at: usize, len: usize) -> bool {
    let hi = BOUNDS[1].load(Ordering::Relaxed);
    hi != 0 && (at as u64) < hi && (at as u64).saturating_add(len as u64) > BOUNDS[0].load(Ordering::Relaxed)
}

/// A fill of upload memory read `len` bytes at `src` on the CPU.
pub(crate) fn filled(src: usize, len: usize) {
    if touches(src, len) {
        STATS[9].fetch_add(1, Ordering::Relaxed);
        STATS[10].fetch_add(len as u64, Ordering::Relaxed);
    }
}

/// A title buffer copy was done on the CPU.
pub(crate) fn copied(dst: usize, src: usize, len: usize) {
    if touches(dst, len) || touches(src, len) {
        STATS[11].fetch_add(1, Ordering::Relaxed);
        STATS[12].fetch_add(len as u64, Ordering::Relaxed);
    }
}

/// For the frame-rate line: what is in place, and what of ours read or
/// wrote it on the CPU per frame.
pub(crate) fn log(frames: f64) {
    if windows_on() {
        log_windows();
    }
    if !on() {
        return;
    }
    let s: Vec<u64> = STATS.iter().map(|s| s.load(Ordering::Relaxed)).collect();
    let per: Vec<f64> = STATS[9..].iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::info!(
        "renderer port 1 (VICTORY_PORT_CONSTANTS=1): {} regions of the title's graphics memory in place ({} MB), {} title buffers and windows placed in them \
         (no host copy, nothing sent up or fetched back for them); per frame on the CPU: {:.0} fills read out of them ({:.1} KB), {:.1} buffer copies \
         touching them ({:.1} KB); since the start refused: {} not one stretch of a section, {} not committed, {} by the host, {} no buffer; {} regions \
         forgotten (other pages mapped there)",
        s[0],
        s[1] >> 20,
        s[2],
        per[0],
        per[1] / 1024.0,
        per[2],
        per[3] / 1024.0,
        s[3],
        s[4],
        s[5],
        s[6],
        s[7],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory as mem;

    /// Only the title's 32-bit memory is asked for.
    #[test]
    fn only_memory_below_4_gib_is_wanted_with_the_switch() {
        // The switch is read once from the environment; tests do not set
        // it, so nothing is wanted.
        if !on() {
            assert!(!wanted(0x3431_0000, 0x1000));
        }
        let low = |at: u64, len: u64| at.checked_add(len).is_some_and(|end| end <= LOW && len > 0);
        assert!(low(0x34e1_0000, 0xae0_0000));
        assert!(!low(0xffff_0000, 0x2_0000));
        assert!(!low(0x000e_1c80_0000, 0x1000));
        assert!(!low(u64::MAX, 2));
    }

    /// Written ranges become each 4 KiB page once, in order, and the
    /// ranges joined where they overlap or touch.
    #[test]
    fn written_window_ranges_become_their_pages_once() {
        let (pages, spans) = pages_of(&[(0x5000, 0x5010), (0x1000, 0x3000), (0x2800, 0x4000), (0x9000, 0x9000)]);
        assert_eq!(pages, vec![1, 2, 3, 5]);
        assert_eq!(spans, vec![(0x1000, 0x3000), (0x5000, 0x10)]);
        let (pages, spans) = pages_of(&[]);
        assert!(pages.is_empty() && spans.is_empty());
    }

    /// A window of a reserved section mapped as `xmem` maps physical pages
    /// is opened on our view of the whole section: the card reads what the
    /// title's view shows and its writes show there.
    #[test]
    fn warp_a_window_of_the_page_pool_is_used_in_place_through_our_view_of_its_section() {
        let _turn = crate::indirect::tests::warp_turn();
        let Some(device) = crate::inplace::tests::warp() else { return };
        if windows::core::Interface::cast::<ID3D12Device13>(&device).is_err() {
            return;
        }
        const K: usize = 64 << 10;
        // SAFETY (the whole test): the section and views made here.
        unsafe {
            let process = windows_sys::Win32::System::Threading::GetCurrentProcess();
            let section = mem::CreateFileMappingW(
                windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE,
                std::ptr::null(),
                mem::PAGE_READWRITE | mem::SEC_RESERVE,
                0,
                8 * K as u32,
                std::ptr::null(),
            );
            assert!(!section.is_null());
            crate::inplace::title_memory_section(section as usize, 8 * K as u64, false);
            let view = mem::MapViewOfFile3(section, process, std::ptr::null(), 0, 8 * K, 0, mem::PAGE_READWRITE, std::ptr::null_mut(), 0);
            assert!(!view.Value.is_null(), "{}", std::io::Error::last_os_error());
            assert!(!mem::VirtualAlloc(view.Value, 8 * K, mem::MEM_COMMIT, mem::PAGE_READWRITE).is_null());
            let base = view.Value as usize;
            crate::title_memory_remapped(base, 8 * K);
            crate::inplace::title_memory_view(base, 8 * K, section as usize, 0);
            let (start, len) = ((base + K + 0x80) as u64, 3 * K as u64);
            let placed = place_window_in(&device, start, len).unwrap_or_else(|e| panic!("not placed: {e:?}"));
            assert_eq!(placed.bias, 0x80);
            let mut rig = crate::inplace::Rig::new(&device).unwrap();
            for (i, b) in std::slice::from_raw_parts_mut(start as *mut u8, len as usize).iter_mut().enumerate() {
                *b = (i * 13 + 5) as u8;
            }
            let got = rig.fetch(&placed.buffer, placed.bias, len as usize).unwrap();
            assert!(got == std::slice::from_raw_parts(start as *const u8, len as usize), "the card reads the title's bytes");
            rig.store(&placed.buffer, placed.bias + K as u64, &[0xa5; 512]).unwrap();
            assert!(std::slice::from_raw_parts((start + K as u64) as *const u8, 512).iter().all(|&b| b == 0xa5), "the card's write shows in the title's view");
            drop(placed);
            crate::title_memory_remapped(base, 8 * K);
            mem::UnmapViewOfFile2(process, view, 0);
            crate::inplace::title_memory_section_gone(section as usize);
            windows_sys::Win32::Foundation::CloseHandle(section);
        }
    }

    /// A stretch of a reserved section, mapped as `xmem` maps physical
    /// pages (views of consecutive pages in turn, committed), is opened
    /// through a view of ours: the card reads the bytes the title's views
    /// show, at the buffer's offset, and its writes show in them; a second
    /// buffer in the stretch is placed in the same region.
    #[test]
    fn warp_a_stretch_of_a_reserved_section_is_used_in_place_through_a_view_of_ours() {
        let _turn = crate::indirect::tests::warp_turn();
        let Some(device) = crate::inplace::tests::warp() else { return };
        if windows::core::Interface::cast::<ID3D12Device13>(&device).is_err() {
            return;
        }
        const K: usize = 64 << 10;
        // SAFETY (the whole test): the section, placeholder and views made
        // here.
        unsafe {
            let process = windows_sys::Win32::System::Threading::GetCurrentProcess();
            let section = mem::CreateFileMappingW(
                windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE,
                std::ptr::null(),
                mem::PAGE_READWRITE | mem::SEC_RESERVE,
                0,
                8 * K as u32,
                std::ptr::null(),
            );
            assert!(!section.is_null());
            crate::inplace::title_memory_section(section as usize, (8 * K) as u64, true);
            let hole = mem::VirtualAlloc2(process, std::ptr::null(), 8 * K, mem::MEM_RESERVE | mem::MEM_RESERVE_PLACEHOLDER, mem::PAGE_NOACCESS, std::ptr::null_mut(), 0)
                .cast::<u8>();
            assert!(!hole.is_null());
            // Two views, pages 0..3 and 3..8 of the section, in turn.
            mem::VirtualFree(hole.cast(), 3 * K, mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER);
            let mut views = Vec::new();
            for (page, n) in [(0usize, 3usize), (3, 5)] {
                let view = mem::MapViewOfFile3(section, process, hole.add(page * K).cast(), (page * K) as u64, n * K, mem::MEM_REPLACE_PLACEHOLDER, mem::PAGE_READWRITE, std::ptr::null_mut(), 0);
                assert!(!view.Value.is_null(), "{}", std::io::Error::last_os_error());
                assert!(!mem::VirtualAlloc(view.Value, n * K, mem::MEM_COMMIT, mem::PAGE_READWRITE).is_null());
                crate::inplace::title_memory_view(view.Value as usize, n * K, section as usize, (page * K) as u64);
                views.push(view);
            }
            let base = hole as u64;
            let (start, len) = (base + K as u64 + 0x40, 5 * K as u64);
            let placed = place_in(&device, start, len).unwrap_or_else(|e| panic!("not placed: {e:?}"));
            assert_eq!(placed.bias, 0x40);
            let mut rig = crate::inplace::Rig::new(&device).unwrap();
            for (i, b) in std::slice::from_raw_parts_mut(start as *mut u8, len as usize).iter_mut().enumerate() {
                *b = (i * 7 + 3) as u8;
            }
            let got = rig.fetch(&placed.buffer, placed.bias, len as usize).unwrap();
            assert!(got == std::slice::from_raw_parts(start as *const u8, len as usize), "the card reads the title's bytes, across both views");
            rig.store(&placed.buffer, placed.bias + 3 * K as u64, &[0x5a; 256]).unwrap();
            assert!(std::slice::from_raw_parts((start + 3 * K as u64) as *const u8, 256).iter().all(|&b| b == 0x5a), "the card's write shows in the title's view");
            // Another buffer in the same stretch: the same region.
            let regions = REGIONS.lock().unwrap().len();
            let second = place_in(&device, base + 6 * K as u64, 100).unwrap_or_else(|e| panic!("not placed: {e:?}"));
            assert_eq!(REGIONS.lock().unwrap().len(), regions, "one region for the stretch");
            assert_eq!(second.bias, 0);
            // The title's own views may change under the heap: ours is a view of the section,
            // not of their placeholders. Protect one read-only and unmap the other; the placed
            // buffer reads the section's committed pages all the same. What the placed buffer
            // must still read is saved first: after the title's view is unmapped its address
            // range is a placeholder, and reading it on the CPU (as a comparison against it
            // would) faults - which is exactly what the placed buffer must not do.
            let expected: Vec<u8> = std::slice::from_raw_parts(start as *const u8, len as usize).to_vec();
            let mut old = 0;
            assert_ne!(
                mem::VirtualProtect(views[0].Value, 256, mem::PAGE_READONLY, &mut old),
                0,
                "the title's view can be made read-only under the heap"
            );
            assert_ne!(mem::VirtualProtect(views[0].Value, 256, mem::PAGE_READWRITE, &mut old), 0);
            assert_ne!(
                mem::UnmapViewOfFile2(process, views[1], mem::MEM_PRESERVE_PLACEHOLDER),
                0,
                "the title's view can be unmapped under the heap"
            );
            let got = rig.fetch(&placed.buffer, placed.bias, len as usize).unwrap();
            assert!(got == expected, "the card still reads the section's pages after the title's view went");
            // The section going away does not take the placed buffer's own view with it.
            crate::port::section_gone(section as usize);
            let got = rig.fetch(&placed.buffer, placed.bias, len as usize).unwrap();
            assert!(got == expected, "the placed buffer keeps its pages");
            drop((placed, second));
            forget(base as usize, 8 * K);
            assert!(mem::UnmapViewOfFile2(process, views[0], mem::MEM_PRESERVE_PLACEHOLDER) != 0, "the title's own view can be unmapped");
            crate::inplace::views_gone(base as usize, 8 * K);
            mem::VirtualFree(hole.cast(), 0, mem::MEM_RELEASE);
            mem::VirtualFree(hole.add(3 * K).cast(), 0, mem::MEM_RELEASE);
            crate::inplace::title_memory_section_gone(section as usize);
            windows_sys::Win32::Foundation::CloseHandle(section);
        }
    }

    #[test]
    fn parse_mode_handles_explicit_values_and_defaults_to_none() {
        assert_eq!(parse_mode(Some("1")), Some(true));
        assert_eq!(parse_mode(Some(" true ")), Some(true));
        assert_eq!(parse_mode(Some("ON")), Some(true));
        assert_eq!(parse_mode(Some("0")), Some(false));
        assert_eq!(parse_mode(Some("off")), Some(false));
        assert_eq!(parse_mode(Some("auto")), None);
        assert_eq!(parse_mode(None), None);
    }

    #[test]
    fn resolve_port_mode_disables_default_on_ampere_but_honors_explicit_override() {
        assert!(!resolve_port_mode(None, Some("NVIDIA GeForce RTX 3090")));
        assert!(!resolve_port_mode(Some("auto"), Some("NVIDIA GeForce RTX 3060 Ti")));
        assert!(resolve_port_mode(Some("1"), Some("NVIDIA GeForce RTX 3090")));
        assert!(!resolve_port_mode(Some("0"), Some("NVIDIA GeForce RTX 4090")));
        assert!(resolve_port_mode(None, Some("NVIDIA GeForce RTX 4090")));
    }
}