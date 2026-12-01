//! GPU page protections reported by the title's virtual allocation calls.
//!
//! A large UAV can span a GPU-read-only constant ring and writable buffers.
//! Keeping the constant ring out of write declarations avoids GPU compare
//! work and false read-after-write waits. Based on VIctory-NVIDIA 62312dfd.

use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};

static READ_ONLY: RwLock<ReadOnly> = RwLock::new(ReadOnly(Vec::new()));
static END: AtomicU64 = AtomicU64::new(0);

/// Enable clipping of known GPU-read-only memory from shader UAV writes.
pub fn gpu_readonly_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("VICTORY_GPU_RO_SKIP").is_some_and(|v| v == "1"))
}

/// Records the graphics protection requested for a title address range.
/// Unknown and writable protection both clear known read-only coverage.
pub fn title_gpu_protection(at: usize, len: usize, read_only: bool) {
    let start = at as u64;
    let Some(end) = start.checked_add(len as u64).filter(|&end| start < end) else { return };
    if !read_only {
        forget_title_gpu_protection(at, len);
    } else if gpu_readonly_enabled() {
        let mut ranges = READ_ONLY.write().unwrap_or_else(|e| e.into_inner());
        ranges.insert(start..end);
        END.store(ranges.end(), Ordering::Release);
    }
}

/// Invalidates protection when title memory is recycled or its protection
/// becomes unknown. With an unknown release length, forget the suffix.
pub fn forget_title_gpu_protection(at: usize, len: usize) {
    // Windows changes protection for the whole page of a partial request.
    const HOST_PAGE: u64 = 4096;
    let start = (at as u64) & !(HOST_PAGE - 1);
    let end = if len == 0 {
        u64::MAX
    } else {
        (at as u64).saturating_add(len as u64).checked_next_multiple_of(HOST_PAGE).unwrap_or(u64::MAX)
    };
    forget(start..end);
}

fn forget(range: Range<u64>) {
    if range.start >= END.load(Ordering::Acquire) {
        return;
    }
    let mut ranges = READ_ONLY.write().unwrap_or_else(|e| e.into_inner());
    ranges.remove(range);
    END.store(ranges.end(), Ordering::Release);
}

/// Returns the unknown or writable portions of a range when there is a
/// known read-only overlap. No overlap returns None without allocating.
pub(crate) fn writable_parts(start: u64, len: u64) -> Option<WritableParts> {
    if len == 0 || start >= END.load(Ordering::Acquire) {
        return None;
    }
    let end = start.checked_add(len)?;
    READ_ONLY.read().unwrap_or_else(|e| e.into_inner()).writable(start..end)
}

/// The usual case is a read-only prefix followed by one writable range.
#[derive(Default)]
pub(crate) struct WritableParts {
    first: Option<Range<u64>>,
    rest: Vec<Range<u64>>,
}

impl WritableParts {
    fn push(&mut self, range: Range<u64>) {
        if self.first.is_none() {
            self.first = Some(range);
        } else {
            self.rest.push(range);
        }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &Range<u64>> {
        self.first.iter().chain(self.rest.iter())
    }
}

/// Sorted and merged half-open intervals.
struct ReadOnly(Vec<Range<u64>>);

impl ReadOnly {
    fn end(&self) -> u64 {
        self.0.last().map_or(0, |range| range.end)
    }

    fn insert(&mut self, mut range: Range<u64>) {
        let first = self.0.partition_point(|known| known.end < range.start);
        let last = self.0.partition_point(|known| known.start <= range.end);
        if first < last {
            range.start = range.start.min(self.0[first].start);
            range.end = range.end.max(self.0[last - 1].end);
        }
        self.0.splice(first..last, [range]);
    }

    fn remove(&mut self, range: Range<u64>) {
        let first = self.0.partition_point(|known| known.end <= range.start);
        let last = self.0.partition_point(|known| known.start < range.end);
        if first < last {
            let before = self.0[first].start..range.start;
            let after = range.end..self.0[last - 1].end;
            self.0.splice(first..last, [before, after].into_iter().filter(|part| !part.is_empty()));
        }
    }

    fn writable(&self, range: Range<u64>) -> Option<WritableParts> {
        let first = self.0.partition_point(|known| known.end <= range.start);
        let last = self.0.partition_point(|known| known.start < range.end);
        if first >= last {
            return None;
        }
        let mut parts = WritableParts::default();
        let mut cursor = range.start;
        for known in &self.0[first..last] {
            if cursor < known.start {
                parts.push(cursor..known.start);
            }
            cursor = known.end;
        }
        if cursor < range.end {
            parts.push(cursor..range.end);
        }
        Some(parts)
    }
}

#[cfg(test)]
mod tests {
    use super::{ReadOnly, WritableParts};
    use std::ops::Range;

    fn parts(writable: Option<WritableParts>) -> Option<Vec<Range<u64>>> {
        writable.map(|parts| parts.iter().cloned().collect())
    }

    #[test]
    fn clips_only_proven_read_only_intervals() {
        let mut known = ReadOnly(Vec::new());
        known.insert(100..127);
        known.insert(145..153);
        assert_eq!(parts(known.writable(100..274)), Some(vec![127..145, 153..274]));
        assert_eq!(parts(known.writable(103..111)), Some(Vec::new()));
        assert_eq!(parts(known.writable(127..145)), None);
    }

    #[test]
    fn recycled_and_reprotected_pages_leave_the_read_only_set() {
        let mut known = ReadOnly(Vec::new());
        known.insert(100..123);
        known.insert(123..135);
        known.remove(105..120);
        assert_eq!(parts(known.writable(100..135)), Some(vec![105..120]));
        known.remove(120..u64::MAX);
        assert_eq!(parts(known.writable(120..135)), None);
        assert_eq!(known.end(), 105);
    }
}
