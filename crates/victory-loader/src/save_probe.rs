//! Diagnostics (`VICTORY_SAVE_PROBE=1`; off unless set): what the title's cipher is set up with.
//!
//! Leila, to read the title's saves. On game_scarlett_master.exe 1.0.2.1 a story save
//! (`SARC00nn`, "Save Game Data") is an `ASAV` header (the header's builder is at +0x5848280)
//! and a body that reads as random bytes; the title's AES (its tables at +0x5fc1b20, used by
//! +0x215f06c and +0x21612ed) is set up through one function, +0x58581a0, reached through the
//! function tables of its cipher objects: (object, key, key length, IV, IV length, mode).
//!
//! The probe puts an `int3` on that function's first byte (`push rsi`). At each call the
//! vectored handler logs the key, the IV, the object's kind byte (+8), the direction and the
//! caller, then does the `push rsi` itself and goes on after it: nothing is restored or
//! stepped over, and the title runs as without the probe. At most [`MOST`] calls are logged.

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

/// The cipher setup function, from the image's start.
pub const SETUP: usize = 0x58581a0;
/// Its first bytes: `push rsi; push rdi; push rbx; sub rsp, 0x30`.
const SETUP_BYTES: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x30];
/// Calls logged at most.
const MOST: u32 = 400;

static AT: AtomicUsize = AtomicUsize::new(0);
/// Right after the save loader copies a story save's data into the save system's buffer
/// (`memcpy([rbp+0x650], data, edi)` at +0x28d35b4): `mov [rbp+0x758], edi`.
pub const COPIED: usize = 0x28d35b9;
const COPIED_BYTES: [u8; 6] = [0x89, 0xbd, 0x58, 0x07, 0x00, 0x00];
static COPIED_AT: AtomicUsize = AtomicUsize::new(0);
/// The `nop` after the save manager checks a story save's signature (`call [r8+0x40]` at
/// +0x289e0c7, a keyed SHA-256 over the copied data): the copy is guarded again there, so that what
/// reads it after the check is logged.
pub const CHECKED: usize = 0x289e0cb;
static CHECKED_AT: AtomicUsize = AtomicUsize::new(0);
/// The stream cipher's chunk step, (context, input, length, output): `push rsi` (`40 56`).
pub const CHUNK: usize = 0x5644da0;
static CHUNK_AT: AtomicUsize = AtomicUsize::new(0);
/// Its caller's `cmp eax, 0x3f1ba1a4; sete al` right after it (8 bytes).
pub const CHUNKED: usize = 0x4d936ca;
static CHUNKED_AT: AtomicUsize = AtomicUsize::new(0);
/// Chunks dumped at most.
const MOST_CHUNKS: u32 = 4000;
static CHUNKS: AtomicU32 = AtomicU32::new(0);
thread_local! {
    /// The chunk step's input, length and output on this thread, for its return.
    static ARGS: std::cell::Cell<(u64, u64, u64)> = const { std::cell::Cell::new((0, 0, 0)) };
}

/// Appends `bytes` at `p` to `name` in the dump folder (`VICTORY_SAVE_PROBE_DIR`).
fn dump(name: &str, p: u64, n: u64) {
    use std::io::Write;
    let Some(dir) = std::env::var_os("VICTORY_SAVE_PROBE_DIR") else { return };
    let n = n.min(1 << 20) as usize;
    let mut buf = vec![0u8; n];
    let mut read = 0usize;
    // SAFETY: our own process's memory, read through the system (fails instead of faulting).
    unsafe {
        windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory(
            windows_sys::Win32::System::Threading::GetCurrentProcess(),
            p as *const _,
            buf.as_mut_ptr().cast(),
            n,
            &mut read,
        )
    };
    let path = std::path::Path::new(&dir).join(name);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(&buf[..read]);
    }
}

/// The last copy guarded: start and length.
static LAST: std::sync::Mutex<(usize, usize)> = std::sync::Mutex::new((0, 0));
static BASE: AtomicUsize = AtomicUsize::new(0);
static SEEN: AtomicU32 = AtomicU32::new(0);

/// `VICTORY_SAVE_PROBE=1`.
pub fn on() -> bool {
    std::env::var_os("VICTORY_SAVE_PROBE").is_some_and(|v| v == "1")
}

/// Puts the breakpoint at [`SETUP`] if the title's bytes there are the expected ones.
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped and no thread runs its code yet.
#[cfg(windows)]
pub unsafe fn apply(base: usize, size: usize) -> bool {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    if SETUP + SETUP_BYTES.len() > size {
        return false;
    }
    let at = base + SETUP;
    // SAFETY: inside the mapped image (checked above).
    let there = unsafe { std::slice::from_raw_parts(at as *const u8, SETUP_BYTES.len()) };
    if there != SETUP_BYTES {
        tracing::warn!("save probe: the title's bytes at {SETUP:#x} are not the ones expected (another build?); not set");
        return false;
    }
    let mut old = 0;
    // SAFETY: one byte of the image, made writable for this and put back; nothing runs it yet.
    unsafe {
        if VirtualProtect(at as *const _, 1, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return false;
        }
        *(at as *mut u8) = 0xcc;
        VirtualProtect(at as *const _, 1, old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), at as *const _, 1);
    }
    BASE.store(base, Ordering::Relaxed);
    AT.store(at, Ordering::Relaxed);
    let copied = base + COPIED;
    // SAFETY: inside the mapped image (the caller's size covers it on this build).
    let there = unsafe { std::slice::from_raw_parts(copied as *const u8, COPIED_BYTES.len()) };
    if COPIED + COPIED_BYTES.len() <= size && there == COPIED_BYTES {
        // SAFETY: as above, one byte made writable and put back.
        unsafe {
            if VirtualProtect(copied as *const _, 1, PAGE_EXECUTE_READWRITE, &mut old) != 0 {
                *(copied as *mut u8) = 0xcc;
                VirtualProtect(copied as *const _, 1, old, &mut old);
                FlushInstructionCache(GetCurrentProcess(), copied as *const _, 1);
                COPIED_AT.store(copied, Ordering::Relaxed);
            }
        }
    }
    for (off, want, slot) in [(CHUNK, &[0x40u8, 0x56][..], &CHUNK_AT), (CHUNKED, &[0x3d, 0xa4, 0xa1, 0x1b, 0x3f, 0x0f, 0x94, 0xc0][..], &CHUNKED_AT)] {
        let p = base + off;
        // SAFETY: inside the mapped image.
        if off + want.len() < size && unsafe { std::slice::from_raw_parts(p as *const u8, want.len()) } == want {
            // SAFETY: one byte made writable and put back.
            unsafe {
                if VirtualProtect(p as *const _, 1, PAGE_EXECUTE_READWRITE, &mut old) != 0 {
                    *(p as *mut u8) = 0xcc;
                    VirtualProtect(p as *const _, 1, old, &mut old);
                    FlushInstructionCache(GetCurrentProcess(), p as *const _, 1);
                    slot.store(p, Ordering::Relaxed);
                }
            }
        }
    }
    let checked = base + CHECKED;
    // SAFETY: inside the mapped image.
    if CHECKED < size && unsafe { *(checked as *const u8) } == 0x90 {
        // SAFETY: one byte made writable and put back.
        unsafe {
            if VirtualProtect(checked as *const _, 1, PAGE_EXECUTE_READWRITE, &mut old) != 0 {
                *(checked as *mut u8) = 0xcc;
                VirtualProtect(checked as *const _, 1, old, &mut old);
                FlushInstructionCache(GetCurrentProcess(), checked as *const _, 1);
                CHECKED_AT.store(checked, Ordering::Relaxed);
            }
        }
    }
    tracing::info!("save probe: set at the title's cipher setup (+{SETUP:#x}); its calls are logged (VICTORY_SAVE_PROBE)");
    true
}

/// Bytes at `p`, `n` of them at most, as hex; `-` if `p` is null or they cannot be read.
fn hex_at(p: u64, n: u64) -> String {
    if p == 0 {
        return "-".into();
    }
    let n = n.min(64) as usize;
    let mut buf = vec![0u8; n];
    let mut read = 0usize;
    // SAFETY: reads our own process's memory through the system, which fails instead of faulting.
    let ok = unsafe {
        windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory(
            windows_sys::Win32::System::Threading::GetCurrentProcess(),
            p as *const _,
            buf.as_mut_ptr().cast(),
            n,
            &mut read,
        )
    } != 0;
    if !ok {
        return "-".into();
    }
    buf[..read].iter().map(|b| format!("{b:02x}")).collect()
}

/// For the vectored handler: whether `ctx` stopped at the probe; if so it is logged and moved on.
#[cfg(windows)]
pub fn hit(ctx: &mut windows_sys::Win32::System::Diagnostics::Debug::CONTEXT) -> bool {
    let chunk = CHUNK_AT.load(Ordering::Relaxed);
    if chunk != 0 && ctx.Rip == chunk as u64 {
        ARGS.with(|a| a.set((ctx.Rdx, ctx.R8, ctx.R9)));
        // `push rsi`, done here.
        ctx.Rsp -= 8;
        // SAFETY: the thread's own stack.
        unsafe { *(ctx.Rsp as *mut u64) = ctx.Rsi };
        ctx.Rip += 2;
        return true;
    }
    let chunked = CHUNKED_AT.load(Ordering::Relaxed);
    if chunked != 0 && ctx.Rip == chunked as u64 {
        let (input, len, output) = ARGS.with(|a| a.get());
        let n = CHUNKS.fetch_add(1, Ordering::Relaxed);
        if n < MOST_CHUNKS && len > 0 {
            if n < 8 {
                tracing::info!(n, input = format_args!("{input:#x}"), len, output = format_args!("{output:#x}"), status = format_args!("{:#x}", ctx.Rax as u32), "save probe: a stream chunk; dumped");
            }
            dump("chunks-in.bin", input, len);
            dump("chunks-out.bin", output, len);
            let line = format!("{n} {len} {:#x}
", ctx.Rax as u32);
            if let Some(dir) = std::env::var_os("VICTORY_SAVE_PROBE_DIR") {
                use std::io::Write;
                if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(std::path::Path::new(&dir).join("chunks.txt")) {
                    let _ = f.write_all(line.as_bytes());
                }
            }
        }
        // `cmp eax, 0x3f1ba1a4; sete al`, done here.
        let ok = (ctx.Rax as u32) == 0x3f1b_a1a4;
        ctx.Rax = (ctx.Rax & !0xff) | u64::from(ok);
        ctx.Rip += 8;
        return true;
    }
    let checked = CHECKED_AT.load(Ordering::Relaxed);
    if checked != 0 && ctx.Rip == checked as u64 {
        let (at, len) = *LAST.lock().unwrap_or_else(|e| e.into_inner());
        tracing::info!(at = format_args!("{at:#x}"), len, "save probe: the save's signature was checked; guarded again");
        HITS.store(0, Ordering::Relaxed);
        protect(at, len);
        ctx.Rip += 1; // the `nop`
        return true;
    }
    let copied = COPIED_AT.load(Ordering::Relaxed);
    if copied != 0 && ctx.Rip == copied as u64 {
        // The story save's data, now in the save system's buffer: guarded, so that what reads it
        // next (what unpacks it) is logged.
        // SAFETY: rbp is the save system's object at this point of the loader.
        let dest = unsafe { *((ctx.Rbp + 0x650) as *const u64) } as usize;
        let len = (ctx.Rdi & 0xffff_ffff) as usize;
        tracing::info!(dest = format_args!("{dest:#x}"), len, "save probe: the loader copied a save's data");
        if len > 0x10000 {
            *LAST.lock().unwrap_or_else(|e| e.into_inner()) = (dest, len);
        }
        protect(dest, len);
        // `mov [rbp+0x758], edi`, done here.
        // SAFETY: the save system's object, as the title's own instruction would write it.
        unsafe { *((ctx.Rbp + 0x758) as *mut u32) = ctx.Rdi as u32 };
        ctx.Rip += 6;
        return true;
    }
    let at = AT.load(Ordering::Relaxed);
    if at == 0 || ctx.Rip != at as u64 {
        return false;
    }
    let n = SEEN.fetch_add(1, Ordering::Relaxed);
    if n < MOST {
        let base = BASE.load(Ordering::Relaxed) as u64;
        let read_u64 = |p: u64| -> u64 {
            let s = hex_at(p, 8);
            u64::from_str_radix(&s.as_bytes().chunks(2).rev().map(|c| std::str::from_utf8(c).unwrap_or("0")).collect::<String>(), 16).unwrap_or(0)
        };
        let ret = read_u64(ctx.Rsp);
        let iv_len = read_u64(ctx.Rsp + 0x28);
        let dir = read_u64(ctx.Rsp + 0x30) & 0xffff_ffff;
        let kind = hex_at(ctx.Rcx + 8, 1);
        tracing::info!(
            n,
            caller = format_args!("+{:#x}", ret.wrapping_sub(base)),
            object = format_args!("{:#x}", ctx.Rcx),
            kind = %kind,
            key_len = ctx.R8,
            key = %hex_at(ctx.Rdx, ctx.R8),
            iv_len,
            iv = %hex_at(ctx.R9, iv_len),
            dir,
            "save probe: the title sets up a cipher"
        );
    }
    // `push rsi`, done here; the title goes on after it.
    ctx.Rsp -= 8;
    // SAFETY: the thread's own stack, one slot below where it stood.
    unsafe { *(ctx.Rsp as *mut u64) = ctx.Rsi };
    ctx.Rip += 1;
    true
}

/// Title memory holding a save's data as it was read, guarded (`PAGE_GUARD`) so that the first code
/// to touch each page is logged ([`guard_hit`]): what reads a save first is what unpacks it.
static GUARDED: std::sync::Mutex<Vec<(usize, usize)>> = std::sync::Mutex::new(Vec::new());
/// Guard hits logged at most.
const MOST_HITS: u32 = 24;
static HITS: AtomicU32 = AtomicU32::new(0);

/// With the probe on: guards the whole pages of `[at, at + len)`, the data of blob `name`.
#[cfg(windows)]
pub fn guard(name: &str, at: usize, len: usize) {
    use windows_sys::Win32::System::Memory::{PAGE_GUARD, PAGE_READWRITE, VirtualProtect};
    if !on() || len == 0 {
        return;
    }
    let first = (at + 0xfff) & !0xfff;
    let end = (at + len) & !0xfff;
    tracing::info!(name, at = format_args!("{at:#x}"), len, "save probe: the title reads a save blob");
    let _ = (first, end, PAGE_GUARD, PAGE_READWRITE);
}

/// Guards the whole pages of `[at, at + len)`.
#[cfg(windows)]
fn protect(at: usize, len: usize) {
    use windows_sys::Win32::System::Memory::{PAGE_GUARD, PAGE_READWRITE, VirtualProtect};
    let first = (at + 0xfff) & !0xfff;
    let end = (at + len) & !0xfff;
    let name = "copied save data";
    if end <= first {
        return;
    }
    let mut old = 0;
    // SAFETY: title memory the save was just copied into, whole pages inside it; the guard only
    // adds a one-time fault on the next touch of each page.
    if unsafe { VirtualProtect(first as *const _, end - first, PAGE_READWRITE | PAGE_GUARD, &mut old) } != 0 {
        GUARDED.lock().unwrap_or_else(|e| e.into_inner()).push((first, end));
        tracing::info!(name, from = format_args!("{first:#x}"), to = format_args!("{end:#x}"), "save probe: guarded");
    }
}

/// For the vectored handler: whether a guard-page fault at `address` is one of ours. Its page has
/// already lost its guard (the system takes it off as it reports the fault), so the access goes on
/// as it was when the handler returns.
pub fn guarded(address: usize) -> bool {
    GUARDED.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|&(a, b)| (a..b).contains(&address))
}

/// Whether another guard hit is to be logged.
pub fn log_hit() -> bool {
    HITS.fetch_add(1, Ordering::Relaxed) < MOST_HITS
}
