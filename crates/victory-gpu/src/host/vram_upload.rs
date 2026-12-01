//! Capturing a watched range copies the title bytes immediately, before
//! another CPU step of the same submission can replace them. The queue
//! sees a prelude of these copies before any of the submission's draws.
//! A full ring publishes the accumulated prelude, then waits for its
//! oldest still-live use. It does not put title pointers in GPU work.

use super::{Host, Prelude, copy_mapped, fail};
use super::transfer_meter::{self, Field};
use super::vram_ring::{Full, Ring, Slice};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_FENCE_FLAG_NONE, ID3D12Fence, ID3D12Resource,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::Interface;

const CAPACITY: u64 = 192 << 20;
static UPLOAD: OnceLock<Mutex<Upload>> = OnceLock::new();

struct Copy {
    target: ID3D12Resource,
    offset: u64,
    data: Slice,
}

struct Flight {
    number: u64,
    list: Prelude,
    _copies: Vec<Copy>,
}

struct Upload {
    ring: Arc<Ring>,
    fence: ID3D12Fence,
    // Own auto-reset event. It is waited on only while UPLOAD is locked.
    event: usize,
    posted: u64,
    pending: Vec<Copy>,
    flying: VecDeque<Flight>,
    spare: Vec<Prelude>,
}

impl Upload {
    fn new(host: &Host) -> Option<Self> {
        let ring = Ring::upload(host, CAPACITY)?;
        // SAFETY: plain allocation of an independent fence and unnamed event.
        let (fence, event) = unsafe {
            (host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?, CreateEventW(None, false, false, None).ok()?)
        };
        Some(Self {
            ring, fence, event: event.0 as usize, posted: 0,
            pending: Vec::new(), flying: VecDeque::new(), spare: Vec::new(),
        })
    }

    fn completed(&mut self) -> u64 {
        // SAFETY: a plain query of the queue's upload fence.
        let completed = unsafe { self.fence.GetCompletedValue() };
        if completed == u64::MAX {
            fail(format_args!("VRAM-only upload fence reports a device loss"));
        }
        while self.flying.front().is_some_and(|f| f.number <= completed) {
            if let Some(flight) = self.flying.pop_front() {
                self.spare.push(flight.list);
            }
        }
        completed
    }

    fn wait(&self, fence: u64) {
        let event = HANDLE(self.event as _);
        // SAFETY: this upload fence and event are alive and the mutex gives
        // this call sole use of the event.
        unsafe {
            if let Err(error) = self.fence.SetEventOnCompletion(fence, event) {
                fail(format_args!("could not wait for VRAM-only upload {fence} ({error})"));
            }
            if WaitForSingleObject(event, 15_000).0 != 0 {
                fail(format_args!("could not wait for VRAM-only upload {fence}"));
            }
        }
    }

    fn flush(&mut self, host: &Host) {
        if self.pending.is_empty() {
            return;
        }
        self.completed();
        let Some(prelude) = self.spare.pop().or_else(|| host.make_prelude()) else {
            fail(format_args!("no host list for the VRAM-only upload ring"));
        };
        let (allocator, list) = &prelude;
        let number = self.posted + 1;
        // SAFETY: this prelude is new or its last fence passed. All buffers
        // are kept until the fence behind this prelude passes.
        let recorded = unsafe {
            (|| -> windows::core::Result<()> {
                allocator.Reset()?;
                list.Reset(allocator, None)?;
                for copy in &self.pending {
                    list.CopyBufferRegion(&copy.target, copy.offset, copy.data.buffer(), copy.data.offset, copy.data.len);
                }
                list.Close()?;
                host.queue().ExecuteCommandLists(&[Some(list.cast()?)]);
                host.queue().Signal(&self.fence, number)
            })()
        };
        if let Err(error) = recorded {
            fail(format_args!("could not send VRAM-only uploads ({error})"));
        }
        self.posted = number;
        let mut copies = std::mem::take(&mut self.pending);
        for copy in &mut copies {
            copy.data.submitted(number);
        }
        self.flying.push_back(Flight { number, list: prelude, _copies: copies });
    }

    fn capture(&mut self, host: &Host, target: &ID3D12Resource, offset: u64, address: usize, len: u64) {
        let mut full_since = None;
        let data = loop {
            let completed = self.completed();
            match self.ring.reserve(len, completed) {
                Ok(data) => break data,
                Err(Full::Held) if !self.pending.is_empty() => {
                    full_since.get_or_insert_with(std::time::Instant::now);
                    self.flush(host);
                }
                Err(Full::Fence(fence)) => {
                    full_since.get_or_insert_with(std::time::Instant::now);
                    self.wait(fence);
                }
                Err(_) => fail(format_args!("could not reserve {len} bytes of the VRAM-only upload ring")),
            }
        };
        if let Some(start) = full_since {
            transfer_meter::add(Field::UploadFull, 1);
            transfer_meter::add(Field::UploadFullUs, start.elapsed().as_micros() as u64);
        }
        copy_mapped(data.mapped(), address as *const u8, len as usize, false);
        transfer_meter::add(Field::UploadBytes, len);
        self.pending.push(Copy { target: target.clone(), offset, data });
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        // SAFETY: the event was allocated with CreateEventW and is owned here.
        let _ = unsafe { CloseHandle(HANDLE(self.event as _)) };
    }
}

pub(super) fn capture(host: &Host, target: &ID3D12Resource, mut offset: u64, mut at: usize, mut len: u64) {
    let state = UPLOAD.get_or_init(|| {
        let Some(upload) = Upload::new(host) else { fail(format_args!("no VRAM-only upload ring")) };
        Mutex::new(upload)
    });
    let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
    while len > 0 {
        let part = len.min(CAPACITY);
        state.capture(host, target, offset, at, part);
        offset += part;
        at += part as usize;
        len -= part;
    }
}

pub(super) fn flush(host: &Host) {
    if let Some(state) = UPLOAD.get() {
        state.lock().unwrap_or_else(|e| e.into_inner()).flush(host);
    }
}
