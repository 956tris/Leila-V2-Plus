//! Unified memory (`VICTORY_UMA=1`, off by default): the title's physical
//! pages as the one copy of its memory, which the CPU and the card both
//! use.
//!
//! What it replaces: a window of title memory outside buffers, or the CPU's
//! side of a title buffer's copy, is a write-combined buffer of ours in the
//! PC's memory that the card reads over the bus. Measured on a 16 GB PC (RX
//! 6700 XT, 12 GB): the process commits 21 to 23 GB, about 11 GB of it the
//! title's own memory and about 10 GB of it our copies of that memory, plus
//! 7.6 GB of other private memory; free memory falls to single-digit MB and
//! the title is paged out. The copies hold bytes the title's pages hold
//! already.
//!
//! What the driver allows, measured on this card (`VICTORY_INPLACE_PROBE=2`):
//! `OpenExistingHeapFromFileMapping` refuses a section made with
//! `SEC_RESERVE` (0x80070057) and takes one made with `SEC_COMMIT`; a buffer
//! placed at an offset of that heap reads and writes the bytes every view of
//! the section shows; views may be remapped, made read-only or unmapped
//! under the heap; the pages of an opened heap are resident while it stands
//! (64 MB opened: working set +66 MB); and the card copies out of it as fast
//! as out of today's shared buffers. The runtime makes such sections when
//! `xmem` allocates physical pages with the switch on (the pool is cut into
//! chunks, each its own section, each reported by
//! [`crate::inplace::title_memory_section`] as committed).
//!
//! What is done here: the first time a range of title memory is asked for in
//! place, the section its pages are one run of ([`crate::inplace::cover`])
//! is opened as a heap, and ONE buffer is placed over the whole section.
//! Every range in the section is then that buffer, seen from its offset: a
//! [`Placed`] whose `bias` is the byte offset of the range's first byte in
//! the section, so that [`crate::shadow::Shadow`]'s `address - start + bias`
//! (and its `gpu`) address the right byte, whatever the section's size (a
//! section is at most 4095 MB, so every raw offset fits 32 bits). One heap and
//! one buffer to a section, however many windows and title buffers lie in
//! it: opening costs a call per section, not per range, and no placed buffer
//! is made per range.
//!
//! What the card's writes need: a copy of ours elsewhere of the same bytes
//! (a title buffer, a texture, the same pages at another address) knows only
//! what the CPU wrote, which write watching saw. A shader that writes
//! through a buffer placed here writes the title's own pages without any
//! guard noticing, so every such range is noted written after its list ran,
//! as the windows of `crate::port` are ([`crate::port::windows_written`];
//! [`crate::shadow::Shadow::gpu_writes`] declares it).
//!
//! What it costs: an opened section is resident for as long as its heap
//! stands, whatever of it the title has touched, so at most `VICTORY_UMA_MB`
//! (8192) of sections are open at once; past it a range is copied as before.
//! The heap goes when the runtime lets go of the section
//! ([`crate::inplace::title_memory_section_gone`]) and the last copy that
//! holds a buffer in it is retired.
//!
//! What it does not do: a range that is not one run of one section (pages
//! scattered, or a run that crosses from one chunk's section into the
//! next's) is refused; the caller copies it. No tile mapping is ever made
//! into such a heap (it removes the device).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::*;

use crate::inplace::{Cover, From, Placed};

const K64: u64 = 64 << 10;

/// The most a section may be: its raw offsets and the views' element counts
/// are 32 bits.
const MOST_SECTION: u64 = 4095 << 20;

/// `VICTORY_UMA=1` turns it on (windows of title memory outside buffers in
/// the sections of the page pool are used in place); unset or anything
/// else: off, everything as before.
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_UMA").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!(most_mb = budget() >> 20, buffers = buffers_on(), "title memory used in place in its committed sections (VICTORY_UMA)");
        }
        on
    })
}

/// `VICTORY_UMA_BUFFERS=1` (off by default; with [`on`]): title buffers
/// are placed too, not only windows. They were left out at first: title
/// buffers in place broke the picture when shader writes to them were not
/// noted (`VICTORY_INPLACE=2`); [`crate::shadow::Shadow::gpu_writes`] notes
/// them now.
pub(crate) fn buffers_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_UMA_BUFFERS").is_ok_and(|v| v.trim() == "1"))
}

/// `VICTORY_UMA_MB` in bytes: the sections open at once (8,192 MB; 64 to
/// 65,536).
fn budget() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| std::env::var("VICTORY_UMA_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).map_or(8192, |mb| mb.clamp(64, 65_536)) << 20)
}

/// A section opened as a heap, and the buffer over all of it.
struct Chunk {
    heap: ID3D12Heap,
    buffer: ID3D12Resource,
    /// The host GPU address of the buffer's first byte.
    gpu: u64,
    bytes: u64,
}

// SAFETY: D3D12 heaps and resources are free-threaded.
unsafe impl Send for Chunk {}

enum Slot {
    Open(Chunk),
    /// The host refused the section (asked once; not asked again).
    Refused,
}

/// The sections asked for, by handle (a handful: one to a chunk).
static CHUNKS: Mutex<Vec<(usize, Slot)>> = Mutex::new(Vec::new());

/// Since the start unless said: sections opened, their bytes; open now,
/// their bytes; ranges placed, their bytes; in place now, their bytes;
/// turned down because not one run of a section, not a section made
/// committed (or too big), over the budget, refused by the host; and since
/// the last line, ranges noted written after their lists ran, their bytes.
static STATS: [AtomicU64; 14] = [const { AtomicU64::new(0) }; 14];

/// Why a range was not placed.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Refused {
    /// Not all one run of one section (scattered, holes, not a view of
    /// physical pages, or across the end of one chunk into the next).
    NotOneRun,
    /// The section is not one the runtime made committed, or is too big.
    NotCommitted,
    /// Opening the section would pass [`budget`].
    OverBudget,
    /// The host refused to open the section or to place a buffer in it.
    Host,
}

impl Refused {
    fn stat(self) -> usize {
        match self {
            Refused::NotOneRun => 8,
            Refused::NotCommitted => 9,
            Refused::OverBudget => 10,
            Refused::Host => 11,
        }
    }
}

/// Title memory `[start, start + len)` in place, if [`on`] and its pages are
/// one run of a committed section that is open or can be opened within the
/// budget: the buffer over the section, seen from the range's offset in it.
/// `window` as for [`crate::inplace::counted`]; the caller's copy of it
/// ([`crate::shadow::Shadow`]) lets it go with [`crate::inplace::gone`] and
/// [`gone`]. `None` leaves the caller to make a copy, as before.
pub(crate) fn place(start: u64, len: u64, window: bool) -> Option<Placed> {
    if !on() || len == 0 {
        return None;
    }
    let host = crate::host::host()?;
    match place_in(&host.device, start, len) {
        Ok(placed) => {
            crate::inplace::counted(window, len);
            STATS[4].fetch_add(1, Ordering::Relaxed);
            STATS[5].fetch_add(len, Ordering::Relaxed);
            STATS[6].fetch_add(1, Ordering::Relaxed);
            STATS[7].fetch_add(len, Ordering::Relaxed);
            Some(placed)
        }
        Err(why) => {
            STATS[why.stat()].fetch_add(1, Ordering::Relaxed);
            None
        }
    }
}

/// A range placed by [`place`] is let go (its copy is dropped).
pub(crate) fn gone(len: u64) {
    STATS[6].fetch_sub(1, Ordering::Relaxed);
    STATS[7].fetch_sub(len, Ordering::Relaxed);
}

/// Shaders wrote `len` bytes of title memory in place; they are noted
/// written once the list has run.
pub(crate) fn wrote(len: u64) {
    STATS[12].fetch_add(1, Ordering::Relaxed);
    STATS[13].fetch_add(len, Ordering::Relaxed);
}

/// [`place`]'s work, with no switch and no counting: the 64 KiB pages that
/// hold `[start, start + len)`, if one run of a committed section, in that
/// section's buffer.
pub(crate) fn place_in(device: &ID3D12Device, start: u64, len: u64) -> Result<Placed, Refused> {
    let at = start & !(K64 - 1);
    let end = start.checked_add(len.max(1)).ok_or(Refused::NotOneRun)?.next_multiple_of(K64);
    let Cover::Run(section, offset) = crate::inplace::cover(at as usize, (end - at) as usize) else {
        return Err(Refused::NotOneRun);
    };
    let Some((bytes, true)) = crate::inplace::section_info(section) else {
        return Err(Refused::NotCommitted);
    };
    if bytes > MOST_SECTION || bytes % K64 != 0 {
        return Err(Refused::NotCommitted);
    }
    if offset + (end - at) > bytes {
        return Err(Refused::NotOneRun);
    }
    // Where `start` lies in the section, and so in its buffer.
    let inside = offset + (start - at);
    let (buffer, heap, gpu) = chunk(device, section, bytes)?;
    Ok(Placed { buffer, heap, gpu: gpu + inside, bias: inside })
}

/// The buffer, heap and GPU address of the section's chunk, opened if it is
/// not yet.
fn chunk(device: &ID3D12Device, section: usize, bytes: u64) -> Result<(ID3D12Resource, ID3D12Heap, u64), Refused> {
    let mut chunks = CHUNKS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, slot)) = chunks.iter().find(|c| c.0 == section) {
        return match slot {
            Slot::Open(c) => Ok((c.buffer.clone(), c.heap.clone(), c.gpu)),
            Slot::Refused => Err(Refused::Host),
        };
    }
    if STATS[3].load(Ordering::Relaxed) + bytes > budget() {
        return Err(Refused::OverBudget);
    }
    let opened = crate::inplace::open(device, From::Section(section)).and_then(|heap| {
        // SAFETY: a plain query of a live heap.
        let size = unsafe { heap.GetDesc() }.SizeInBytes.min(bytes);
        let buffer = crate::inplace::place(device, &heap, 0, size)?;
        Ok((heap, buffer, size))
    });
    match opened {
        Ok((heap, buffer, size)) => {
            // SAFETY: a live buffer.
            let gpu = unsafe { buffer.GetGPUVirtualAddress() };
            crate::host::name(&buffer, || format!("title memory, section {section:#x}, in place"));
            let n = STATS[0].fetch_add(1, Ordering::Relaxed) + 1;
            STATS[1].fetch_add(size, Ordering::Relaxed);
            STATS[2].fetch_add(1, Ordering::Relaxed);
            STATS[3].fetch_add(size, Ordering::Relaxed);
            if n <= 32 {
                tracing::info!(section = format_args!("{section:#x}"), mb = size >> 20, n, "a section of the title's physical pages opened as a host heap (VICTORY_UMA)");
            }
            let out = (buffer.clone(), heap.clone(), gpu);
            chunks.push((section, Slot::Open(Chunk { heap, buffer, gpu, bytes: size })));
            Ok(out)
        }
        Err(e) => {
            tracing::warn!(section = format_args!("{section:#x}"), mb = bytes >> 20, error = %e, "a section of the title's physical pages not opened: copies as before (VICTORY_UMA)");
            chunks.push((section, Slot::Refused));
            Err(Refused::Host)
        }
    }
}

/// The runtime let go of the section (or gave its handle's number to
/// another): its heap is let go of. Buffers already placed in it live on
/// through the copies that hold them.
pub(crate) fn forget(section: usize) {
    let mut chunks = CHUNKS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(at) = chunks.iter().position(|c| c.0 == section) {
        if let (_, Slot::Open(c)) = &chunks[at] {
            STATS[2].fetch_sub(1, Ordering::Relaxed);
            STATS[3].fetch_sub(c.bytes, Ordering::Relaxed);
        }
        chunks.swap_remove(at);
    }
}

/// For the frame-rate line, with [`on`].
pub(crate) fn log(_frames: f64) {
    if !on() {
        return;
    }
    let written = [STATS[12].swap(0, Ordering::Relaxed), STATS[13].swap(0, Ordering::Relaxed)];
    let s: Vec<u64> = STATS.iter().map(|s| s.load(Ordering::Relaxed)).collect();
    tracing::info!(
        "title memory in place (VICTORY_UMA=1{}): {} sections open now ({} MB of at most {} MB; {} opened since the start, {} MB); {} ranges placed ({} MB; \
         {} since the start, {} MB); shader writes noted since the last line: {} ranges, {} MB; turned down, copied as before: {} not one run of a section, \
         {} not a committed section, {} over the budget, {} by the host",
        if buffers_on() { ", with title buffers" } else { "" },
        s[2],
        s[3] >> 20,
        budget() >> 20,
        s[0],
        s[1] >> 20,
        s[6],
        s[7] >> 20,
        s[4],
        s[5] >> 20,
        written[0],
        written[1] >> 20,
        s[8],
        s[9],
        s[10],
        s[11],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::Interface;
    use windows_sys::Win32::System::Memory as mem;

    const K: usize = 64 << 10;

    /// Two ranges of one committed section, mapped as `xmem` maps physical
    /// pages (a view of the section's pages), are one heap and one buffer
    /// seen from two offsets: the card reads what the title's view shows at
    /// each, and its write shows in the view.
    #[test]
    fn warp_two_ranges_of_a_committed_section_share_one_heap_and_buffer() {
        let _turn = crate::indirect::tests::warp_turn();
        let Some(device) = crate::inplace::tests::warp() else { return };
        if device.cast::<ID3D12Device13>().is_err() {
            return;
        }
        // SAFETY (the whole test): the section and views made here.
        unsafe {
            let process = windows_sys::Win32::System::Threading::GetCurrentProcess();
            let section = mem::CreateFileMappingW(
                windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE,
                std::ptr::null(),
                mem::PAGE_READWRITE | mem::SEC_COMMIT,
                0,
                16 * K as u32,
                std::ptr::null(),
            );
            assert!(!section.is_null());
            crate::inplace::title_memory_section(section as usize, 16 * K as u64, true);
            // The section's pages 4..12 in one view (the first four pages
            // are shown nowhere).
            let view = mem::MapViewOfFile3(section, process, std::ptr::null(), (4 * K) as u64, 8 * K, 0, mem::PAGE_READWRITE, std::ptr::null_mut(), 0);
            assert!(!view.Value.is_null(), "{}", std::io::Error::last_os_error());
            let base = view.Value as usize;
            crate::inplace::title_memory_view(base, 8 * K, section as usize, (4 * K) as u64);
            // One range inside the second page of the view, one across the
            // fifth and sixth, both off the 64 KiB lines.
            let first = ((base + K + 0x80) as u64, 3 * K as u64);
            let second = ((base + 5 * K + 0x10) as u64, (K + 0x100) as u64);
            let (a, b) = (place_in(&device, first.0, first.1).unwrap(), place_in(&device, second.0, second.1).unwrap());
            assert_eq!(a.bias, (5 * K + 0x80) as u64, "the range's offset in the section");
            assert_eq!(b.bias, (9 * K + 0x10) as u64);
            assert_eq!(a.heap.as_raw(), b.heap.as_raw(), "one heap to a section");
            assert_eq!(a.buffer.as_raw(), b.buffer.as_raw(), "one buffer to a section");
            assert_eq!(a.buffer.GetDesc().Width, 16 * K as u64, "over the whole section");
            assert_eq!(a.gpu, a.buffer.GetGPUVirtualAddress() + a.bias);
            assert_eq!(b.gpu, a.buffer.GetGPUVirtualAddress() + b.bias);
            assert_eq!(CHUNKS.lock().unwrap().iter().filter(|c| c.0 == section as usize).count(), 1);
            let mut rig = crate::inplace::Rig::new(&device).unwrap();
            for (i, byte) in std::slice::from_raw_parts_mut(first.0 as *mut u8, first.1 as usize).iter_mut().enumerate() {
                *byte = (i * 13 + 5) as u8;
            }
            for (i, byte) in std::slice::from_raw_parts_mut(second.0 as *mut u8, second.1 as usize).iter_mut().enumerate() {
                *byte = (i * 7 + 1) as u8;
            }
            let got = rig.fetch(&a.buffer, a.bias, first.1 as usize).unwrap();
            assert!(got == std::slice::from_raw_parts(first.0 as *const u8, first.1 as usize), "the card reads the first range's bytes at its bias");
            let got = rig.fetch(&b.buffer, b.bias, second.1 as usize).unwrap();
            assert!(got == std::slice::from_raw_parts(second.0 as *const u8, second.1 as usize), "and the second's, at its own");
            rig.store(&b.buffer, b.bias + 64, &[0xa5; 512]).unwrap();
            assert!(std::slice::from_raw_parts((second.0 + 64) as *const u8, 512).iter().all(|&byte| byte == 0xa5), "the card's write shows in the title's view");
            // The title's own view may go under the heap.
            drop((a, b));
            mem::UnmapViewOfFile2(process, view, 0);
            crate::inplace::views_gone(base, 8 * K);
            crate::inplace::title_memory_section_gone(section as usize);
            assert!(CHUNKS.lock().unwrap().iter().all(|c| c.0 != section as usize), "the section's heap is let go with it");
            windows_sys::Win32::Foundation::CloseHandle(section);
        }
    }

    /// A range that crosses from one chunk's section into the next's is two
    /// runs, not one: refused, as are memory that is no view, and a section
    /// the runtime made reserved.
    #[test]
    fn warp_a_range_across_a_chunk_boundary_is_refused() {
        let _turn = crate::indirect::tests::warp_turn();
        let Some(device) = crate::inplace::tests::warp() else { return };
        // Addresses nothing has: only the runtime's record is asked.
        let at = 0x7_a000_0000usize;
        let (low, high, reserved) = (0x7a01usize, 0x7a02usize, 0x7a03usize);
        crate::inplace::title_memory_section(low, 4 * K as u64, true);
        crate::inplace::title_memory_section(high, 4 * K as u64, true);
        crate::inplace::title_memory_section(reserved, 4 * K as u64, false);
        // The title sees the end of one chunk and the start of the next
        // side by side, as a pool mapped from pages of two sections; and a
        // run of a section made reserved after them.
        crate::inplace::title_memory_view(at, 4 * K, low, 0);
        crate::inplace::title_memory_view(at + 4 * K, 4 * K, high, 0);
        crate::inplace::title_memory_view(at + 8 * K, 2 * K, reserved, 0);
        let across = ((at + 3 * K) as u64, 2 * K as u64);
        assert_eq!(place_in(&device, across.0, across.1).err(), Some(Refused::NotOneRun), "across the boundary");
        assert_eq!(place_in(&device, (at + 8 * K) as u64, 100).err(), Some(Refused::NotCommitted), "a section made reserved");
        assert_eq!(place_in(&device, 0x1000, 100).err(), Some(Refused::NotOneRun), "not a view of physical pages");
        crate::inplace::views_gone(at, 10 * K);
        for section in [low, high, reserved] {
            crate::inplace::title_memory_section_gone(section);
        }
    }
}
