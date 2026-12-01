//! Monotonic transfer and wait counts for VICTORY_FRAME_CSV. The frame
//! meter resets its human-readable counters periodically, so the CSV
//! takes differences from these counters instead of sharing their reset.
//! Ring occupancy includes wrap padding and readbacks still held by the
//! CPU. Its high-water marks are since the device started.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[repr(usize)]
pub(super) enum Field {
    UploadBytes,
    ReadbackBytes,
    UploadFull,
    UploadFullUs,
    ReadbackFull,
    ReadbackFullUs,
    ReadbackOversize,
    SyncChunks,
    SyncChunkUs,
    LegacySent,
    LegacyFetched,
    TitleReadUs,
    TitleStaleUs,
    TitleCompletionUs,
    RelayOtherUs,
    SyncGpuUs,
}

const FIELDS: usize = Field::SyncGpuUs as usize + 1;
static TOTAL: [AtomicU64; FIELDS] = [const { AtomicU64::new(0) }; FIELDS];
static PEAKS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

pub(super) const HEADER: &str = ",upload_ring_bytes,readback_ring_bytes,upload_ring_full,upload_ring_full_ms,\
readback_ring_full,readback_ring_full_ms,readback_ring_oversize,readback_sync_chunks,readback_sync_chunk_ms,\
legacy_card_sent_mib,legacy_card_fetched_mib,wait_title_read_ms,wait_title_stale_ms,wait_title_completion_ms,\
wait_other_relay_ms,wait_sync_gpu_ms,upload_ring_high_water_bytes,readback_ring_high_water_bytes";

pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_FRAME_CSV").is_some_and(|file| !file.is_empty()))
}

pub(super) fn add(field: Field, value: u64) {
    if on() {
        TOTAL[field as usize].fetch_add(value, Relaxed);
    }
}

pub(super) fn peak(readback: bool, occupied: u64) {
    if on() {
        PEAKS[usize::from(readback)].fetch_max(occupied, Relaxed);
    }
}

pub(super) fn waited(why: usize, us: u64) {
    add(match why {
        super::WHY_READ => Field::TitleReadUs,
        super::WHY_STALE => Field::TitleStaleUs,
        super::WHY_VALUE | super::WHY_WRITES | super::WHY_FENCE => Field::TitleCompletionUs,
        _ => Field::RelayOtherUs,
    }, us);
}

pub(super) struct Sample([u64; FIELDS]);

impl Sample {
    pub(super) fn now() -> Self {
        Self(TOTAL.each_ref().map(|counter| counter.load(Relaxed)))
    }

    pub(super) fn append(&mut self, line: &mut String) {
        use std::fmt::Write as _;
        let now = Self::now();
        let [up, back, up_full, up_us, back_full, back_us, oversized, chunks, chunk_us,
            sent, fetched, read, stale, completion, other, sync] = std::array::from_fn::<_, FIELDS, _>(
                |i| now.0[i].saturating_sub(self.0[i]),
            );
        *self = now;
        let ms = |us: u64| us as f64 / 1000.0;
        let mib = |bytes: u64| bytes as f64 / (1 << 20) as f64;
        let _ = write!(line,
            ",{up},{back},{up_full},{:.3},{back_full},{:.3},{oversized},{chunks},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{},{}",
            ms(up_us), ms(back_us), ms(chunk_us), mib(sent), mib(fetched), ms(read), ms(stale),
            ms(completion), ms(other), ms(sync), PEAKS[0].load(Relaxed), PEAKS[1].load(Relaxed),
        );
    }
}
