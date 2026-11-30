//! Leila: story saves written out as readable JSON as the title loads and writes them
//! (`VICTORY_SAVE_CAPTURE=<folder>`; off unless set).
//!
//! On game_scarlett_master.exe 1.0.2.1 a story save's data ("Save Game Data" of a `SARC00nn`
//! container) is a 0x170-byte `ASAV` header and a body the title runs through a table-driven
//! stream cipher, in place, one call of its chunk step (+0x5644da0: context, input, length,
//! output) over the whole body. Decrypted, the body is one LZ4 block that decodes to a `JSAV`
//! container: a header, a table of blocks, then JSON (`{"CodeSaveBlocks":[...],
//! "ScriptSaveBlocks":[...]}`, keys hashed).
//!
//! The capture puts an `int3` on the chunk step's first byte and on its caller's instruction
//! after it (+0x4d936ca), and does each replaced instruction itself. At the step's start its input
//! is the title's plain body when the title is saving; right after it, its output is the plain
//! body when the title is loading. Either way, if the bytes are an LZ4 block that decodes to
//! `JSAV`, they are copied and decoded on a thread of their own and written to the folder as
//! `load-<seconds>.json` or `save-<seconds>.json`, beside the `JSAV` container as `.jsav`.
//! The title's data is only read.

use std::sync::atomic::{AtomicUsize, Ordering};

/// The stream cipher's chunk step: `push rsi` (`40 56`).
const CHUNK: usize = 0x5644da0;
/// Its caller, right after it: `cmp eax, 0x3f1ba1a4; sete al`.
const CHUNKED: usize = 0x4d936ca;
const CHUNKED_BYTES: [u8; 8] = [0x3d, 0xa4, 0xa1, 0x1b, 0x3f, 0x0f, 0x94, 0xc0];
/// The chunk step's success.
const OK: u32 = 0x3f1b_a1a4;
/// Bodies larger than this are not story saves.
const MOST: u64 = 64 << 20;

static CHUNK_AT: AtomicUsize = AtomicUsize::new(0);
static CHUNKED_AT: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// The chunk step's output and length on this thread, for its return.
    static ARGS: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
}

/// `VICTORY_SAVE_CAPTURE`: the folder the JSON goes to.
pub fn folder() -> Option<std::path::PathBuf> {
    std::env::var_os("VICTORY_SAVE_CAPTURE").filter(|v| !v.is_empty() && v != "0").map(Into::into)
}

/// Sets the two breakpoints if the title's bytes there are the expected ones.
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped and no thread runs its code yet.
#[cfg(windows)]
pub unsafe fn apply(base: usize, size: usize) -> bool {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let points: [(usize, &[u8], &AtomicUsize); 2] =
        [(CHUNK, &[0x40, 0x56], &CHUNK_AT), (CHUNKED, &CHUNKED_BYTES, &CHUNKED_AT)];
    for (off, want, _) in points {
        if off + want.len() > size {
            return false;
        }
        // SAFETY: inside the mapped image (checked above).
        if unsafe { std::slice::from_raw_parts((base + off) as *const u8, want.len()) } != want {
            tracing::warn!("save capture: the title's bytes at {off:#x} are not the ones expected (another build?); off");
            return false;
        }
    }
    for (off, _, slot) in points {
        let p = base + off;
        let mut old = 0;
        // SAFETY: one byte of the image made writable and put back; nothing runs it yet.
        unsafe {
            if VirtualProtect(p as *const _, 1, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
                return false;
            }
            *(p as *mut u8) = 0xcc;
            VirtualProtect(p as *const _, 1, old, &mut old);
            FlushInstructionCache(GetCurrentProcess(), p as *const _, 1);
        }
        slot.store(p, Ordering::Relaxed);
    }
    true
}

/// For the vectored handler: whether `ctx` stopped at one of the capture's breakpoints; if so the
/// replaced instruction is done and the title goes on.
#[cfg(windows)]
pub fn hit(ctx: &mut windows_sys::Win32::System::Diagnostics::Debug::CONTEXT) -> bool {
    let chunk = CHUNK_AT.load(Ordering::Relaxed);
    if chunk != 0 && ctx.Rip == chunk as u64 {
        // (context, input, length, output): the input as it goes in is plain when saving.
        ARGS.with(|a| a.set((ctx.R9, ctx.R8)));
        take(ctx.Rdx, ctx.R8, "save");
        // `push rsi`, done here.
        ctx.Rsp -= 8;
        // SAFETY: the thread's own stack, one slot below where it stood.
        unsafe { *(ctx.Rsp as *mut u64) = ctx.Rsi };
        ctx.Rip += 2;
        return true;
    }
    let chunked = CHUNKED_AT.load(Ordering::Relaxed);
    if chunked != 0 && ctx.Rip == chunked as u64 {
        let ok = ctx.Rax as u32 == OK;
        if ok {
            let (output, len) = ARGS.with(|a| a.get());
            take(output, len, "load");
        }
        // `cmp eax, 0x3f1ba1a4; sete al`, done here.
        ctx.Rax = (ctx.Rax & !0xff) | u64::from(ok);
        ctx.Rip += CHUNKED_BYTES.len() as u64;
        return true;
    }
    false
}

/// If `[p, p + len)` is a plain story save body, a copy of it is decoded and written out on a
/// thread of its own.
fn take(p: u64, len: u64, kind: &'static str) {
    if p == 0 || !(16..=MOST).contains(&len) {
        return;
    }
    let Some(dir) = folder() else { return };
    let mut body = vec![0u8; len as usize];
    if !read(p, &mut body) || !starts_jsav(&body) {
        return;
    }
    let _ = std::thread::Builder::new().name("leila-save".into()).spawn(move || write(&dir, kind, &body));
}

/// Reads our own process's memory through the system, which fails instead of faulting.
fn read(p: u64, out: &mut [u8]) -> bool {
    let mut got = 0usize;
    // SAFETY: a read of our own process into a buffer of that size.
    let ok = unsafe {
        windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory(
            windows_sys::Win32::System::Threading::GetCurrentProcess(),
            p as *const _,
            out.as_mut_ptr().cast(),
            out.len(),
            &mut got,
        )
    } != 0;
    ok && got == out.len()
}

/// Whether the first bytes of `body` decode as LZ4 to `JSAV`.
fn starts_jsav(body: &[u8]) -> bool {
    lz4_block(body, 16).is_some_and(|out| out.starts_with(b"JSAV"))
}

/// An LZ4 block decoded, up to `limit` bytes of output; `None` if it is not one. A block whose
/// last sequence runs past the input ends there (the title's body ends that way).
pub fn lz4_block(src: &[u8], limit: usize) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0usize;
    let byte = |i: &mut usize| -> Option<u8> {
        let b = *src.get(*i)?;
        *i += 1;
        Some(b)
    };
    while i < src.len() && out.len() < limit {
        let token = byte(&mut i)?;
        let mut lit = usize::from(token >> 4);
        if lit == 15 {
            loop {
                let Some(b) = byte(&mut i) else { return Some(out) };
                lit += usize::from(b);
                if b != 255 {
                    break;
                }
            }
        }
        let end = (i + lit).min(src.len());
        out.extend_from_slice(&src[i..end]);
        i = end;
        if i + 2 > src.len() {
            break;
        }
        let off = usize::from(src[i]) | usize::from(src[i + 1]) << 8;
        i += 2;
        if off == 0 || off > out.len() {
            return None;
        }
        let mut len = usize::from(token & 15) + 4;
        if token & 15 == 15 {
            loop {
                let Some(b) = byte(&mut i) else { return Some(out) };
                len += usize::from(b);
                if b != 255 {
                    break;
                }
            }
        }
        for _ in 0..len {
            let b = out[out.len() - off];
            out.push(b);
        }
    }
    Some(out)
}

/// Decodes `body` and writes the `JSAV` container and its JSON to `dir`.
fn write(dir: &std::path::Path, kind: &str, body: &[u8]) {
    let Some(jsav) = lz4_block(body, 64 << 20) else { return };
    let start = jsav.windows(2).position(|w| w == b"{\"").unwrap_or(0);
    let mut json = &jsav[start..];
    while let [rest @ .., 0] = json {
        json = rest;
    }
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let _ = std::fs::write(dir.join(format!("{kind}-{stamp}.jsav")), &jsav);
    let _ = std::fs::write(dir.join(format!("{kind}-{stamp}.json")), json);
    tracing::info!(kind, bytes = json.len(), dir = %dir.display(), "a story save written out as JSON (VICTORY_SAVE_CAPTURE)");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Literals, then a match that repeats them; a block cut in its last sequence ends there.
    #[test]
    fn lz4_blocks_decode() {
        // "JSAV" as literals, then 8 bytes copied from 4 back: "JSAVJSAVJSAV".
        let block = [0x44, b'J', b'S', b'A', b'V', 4, 0];
        assert_eq!(lz4_block(&block, 100).unwrap(), b"JSAVJSAVJSAV");
        assert!(starts_jsav(&block));
        // An offset before the start is not a block.
        assert!(lz4_block(&[0x10, b'x', 9, 0], 100).is_none());
    }
}
