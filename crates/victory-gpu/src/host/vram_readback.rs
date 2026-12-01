//! A readback covers the declarations, clipped by Shadow when they are
//! made. A single bounded READBACK buffer serves even a declaration larger
//! than it, in ordered pieces. No before image or shader-side comparison
//! is needed. The relay appends the copies to the same submission, so a
//! later upload cannot replace their source before the copies run. A batch
//! larger than the ring is copied back synchronously in bounded pieces.

use super::{Declared, Host, Prelude, fail, join_ranges, write_mapped};
use super::transfer_meter::{self, Field};
use super::vram_ring::{Full, Ring};
use std::sync::{Arc, Mutex, OnceLock};
use windows::Win32::Graphics::Direct3D12::ID3D12CommandList;
use windows::core::Interface;

const CAPACITY: u64 = 128 << 20;
static READBACK: OnceLock<Mutex<Readback>> = OnceLock::new();

struct Readback {
    ring: Arc<Ring>,
    prelude: Prelude,
}

impl Readback {
    fn new(host: &Host) -> Option<Self> {
        Some(Self { ring: Ring::readback(host, CAPACITY)?, prelude: host.make_prelude()? })
    }
}

fn state(host: &Host) -> &'static Mutex<Readback> {
    READBACK.get_or_init(|| {
        let Some(state) = Readback::new(host) else { fail(format_args!("no VRAM-only readback ring")) };
        Mutex::new(state)
    })
}

fn each_piece<'a>(declared: &'a [Declared], mut take: impl FnMut(Piece<'a>)) {
    for (owner, (shadow, ranges)) in declared.iter().enumerate() {
        let start = shadow.span().0;
        let mut joined = Vec::new();
        join_ranges(&mut joined, ranges.iter().copied());
        for (address, end) in joined {
            if address < end {
                take(Piece { shadow, owner, address, source: address as u64 - start, len: end - address });
            }
        }
    }
}

pub(super) struct Ready {
    list: Prelude,
    slot: super::vram_ring::Slice,
    declared: Vec<Declared>,
    targets: Vec<(usize, usize, usize)>,
}

impl Ready {
    pub(super) fn submitted(&mut self, fence: u64) {
        self.slot.submitted(fence);
    }

    pub(super) fn land(self) -> u64 {
        let mut offset = 0;
        for (owner, at, len) in self.targets {
            let shadow = self.declared.get(owner).map(|(shadow, _)| shadow.as_ref());
            put(shadow, at, self.slot.mapped().wrapping_add(offset), len);
            offset += len;
        }
        for (shadow, ranges) in self.declared {
            shadow.copy_back_done(&ranges);
        }
        SPARE.lock().unwrap_or_else(|e| e.into_inner()).push(self.list);
        offset as u64
    }
}

static SPARE: Mutex<Vec<Prelude>> = Mutex::new(Vec::new());

#[cfg(test)]
pub(super) fn assert_title_completion(
    list: Prelude, slot: super::vram_ring::Slice, title: &mut [u8], expected: &[u8],
) {
    let object = list.1.as_raw() as usize;
    let ready = Ready {
        list, slot, declared: Vec::new(),
        targets: vec![(0, title.as_mut_ptr() as usize, title.len())],
    };
    let mut completion: u64 = 0;
    assert_ne!(title, expected);
    super::after_vram_readback(Some(ready), || {
        assert_eq!(title, expected, "title readback precedes the completion write");
        assert_eq!(completion, 0);
        crate::queue::Written::Value(42).write((&raw mut completion).cast(), 8);
    });
    assert_eq!(completion, 42);
    SPARE.lock().unwrap_or_else(|e| e.into_inner()).retain(|p| p.1.as_raw() as usize != object);
}

pub(super) enum RecordError {
    Ring(Full),
    NoPrelude,
}

pub(super) fn record(host: &Host, declared: &[Declared]) -> Result<Option<(Ready, ID3D12CommandList)>, RecordError> {
    let mut pieces = Vec::new();
    each_piece(declared, |piece| pieces.push(piece));
    let len: u64 = pieces.iter().map(|piece| piece.len as u64).sum();
    if len == 0 {
        return Ok(None);
    }
    let slot = state(host).lock().unwrap_or_else(|e| e.into_inner())
        .ring.reserve(len, host.fence_completed()).map_err(RecordError::Ring)?;
    let spare = SPARE.lock().unwrap_or_else(|e| e.into_inner()).pop();
    let list = spare.or_else(|| host.make_prelude()).ok_or(RecordError::NoPrelude)?;
    let named = record_pieces(&list, &slot, &pieces).unwrap_or_else(|error| {
        fail(format_args!("could not record a VRAM-only readback ({error})"))
    });
    let targets = pieces.iter().map(|piece| (piece.owner, piece.address, piece.len)).collect();
    transfer_meter::add(Field::ReadbackBytes, len);
    Ok(Some((Ready { list, slot, declared: declared.to_vec(), targets }, named)))
}

pub(super) fn land(host: &Host, declared: &[Declared], submitted: &mut u64) -> u64 {
    if declared.is_empty() {
        return 0;
    }
    let state = state(host).lock().unwrap_or_else(|e| e.into_inner());
    let mut total = 0;
    let mut batch = Vec::new();
    let mut room = CAPACITY as usize;
    each_piece(declared, |piece| {
        let mut at = piece.address;
        let end = at + piece.len;
        let mut source = piece.source;
        while at < end {
            let len = (end - at).min(room);
            batch.push(Piece { shadow: piece.shadow, owner: piece.owner, address: at, source, len });
            at += len;
            source += len as u64;
            room -= len;
            if room == 0 {
                state.copy(host, &batch, CAPACITY, submitted);
                batch.clear();
                total += CAPACITY;
                room = CAPACITY as usize;
            }
        }
    });
    if !batch.is_empty() {
        let len = CAPACITY - room as u64;
        state.copy(host, &batch, len, submitted);
        total += len;
    }
    for (shadow, ranges) in declared {
        shadow.copy_back_done(ranges);
    }
    total
}

struct Piece<'a> {
    shadow: &'a crate::shadow::Shadow,
    owner: usize,
    address: usize,
    source: u64,
    len: usize,
}

fn record_pieces(list: &Prelude, slot: &super::vram_ring::Slice, pieces: &[Piece<'_>]) -> windows::core::Result<ID3D12CommandList> {
    let (allocator, list) = list;
    // SAFETY: this prelude is new or its fence passed. Its sources and
    // the bounded destination slice stay alive through the new fence.
    unsafe {
        allocator.Reset()?;
        list.Reset(allocator, None)?;
        let mut offset = slot.offset;
        for piece in pieces {
            list.CopyBufferRegion(slot.buffer(), offset, &piece.shadow.buffer, piece.source, piece.len as u64);
            offset += piece.len as u64;
        }
        list.Close()?;
        list.cast()
    }
}

fn put(shadow: Option<&crate::shadow::Shadow>, at: usize, data: *const u8, len: usize) {
    const BLOCK: usize = 64 << 10;
    const PAGE: usize = 4 << 10;
    // The copy's kept conflict pages (`crate::shadow::ConflictRefs`), held
    // from before the landed bytes go into title memory until they are in
    // the kept pages too: a merge between the two would take the shaders'
    // bytes in title memory for the title's and send them up over newer ones.
    let mut kept = shadow.and_then(|s| s.landing_refs().map(|refs| (refs, s.span_bounds())));
    let mut alias_generation = None;
    let mut echoed = Vec::new();
    let mut ordinary: Vec<(usize, usize)> = Vec::new();
    if crate::safecopy::on() && let Some(reading) = crate::watch::title_memory_reading_now() {
        alias_generation = Some(crate::watch::changes());
        let through_alias = |at, data, len| {
            crate::inplace::beside(at, len).is_some_and(|dst| {
                // SAFETY: the reading guard holds the physical mapping,
                // and this part of the fenced readback slice is still held.
                unsafe { crate::safecopy::copy(dst as *mut u8, data, len) }
            })
        };
        if through_alias(at, data, len) {
            echoed.extend(at / BLOCK..(at + len).div_ceil(BLOCK));
        } else {
            // A title's virtually consecutive pages may be scattered
            // throughout its sections. Find aliases one block at a time.
            let end = at + len;
            let mut from = at;
            while from < end {
                let to = (from / BLOCK + 1).saturating_mul(BLOCK).min(end);
                if through_alias(from, data.wrapping_add(from - at), to - from) {
                    echoed.push(from / BLOCK);
                } else if let Some((_, last)) = ordinary.last_mut()
                    && *last == from
                {
                    *last = to;
                } else {
                    ordinary.push((from, to));
                }
                from = to;
            }
        }
        drop(reading);
    } else {
        ordinary.push((at, at + len));
    }
    for (from, to) in ordinary {
        crate::watch::writing(from, to - from);
        write_mapped(from as *mut u8, data.wrapping_add(from - at), to - from);
    }
    if let Some((refs, (start, end))) = kept.as_mut() {
        crate::shadow::fold_landed(refs, *start, *end, at, data, len);
    }
    drop(kept);
    let pages: Vec<_> = (at / PAGE..(at + len).div_ceil(PAGE)).collect();
    let (generation, blocks) = crate::watch::landed_beside(&pages, &[(at, len)]);
    // Other copies and aliases still observe the write. The source copy
    // can reuse only the ranges delivered without opening title guards.
    if let Some(shadow) = shadow
        && !echoed.is_empty()
        && alias_generation == Some(crate::watch::changes())
    {
        for (block, before) in blocks {
            if echoed.binary_search(&block).is_ok() {
                shadow.landed_direct(block, before, generation, at, at + len);
            }
        }
    }
}

impl Readback {
    fn copy(&self, host: &Host, pieces: &[Piece<'_>], len: u64, submitted: &mut u64) {
        let started = std::time::Instant::now();
        let Ok(mut slot) = self.ring.reserve_after_fences(host, len) else {
            fail(format_args!("no room for a {len}-byte VRAM-only readback"));
        };
        let list = record_pieces(&self.prelude, &slot, pieces).unwrap_or_else(|error| {
            fail(format_args!("could not record a VRAM-only readback ({error})"))
        });
        *submitted += 1;
        // SAFETY: live closed list and queue, and the host owns the fence.
        let posted = unsafe {
            host.queue().ExecuteCommandLists(&[Some(list)]);
            host.queue().Signal(&host.fence, *submitted)
        };
        if let Err(error) = posted {
            fail(format_args!("could not submit VRAM-only readback ({error})"));
        }
        slot.submitted(*submitted);
        if !host.wait_fence_for(*submitted, 15_000) || host.fence_completed() == u64::MAX {
            fail(format_args!("VRAM-only readback did not reach fence {}", *submitted));
        }
        transfer_meter::add(Field::ReadbackBytes, len);
        transfer_meter::add(Field::SyncChunks, 1);
        let mut offset = 0;
        for piece in pieces {
            put(Some(piece.shadow), piece.address, slot.mapped().wrapping_add(offset), piece.len);
            offset += piece.len;
        }
        transfer_meter::add(Field::SyncChunkUs, started.elapsed().as_micros() as u64);
    }
}
