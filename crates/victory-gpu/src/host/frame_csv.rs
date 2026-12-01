//! `VICTORY_FRAME_CSV=<file>`: one line per presented frame, for the whole
//! run, in every build. The frame-rate line says where a second went on
//! average (a cutscene that swings between 10 fps and 1 fps averages the
//! swing away: the 5 s line of run 71 showed "3.1 fps" for a window with
//! frames of 100 ms and of 800 ms in it); this keeps each frame's own
//! numbers, so the slow ones can be found afterwards (`frames.py`) and
//! looked at deeply (the timeline, the replay recorder).
//!
//! The columns are the counters the frame-rate line divides, as what grew
//! since the last present: `preparing_ms` is [`SUBMISSION_US`]`[0]` (its
//! parts, `copies_*` and `textures_*`, are [`PREPARING`], and `back_*` is
//! [`COPY_BACK`]), `card_wait_ms` is [`SUBMISSION_US`]`[1]` (the submitting
//! thread waiting for the card), `card_idle_ms`, `card_idle_behind_ms` and
//! `card_stood_ms` are [`CARD_CLOCK_US`] (so `card_busy_ms` is the interval
//! less `card_idle_ms`; the clock's thread notes an idle stretch when the
//! next send ends it, so a frame's idle may land in the next line). The
//! counters are not reset here: the frame-rate line swaps them to zero
//! every second ([`FrameCsv::reset`] follows it), and a counter that went
//! back (the preparing parts take back time counted twice) is held at zero
//! for that frame and netted against the next growth.
//!
//! `private_mb` (the process' committed memory) and `free_mb` (the PC's
//! free physical memory) are read once a second and repeated between: two
//! kernel calls a second, not a frame (a frame costs about a microsecond
//! here, a dozen loads and one line into a buffer). The file is flushed
//! every second and when the meter goes. `shared_gpu_alloc_mb` is the
//! live system-memory allocation total in MiB, sampled every second with
//! `VICTORY_SHARED_MEMORY_STATS=1` and omitted when accounting is off.
//! Live command object counts and creations since the prior frame are
//! appended under the same switch.
//!
//! `t_s` is seconds since the device was made, the clock the timeline and
//! the recorder's triggers count from, so a start time read off this file
//! can be given to `VICTORY_TIMELINE`.

use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::transfer_meter;
use super::{CARD_CLOCK_US, COPY_BACK, PREPARING, SUBMISSION_US};

/// The columns, in the order of a line.
const HEADER: &str = "present,t_s,interval_ms,draws,preparing_ms,copies_ms,copies_mb,textures_ms,textures_mb,card_wait_ms,\
back_ms,back_mb,card_busy_ms,card_idle_ms,card_idle_behind_ms,card_stood_ms,textures_waiting,private_mb,free_mb";

/// The counters, as they stood: preparing, waiting for the card, copies
/// (microseconds, bytes), textures (microseconds, bytes), copying back
/// (microseconds, bytes), the card's clock (idle, idle behind us, stood),
/// draws.
#[derive(Clone, Copy, Default)]
struct Counters([u64; 12]);

impl Counters {
    fn now(drawn: u64) -> Counters {
        let load = |c: &std::sync::atomic::AtomicU64| c.load(Ordering::Relaxed);
        Counters([
            load(&SUBMISSION_US[0]),
            load(&SUBMISSION_US[1]),
            load(&PREPARING[0]),
            load(&PREPARING[1]),
            load(&PREPARING[2]),
            load(&PREPARING[3]),
            load(&COPY_BACK[0]),
            load(&COPY_BACK[1]),
            load(&CARD_CLOCK_US[0]),
            load(&CARD_CLOCK_US[1]),
            load(&CARD_CLOCK_US[2]),
            drawn,
        ])
    }
}

pub(super) struct FrameCsv {
    out: std::io::BufWriter<std::fs::File>,
    line: String,
    /// What each counter was when it was last taken from.
    was: Counters,
    presents: u64,
    flushed: Instant,
    /// Memory, as of `sampled`: private MiB, free MiB, shared GPU allocations.
    memory: (f64, f64, Option<f64>),
    sampled: Instant,
    command_counts: [u64; 2],
    transfers: transfer_meter::Sample,
}

impl FrameCsv {
    /// Opens the file `VICTORY_FRAME_CSV` names, with its header row; none
    /// when it is not set or cannot be made (said once).
    pub(super) fn from_env() -> Option<FrameCsv> {
        Self::open(std::path::PathBuf::from(std::env::var_os("VICTORY_FRAME_CSV").filter(|v| !v.is_empty())?))
    }

    fn open(path: std::path::PathBuf) -> Option<FrameCsv> {
        let made = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::File::create(&path));
        let file = match made {
            Ok(file) => file,
            Err(e) => {
                tracing::warn!(file = %path.display(), error = %e, "no frame csv (VICTORY_FRAME_CSV)");
                return None;
            }
        };
        let mut out = std::io::BufWriter::with_capacity(1 << 16, file);
        let shared_header = if crate::shared_memory::on() {
            ",shared_gpu_alloc_mb,allocators_live,command_lists_live,allocators_created,command_lists_created"
        } else {
            ""
        };
        if writeln!(out, "{HEADER}{shared_header}{}", transfer_meter::HEADER).is_err() {
            return None;
        }
        tracing::info!(file = %path.display(), "a line for every frame (VICTORY_FRAME_CSV)");
        let now = Instant::now();
        Some(FrameCsv {
            out,
            line: String::with_capacity(256),
            was: Counters::now(crate::draw::drawn()),
            presents: 0,
            flushed: now,
            memory: sample_memory(),
            sampled: now,
            transfers: transfer_meter::Sample::now(),
            command_counts: {
                let [_, _, allocators, lists] = crate::shared_memory::commands();
                [allocators, lists]
            },
        })
    }

    /// A frame was presented, `interval_ms` after the one before, having
    /// drawn up to `drawn` in all.
    pub(super) fn frame(&mut self, interval_ms: f32, drawn: u64, now: Instant) {
        self.presents += 1;
        let at = Counters::now(drawn);
        let mut grew = [0u64; 12];
        for ((g, &cur), was) in grew.iter_mut().zip(&at.0).zip(self.was.0.iter_mut()) {
            // A counter that went back (see above) stays as it was.
            if cur >= *was {
                *g = cur - *was;
                *was = cur;
            }
        }
        if now.duration_since(self.sampled) >= Duration::from_secs(1) {
            self.memory = sample_memory();
            self.sampled = now;
        }
        let ms = |i: usize| grew[i] as f64 / 1e3;
        let mb = |i: usize| grew[i] as f64 / 1e6;
        let interval = f64::from(interval_ms);
        self.line.clear();
        let _ = write!(
            self.line,
            "{},{:.3},{interval:.2},{},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{:.2},{},{:.0},{:.0}",
            self.presents,
            super::since_device_made(),
            grew[11],
            ms(0),
            ms(2),
            mb(3),
            ms(4),
            mb(5),
            ms(1),
            ms(6),
            mb(7),
            (interval - ms(8)).max(0.0),
            ms(8),
            ms(9),
            ms(10),
            crate::draw::HEAP_TEXTURES_WAITING.load(Ordering::Relaxed),
            self.memory.0,
            self.memory.1,
        );
        if let Some(shared) = self.memory.2 {
            let [allocators, lists, allocators_made, lists_made] = crate::shared_memory::commands();
            let new_allocators = allocators_made.saturating_sub(self.command_counts[0]);
            let new_lists = lists_made.saturating_sub(self.command_counts[1]);
            self.command_counts = [allocators_made, lists_made];
            let _ = write!(self.line, ",{shared:.2},{allocators},{lists},{new_allocators},{new_lists}");
        }
        self.transfers.append(&mut self.line);
        self.line.push('\n');
        if self.out.write_all(self.line.as_bytes()).is_err() {
            // A full disk must not slow the run: nothing more is written.
            self.line.clear();
        }
        if now.duration_since(self.flushed) >= Duration::from_secs(1) {
            self.flushed = now;
            let _ = self.out.flush();
        }
    }

    /// The frame-rate line took the counters (swapped them to zero).
    pub(super) fn reset(&mut self) {
        let drawn = self.was.0[11];
        self.was = Counters::default();
        self.was.0[11] = drawn;
    }
}

impl Drop for FrameCsv {
    fn drop(&mut self) {
        let _ = self.out.flush();
    }
}

/// The process' private (committed) MiB, free physical MiB and GPU allocation MiB.
fn sample_memory() -> (f64, f64, Option<f64>) {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure. The pagefile usage of a
    // process is its private bytes.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) } != 0;
    // SAFETY: plain data the call fills in.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: a sized structure.
    let free = unsafe { GlobalMemoryStatusEx(&mut m) } != 0;
    (
        if ok { c.PagefileUsage as f64 / 1048576.0 } else { 0.0 },
        if free { m.ullAvailPhys as f64 / 1048576.0 } else { 0.0 },
        crate::shared_memory::shared_mb(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_a_frame_with_a_column_each() {
        // (The counters are the process', other tests may add to them: at least.)
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("deep").join("frames.csv");
        let mut csv = FrameCsv::open(file.clone()).unwrap();
        let drawn = u64::MAX / 2;
        SUBMISSION_US[0].fetch_add(4000, Ordering::Relaxed);
        PREPARING[2].fetch_add(1500, Ordering::Relaxed);
        csv.frame(120.5, drawn, Instant::now());
        // The frame-rate line swaps them to zero; the next frame's is what grew since.
        SUBMISSION_US[0].swap(0, Ordering::Relaxed);
        PREPARING[2].swap(0, Ordering::Relaxed);
        csv.reset();
        PREPARING[2].fetch_add(700, Ordering::Relaxed);
        let started = Instant::now();
        csv.frame(8.0, drawn, Instant::now());
        assert!(started.elapsed() < Duration::from_millis(5), "a frame costs microseconds");
        drop(csv);
        let text = std::fs::read_to_string(file).unwrap();
        let lines: Vec<Vec<&str>> = text.lines().map(|l| l.split(',').collect()).collect();
        assert_eq!(lines.len(), 3);
        assert!(lines.iter().all(|l| l.len() == lines[0].len()), "{text}");
        let value = |row: usize, name: &str| -> f64 {
            let at = lines[0].iter().position(|c| *c == name).unwrap();
            lines[row][at].parse().unwrap()
        };
        assert_eq!(value(1, "present"), 1.0);
        assert_eq!(value(1, "interval_ms"), 120.5);
        assert_eq!(value(2, "interval_ms"), 8.0);
        assert!(value(1, "draws") > 0.0);
        assert_eq!(value(2, "draws"), 0.0);
        assert!(value(1, "preparing_ms") >= 4.0);
        assert!(value(1, "textures_ms") >= 1.5);
        assert!(value(2, "textures_ms") >= 0.7);
        assert!(value(2, "textures_ms") < 1.5, "what the first frame had is not counted twice");
    }
}
