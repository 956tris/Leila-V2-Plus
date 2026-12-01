//! Host copies of textures picked by index made on a thread of their own
//! (`VICTORY_TEXSPK_PREP=1`; off): the pass over those textures
//! (`crate::draw::State::heap_textures`) asks, for a slot whose texture has
//! no host copy yet, to have it made here and leaves the slot due for the
//! next pass, which finds it made. Creation and residency of a copy
//! (`crate::resource::host_resource`) took 449 ms of every 1.1 s of that
//! pass in the opening cutscenes, on the thread that records the frame.
//!
//! Nothing but the making moves: the same function makes the copy
//! ([`crate::resource::prepare_host`]) under the texture's own lock, as any
//! thread's first use of it does, and the slot is brought up to date and
//! shown by the pass, on its thread, as before (so everything the pass does
//! after the copy exists, `show_new_later` and the flip after submissions
//! included, is unchanged: a copy made here is a copy "made in the last
//! second" like any other, by the pool's own stamps). A copy is made only
//! while the card has room and the commit reserve holds, as the pass does
//! it, and it may wait for a place in a block rather than make one the card
//! has no room for ([`crate::pool::waiting`]). Bakes, and passes before
//! them, never ask: they make theirs themselves.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, OnceLock};

use crate::object::This;
use crate::resource::Held;

/// Whether it is on (`VICTORY_TEXSPK_PREP=1`).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_TEXSPK_PREP").is_ok_and(|v| v.trim() == "1"))
}

/// Textures asked for and not made yet, at most: the rest of the slots wait
/// in the pass's queue (and the copies of ones never used are let go by the
/// sweep if they idle).
const MOST: usize = 512;

/// Since the last 5-second line: copies made here, looks of the pass at a
/// slot whose copy was not made yet, copies not made (no place, no room),
/// nanoseconds the thread spent making.
pub(crate) static STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
pub(crate) const MADE: usize = 0;
pub(crate) const SKIPPED: usize = 1;
pub(crate) const FAILED: usize = 2;
pub(crate) const NANOS: usize = 3;

/// What the pass finds when it asks about a texture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ask {
    /// Nothing to wait for: made, or not to be made here (refused,
    /// released, no thread): the pass goes on as before.
    Ready,
    /// Asked for, or being made: the slot stays due.
    Wait,
    /// Not made (no room, no place, the reserve): the slot waits a while.
    NoPlace,
}

enum Phase {
    Queued,
    Failed,
}

/// A texture kept alive until its copy is made.
struct Job(Held);
// SAFETY: a title texture is read by every thread of the runtime; the hold
// is a reference count.
unsafe impl Send for Job {}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<(usize, Job)>,
    known: HashMap<usize, Phase>,
    started: bool,
}

static QUEUE: Mutex<Option<Queue>> = Mutex::new(None);
static WAKE: Condvar = Condvar::new();

fn lock() -> std::sync::MutexGuard<'static, Option<Queue>> {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The pass asks whether the host copy of `texture` is there ([`Ask`]); if
/// it is not, and the texture is not asked for yet, it is queued.
pub(crate) fn ask(texture: This) -> Ask {
    if !crate::resource::host_waits(texture) {
        return Ask::Ready;
    }
    let address = texture as usize;
    let mut guard = lock();
    let queue = guard.get_or_insert_with(Queue::default);
    match queue.known.get(&address) {
        Some(Phase::Queued) => {
            STATS[SKIPPED].fetch_add(1, Relaxed);
            return Ask::Wait;
        }
        Some(Phase::Failed) => {
            queue.known.remove(&address);
            return Ask::NoPlace;
        }
        None => {}
    }
    if queue.jobs.len() >= MOST {
        STATS[SKIPPED].fetch_add(1, Relaxed);
        return Ask::Wait;
    }
    if !queue.started {
        let spawned = std::thread::Builder::new().name("victory-texspk-prep".into()).spawn(work);
        if spawned.is_err() {
            // No thread: the pass makes the copies itself.
            return Ask::Ready;
        }
        queue.started = true;
    }
    let Some(held) = crate::resource::pin(texture) else {
        return Ask::Ready;
    };
    queue.jobs.push_back((address, Job(held)));
    queue.known.insert(address, Phase::Queued);
    STATS[SKIPPED].fetch_add(1, Relaxed);
    drop(guard);
    WAKE.notify_one();
    Ask::Wait
}

fn work() {
    loop {
        let (address, job) = {
            let mut guard = lock();
            loop {
                if let Some(job) = guard.as_mut().and_then(|q| q.jobs.pop_front()) {
                    break job;
                }
                guard = WAKE.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        };
        let began = std::time::Instant::now();
        let made = crate::resource::prepare_host(job.0.get());
        STATS[NANOS].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
        STATS[if made { MADE } else { FAILED }].fetch_add(1, Relaxed);
        {
            let mut guard = lock();
            if let Some(queue) = guard.as_mut() {
                if made {
                    queue.known.remove(&address);
                } else {
                    queue.known.insert(address, Phase::Failed);
                }
            }
        }
        // (The hold is let go here, off the lock: the last one frees.)
        drop(job);
    }
}
