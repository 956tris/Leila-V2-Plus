//! Optional FIFO sender for prepared late submissions. The flight and its
//! compare plan are registered before the packet can signal its fence.
//! Copies from mutable CPU staging stay on the serial path. Adapted from
//! VIctory-NVIDIA ebcb7ce6 (GPL-3.0-or-later).

use super::*;
use std::sync::Condvar;
use std::sync::atomic::{AtomicBool, AtomicU64};

pub(super) struct Packet {
    pub(super) fence: u64,
    pub(super) upload: Option<ID3D12CommandList>,
    pub(super) lists: Vec<Option<ID3D12CommandList>>,
    pub(super) cuts: Vec<usize>,
    pub(super) heaps: crate::descriptor::SyncedHeaps,
    #[cfg(feature = "diagnostics")]
    pub(super) compute: bool,
}

// SAFETY: D3D12 lists are free-threaded. They are closed and the packet only
// moves from the producer to the single sender. The flight retains their
// allocators and resources until its fence is reached.
unsafe impl Send for Packet {}

struct State<T> {
    ready: Option<(u64, T)>,
    published: u64,
    sent: u64,
}

/// One packet ready and at most one being sent. Popping a packet frees
/// room for the producer, but only completing its send satisfies a drain.
struct Lane<T> {
    state: Mutex<State<T>>,
    moved: Condvar,
}

impl<T> Lane<T> {
    const fn new() -> Self {
        Self {
            state: Mutex::new(State { ready: None, published: 0, sent: 0 }),
            moved: Condvar::new(),
        }
    }

    fn publish(&self, fence: u64, packet: T) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while state.ready.is_some() {
            state = self.moved.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        debug_assert!(fence > state.published);
        state.ready = Some((fence, packet));
        state.published = fence;
        drop(state);
        self.moved.notify_all();
    }

    fn next(&self) -> (u64, T) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(item) = state.ready.take() {
                drop(state);
                self.moved.notify_all();
                return item;
            }
            state = self.moved.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn complete(&self, fence: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        debug_assert!(fence > state.sent && fence <= state.published);
        state.sent = fence;
        drop(state);
        self.moved.notify_all();
    }

    fn drain(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let target = state.published;
        while state.sent < target {
            state = self.moved.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }
}

static LANE: Lane<Packet> = Lane::new();
static COPY_QUEUE: AtomicBool = AtomicBool::new(false);
static STARTED: OnceLock<()> = OnceLock::new();
static STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

pub(super) fn copy_queue_ready() {
    COPY_QUEUE.store(true, Ordering::Release);
}

pub(super) fn available() -> bool {
    static ASKED: OnceLock<bool> = OnceLock::new();
    *ASKED.get_or_init(|| {
        crate::switch::on("VICTORY_SUBMIT_SPLIT")
            && relay_exact()
            && relay_copy()
            && send::own()
            && !upcheck::on()
            // Tiled textures enqueue mappings on the drawing queue during
            // list preparation, outside the sender's packet order.
            && !crate::tiles::wanted()
    }) && COPY_QUEUE.load(Ordering::Acquire)
}

pub(super) fn publish(packet: Packet) {
    STARTED.get_or_init(|| {
        if let Err(error) = std::thread::Builder::new().name("victory-send".into()).spawn(sender) {
            fail(format_args!("could not start the submission sender: {error}"));
        }
        tracing::info!("submission split enabled, the FIFO sender submits prepared packets");
    });
    let began = std::time::Instant::now();
    LANE.publish(packet.fence, packet);
    STATS[2].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// The caller holds the submission lock when using the direct queue.
pub(super) fn drain() {
    if STARTED.get().is_some() {
        let began = std::time::Instant::now();
        LANE.drain();
        STATS[3].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
    }
}

fn sender() {
    crate::cores::keep_on_fast_cores("victory-send");
    crate::queue::no_drain_here();
    let host = host().unwrap_or_else(|| fail(format_args!("submission sender has no host")));
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| loop {
        let (fence, packet) = LANE.next();
        let began = std::time::Instant::now();
        send_packet(host, packet);
        STATS[0].fetch_add(1, Ordering::Relaxed);
        STATS[1].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
        LANE.complete(fence);
    }));
    fail(format_args!("submission sender terminated while packets may be pending"));
}

fn send_packet(host: &Host, packet: Packet) {
    let Packet { fence, upload, lists, mut cuts, heaps, #[cfg(feature = "diagnostics")] compute } = packet;
    let heaps_began = std::time::Instant::now();
    drop(heaps);
    if crate::heap_marks::on() {
        crate::heap_marks::heaps_waited(heaps_began.elapsed().as_nanos() as u64);
    }
    crate::descriptor::make_waiting();

    #[cfg(feature = "diagnostics")]
    let mut lists = lists;
    #[cfg(feature = "diagnostics")]
    let stamp = stamps::take();
    #[cfg(feature = "diagnostics")]
    if let Some((ahead, behind)) = stamp.and_then(stamps::lists) {
        lists.insert(0, Some(ahead));
        lists.push(Some(behind));
        cuts.iter_mut().for_each(|cut| *cut += 1);
    }
    #[cfg(feature = "diagnostics")]
    if let Some([ahead, behind]) = host.span_lists(fence) {
        lists.insert(0, Some(ahead));
        lists.push(Some(behind));
        cuts.iter_mut().for_each(|cut| *cut += 1);
    }
    #[cfg(feature = "diagnostics")]
    let sending = crate::timeline::ticks();
    // SAFETY: closed lists, retained by the flight. This sender alone
    // writes the drawing queue while these fence values are outstanding.
    let signalled = unsafe {
        if let Some(upload) = upload {
            host.queue.ExecuteCommandLists(&[Some(upload)]);
        }
        let mut from = 0;
        for to in cuts.drain(..).chain([lists.len()]) {
            host.queue.ExecuteCommandLists(&lists[from..to]);
            from = to;
        }
        host.queue.Signal(&host.fence, fence)
    };
    if let Err(error) = signalled {
        fail(format_args!("split submission fence {fence} could not be signalled ({error})"));
    }
    awake::sent(&host.device);
    host.card_sent();
    #[cfg(feature = "diagnostics")]
    crate::timeline::sent(sending, fence, stamp, compute);
}

pub(super) fn frame_line(frames: f64) {
    let [sent, work, publish, drain] = STATS.each_ref().map(|n| n.swap(0, Ordering::Relaxed) as f64 / frames);
    if sent > 0.0 || publish > 0.0 || drain > 0.0 {
        tracing::info!(
            "submission split per frame: {sent:.1} packets, {:.2} ms sending, {:.2} ms publishing, {:.2} ms draining",
            work / 1000.0, publish / 1000.0, drain / 1000.0,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::Lane;

    #[test]
    fn publication_is_fifo_and_drain_waits_for_completion() {
        let lane = Lane::new();
        lane.publish(12, "first");
        std::thread::scope(|scope| {
            let (began_tx, began_rx) = std::sync::mpsc::channel();
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let submit = &lane;
            scope.spawn(move || {
                let (first, data) = submit.next();
                assert_eq!((first, data), (12, "first"));
                began_tx.send(()).unwrap();
                ready_rx.recv().unwrap();
                submit.complete(first);
                let (second, data) = submit.next();
                assert_eq!((second, data), (14, "second"));
                submit.complete(second);
            });
            began_rx.recv().unwrap();
            lane.publish(14, "second");
            assert_eq!(lane.state.lock().unwrap().sent, 0);
            ready_tx.send(()).unwrap();
            lane.drain();
        });
        assert_eq!(lane.state.lock().unwrap().sent, 14);
    }
}
