//! Leila's mod menu: where the title's own code for its actions is, and the hook that runs them once a
//! frame on the title's own thread. Off unless the menu is on (`VICTORY_LEILA_MENU=1`).
//!
//! The title has a cheat system of its own: a function reads the pad once a frame (a step of the title's
//! update graph), and a typed cheat is run through a table of sixteen handlers that take no argument. That
//! function is where the menu's work is done: its one call site becomes a call of ours, which calls it and
//! then hands the title's own deferred-call queue (the one its cheats go through) the work the menu asked
//! for. So an action runs where the title runs its own cheats, never on a thread of ours.
//!
//! Every place is named by a short pattern of its bytes (`??`: any byte) that must be in the image's code
//! exactly once, never by an address; on game_scarlett_master.exe 1.0.2.1 all eleven are.
#![cfg_attr(not(windows), allow(dead_code))]

/// `IMAGE_SCN_MEM_EXECUTE`.
const SCN_MEM_EXECUTE: u32 = 0x2000_0000;

/// `VICTORY_LEILA_MENU=1`: the menu and its actions are there.
pub fn wanted() -> bool {
    std::env::var_os("VICTORY_LEILA_MENU").is_some_and(|v| v == "1")
}

/// A byte pattern: each byte fixed or any (`??`).
struct Pattern(Vec<Option<u8>>);

impl Pattern {
    fn parse(text: &str) -> Option<Pattern> {
        let bytes: Option<Vec<Option<u8>>> = text
            .split_ascii_whitespace()
            .map(|t| if t == "??" { Some(None) } else { u8::from_str_radix(t, 16).ok().map(Some) })
            .collect();
        bytes.filter(|b| !b.is_empty()).map(Pattern)
    }

    /// The offsets in `bytes` where it is, `most` of them at most.
    fn find(&self, bytes: &[u8], most: usize) -> Vec<usize> {
        let p = &self.0;
        let Some(first) = p.iter().position(Option::is_some) else { return Vec::new() };
        let lead = p[first].unwrap_or(0);
        let mut out = Vec::new();
        if bytes.len() < p.len() {
            return out;
        }
        let mut i = first;
        while i + p.len() - first <= bytes.len() {
            match bytes[i..bytes.len() - (p.len() - first) + 1].iter().position(|&b| b == lead) {
                Some(k) => i += k,
                None => break,
            }
            let at = i - first;
            if p.iter().enumerate().all(|(j, b)| b.is_none_or(|b| bytes[at + j] == b)) {
                out.push(at);
                if out.len() >= most {
                    break;
                }
            }
            i += 1;
        }
        out
    }
}

/// What the actions need of the title, each an offset in its image (or a number read from its code).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Site {
    /// The `call` (its first byte) of the cheat input function, in the update step that wraps it.
    HookCall,
    /// The cheat input function: reads the pad, once a frame.
    CheatsUpdate,
    /// The title's deferred call: `(queue, closure)`; runs the closure now, or at the queue's next point of
    /// rest when the thread is inside a parallel update.
    Defer,
    /// Runs cheat `*index`: `(index: *const u32)`, through the table.
    CheatDispatch,
    /// The table of the sixteen cheat handlers (functions without arguments).
    CheatTable,
    /// The global that holds the player's ped.
    PlayerPed,
    /// Sets a ped's wanted level: `(ped, level, bool, bool, bool)`; level 0 clears it.
    WantedSet,
    /// The wanted state of an entity: `(entity id) -> pointer or null`.
    WantedGet,
    /// Number: where the level is in the wanted state.
    WantedLevelAt,
    /// Sets the time of day: `(hour, minute, second)`.
    ClockSet,
    /// The clock's time: hour, minute, second, millisecond (four `i32`).
    ClockTime,
    /// The byte that stops the clock.
    ClockPaused,
    /// Forces a weather type now: `(type index, flags)`.
    WeatherForce,
    /// Lets the weather run again: `()`.
    WeatherClear,
    /// The weather state; its first `u32` is the number of types.
    Weather,
    /// The weather's previous, next and forced type index (`u32` each; forced is -1 when none).
    WeatherPrev,
    WeatherNext,
    WeatherForced,
    /// The global that points at the weather types ([`WEATHER_TYPE_STRIDE`] bytes each, the name's hash first).
    WeatherTypes,
    /// The global that holds the vehicle the player is in, null on foot. Read from the code, not yet seen in
    /// the running title: its one setter is called with a vehicle from a large function, with null where a ped
    /// that is the player is taken out of a vehicle, and with what the title's own "the vehicle this ped is in"
    /// gives when the player's ped is set.
    PlayerVehicle,
}

/// How many [`Site`]s there are.
pub const SITES: usize = Site::PlayerVehicle as usize + 1;

/// The queue the title's own cheats are deferred to (`mov ecx, 4` in the pattern of [`Site::Defer`], whose
/// stores are the closure's four words).
pub const CHEAT_QUEUE: u32 = 4;
/// The cheat table's entries: 0 to 15 (the dispatcher does not check).
pub const CHEATS: u32 = 16;
/// Where an entity keeps its id (`mov ebx, [rsi + 9Ch]` in the pattern of [`Site::WantedSet`]).
pub const ENTITY_ID_AT: usize = 0x9c;
/// Where an entity keeps its position (`vmovaps xmm0, [rax + 70h]` in the pattern of [`Site::PlayerPed`]): the
/// fourth row of a 4x4 matrix at 40h, whose second row (50h) is the forward axis the title's vehicle cheats use.
pub const ENTITY_POSITION_AT: usize = 0x70;
pub const ENTITY_FORWARD_AT: usize = 0x50;
/// The size of a weather type and where its name's hash is (`imul rax, rax, 38h; mov eax, [rcx + rax]` in the
/// pattern of [`Site::WeatherTypes`]).
pub const WEATHER_TYPE_STRIDE: usize = 0x38;

/// What a place gives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Take {
    /// The address this many bytes into the pattern.
    At(usize),
    /// The address this many bytes before the pattern: the start of the function the pattern lies in, which
    /// must be at a multiple of 16 as the title's functions are.
    Back(usize),
    /// What a 32-bit displacement at `at` points to, counted from `next` (offsets in the pattern).
    Rel { at: usize, next: usize },
    /// The 32-bit number at this offset in the pattern.
    Number(usize),
}

/// A place in the title's code and what is read there.
struct Place {
    what: &'static str,
    pattern: &'static str,
    takes: &'static [(Site, Take)],
}

/// The places. The comments read the patterns, which are no longer than they must be to be in the code once
/// and to hold what is taken.
const PLACES: &[Place] = &[
    Place {
        what: "the update step that reads the cheat buttons",
        // sub rsp, 28h; call +7 (the function right after); mov al, 1; add rsp, 28h; ret;
        // push rsi; push rdi; push rbx; sub rsp, 30h; mov esi, [...
        pattern: "48 83 EC 28 E8 07 00 00 00 B0 01 48 83 C4 28 C3 56 57 53 48 83 EC 30 8B 35",
        takes: &[(Site::HookCall, Take::At(4)), (Site::CheatsUpdate, Take::At(16))],
    },
    Place {
        what: "the deferred call of a typed cheat",
        // mov ecx, 4; lea r9, [copy]; mov byte [x], 1; mov [rdx], rax; mov [rdx + 8], r8; lea r8, [nothing];
        // mov [rdx + 10h], r9; mov dword [rax], 0; mov [rdx + 18h], r8; call defer
        pattern: "B9 04 00 00 00 4C 8D 0D ?? ?? ?? ?? C6 05 ?? ?? ?? ?? 01 48 89 02 4C 89 42 08 4C 8D 05 ?? ?? ?? ?? \
                  4C 89 4A 10 C7 00 00 00 00 00 4C 89 42 18 E8 ?? ?? ?? ??",
        takes: &[(Site::Defer, Take::Rel { at: 48, next: 52 })],
    },
    Place {
        what: "the cheat dispatcher",
        // mov eax, [rcx]; lea rcx, [rax - 10h]; cmp rcx, 3; jae +0Ch; lea rcx, [toggles]; xor byte [rax + rcx], 1;
        // ret; lea rcx, [table]; jmp [rcx + rax * 8]
        pattern: "8B 01 48 8D 48 F0 48 83 F9 03 73 0C 48 8D 0D ?? ?? ?? ?? 80 34 08 01 C3 48 8D 0D ?? ?? ?? ?? 48 FF 24 C1",
        takes: &[(Site::CheatDispatch, Take::At(0)), (Site::CheatTable, Take::Rel { at: 27, next: 31 })],
    },
    Place {
        what: "the function that gives the player's position",
        // sub rsp, 38h; mov rax, [player]; mov rdx, rcx; test rax, rax; je +1Bh; vmovaps xmm0, [rax + 70h]
        pattern: "48 83 EC 38 48 8B 05 ?? ?? ?? ?? 48 89 CA 48 85 C0 74 1B C5 F8 28 40 70",
        takes: &[(Site::PlayerPed, Take::Rel { at: 7, next: 11 })],
    },
    Place {
        what: "the function that sets a ped's wanted level",
        // 39 bytes into it: mov ebx, [rsi + 9Ch]; mov bpl, [rsp + n]; mov edi, edx; mov r15d, r8d; mov r13d, r9d;
        // mov ecx, ebx; call (wanted state); test rax, rax; je; mov r12d, [rax + level]
        pattern: "8B 9E 9C 00 00 00 40 8A AC 24 ?? ?? ?? ?? 89 D7 45 89 C7 45 89 CD 89 D9 E8 ?? ?? ?? ?? 48 85 C0 \
                  0F 84 ?? ?? ?? ?? 44 8B A0 ?? ?? 00 00",
        takes: &[
            (Site::WantedSet, Take::Back(39)),
            (Site::WantedGet, Take::Rel { at: 25, next: 29 }),
            (Site::WantedLevelAt, Take::Number(41)),
        ],
    },
    Place {
        what: "the function that sets the time of day",
        // push rsi, rdi, rbx; sub rsp, 50h; vmovups ymm0, [clock]; mov r9d, r8d; mov r8d, edx; mov edx, ecx;
        // lea rsi, [rsp + 30h]; lea rcx, [clock's time]; lea rdi, [...
        pattern: "56 57 53 48 83 EC 50 C5 FC 10 05 ?? ?? ?? ?? 45 89 C1 41 89 D0 89 CA 48 8D 74 24 30 48 8D 0D ?? ?? ?? ?? 48 8D 3D",
        takes: &[(Site::ClockSet, Take::At(0)), (Site::ClockTime, Take::Rel { at: 31, next: 35 })],
    },
    Place {
        what: "the function that gives the length of a game minute",
        // cmp byte [paused], 0; mov eax, [ms a minute]; jne; vmovss xmm0, [x]; vxorps xmm1, xmm1, xmm1;
        // xor ecx, ecx; vmulss
        pattern: "80 3D ?? ?? ?? ?? 00 8B 05 ?? ?? ?? ?? 75 ?? C5 FA 10 05 ?? ?? ?? ?? C5 F0 57 C9 31 C9 C5 FA 59",
        takes: &[(Site::ClockPaused, Take::Rel { at: 2, next: 7 })],
    },
    Place {
        what: "the function that forces a weather type",
        // push rsi, rdi; sub rsp, 28h; cmp [types], ecx; jbe; mov esi, edx; mov edi, ecx; call; mov edx, esi;
        // mov ecx, edi; mov dword [x], 0; and edx, 2; shr edx, 1; call; (12 bytes); mov [previous], edi;
        // mov [next], edi; mov [forced], edi
        pattern: "56 57 48 83 EC 28 39 0D ?? ?? ?? ?? 76 ?? 89 D6 89 CF E8 ?? ?? ?? ?? 89 F2 89 F9 C7 05 ?? ?? ?? ?? \
                  00 00 00 00 83 E2 02 D1 EA E8 ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? ?? \
                  89 3D ?? ?? ?? ?? 89 3D ?? ?? ?? ?? 89 3D ?? ?? ?? ??",
        takes: &[
            (Site::WeatherForce, Take::At(0)),
            (Site::Weather, Take::Rel { at: 8, next: 12 }),
            (Site::WeatherPrev, Take::Rel { at: 61, next: 65 }),
            (Site::WeatherNext, Take::Rel { at: 67, next: 71 }),
            (Site::WeatherForced, Take::Rel { at: 73, next: 77 }),
        ],
    },
    Place {
        what: "the function that lets the weather run again",
        // sub rsp, 28h; vxorps xmm1, xmm1, xmm1; mov ecx, -1; mov r8b, 1; mov dword [forced], -1; call
        pattern: "48 83 EC 28 C5 F0 57 C9 B9 FF FF FF FF 41 B0 01 C7 05 ?? ?? ?? ?? FF FF FF FF E8",
        takes: &[(Site::WeatherClear, Take::At(0))],
    },
    Place {
        what: "a read of the current weather type's name",
        // mov rcx, [types]; lea rdx, [rsp + n]; mov r8w, 8000h; vucomiss xmm0, [half]; seta al; add rsi, imm;
        // mov eax, [rdi + rax * 4 + n]; imul rax, rax, 38h; mov eax, [rcx + rax]
        pattern: "48 8B 0D ?? ?? ?? ?? 48 8D 54 24 ?? 66 41 B8 00 80 C5 F8 2E 05 ?? ?? ?? ?? 0F 97 C0 48 81 C6 ?? ?? ?? ?? \
                  8B 84 87 ?? ?? 00 00 48 6B C0 38 8B 04 01",
        takes: &[(Site::WeatherTypes, Take::Rel { at: 3, next: 7 })],
    },
    Place {
        what: "the function that records the vehicle the player is in",
        // push rsi, rdi; sub rsp, 38h; mov rsi, rcx; lea rcx, [player's vehicle]; mov rdx, rsi; call (set the
        // reference); test rsi, rsi; je; mov rcx, rsi; call; test al, al; jne
        pattern: "56 57 48 83 EC 38 48 89 CE 48 8D 0D ?? ?? ?? ?? 48 89 F2 E8 ?? ?? ?? ?? 48 85 F6 0F 84 ?? ?? ?? ?? \
                  48 89 F1 E8 ?? ?? ?? ?? 84 C0 0F 85",
        takes: &[(Site::PlayerVehicle, Take::Rel { at: 12, next: 16 })],
    },
];

/// What was found: each [`Site`]'s offset in the image (or its number), `None` for what this executable does
/// not have.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sites {
    found: [Option<usize>; SITES],
    /// The places that were not found, or were found more than once, as text for the log.
    pub missing: Vec<String>,
}

impl Sites {
    /// The site's offset in the image, or its number.
    pub fn get(&self, site: Site) -> Option<usize> {
        self.found[site as usize]
    }

    /// How many of the [`SITES`] were found.
    pub fn count(&self) -> usize {
        self.found.iter().flatten().count()
    }

    /// Whether every one of `sites` was found.
    pub fn has(&self, sites: &[Site]) -> bool {
        sites.iter().all(|s| self.get(*s).is_some())
    }
}

/// Where the pattern is in `code` (offset in the image, bytes), if it is there exactly once.
fn once(pattern: &Pattern, code: &[(usize, &[u8])]) -> Result<(usize, usize), &'static str> {
    let mut found = None;
    for (section, &(start, bytes)) in code.iter().enumerate() {
        for offset in pattern.find(bytes, 2) {
            if found.is_some() {
                return Err("is there more than once");
            }
            found = Some((section, start + offset));
        }
    }
    found.ok_or("is not there")
}

/// The sites of an image whose executable sections are `code` (offset in the image, bytes) and whose size is
/// `image_size`. A place that is missing, there twice, or that points outside the image leaves its sites `None`
/// and a line in [`Sites::missing`].
pub fn resolve(code: &[(usize, &[u8])], image_size: usize) -> Sites {
    resolve_some(code, image_size, None)
}

/// [`resolve`] for the places that give one of `wanted` only (all of them with `None`): each place is a pass
/// over the image's code, and whoever needs two sites need not pay for all.
pub fn resolve_some(code: &[(usize, &[u8])], image_size: usize, wanted: Option<&[Site]>) -> Sites {
    let mut sites = Sites::default();
    for place in PLACES {
        if wanted.is_some_and(|wanted| !place.takes.iter().any(|(site, _)| wanted.contains(site))) {
            continue;
        }
        let Some(pattern) = Pattern::parse(place.pattern) else {
            sites.missing.push(format!("{}: its pattern does not read", place.what));
            continue;
        };
        let (section, at) = match once(&pattern, code) {
            Ok(found) => found,
            Err(why) => {
                sites.missing.push(format!("{}: its code {why} in this executable", place.what));
                continue;
            }
        };
        let (start, bytes) = code[section];
        let here = &bytes[at - start..];
        let u32_at = |offset: usize| -> Option<u32> {
            Some(u32::from_le_bytes(here.get(offset..offset + 4)?.try_into().ok()?))
        };
        let taken: Option<Vec<(Site, usize)>> = place
            .takes
            .iter()
            .map(|&(site, take)| {
                let value = match take {
                    Take::At(offset) => at + offset,
                    Take::Back(offset) => at.checked_sub(offset).filter(|start| start.is_multiple_of(16))?,
                    Take::Rel { at: disp, next } => {
                        let target = (at + next) as i64 + i64::from(u32_at(disp)? as i32);
                        usize::try_from(target).ok().filter(|t| *t > 0 && *t < image_size)?
                    }
                    Take::Number(offset) => u32_at(offset)? as usize,
                };
                Some((site, value))
            })
            .collect();
        match taken {
            Some(taken) => taken.into_iter().for_each(|(site, value)| sites.found[site as usize] = Some(value)),
            None => sites.missing.push(format!("{}: it does not lead where it should", place.what)),
        }
    }
    sites
}

/// The sites (those of `wanted`, or all with `None`) of the image mapped at `base`. Reads the image's code and
/// changes nothing.
///
/// # Safety
/// `base` is the mapped image `info` describes, and nothing writes its code meanwhile (none of it runs yet).
pub unsafe fn find(base: usize, info: &victory_pe::ImageInfo, wanted: Option<&[Site]>) -> Sites {
    let code: Vec<(usize, &[u8])> = info
        .sections
        .iter()
        .filter(|s| s.characteristics & SCN_MEM_EXECUTE != 0)
        .filter(|s| u64::from(s.rva) + u64::from(s.virtual_size) <= u64::from(info.size_of_image))
        .map(|s| {
            let (start, len) = (s.rva as usize, s.virtual_size as usize);
            // SAFETY: a section of the mapped image, readable, which nothing writes now.
            (start, unsafe { std::slice::from_raw_parts((base + start) as *const u8, len) })
        })
        .collect();
    resolve_some(&code, info.size_of_image as usize, wanted)
}

/// `jmp [rip + 0]` and the address it jumps to: 14 bytes of code that reach anywhere.
fn far_jump(to: usize) -> [u8; 14] {
    let mut code = [0xFF, 0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    code[6..].copy_from_slice(&(to as u64).to_le_bytes());
    code
}

/// The 32-bit distance of a `call` at `call` (its first byte) to `to`, if it reaches.
fn call_distance(call: usize, to: usize) -> Option<[u8; 4]> {
    i32::try_from(to as i64 - (call as i64 + 5)).ok().map(i32::to_le_bytes)
}

/// Finds the sites in the image mapped at `base` and makes the title's call of its cheat input function a
/// call of `hook` (a function without arguments in the title's calling convention, which calls
/// [`Site::CheatsUpdate`] itself). `Err` says why nothing was changed.
///
/// # Safety
/// `base` is the mapped image `info` describes, no title code runs yet, and `hook` stays valid.
#[cfg(windows)]
pub unsafe fn install(base: usize, info: &victory_pe::ImageInfo, hook: usize) -> (Sites, Result<(), String>) {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: forwarded from this function's contract.
    let sites = unsafe { find(base, info, None) };
    let (Some(call), Some(_), Some(_)) =
        (sites.get(Site::HookCall), sites.get(Site::CheatsUpdate), sites.get(Site::Defer))
    else {
        return (sites, Err("the title's cheat update or its deferred call was not found".into()));
    };
    let Some(stub) = crate::console_insn::near(base + call) else {
        return (sites, Err("no free memory near the title's code for the hook".into()));
    };
    let Some(distance) = call_distance(base + call, stub) else {
        return (sites, Err("the hook's code is out of reach of the call".into()));
    };
    // SAFETY: `stub` is fresh writable memory of ours.
    unsafe { std::ptr::copy_nonoverlapping(far_jump(hook).as_ptr(), stub as *mut u8, 14) };
    let at = base + call + 1;
    // SAFETY: inside the image's code, which nothing runs yet.
    let there = unsafe { std::slice::from_raw_parts(at as *const u8, 4) };
    if there != [0x07, 0, 0, 0] {
        return (sites, Err("the cheat update's call is not the one expected".into()));
    }
    let mut old = 0;
    // SAFETY: four bytes of the image made writable and put back; nothing runs them yet.
    unsafe {
        if VirtualProtect(at as *const _, 4, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return (sites, Err("the call could not be made writable".into()));
        }
        std::ptr::copy_nonoverlapping(distance.as_ptr(), at as *mut u8, 4);
        VirtualProtect(at as *const _, 4, old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), at as *const _, 4);
    }
    (sites, Ok(()))
}

/// What Leila's menu asks the title's thread to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// The title's own health and armour cheat.
    Heal,
    /// Wanted level up or down by one; 0 clears it.
    WantedUp,
    WantedDown,
    ClearWanted,
    /// Kept at 0 while on.
    NeverWanted(bool),
    /// One of the title's nine vehicle cheats (0 to 8), in front of the player.
    Vehicle(u32),
    /// The time of day an hour on or back.
    HourForward,
    HourBack,
    /// The clock stopped or running.
    ClockPaused(bool),
    /// The next weather type of the title's table, kept until let go.
    WeatherNext,
    WeatherFree,
    /// The wanted level set to this (0 to 5).
    SetWanted(i32),
    /// The time of day set to this hour and minute.
    SetTime(i32, i32),
    /// The weather type of this name ([`WEATHER_NAMES`]), kept until let go.
    Weather(usize),
    /// The weather kept as it is now.
    WeatherFreeze,
    /// Where the player stands, kept for [`Action::TeleportSaved`].
    SavePosition,
    /// The player put back where [`Action::SavePosition`] was asked (written for some frames).
    TeleportSaved,
    /// The player put this many metres ahead.
    TeleportForward(i32),
}

/// The weather names the menu offers, as the title's table holds their hashes (GTA's names).
pub const WEATHER_NAMES: [&str; 9] = ["EXTRASUNNY", "CLEAR", "CLOUDS", "OVERCAST", "FOGGY", "RAIN", "THUNDER", "SMOG", "WINDY"];

/// Jenkins one-at-a-time of the lower-cased name: the title's hash of names.
pub fn joaat(name: &str) -> u32 {
    let mut h = 0u32;
    for c in name.to_ascii_lowercase().bytes() {
        h = h.wrapping_add(u32::from(c));
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h.wrapping_add(h << 15)
}

/// What the menu shows of the game, read on the game's thread about twice a second.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Info {
    pub position: Option<[f32; 3]>,
    pub clock: Option<(i32, i32)>,
    pub weather: Option<String>,
    pub wanted: Option<i32>,
}

/// The title's deferred call takes four words: what the function is given, the function, how its
/// argument is copied into the queue and how the copy is dropped.
#[repr(C)]
struct Closure {
    data: *mut u32,
    call: unsafe extern "win64" fn(*mut u32),
    copy: unsafe extern "win64" fn(*mut u32, *const u32),
    drop: unsafe extern "win64" fn(*mut u32),
}

/// The title's functions, each at the address its pattern gave.
struct Game {
    base: usize,
    size: usize,
    sites: Sites,
    cheats_update: unsafe extern "win64" fn(),
    defer: unsafe extern "win64" fn(u32, *const Closure),
}

static GAME: std::sync::OnceLock<Game> = std::sync::OnceLock::new();
static QUEUE: std::sync::Mutex<std::collections::VecDeque<Action>> = std::sync::Mutex::new(std::collections::VecDeque::new());
static FRAMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static BROKEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static NEVER_WANTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static LAST: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
static TICKET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static INFO: std::sync::Mutex<Option<Info>> = std::sync::Mutex::new(None);
static SAVED: std::sync::Mutex<Option<[f32; 3]>> = std::sync::Mutex::new(None);
/// A position written over the player's for this many more frames.
static WARP: std::sync::Mutex<Option<([f32; 3], u32)>> = std::sync::Mutex::new(None);
/// Frames a teleport's position is written for.
const WARP_FRAMES: u32 = 20;

const CHEAT_HEALTH: u32 = 2;
const CHEAT_VEHICLES: u32 = 7;

/// The models of the game's nine vehicle cheats (7 to 15), as their handlers ask for them.
const VEHICLE_MODELS: [u64; 9] = [
    0x1d27_91ce_e56c_976b,
    0x3b9b_283a_5603_d341,
    0x4e86_41a5_68ee_2d15,
    0x71c4_65a1_4056_5342,
    0xc39f_87f8_ecbd_a3fb,
    0x1d27_91ce_e56c_976b,
    0x76e8_a9ba_e0c0_7d92,
    0x53b4_cee6_bf57_a0ac,
    0x10d3_23d5_55ac_74db,
];

/// The game's functions a vehicle cheat uses to have its model loaded, on game_scarlett_master.exe
/// 1.0.2.1, with their first bytes (checked before use): a model's index by its name's hash, a request
/// that loads it (a handle), whether that request's model is loaded, and the request let go. A vehicle
/// cheat asks for its model and lets the request go at once when the model is not loaded yet, so on a
/// PC, where models stream in slower than on the console, it spawned nothing; the menu holds its own
/// request until the model is in and runs the cheat then.
const MODEL_LOOKUP: (usize, [u8; 7]) = (0x00b_f810, [0x56, 0x57, 0x55, 0x53, 0x48, 0x85, 0xc9]);
const MODEL_REQUEST: (usize, [u8; 9]) = (0x3b2_5440, [0x56, 0x48, 0x83, 0xec, 0x60, 0x89, 0x54, 0x24, 0x48]);
const MODEL_LOADED: (usize, [u8; 8]) = (0x51e_7ff0, [0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x89, 0xce]);
const MODEL_RELEASE: (usize, [u8; 8]) = (0x52d_56f0, [0x56, 0x48, 0x83, 0xec, 0x20, 0x0f, 0xb7, 0x01]);
/// Frames a vehicle's model is waited for (about ten seconds).
const VEHICLE_WAIT: u32 = 300;

/// A vehicle asked for whose model is loading: the cheat, the request's handle, frames left.
static LOADING: std::sync::Mutex<Option<(u32, [u8; 16], u32)>> = std::sync::Mutex::new(None);

/// Bytes of our own process, read through the system, which fails instead of faulting.
#[cfg(windows)]
fn read(address: usize, out: &mut [u8]) -> bool {
    let mut got = 0usize;
    // SAFETY: a read of our own process into a buffer of that size.
    let ok = unsafe {
        windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory(
            windows_sys::Win32::System::Threading::GetCurrentProcess(),
            address as *const _,
            out.as_mut_ptr().cast(),
            out.len(),
            &mut got,
        )
    } != 0;
    ok && got == out.len()
}

#[cfg(windows)]
fn read_u32(address: usize) -> Option<u32> {
    let mut b = [0u8; 4];
    read(address, &mut b).then(|| u32::from_le_bytes(b))
}

#[cfg(windows)]
fn read_u64(address: usize) -> Option<u64> {
    let mut b = [0u8; 8];
    read(address, &mut b).then(|| u64::from_le_bytes(b))
}

#[cfg(windows)]
impl Game {
    fn at(&self, site: Site) -> Option<usize> {
        self.sites.get(site).map(|rva| self.base + rva)
    }

    /// The player's ped, when there is one.
    fn ped(&self) -> Option<usize> {
        let ped = read_u64(self.at(Site::PlayerPed)?)? as usize;
        (ped > 0x10000).then_some(ped)
    }

    /// Hour, minute, second.
    fn clock(&self) -> Option<(i32, i32, i32)> {
        let at = self.at(Site::ClockTime)?;
        let n = |i: usize| read_u32(at + i * 4).map(|v| v as i32);
        let (h, m, s) = (n(0)?, n(1)?, n(2)?);
        ((0..24).contains(&h) && (0..60).contains(&m) && (0..60).contains(&s)).then_some((h, m, s))
    }

    /// Three floats at `address`, when they are a place in a world.
    fn vector(address: usize) -> Option<[f32; 3]> {
        let v = [0, 1, 2].map(|i| read_u32(address + i * 4).map(f32::from_bits));
        let v = [v[0]?, v[1]?, v[2]?];
        v.iter().all(|c| c.is_finite() && c.abs() < 1.0e6).then_some(v)
    }

    fn position(&self) -> Option<[f32; 3]> {
        Self::vector(self.ped()? + ENTITY_POSITION_AT)
    }

    fn forward(&self) -> Option<[f32; 3]> {
        Self::vector(self.ped()? + ENTITY_FORWARD_AT)
    }

    /// The hashes of the weather types' names, in the title's order.
    fn weather_hashes(&self) -> Option<Vec<u32>> {
        let count = read_u32(self.at(Site::Weather)?)? as usize;
        let types = read_u64(self.at(Site::WeatherTypes)?)? as usize;
        if count == 0 || count > 256 || types < 0x10000 {
            return None;
        }
        (0..count).map(|i| read_u32(types + i * WEATHER_TYPE_STRIDE)).collect()
    }

    /// The weather type of index `index`, forced.
    ///
    /// # Safety
    /// On the title's thread, from the deferred call.
    unsafe fn force_weather(&self, index: u32) -> Result<String, String> {
        let force = self.at(Site::WeatherForce).ok_or("not found in this game build")?;
        // SAFETY: the address of the title's function, found by its pattern.
        let force: unsafe extern "win64" fn(u32, u32) = unsafe { std::mem::transmute(force) };
        // SAFETY: the title's own function, with a type index below its count and no flag.
        unsafe { force(index, 0) };
        Ok("weather set".into())
    }

    /// What the menu shows, read now.
    ///
    /// # Safety
    /// On the title's thread, from the deferred call.
    unsafe fn info(&self) -> Info {
        let weather = (|| {
            let hashes = self.weather_hashes()?;
            let next = read_u32(self.at(Site::WeatherNext)?)? as usize;
            let h = *hashes.get(next)?;
            Some(WEATHER_NAMES.iter().find(|n| joaat(n) == h).map_or_else(|| format!("type {}", next + 1), |n| (*n).to_owned()))
        })();
        Info {
            position: self.position(),
            clock: self.clock().map(|(h, m, _)| (h, m)),
            weather,
            // SAFETY: forwarded from this function's contract.
            wanted: self.ped().and_then(|ped| unsafe { self.wanted_level(ped) }),
        }
    }

    /// The number of weather types and the next one.
    fn weather(&self) -> Option<(u32, u32)> {
        let count = read_u32(self.at(Site::Weather)?)?;
        let next = read_u32(self.at(Site::WeatherNext)?)?;
        (1..=256).contains(&count).then_some((count, next))
    }

    /// # Safety
    /// On the title's thread, from the deferred call.
    unsafe fn wanted_level(&self, ped: usize) -> Option<i32> {
        // SAFETY: the address of the title's function, found by its pattern.
        let get: unsafe extern "win64" fn(u32) -> usize = unsafe { std::mem::transmute(self.at(Site::WantedGet)?) };
        let id = read_u32(ped + ENTITY_ID_AT)?;
        // SAFETY: the title's own lookup, called as its wanted-level function calls it.
        let state = unsafe { get(id) };
        if state < 0x10000 {
            return None;
        }
        read_u32(state + self.sites.get(Site::WantedLevelAt)?).map(|l| l as i32)
    }

    /// A function of the game's at `rva` whose first bytes are `bytes`, or `None` on another build.
    fn function<const N: usize>(&self, (rva, bytes): (usize, [u8; N])) -> Option<usize> {
        let mut there = [0u8; N];
        (rva + N <= self.size && read(self.base + rva, &mut there) && there == bytes).then_some(self.base + rva)
    }

    /// Asks for vehicle `n`'s model to be loaded and holds the request; the cheat runs once it is in.
    ///
    /// # Safety
    /// On the title's thread, from the deferred call.
    unsafe fn vehicle(&self, n: u32) -> Result<String, String> {
        let model = *VEHICLE_MODELS.get(n as usize).ok_or("no such vehicle")?;
        self.ped().ok_or("no player yet")?;
        let (Some(lookup), Some(request)) = (self.function(MODEL_LOOKUP), self.function(MODEL_REQUEST)) else {
            // Another build: the cheat as it is.
            // SAFETY: forwarded from this function's contract.
            return unsafe { self.cheat(CHEAT_VEHICLES + n) };
        };
        let mut loading = LOADING.lock().unwrap_or_else(|e| e.into_inner());
        if loading.is_some() {
            return Err("a vehicle is still loading".into());
        }
        let mut index: u32 = 0x3f_ffff;
        // SAFETY: the game's own lookup of a model's index by its name's hash, as its cheats call it.
        let lookup: unsafe extern "win64" fn(u64, *mut u32, u32) = unsafe { std::mem::transmute(lookup) };
        unsafe { lookup(model, &mut index, 0) };
        if !index & 0x3f_ffff == 0 {
            return Err("this game build has no such vehicle".into());
        }
        let mut handle = [0u8; 16];
        // SAFETY: the game's own request of a model by its index, into a handle of ours it fills.
        let request: unsafe extern "win64" fn(*mut u8, u32) -> *mut u8 = unsafe { std::mem::transmute(request) };
        unsafe { request(handle.as_mut_ptr(), index) };
        *loading = Some((CHEAT_VEHICLES + n, handle, VEHICLE_WAIT));
        Ok("vehicle loading".into())
    }

    /// Once a frame while a vehicle's model loads: the cheat run when it is in, the request let go then
    /// or when it took too long.
    ///
    /// # Safety
    /// On the title's thread, from the deferred call.
    unsafe fn vehicle_wait(&self) {
        let mut loading = LOADING.lock().unwrap_or_else(|e| e.into_inner());
        let Some((cheat, mut handle, left)) = *loading else { return };
        let (Some(loaded), Some(release)) = (self.function(MODEL_LOADED), self.function(MODEL_RELEASE)) else {
            *loading = None;
            return;
        };
        // SAFETY: the game's own functions, on a handle its request filled.
        let loaded: unsafe extern "win64" fn(*mut u8) -> bool = unsafe { std::mem::transmute(loaded) };
        let release: unsafe extern "win64" fn(*mut u8) = unsafe { std::mem::transmute(release) };
        let said = if unsafe { loaded(handle.as_mut_ptr()) } {
            // SAFETY: forwarded from this function's contract; the model is in, so the cheat spawns.
            Some(match unsafe { self.cheat(cheat) } {
                Ok(_) => "vehicle spawned".to_owned(),
                Err(why) => format!("not done: {why}"),
            })
        } else if left <= 1 {
            Some("not done: the vehicle did not load in time".to_owned())
        } else {
            None
        };
        match said {
            Some(said) => {
                // SAFETY: the request is ours, let go once.
                unsafe { release(handle.as_mut_ptr()) };
                *loading = None;
                *LAST.lock().unwrap_or_else(|e| e.into_inner()) = said;
            }
            None => *loading = Some((cheat, handle, left - 1)),
        }
    }

    /// # Safety
    /// On the title's thread, from the deferred call.
    unsafe fn cheat(&self, number: u32) -> Result<String, String> {
        let (Some(dispatch), Some(table)) = (self.at(Site::CheatDispatch), self.at(Site::CheatTable)) else {
            return Err("not found in this game build".into());
        };
        self.ped().ok_or("no player yet")?;
        let handler = read_u64(table + number as usize * 8).unwrap_or(0) as usize;
        if number >= CHEATS || !(self.base..self.base + self.size).contains(&handler) {
            return Err("not found in this game build".into());
        }
        // SAFETY: the address of the title's dispatcher, found by its pattern.
        let dispatch: unsafe extern "win64" fn(*const u32) = unsafe { std::mem::transmute(dispatch) };
        // SAFETY: what the title does with a typed cheat: the dispatcher with the cheat's number.
        unsafe { dispatch(&number) };
        Ok("done".into())
    }

    /// # Safety
    /// On the title's thread, from the deferred call.
    unsafe fn set_wanted(&self, level: i32) -> Result<String, String> {
        let level = level.clamp(0, 5);
        let ped = self.ped().ok_or("no player yet")?;
        let set = self.at(Site::WantedSet).ok_or("not found in this game build")?;
        // SAFETY: forwarded from this function's contract.
        let now = unsafe { self.wanted_level(ped) }.ok_or("no wanted state yet")?;
        if now != level {
            // SAFETY: the address of the title's function, found by its pattern.
            let set: unsafe extern "win64" fn(usize, i32, u32, u32, u32) = unsafe { std::mem::transmute(set) };
            // The flags the title's own two cheats pass: (0, 1, 1) to raise, (1, 1, 1) to lower.
            // SAFETY: the title's function with the player's ped, as its cheats call it.
            unsafe { set(ped, level, u32::from(level < now), 1, 1) };
        }
        Ok(format!("wanted level {level}"))
    }

    /// # Safety
    /// On the title's thread, from the deferred call.
    unsafe fn hours(&self, by: i32) -> Result<String, String> {
        let set = self.at(Site::ClockSet).ok_or("not found in this game build")?;
        let (h, m, s) = self.clock().ok_or("the clock does not read yet")?;
        let hour = (h + by).rem_euclid(24);
        // SAFETY: the address of the title's function, found by its pattern.
        let set: unsafe extern "win64" fn(i32, i32, i32) = unsafe { std::mem::transmute(set) };
        // SAFETY: the title's own setter of the time of day, three numbers in range.
        unsafe { set(hour, m, s) };
        Ok(format!("time {hour:02}:{m:02}"))
    }

    /// # Safety
    /// On the title's thread, from the deferred call.
    unsafe fn perform(&self, action: Action) -> Result<String, String> {
        use std::sync::atomic::Ordering::Relaxed;
        // SAFETY (each call below): forwarded from this function's contract.
        match action {
            Action::Heal => unsafe { self.cheat(CHEAT_HEALTH) },
            Action::Vehicle(n) if n < CHEATS - CHEAT_VEHICLES => unsafe { self.vehicle(n) },
            Action::Vehicle(_) => Err("no such vehicle".into()),
            Action::ClearWanted => unsafe { self.set_wanted(0) },
            Action::WantedUp | Action::WantedDown => {
                let ped = self.ped().ok_or("no player yet")?;
                let now = unsafe { self.wanted_level(ped) }.ok_or("no wanted state yet")?;
                let by = if action == Action::WantedUp { 1 } else { -1 };
                unsafe { self.set_wanted(now + by) }
            }
            Action::NeverWanted(on) => {
                NEVER_WANTED.store(on, Relaxed);
                Ok(if on { "never wanted: on" } else { "never wanted: off" }.into())
            }
            Action::HourForward => unsafe { self.hours(1) },
            Action::HourBack => unsafe { self.hours(-1) },
            Action::ClockPaused(paused) => {
                let at = self.at(Site::ClockPaused).ok_or("not found in this game build")?;
                // The title's own setter is this one store, of a byte in its data.
                // SAFETY: a byte of the title's writable data, found by its pattern.
                unsafe { *(at as *mut u8) = u8::from(paused) };
                Ok(if paused { "clock stopped" } else { "clock running" }.into())
            }
            Action::WeatherNext => {
                let force = self.at(Site::WeatherForce).ok_or("not found in this game build")?;
                let (count, next) = self.weather().ok_or("the weather does not read yet")?;
                let to = (next + 1) % count;
                // SAFETY: the address of the title's function, found by its pattern.
                let force: unsafe extern "win64" fn(u32, u32) = unsafe { std::mem::transmute(force) };
                // SAFETY: the title's own function, with a type index below its count and no flag.
                unsafe { force(to, 0) };
                Ok(format!("weather {} of {count}", to + 1))
            }
            Action::SetWanted(level) => unsafe { self.set_wanted(level) },
            Action::SetTime(hour, minute) => {
                let set = self.at(Site::ClockSet).ok_or("not found in this game build")?;
                let (hour, minute) = (hour.rem_euclid(24), minute.clamp(0, 59));
                // SAFETY: the address of the title's function, found by its pattern.
                let set: unsafe extern "win64" fn(i32, i32, i32) = unsafe { std::mem::transmute(set) };
                // SAFETY: the title's own setter of the time of day, three numbers in range.
                unsafe { set(hour, minute, 0) };
                Ok(format!("time {hour:02}:{minute:02}"))
            }
            Action::Weather(name) => {
                let wanted = joaat(WEATHER_NAMES.get(name).ok_or("no such weather")?);
                let hashes = self.weather_hashes().ok_or("the weather does not read yet")?;
                let index = hashes.iter().position(|h| *h == wanted).ok_or("this game has no such weather")?;
                unsafe { self.force_weather(index as u32) }.map(|_| format!("weather {}", WEATHER_NAMES[name].to_ascii_lowercase()))
            }
            Action::WeatherFreeze => {
                let (_, next) = self.weather().ok_or("the weather does not read yet")?;
                unsafe { self.force_weather(next) }.map(|_| "weather kept as it is".into())
            }
            Action::SavePosition => {
                let at = self.position().ok_or("no player yet")?;
                *SAVED.lock().unwrap_or_else(|e| e.into_inner()) = Some(at);
                Ok(format!("position saved ({:.0}, {:.0}, {:.0})", at[0], at[1], at[2]))
            }
            Action::TeleportSaved => {
                let to = SAVED.lock().unwrap_or_else(|e| e.into_inner()).ok_or("no position saved yet")?;
                *WARP.lock().unwrap_or_else(|e| e.into_inner()) = Some((to, WARP_FRAMES));
                Ok("teleported to the saved position".into())
            }
            Action::TeleportForward(metres) => {
                let (here, fwd) = (self.position().ok_or("no player yet")?, self.forward().ok_or("no player yet")?);
                let len = (fwd[0] * fwd[0] + fwd[1] * fwd[1]).sqrt().max(1.0e-3);
                let d = metres as f32;
                let to = [here[0] + fwd[0] / len * d, here[1] + fwd[1] / len * d, here[2] + 0.5];
                *WARP.lock().unwrap_or_else(|e| e.into_inner()) = Some((to, WARP_FRAMES));
                Ok(format!("teleported {metres} m ahead"))
            }
            Action::WeatherFree => {
                let clear = self.at(Site::WeatherClear).ok_or("not found in this game build")?;
                // SAFETY: the address of the title's function, found by its pattern.
                let clear: unsafe extern "win64" fn() = unsafe { std::mem::transmute(clear) };
                // SAFETY: the title's own function, which takes nothing.
                unsafe { clear() };
                Ok("weather runs again".into())
            }
        }
    }

    /// Our work on the title's thread: what was asked, then never wanted.
    ///
    /// # Safety
    /// On the title's thread, from the deferred call.
    unsafe fn work(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        let asked: Vec<Action> = QUEUE.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect();
        for action in asked {
            // SAFETY: forwarded from this function's contract.
            let said = match unsafe { self.perform(action) } {
                Ok(line) => line,
                Err(why) => format!("not done: {why}"),
            };
            tracing::info!(?action, said, "Leila menu");
            *LAST.lock().unwrap_or_else(|e| e.into_inner()) = said;
        }
        // A vehicle whose model is loading.
        // SAFETY: forwarded from this function's contract.
        unsafe { self.vehicle_wait() };
        // The menu's readout, about twice a second.
        if FRAMES.load(Relaxed).is_multiple_of(15) {
            // SAFETY: forwarded from this function's contract.
            let info = unsafe { self.info() };
            *INFO.lock().unwrap_or_else(|e| e.into_inner()) = Some(info);
        }
        // A teleport: the position written for some frames, so the game takes it.
        let mut warp = WARP.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((to, left)) = *warp {
            let written = self.ped().is_some_and(|ped| {
                let at = ped + ENTITY_POSITION_AT;
                // SAFETY: the player's ped, a live object of the game's; three floats of its position.
                unsafe { std::ptr::copy_nonoverlapping(to.as_ptr().cast::<u8>(), at as *mut u8, 12) };
                true
            });
            *warp = if left > 1 && written { Some((to, left - 1)) } else { None };
        }
        drop(warp);
        if NEVER_WANTED.load(Relaxed)
            && let Some(ped) = self.ped()
            // SAFETY: forwarded from this function's contract.
            && unsafe { self.wanted_level(ped) }.is_some_and(|l| l > 0)
        {
            // SAFETY: forwarded from this function's contract.
            let _ = unsafe { self.set_wanted(0) };
        }
    }
}

/// Whether the title's thread has something of ours to do this frame.
fn work_waits(frame: u64) -> bool {
    use std::sync::atomic::Ordering::Relaxed;
    QUEUE.try_lock().is_ok_and(|q| !q.is_empty())
        || frame.is_multiple_of(15)
        || WARP.try_lock().is_ok_and(|w| w.is_some())
        || LOADING.try_lock().is_ok_and(|l| l.is_some())
        || (frame.is_multiple_of(30) && NEVER_WANTED.load(Relaxed))
}

/// The title's update step calls this in place of its cheat input function.
#[cfg(windows)]
extern "win64" fn frame_hook() {
    use std::sync::atomic::Ordering::Relaxed;
    let Some(game) = GAME.get() else { return };
    // SAFETY: the title's own function, called where the title called it, with what it takes: nothing.
    unsafe { (game.cheats_update)() };
    let frame = FRAMES.fetch_add(1, Relaxed) + 1;
    if BROKEN.load(Relaxed) || !work_waits(frame) {
        return;
    }
    let closure = Closure { data: TICKET.as_ptr().cast(), call: deferred, copy: copy_ticket, drop: drop_ticket };
    // SAFETY: the title's deferred call, as its cheat input function calls it for a typed cheat: the
    // cheats' queue and a closure of four words, which it copies before it returns.
    unsafe { (game.defer)(CHEAT_QUEUE, &closure) };
}

/// What the title's queue calls, on the title's thread.
#[cfg(windows)]
unsafe extern "win64" fn deferred(_ticket: *mut u32) {
    let Some(game) = GAME.get() else { return };
    // SAFETY: this is the deferred call, on the title's thread.
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe { game.work() })).is_err() {
        BROKEN.store(true, std::sync::atomic::Ordering::Relaxed);
        tracing::warn!("Leila menu: its work in the game failed once; nothing more is done there");
    }
}

/// Copies the closure's argument into the title's queue.
unsafe extern "win64" fn copy_ticket(to: *mut u32, from: *const u32) {
    if !to.is_null() && !from.is_null() {
        // SAFETY: the queue's storage for one entry and our ticket: four bytes each.
        unsafe { to.write_unaligned(from.read_unaligned()) };
    }
}

unsafe extern "win64" fn drop_ticket(_ticket: *mut u32) {}

/// With the menu on: finds the title's code in the image just mapped and hooks its cheat update. Says
/// what came of it.
///
/// # Safety
/// `base` is the title's executable `info` describes, mapped, and none of its code runs yet.
#[cfg(windows)]
pub unsafe fn start(base: usize, info: &victory_pe::ImageInfo) -> Result<String, String> {
    // SAFETY: forwarded from this function's contract; the hook is a function of this program.
    let (sites, hooked) = unsafe { install(base, info, frame_hook as extern "win64" fn() as usize) };
    for line in &sites.missing {
        tracing::warn!("Leila menu: not found: {line}");
    }
    hooked?;
    let (Some(update), Some(defer)) = (sites.get(Site::CheatsUpdate), sites.get(Site::Defer)) else {
        return Err("the title's cheat update was not found".into());
    };
    let found = sites.count();
    let game = Game {
        base,
        size: info.size_of_image as usize,
        // SAFETY: the addresses of the title's functions, found by their patterns.
        cheats_update: unsafe { std::mem::transmute::<usize, unsafe extern "win64" fn()>(base + update) },
        // SAFETY: as above.
        defer: unsafe { std::mem::transmute::<usize, unsafe extern "win64" fn(u32, *const Closure)>(base + defer) },
        sites,
    };
    let _ = GAME.set(game);
    Ok(format!("on: {found} of {SITES} of the game's places found"))
}

/// Asks the title's thread to do `action` at its next update.
pub fn ask(action: Action) {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner()).push_back(action);
}

/// Whether the actions run in this process (the game's code was found and hooked).
pub fn on() -> bool {
    GAME.get().is_some()
}

/// What the menu shows of the game, as last read.
pub fn info() -> Info {
    INFO.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default()
}

/// What the last action said.
pub fn last() -> String {
    LAST.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_hash_as_the_game_hashes_them() {
        assert_eq!(joaat("a"), 0xca2e9442);
        assert_eq!(joaat("RAIN"), 0x54a69840);
        assert_eq!(joaat("SNOW"), 0xefb6eff6);
    }

    #[test]
    fn patterns_read_and_find() {
        for place in PLACES {
            assert!(Pattern::parse(place.pattern).is_some(), "{}", place.what);
        }
        let p = Pattern::parse("AA ?? CC").unwrap();
        assert_eq!(p.find(&[1, 0xAA, 2, 0xCC, 0xAA, 9, 0xCC], 4), vec![1, 4]);
        assert!(p.find(&[0xAA, 0xCC], 4).is_empty());
    }
}
