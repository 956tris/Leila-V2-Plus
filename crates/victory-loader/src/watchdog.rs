//! The title's hang watchdog (`VICTORY_TITLE_WATCHDOG=0`; on without it).
//!
//! Measured on game_scarlett_master.exe 1.0.2.1 (image offsets): the thread at
//! +0x2215a60 wakes every 1,000 ms; when the main thread's beat (+0x71b6338,
//! petted through +0x71b6331) has not moved it counts down from 30 (`mov ebp,
//! 1Eh` / `dec ebp`) and at 0 calls the abort reporter (+0x23cf620). Both
//! copies of its loop first test a flag at +0x71b6330 (`mov cl, [..]; test cl,
//! 1; je`): while it is set the count goes back to 30 and nothing is checked.
//! On a PC where a frame can take over 30 s (a mission's first load at a few
//! frames a second) that watchdog ends the run; both `je`s become two `nop`s,
//! the flag's path taken always. A true hang then stays a hang (close the
//! window) instead of a crash report.
//!
//! Project Leila, from its patch 0003 on Kelvaroq.

/// A flag test of the watchdog's loop: its offset and its bytes (compared
/// before anything is written).
pub struct Site {
    pub at: usize,
    pub bytes: &'static [u8],
}

/// mov cl, [+0x71b6330] ; test cl, 1 ; je +0x11, in each copy of the loop.
pub const SITES: [Site; 2] = [
    Site { at: 0x2215b50, bytes: &[0x8a, 0x0d, 0xda, 0x07, 0xfa, 0x04, 0xf6, 0xc1, 0x01, 0x74, 0x11] },
    Site { at: 0x2215cf4, bytes: &[0x8a, 0x0d, 0x36, 0x06, 0xfa, 0x04, 0xf6, 0xc1, 0x01, 0x74, 0x11] },
];

/// The flag both sites load.
pub const FLAG: usize = 0x71b6330;

/// `VICTORY_TITLE_WATCHDOG=0`: leave the title's hang watchdog without effect.
pub fn off() -> bool {
    std::env::var_os("VICTORY_TITLE_WATCHDOG").is_some_and(|v| v == "0")
}

/// What goes at a site: its bytes with the `je` made two `nop`s.
pub fn code(site: &Site) -> Vec<u8> {
    let mut c = site.bytes.to_vec();
    let n = c.len();
    c[n - 2..].copy_from_slice(&[0x90, 0x90]);
    c
}

/// Writes every site whose bytes are the expected ones; how many were.
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped and no thread runs its
/// code yet.
#[cfg(windows)]
pub unsafe fn apply(base: usize, size: usize) -> usize {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut done = 0;
    for site in &SITES {
        let offset = format_args!("{:#x}", site.at);
        if site.at.checked_add(site.bytes.len()).is_none_or(|end| end > size) {
            tracing::warn!(site = %offset, "title watchdog: not patched, outside the image");
            continue;
        }
        let at = base + site.at;
        // SAFETY: inside the mapped image (checked above).
        let there = unsafe { std::slice::from_raw_parts(at as *const u8, site.bytes.len()) };
        if there != site.bytes {
            tracing::warn!(site = %offset, "title watchdog: not patched, the title's bytes there are not the ones expected (another build?)");
            continue;
        }
        let code = code(site);
        let mut old = 0;
        // SAFETY: the site's bytes, made writable for this and put back;
        // nothing runs them yet.
        unsafe {
            if VirtualProtect(at as *const _, code.len(), PAGE_EXECUTE_READWRITE, &mut old) == 0 {
                tracing::warn!(site = %offset, "title watchdog: not patched, Windows would not make it writable");
                continue;
            }
            std::ptr::copy_nonoverlapping(code.as_ptr(), at as *mut u8, code.len());
            VirtualProtect(at as *const _, code.len(), old, &mut old);
            FlushInstructionCache(GetCurrentProcess(), at as *const _, code.len());
        }
        tracing::info!(site = %offset, "title watchdog: off (VICTORY_TITLE_WATCHDOG=0)");
        done += 1;
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only the `je` goes; both sites load the same flag.
    #[test]
    fn the_sites_keep_their_load_and_test() {
        for site in &SITES {
            let c = code(site);
            assert_eq!(c.len(), site.bytes.len());
            assert_eq!(c[..9], site.bytes[..9]);
            assert_eq!(site.bytes[9..], [0x74, 0x11]);
            assert_eq!(c[9..], [0x90, 0x90]);
            // rip-relative from the end of the 6-byte mov.
            let flag = site.at as i64 + 6 + i64::from(i32::from_le_bytes(site.bytes[2..6].try_into().unwrap()));
            assert_eq!(flag, FLAG as i64);
        }
    }
}
