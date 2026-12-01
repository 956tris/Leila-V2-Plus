//! The two transfer buffers are bounded. Upload slices are filled on the
//! CPU before queue publication and retire on the fence of their consumer.
//! Readback slices stay owned by the CPU even after that fence, until the
//! results have been copied to title memory. The relay can have two frames
//! ahead, so a completed fence can free an upload without waiting for the
//! thread that lands the frame to run.
//!
//! Reservations are contiguous, even at wrap. A caller that takes several
//! slices before publishing must submit a batch when it runs into its own
//! outstanding reservation. Waiting for that reservation cannot free it.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use super::{Host, Purpose};

const ALIGNMENT: u64 = 16;

struct Entry {
    start: u64,
    fence: Option<u64>,
    held: bool,
}

struct State {
    next: u64,
    entries: VecDeque<Entry>,
}

/// The reason the caller must wait, flush its batch, or split a copy.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum Full {
    /// The data exceeds the allocation. The caller must split the batch.
    Oversize,
    /// All of the needed memory remains owned by a queued GPU copy.
    Fence(u64),
    /// A caller must submit its own pending work or consume the readback.
    Held,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Kind {
    Upload,
    Readback,
}

pub(super) struct Ring {
    pub(super) buffer: ID3D12Resource,
    mapped: usize,
    capacity: u64,
    kind: Kind,
    state: Mutex<State>,
}

impl Ring {
    pub(super) fn upload(host: &Host, capacity: u64) -> Option<Arc<Self>> {
        let (buffer, mapped) = host.upload_buffer(capacity, Purpose::Send)?;
        Some(Self::new(buffer, mapped as usize, capacity, Kind::Upload))
    }

    pub(super) fn readback(host: &Host, capacity: u64) -> Option<Arc<Self>> {
        let buffer = host.read_back_buffer(capacity, Purpose::Readback)?;
        let mut mapped = std::ptr::null_mut();
        // SAFETY: a live READBACK buffer. Its mapping is held by the ring.
        unsafe { buffer.Map(0, None, Some(&mut mapped)).ok()? };
        Some(Self::new(buffer, mapped as usize, capacity, Kind::Readback))
    }

    fn new(buffer: ID3D12Resource, mapped: usize, capacity: u64, kind: Kind) -> Arc<Self> {
        debug_assert!(capacity >= ALIGNMENT && capacity.is_multiple_of(ALIGNMENT));
        Arc::new(Self { buffer, mapped, capacity, kind, state: Mutex::new(State { next: 0, entries: VecDeque::new() }) })
    }

    pub(super) fn reserve(self: &Arc<Self>, len: u64, completed: u64) -> Result<Slice, Full> {
        if len == 0 || len > self.capacity {
            return Err(Full::Oversize);
        }
        let bytes = len.next_multiple_of(ALIGNMENT);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while state.entries.front().is_some_and(|entry| {
            !entry.held && entry.fence.is_none_or(|fence| fence <= completed)
        }) {
            state.entries.pop_front();
        }
        if state.entries.is_empty() {
            state.next = 0;
        }
        let mut start = state.next;
        let mut offset = start % self.capacity;
        if offset + bytes > self.capacity {
            start += self.capacity - offset;
            offset = 0;
        }
        let end = start + bytes;
        if let Some(first) = state.entries.front()
            && end - first.start > self.capacity
        {
            return Err(match first.fence {
                Some(fence) if fence > completed => Full::Fence(fence),
                _ => Full::Held,
            });
        }
        let occupied = end - state.entries.front().map_or(start, |entry| entry.start);
        super::transfer_meter::peak(self.kind == Kind::Readback, occupied);
        state.entries.push_back(Entry { start, fence: None, held: true });
        state.next = end;
        Ok(Slice { ring: self.clone(), start, offset, len, submitted: false })
    }

    pub(super) fn reserve_after_fences(self: &Arc<Self>, host: &Host, len: u64) -> Result<Slice, Full> {
        loop {
            match self.reserve(len, host.fence_completed()) {
                Err(Full::Fence(fence)) => {
                    if !host.wait_fence_for(fence, 1000) {
                        return Err(Full::Fence(fence));
                    }
                }
                result => return result,
            }
        }
    }
}

pub(super) struct Slice {
    ring: Arc<Ring>,
    start: u64,
    pub(super) offset: u64,
    pub(super) len: u64,
    submitted: bool,
}

impl Slice {
    pub(super) fn buffer(&self) -> &ID3D12Resource {
        &self.ring.buffer
    }

    /// The caller fills only an upload before it is submitted, or reads a
    /// readback after it has observed the fence. The mapping is live for
    /// this reservation.
    pub(super) fn mapped(&self) -> *mut u8 {
        (self.ring.mapped + self.offset as usize) as *mut u8
    }

    pub(super) fn submitted(&mut self, fence: u64) {
        if self.submitted {
            super::fail(format_args!("a VRAM ring slice was assigned two fences"));
        }
        let mut state = self.ring.state.lock().unwrap_or_else(|e| e.into_inner());
        // An owned slice keeps the entry in the ring until this call. An
        // upload has no CPU owner hereafter, even if the lease stays in a
        // submission record until its other results have landed.
        let Some(entry) = state.entries.iter_mut().find(|entry| entry.start == self.start) else {
            super::fail(format_args!("a held VRAM ring slice lost its reservation"));
        };
        entry.fence = Some(fence);
        if self.ring.kind == Kind::Upload {
            entry.held = false;
        }
        self.submitted = true;
    }
}

impl Drop for Slice {
    fn drop(&mut self) {
        if self.submitted && self.ring.kind == Kind::Upload {
            return;
        }
        let mut state = self.ring.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = state.entries.iter_mut().find(|entry| entry.start == self.start) {
            entry.held = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    use windows::core::Interface;

    #[test]
    fn warp_upload_snapshot_and_readback_precedes_title_completion() {
        const SIZE: u64 = 64 << 10;
        let _turn = crate::indirect::tests::warp_turn();
        let device = crate::inplace::tests::warp().expect("WARP device");

        // SAFETY: plain creation of test buffers and a private queue. The
        // submission keeps its allocator, list and every named buffer alive.
        unsafe {
            let make = |kind, state| {
                let mut buffer: Option<ID3D12Resource> = None;
                device.CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: SIZE,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        ..Default::default()
                    },
                    state, None, &mut buffer,
                ).expect("buffer creation");
                buffer.expect("buffer")
            };
            let mapped = |buffer: ID3D12Resource, kind| {
                let mut at = std::ptr::null_mut();
                buffer.Map(0, None, Some(&mut at)).expect("map");
                Ring::new(buffer, at as usize, SIZE, kind)
            };
            let upload = mapped(make(D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ), Kind::Upload);
            let readback = mapped(make(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST), Kind::Readback);
            let card = make(D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COPY_DEST);
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default()
            }).expect("queue");
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).expect("allocator");
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).expect("list");
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("consumer fence");
            let gate: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("start gate");
            let event = CreateEventW(None, false, false, None).expect("event");

            let mut up = upload.reserve(SIZE, 0).expect("upload slice");
            let mut back = readback.reserve(SIZE, 0).expect("readback slice");
            let mut title = [0x5a_u8; 32];
            std::ptr::copy_nonoverlapping(title.as_ptr(), up.mapped(), title.len());
            list.CopyBufferRegion(&card, 0, up.buffer(), up.offset, title.len() as u64);
            list.ResourceBarrier(&[crate::host::transition(
                &card, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            list.CopyBufferRegion(back.buffer(), back.offset, &card, 0, title.len() as u64);
            list.Close().expect("close");
            queue.Wait(&gate, 1).expect("block copy execution");
            queue.ExecuteCommandLists(&[Some(list.cast().expect("command list"))]);
            queue.Signal(&fence, 1).expect("signal completion");
            up.submitted(1);
            back.submitted(1);
            title.fill(0xa5);
            assert_eq!(upload.reserve(SIZE, fence.GetCompletedValue()).err(), Some(Full::Fence(1)));
            assert_eq!(readback.reserve(SIZE, fence.GetCompletedValue()).err(), Some(Full::Fence(1)));
            gate.Signal(1).expect("unblock copy execution");
            fence.SetEventOnCompletion(1, event).expect("wait for copy");
            assert_eq!(WaitForSingleObject(event, 10_000).0, 0);
            CloseHandle(event).expect("close event");
            assert_eq!(upload.reserve(SIZE, fence.GetCompletedValue()).expect("reuse fenced upload").offset, 0);
            assert_eq!(readback.reserve(SIZE, fence.GetCompletedValue()).err(), Some(Full::Held));
            assert_eq!(std::slice::from_raw_parts(back.mapped(), title.len()), [0x5a_u8; 32]);
            assert_eq!(title, [0xa5_u8; 32]);
            let mut title_target = Box::new([0xa5_u8; 32]);
            crate::host::vram_readback::assert_title_completion((allocator, list), back, &mut title_target[..], &[0x5a_u8; 32]);
            assert_eq!(readback.reserve(SIZE, fence.GetCompletedValue()).expect("reuse consumed readback").offset, 0);
        }
    }
}
