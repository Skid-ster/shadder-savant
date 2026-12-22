//! The game, as larp mapped it: its script commands (bound by their own ids), a few engine
//! functions and globals found at verified sites, and guarded calls.
//!
//! The image is the one larp mapped and passes to [`crate::start`]; nothing searches the
//! process's modules for it. The verified sites and the globals they pin are a known layout for
//! the Xbox Series build 1.0.2.1: each is checked byte for byte before use, and anything that does
//! not match is left alone.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

/// The build this was made for: 1.0.2.1 (its PE timestamp).
pub const KNOWN_BUILD: u32 = 1_794_606_036;

/// The most faults in game calls before the varied weather stops itself.
pub const MAX_FAULTS: u32 = 20;

#[repr(C)]
pub struct NativeCtx {
    pub args: *mut u64,
    pub ret: *mut u64,
    pub argc: i32,
    pub retc: i32,
}

unsafe extern "C" {
    fn larp_weather_call_native(handler: *mut c_void, ctx: *mut NativeCtx) -> i32;
    fn larp_weather_read(dst: *mut c_void, src: *const c_void, n: usize) -> i32;
    fn larp_weather_call_i32_u32(f: *mut c_void, a: u32, out: *mut i32) -> i32;
    fn larp_weather_call_void_u8(f: *mut c_void, a: u8) -> i32;
    fn larp_weather_call_void_u32_u8(f: *mut c_void, a: u32, b: u8) -> i32;
    fn larp_weather_call_void(f: *mut c_void) -> i32;
}

#[cfg(test)]
use self::fake::{call_i32_u32, call_native, call_void, call_void_u8, call_void_u32_u8, read_guarded};
#[cfg(not(test))]
use self::{
    larp_weather_call_i32_u32 as call_i32_u32, larp_weather_call_native as call_native, larp_weather_call_void as call_void,
    larp_weather_call_void_u8 as call_void_u8, larp_weather_call_void_u32_u8 as call_void_u32_u8,
    larp_weather_read as read_guarded,
};

/// The faults seen in game calls, counted together for the script commands and the engine
/// functions: once [`MAX_FAULTS`] are seen, no further call is made.
#[derive(Clone, Default)]
pub struct Faults(Arc<AtomicU32>);

impl Faults {
    pub fn seen(&self) -> u32 {
        self.0.load(Ordering::Relaxed)
    }

    pub fn spent(&self) -> bool {
        self.seen() >= MAX_FAULTS
    }

    fn guard(&self, call: impl FnOnce() -> i32) -> Option<i32> {
        if self.spent() {
            return None;
        }
        let code = call();
        if code != 0 {
            let _ = self.0.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |seen| Some(seen.saturating_add(1)));
        }
        Some(code)
    }
}

/// Reads a `T` from game memory; `None` if the read faulted.
pub fn read<T: Copy + Default>(addr: usize) -> Option<T> {
    if addr < 0x1_0000 {
        return None;
    }
    let mut v = T::default();
    // SAFETY: the copy is guarded; `v` is ours.
    let code = unsafe { read_guarded(&mut v as *mut T as *mut c_void, addr as *const c_void, size_of::<T>()) };
    (code == 0).then_some(v)
}

fn read_bytes(addr: usize, n: usize) -> Option<Vec<u8>> {
    if addr < 0x1_0000 {
        return None;
    }
    let mut v = vec![0u8; n];
    // SAFETY: guarded copy into our buffer.
    let code = unsafe { read_guarded(v.as_mut_ptr() as *mut c_void, addr as *const c_void, n) };
    (code == 0).then_some(v)
}

/// A pointer value that can point at heap memory.
pub fn plausible(p: usize) -> bool {
    (0x1_0000..0x7FFF_FFFF_0000).contains(&p) && p & 7 == 0
}

// ------------------------------------------------------------------------------------------------
// The image
// ------------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Image {
    pub base: usize,
    pub size: u32,
    pub build: u32,
    pub text: (u32, u32),
}

fn pe_header(base: usize) -> Option<usize> {
    let e_lfanew: i32 = read(base + 0x3C)?;
    let nt = base + e_lfanew as usize;
    (read::<u32>(nt)? == 0x0000_4550).then_some(nt) // "PE\0\0"
}

/// A data directory (rva, size) of the image.
fn directory(nt: usize, index: usize) -> Option<(u32, u32)> {
    let at = nt + 24 + 112 + index * 8; // PE32+ optional header: data directories at +112
    Some((read(at)?, read(at + 4)?))
}

fn text_section(nt: usize) -> Option<(u32, u32)> {
    let count: u16 = read(nt + 6)?;
    let opt_size: u16 = read(nt + 20)?;
    let first = nt + 24 + opt_size as usize;
    for i in 0..count as usize {
        let s = first + i * 40;
        let name: [u8; 8] = read(s)?;
        if &name[..6] == b".text\0" {
            let vsize: u32 = read(s + 8)?;
            let va: u32 = read(s + 12)?;
            return Some((va, va + vsize));
        }
    }
    None
}

impl Image {
    /// The image mapped at `base` (its headers, `.text` and build stamp).
    pub fn at(base: usize) -> Option<Image> {
        let nt = pe_header(base)?;
        let size: u32 = read(nt + 24 + 56)?; // OptionalHeader.SizeOfImage
        let text = text_section(nt)?;
        let build: u32 = read(nt + 8).unwrap_or(0);
        (text.1 <= size).then_some(Image { base, size, build, text })
    }
}

// ------------------------------------------------------------------------------------------------
// Script commands
// ------------------------------------------------------------------------------------------------

/// Every handler opens with `cmp dword [rcx+10h], 0` (the argument count) and a `js` to a cold
/// block that, for a negative count, stores the handler's 64-bit id with `mov r64, imm64`.
/// Reading that id back binds each command to its handler (on 1.0.2.1 6,820 of 6,829, each id
/// unique). Ids seen twice are dropped.
///
/// `pdata` is the exception directory (12-byte entries), `text` the `.text` section's bytes and
/// `t0` its RVA. Returns each id's handler RVA.
pub fn scan_natives_in(pdata: &[u8], text: &[u8], t0: u32) -> HashMap<u64, u32> {
    let mut out = HashMap::new();
    let mut seen: HashMap<u64, u32> = HashMap::new();
    let t1 = t0 + text.len() as u32;
    let at = |rva: u32| -> Option<&[u8]> {
        if rva < t0 || rva >= t1 {
            return None;
        }
        Some(&text[(rva - t0) as usize..])
    };
    for f in pdata.chunks_exact(12) {
        let begin = u32::from_le_bytes([f[0], f[1], f[2], f[3]]);
        let end = u32::from_le_bytes([f[4], f[5], f[6], f[7]]);
        if begin < t0 || end > t1 || end.saturating_sub(begin) < 0x10 {
            continue;
        }
        let Some(code) = at(begin) else { continue };
        let len = (end - begin).min(0x50) as usize;
        let code = &code[..len.min(code.len())];
        for o in 0..code.len().saturating_sub(3) {
            if code[o..o + 4] != [0x83, 0x79, 0x10, 0x00] {
                continue;
            }
            let mut target: Option<u32> = None;
            let fn_len = (end - begin) as usize;
            for k in o + 4..(o + 16).min(fn_len.saturating_sub(5)) {
                let Some(c) = at(begin + k as u32) else { break };
                if c.len() < 6 {
                    break;
                }
                if c[0] == 0x78 {
                    target = Some((begin as i64 + k as i64 + 2 + c[1] as i8 as i64) as u32);
                    break;
                }
                if c[0] == 0x0F && c[1] == 0x88 {
                    let d = i32::from_le_bytes([c[2], c[3], c[4], c[5]]);
                    target = Some((begin as i64 + k as i64 + 6 + d as i64) as u32);
                    break;
                }
            }
            let Some(tgt) = target else { break };
            let Some(cold) = at(tgt) else { break };
            if cold.len() < 24 {
                break;
            }
            for k in 0..14 {
                if (cold[k] == 0x48 || cold[k] == 0x49) && (0xB8..=0xBF).contains(&cold[k + 1]) {
                    let id = u64::from_le_bytes(cold[k + 2..k + 10].try_into().unwrap());
                    let n = seen.entry(id).or_insert(0);
                    *n += 1;
                    if *n == 1 {
                        out.insert(id, begin);
                    } else {
                        out.remove(&id);
                    }
                    break;
                }
            }
            break;
        }
    }
    out
}

/// [`scan_natives_in`] over the mapped image: each id's handler address.
pub fn scan_natives(img: &Image) -> HashMap<u64, usize> {
    let Some(nt) = pe_header(img.base) else { return HashMap::new() };
    let Some((pd, pd_len)) = directory(nt, 3) else { return HashMap::new() };
    let (t0, t1) = img.text;
    if pd == 0 || pd as u64 + pd_len as u64 > img.size as u64 || t1 <= t0 {
        return HashMap::new();
    }
    // SAFETY: the exception directory and `.text` lie inside the image larp mapped (checked
    // against SizeOfImage above), committed for the process's life; only read.
    let (pdata, text) = unsafe {
        (
            std::slice::from_raw_parts((img.base + pd as usize) as *const u8, pd_len as usize),
            std::slice::from_raw_parts((img.base + t0 as usize) as *const u8, (t1 - t0) as usize),
        )
    };
    scan_natives_in(pdata, text, t0).into_iter().map(|(id, rva)| (id, img.base + rva as usize)).collect()
}

/// Script command ids (the game's own 64-bit hashes).
pub mod id {
    pub const PLAYER_PED_ID: u64 = 0x6471_F11F_F69D_8A77;
    pub const GET_GAME_TIMER: u64 = 0x582C_0998_B098_1713;
    pub const GET_CLOCK_HOURS: u64 = 0x3D4E_6E66_37D3_0DF7;
    pub const GET_CLOCK_MINUTES: u64 = 0x47DC_2440_B1E9_DDCE;
    pub const GET_CLOCK_DAY_OF_MONTH: u64 = 0x3ABB_7F5A_20D0_2869;
    pub const GET_CLOCK_MONTH: u64 = 0x8615_4E53_D2BB_1703;
    pub const GET_CLOCK_YEAR: u64 = 0x73B5_B745_1EC9_235D;
    pub const GET_CURR_WEATHER_STATE: u64 = 0xCBD0_EB0D_F539_864D;
    pub const SET_CURR_WEATHER_STATE: u64 = 0x5E21_92A2_05C1_C357;
    pub const SET_WEATHER_TYPE: u64 = 0x01F6_A4A5_A6E8_B0E5;
    pub const CLEAR_WEATHER_TYPE_PERSIST: u64 = 0xECE1_B516_27A2_01A3;
    pub const GET_SEASON: u64 = 0xA8DE_A124_30B4_DBDA;
    pub const GET_SEASON_CYCLE: u64 = 0x3F3A_CBCC_0677_FAF4;
    pub const SET_SEASON_AND_CYCLE: u64 = 0xA1AF_F1EB_FAAD_1345;
    pub const IS_SCREEN_FADED_OUT: u64 = 0x20D0_07B8_0AB8_D37F;
    pub const GET_IS_LOADING_SCREEN_ACTIVE: u64 = 0x6F9A_64F3_8E2B_40A7;
    pub const IS_PLAYER_SWITCH_IN_PROGRESS: u64 = 0xAD68_86E2_12DF_34E0;
    pub const FORCE_LIGHTNING_FLASH: u64 = 0xAEF0_5F7F_C962_4A4D;
    /// `(u32 flag) -> bool`: the read-only story flag lookup (not 0x622C67FF3C2BDB16, which
    /// removes flags).
    pub const IS_STORY_FLAG_SET: u64 = 0xD0D3_FDB7_0A5F_EE95;

    pub const ALL: [(u64, &str); 19] = [
        (PLAYER_PED_ID, "PLAYER_PED_ID"),
        (GET_GAME_TIMER, "GET_GAME_TIMER"),
        (GET_CLOCK_HOURS, "GET_CLOCK_HOURS"),
        (GET_CLOCK_MINUTES, "GET_CLOCK_MINUTES"),
        (GET_CLOCK_DAY_OF_MONTH, "GET_CLOCK_DAY_OF_MONTH"),
        (GET_CLOCK_MONTH, "GET_CLOCK_MONTH"),
        (GET_CLOCK_YEAR, "GET_CLOCK_YEAR"),
        (GET_CURR_WEATHER_STATE, "GET_CURR_WEATHER_STATE"),
        (SET_CURR_WEATHER_STATE, "SET_CURR_WEATHER_STATE"),
        (SET_WEATHER_TYPE, "SET_WEATHER_TYPE"),
        (CLEAR_WEATHER_TYPE_PERSIST, "CLEAR_WEATHER_TYPE_PERSIST"),
        (GET_SEASON, "GET_SEASON"),
        (GET_SEASON_CYCLE, "GET_SEASON_CYCLE"),
        (SET_SEASON_AND_CYCLE, "SET_SEASON_AND_CYCLE"),
        (IS_SCREEN_FADED_OUT, "IS_SCREEN_FADED_OUT"),
        (GET_IS_LOADING_SCREEN_ACTIVE, "GET_IS_LOADING_SCREEN_ACTIVE"),
        (IS_PLAYER_SWITCH_IN_PROGRESS, "IS_PLAYER_SWITCH_IN_PROGRESS"),
        (FORCE_LIGHTNING_FLASH, "FORCE_LIGHTNING_FLASH"),
        (IS_STORY_FLAG_SET, "IS_STORY_FLAG_SET"),
    ];
}

/// One argument slot.
pub fn u32_arg(v: u32) -> u64 {
    v as u64
}
pub fn f32_arg(v: f32) -> u64 {
    v.to_bits() as u64
}
pub fn bool_arg(v: bool) -> u64 {
    v as u64
}

/// The bound commands, and the faults seen.
pub struct Natives {
    map: HashMap<u64, usize>,
    pub faults: Faults,
}

impl Natives {
    pub fn new(map: HashMap<u64, usize>) -> Self {
        Natives { map, faults: Faults::default() }
    }

    pub fn has(&self, id: u64) -> bool {
        self.map.contains_key(&id)
    }

    pub fn handler(&self, id: u64) -> Option<usize> {
        self.map.get(&id).copied()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Calls a command with `args`; its result slots, or `None` (unbound, or it faulted).
    ///
    /// # Safety
    /// On a game script thread (inside a command handler), with the arguments the command takes.
    pub unsafe fn call(&mut self, id: u64, args: &[u64]) -> Option<[u64; 4]> {
        let h = self.handler(id)?;
        let mut a = [0u64; 16];
        a[..args.len()].copy_from_slice(args);
        let mut r = [0u64; 4];
        let mut ctx = NativeCtx { args: a.as_mut_ptr(), ret: r.as_mut_ptr(), argc: args.len() as i32, retc: 4 };
        // SAFETY: guarded; the caller vouches for the thread and the arguments.
        let code = self.faults.guard(|| unsafe { call_native(h as *mut c_void, &mut ctx) })?;
        if code != 0 {
            tracing::warn!("weather: command {id:#018x} faulted (code {:#010x})", code as u32);
            return None;
        }
        Some(r)
    }

    /// # Safety
    /// As [`Natives::call`].
    pub unsafe fn u32(&mut self, id: u64, args: &[u64]) -> Option<u32> {
        unsafe { self.call(id, args) }.map(|r| r[0] as u32)
    }

    /// # Safety
    /// As [`Natives::call`].
    pub unsafe fn bool(&mut self, id: u64) -> Option<bool> {
        unsafe { self.call(id, &[]) }.map(|r| r[0] & 0xFF != 0)
    }
}

// ------------------------------------------------------------------------------------------------
// Verified sites
// ------------------------------------------------------------------------------------------------

/// A place in the image whose bytes must match before it is used.
pub struct Site {
    pub name: &'static str,
    pub rva: u32,
    pub bytes: &'static [u8],
}

pub const WEATHER_INDEX: Site = Site {
    name: "Weather_GetTypeIndexFromHash",
    rva: 0x01CD_5210,
    bytes: &[0x8b, 0x05, 0xbe, 0x0c, 0xe7, 0x08, 0x48, 0x85, 0xc0, 0x74, 0x1d, 0x48, 0x8b, 0x15, 0xb6, 0x0c, 0xe7, 0x08, 0x45, 0x31, 0xc0, 0x42, 0x39, 0x0c],
};
pub const WEATHER_TYPES_READ: Site = Site {
    name: "weather type table read",
    rva: 0x01CD_5238,
    bytes: &[0x8b, 0x15, 0x42, 0x0c, 0xe7, 0x08, 0xb8, 0xff, 0xff, 0xff, 0xff, 0x48, 0x85, 0xd2, 0x74, 0x1b, 0x4c, 0x8b, 0x0d, 0x69, 0x0c, 0xe7, 0x08],
};
pub const WEATHER_RESET_FORCED: Site = Site {
    name: "Weather_ResetForcedTransition",
    rva: 0x0237_0E20,
    bytes: &[0x31, 0xc0, 0x89, 0x05, 0x98, 0x53, 0x7d, 0x08, 0xc6, 0x05, 0x97, 0x53, 0x7d, 0x08, 0x00, 0x84, 0xc9, 0x75, 0x06, 0x8b, 0x05, 0x8f, 0x53, 0x7d],
};
pub const WEATHER_SET_NOW_PERSIST: Site = Site {
    name: "Weather_SetNowPersist",
    rva: 0x0237_1E60,
    bytes: &[0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x39, 0x0d, 0x14, 0x40, 0x7d, 0x08, 0x76, 0x4f, 0x89, 0xd6, 0x89, 0xcf, 0xe8, 0xc9, 0xea, 0xff, 0xff, 0x89],
};
pub const WEATHER_CLEAR_PERSIST: Site = Site {
    name: "Weather_ClearPersist",
    rva: 0x0237_0E70,
    bytes: &[0x48, 0x83, 0xec, 0x28, 0xc5, 0xf0, 0x57, 0xc9, 0xb9, 0xff, 0xff, 0xff, 0xff, 0x41, 0xb0, 0x01, 0xc7, 0x05, 0x42, 0x53, 0x7d, 0x08, 0xff, 0xff],
};
pub const SCRIPT_THREADS_READ: Site = Site {
    name: "script thread table read",
    rva: 0x029D_5EB0,
    bytes: &[0x0f, 0xb7, 0x05, 0xa9, 0x19, 0x42, 0x07, 0x48, 0x85, 0xc0, 0x74, 0x27, 0x48, 0x8b, 0x0d, 0x95, 0x19, 0x42, 0x07, 0x31, 0xd2, 0x4c, 0x8b, 0x04],
};

/// `Season_SetSeasonAndCycle(u32 season, u32 cycle)` (what `SET_SEASON_AND_CYCLE` runs): looks the
/// pair up in the season table, `movzx r9d, word [rip+X] ... mov r10, [rip+Y]`, X = the season
/// count, Y = the seasons (24-byte entries: name hash, `*const` cycles at +8, `u16` count at +16;
/// cycles 40 bytes each, name hash first). Checked against this build's code; only read.
pub const SEASON_TABLE_READ: Site = Site {
    name: "season table read",
    rva: 0x0237_0890,
    bytes: &[0x56, 0x44, 0x0f, 0xb7, 0x0d, 0xa7, 0x5c, 0x7d, 0x08, 0x4d, 0x85, 0xc9, 0x74, 0x40, 0x4c, 0x8b, 0x15, 0x93, 0x5c, 0x7d, 0x08, 0x31, 0xc0, 0x4c],
};

/// The weather engine's rain-at-the-camera value: `vmovss [rip+X], xmm1` in the function that
/// computes it, X = an `f32` the rain effect, wetness and many other systems read (the drop
/// intensity: 0 dry, about 1.3 in mission rain). Only read.
pub const RAIN_WRITE: Site = Site {
    name: "rain intensity write",
    rva: 0x0237_1230,
    bytes: &[
        0xc5, 0xfa, 0x10, 0x05, 0x14, 0xea, 0xaf, 0x07, 0xc5, 0xf0, 0x57, 0xc9, 0xc5, 0xf8, 0x2e, 0xc8, 0x72, 0x09, 0xc5,
        0xfa, 0x11, 0x0d, 0xba, 0x4f, 0x7d, 0x08, 0xc3,
    ],
};

/// Every site, in the order [`Engine::find`] checks them.
pub const SITES: [&Site; 8] = [
    &WEATHER_INDEX,
    &WEATHER_TYPES_READ,
    &WEATHER_RESET_FORCED,
    &WEATHER_SET_NOW_PERSIST,
    &WEATHER_CLEAR_PERSIST,
    &SCRIPT_THREADS_READ,
    &SEASON_TABLE_READ,
    &RAIN_WRITE,
];

/// The RVA a `rip`-relative operand points at: its 32-bit displacement sits at `disp_at` (from the
/// site's start) and the instruction ends at `end`.
pub fn rip_target(site_rva: u32, bytes: &[u8], disp_at: usize, end: usize) -> u32 {
    let d = i32::from_le_bytes(bytes[disp_at..disp_at + 4].try_into().unwrap());
    (site_rva as i64 + end as i64 + d as i64) as u32
}

/// Whether the site's bytes are there.
pub fn verify(img: &Image, s: &Site) -> bool {
    if s.rva as u64 + s.bytes.len() as u64 > img.size as u64 {
        tracing::info!("weather: site {} at rva {:#010x} lies outside this image: left alone", s.name, s.rva);
        return false;
    }
    match read_bytes(img.base + s.rva as usize, s.bytes.len()) {
        Some(b) if b == s.bytes => {
            tracing::info!("weather: site {} at rva {:#010x} matches", s.name, s.rva);
            true
        }
        Some(b) => {
            tracing::info!(
                "weather: site {} at rva {:#010x} does not match this build ({:02x?}): left alone",
                s.name,
                s.rva,
                &b[..8.min(b.len())]
            );
            false
        }
        None => {
            tracing::info!("weather: site {} at rva {:#010x} could not be read: left alone", s.name, s.rva);
            false
        }
    }
}

/// The weather engine's functions and globals, each present only if its site matched.
pub struct Engine {
    pub index_fn: Option<usize>,
    pub reset_forced_fn: Option<usize>,
    pub set_now_persist_fn: Option<usize>,
    pub clear_persist_fn: Option<usize>,
    /// `u32` count and `*const [entry; count]` (56-byte entries, the name hash first).
    pub types: Option<(usize, usize)>,
    /// `i32` index of the held weather type (-1: none).
    pub persist: Option<usize>,
    /// `u16` count and `*const *const thread`.
    pub threads: Option<(usize, usize)>,
    /// `u16` count and `*const [season; count]`.
    pub seasons: Option<(usize, usize)>,
    /// `f32` rain at the camera.
    pub rain: Option<usize>,
    /// The faults seen, counted with the script commands'.
    pub faults: Faults,
}

pub const WEATHER_TYPE_SIZE: usize = 56;

impl Engine {
    pub fn find(img: &Image) -> Engine {
        let b = img.base;
        let at = |s: &Site| verify(img, s).then_some(b + s.rva as usize);
        let index_fn = at(&WEATHER_INDEX);
        let types = verify(img, &WEATHER_TYPES_READ).then(|| {
            let s = &WEATHER_TYPES_READ;
            (b + rip_target(s.rva, s.bytes, 2, 6) as usize, b + rip_target(s.rva, s.bytes, 19, 23) as usize)
        });
        let reset_forced_fn = at(&WEATHER_RESET_FORCED);
        let set_now_persist_fn = at(&WEATHER_SET_NOW_PERSIST);
        let clear_persist_fn = at(&WEATHER_CLEAR_PERSIST);
        let persist = clear_persist_fn.map(|_| {
            let s = &WEATHER_CLEAR_PERSIST;
            b + rip_target(s.rva, s.bytes, 18, 26) as usize
        });
        let threads = verify(img, &SCRIPT_THREADS_READ).then(|| {
            let s = &SCRIPT_THREADS_READ;
            (b + rip_target(s.rva, s.bytes, 3, 7) as usize, b + rip_target(s.rva, s.bytes, 15, 19) as usize)
        });
        let seasons = verify(img, &SEASON_TABLE_READ).then(|| {
            let s = &SEASON_TABLE_READ;
            (b + rip_target(s.rva, s.bytes, 5, 9) as usize, b + rip_target(s.rva, s.bytes, 17, 21) as usize)
        });
        let rain = verify(img, &RAIN_WRITE).then(|| {
            let s = &RAIN_WRITE;
            b + rip_target(s.rva, s.bytes, 22, 26) as usize
        });
        let faults = Faults::default();
        Engine { index_fn, reset_forced_fn, set_now_persist_fn, clear_persist_fn, types, persist, threads, seasons, rain, faults }
    }

    /// The game's weather types, by name hash, in its order.
    pub fn weather_types(&self) -> Vec<u32> {
        let Some((count_at, table_at)) = self.types else { return Vec::new() };
        let (Some(n), Some(t)) = (read::<u32>(count_at), read::<usize>(table_at)) else { return Vec::new() };
        if !plausible(t) {
            return Vec::new();
        }
        (0..(n as usize).min(512)).filter_map(|i| read::<u32>(t + WEATHER_TYPE_SIZE * i)).collect()
    }

    /// Rain at the camera now (0 dry), if readable.
    pub fn rain_now(&self) -> Option<f32> {
        read::<f32>(self.rain?).filter(|v| v.is_finite())
    }

    /// Each weather type's sky preset (the pointer at +0x28 of its entry): types sharing one look
    /// alike.
    #[cfg(feature = "diagnostics")]
    pub fn sky_presets(&self) -> Vec<(u32, usize)> {
        let Some((count_at, table_at)) = self.types else { return Vec::new() };
        let (Some(n), Some(t)) = (read::<u32>(count_at), read::<usize>(table_at)) else { return Vec::new() };
        if !plausible(t) {
            return Vec::new();
        }
        (0..(n as usize).min(512))
            .filter_map(|i| Some((read::<u32>(t + WEATHER_TYPE_SIZE * i)?, read::<usize>(t + WEATHER_TYPE_SIZE * i + 0x28)?)))
            .collect()
    }

    /// The game's seasons and their cycles (name hashes); empty until its weather data is loaded.
    pub fn season_table(&self) -> Vec<(u32, Vec<u32>)> {
        let Some((count_at, table_at)) = self.seasons else { return Vec::new() };
        let (Some(n), Some(t)) = (read::<u16>(count_at), read::<usize>(table_at)) else { return Vec::new() };
        if !plausible(t) || n > 64 {
            return Vec::new();
        }
        let mut out = Vec::new();
        for i in 0..n as usize {
            let e = t + 24 * i;
            let (Some(season), Some(cycles), Some(count)) = (read::<u32>(e), read::<usize>(e + 8), read::<u16>(e + 16)) else {
                continue;
            };
            let list = if plausible(cycles) && count <= 64 {
                (0..count as usize).filter_map(|j| read::<u32>(cycles + 40 * j)).collect()
            } else {
                Vec::new()
            };
            out.push((season, list));
        }
        out
    }

    /// The game's index for a weather name hash (`None`: no such type, or no verified function).
    pub fn weather_index(&self, hash: u32) -> Option<i32> {
        let f = self.index_fn?;
        let mut out = -1;
        // SAFETY: guarded call of a verified function: (u32) -> i32, no side effects.
        let code = self.faults.guard(|| unsafe { call_i32_u32(f as *mut c_void, hash, &mut out) })?;
        if code != 0 {
            tracing::warn!("weather: Weather_GetTypeIndexFromHash faulted (code {:#010x})", code as u32);
            return None;
        }
        (out >= 0).then_some(out)
    }

    /// The index of the held weather type: `Some(-1)` when none is held.
    pub fn persisting(&self) -> Option<i32> {
        read::<i32>(self.persist?)
    }

    /// Changes the weather to type `index` now and holds it. `false` if a function is missing or
    /// faulted.
    pub fn hold(&self, index: i32) -> bool {
        let (Some(reset), Some(set)) = (self.reset_forced_fn, self.set_now_persist_fn) else { return false };
        // SAFETY: guarded calls of verified functions with the arguments they take.
        let a = self.faults.guard(|| unsafe { call_void_u8(reset as *mut c_void, 1) });
        let b = if a == Some(0) { self.faults.guard(|| unsafe { call_void_u32_u8(set as *mut c_void, index as u32, 0) }) } else { a };
        if let Some(code) = b.filter(|&code| code != 0) {
            tracing::warn!("weather: holding weather index {index} faulted (code {:#010x})", code as u32);
        }
        b == Some(0)
    }

    /// Back to the natural weather cycle. `false` if missing or faulted.
    pub fn clear(&self) -> bool {
        let Some(f) = self.clear_persist_fn else { return false };
        // SAFETY: guarded call of a verified function: () -> ().
        let code = self.faults.guard(|| unsafe { call_void(f as *mut c_void) });
        if let Some(code) = code.filter(|&code| code != 0) {
            tracing::warn!("weather: Weather_ClearPersist faulted (code {:#010x})", code as u32);
        }
        code == Some(0)
    }

    /// The name hashes of the running script threads (`None`: the table can't be read).
    pub fn running_scripts(&self) -> Option<Vec<u32>> {
        // Script thread fields: name hash, state (1 to 3 while running), id.
        const NAME_HASH: usize = 0x2B8;
        const STATE: usize = 836;
        const ID: usize = 840;
        let (count_at, table_at) = self.threads?;
        let n = read::<u16>(count_at)? as usize;
        let table = read::<usize>(table_at)?;
        if !plausible(table) || n > 4096 {
            return None;
        }
        let mut out = Vec::with_capacity(n);
        for i in 0..n.min(1024) {
            let Some(p) = read::<usize>(table + 8 * i) else { continue };
            if !plausible(p) {
                continue;
            }
            let id = read::<u32>(p + ID).unwrap_or(0);
            let state = read::<u8>(p + STATE).unwrap_or(0);
            if id == 0 || !(1..=3).contains(&state) {
                continue;
            }
            if let Some(h) = read::<u32>(p + NAME_HASH) {
                out.push(h);
            }
        }
        Some(out)
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use std::cell::RefCell;
    use std::collections::{HashMap, HashSet};
    use std::ffi::c_void;

    use super::NativeCtx;

    pub(crate) const ACCESS_VIOLATION: i32 = 0xC000_0005u32 as i32;

    #[derive(Default)]
    pub(crate) struct Game {
        pub(crate) now_ms: u64,
        pub(crate) timer: usize,
        pub(crate) answers: HashMap<usize, u64>,
        pub(crate) faulting: HashSet<(usize, u64)>,
        pub(crate) calls: Vec<(usize, u64)>,
    }

    thread_local! {
        static GAME: RefCell<Game> = RefCell::new(Game::default());
    }

    pub(crate) fn with<R>(f: impl FnOnce(&mut Game) -> R) -> R {
        GAME.with_borrow_mut(f)
    }

    fn called(to: *mut c_void, arg: u64) -> i32 {
        with(|game| {
            game.calls.push((to as usize, arg));
            if game.faulting.contains(&(to as usize, arg)) { ACCESS_VIOLATION } else { 0 }
        })
    }

    pub(crate) unsafe fn call_native(handler: *mut c_void, ctx: *mut NativeCtx) -> i32 {
        let code = called(handler, 0);
        if code == 0 {
            let answer = with(|game| {
                if handler as usize == game.timer { game.now_ms } else { game.answers.get(&(handler as usize)).copied().unwrap_or(0) }
            });
            unsafe { *(*ctx).ret = answer };
        }
        code
    }

    pub(crate) unsafe fn call_i32_u32(f: *mut c_void, a: u32, out: *mut i32) -> i32 {
        let code = called(f, a as u64);
        unsafe { *out = if code == 0 { (a & 0xFF) as i32 } else { -1 } };
        code
    }

    pub(crate) unsafe fn call_void_u8(f: *mut c_void, a: u8) -> i32 {
        called(f, a as u64)
    }

    pub(crate) unsafe fn call_void_u32_u8(f: *mut c_void, a: u32, _b: u8) -> i32 {
        called(f, a as u64)
    }

    pub(crate) unsafe fn call_void(f: *mut c_void) -> i32 {
        called(f, 0)
    }

    pub(crate) unsafe fn read_guarded(dst: *mut c_void, src: *const c_void, n: usize) -> i32 {
        #[cfg(windows)]
        return unsafe { super::larp_weather_read(dst, src, n) };
        #[cfg(not(windows))]
        {
            unsafe { std::ptr::copy_nonoverlapping(src.cast::<u8>(), dst.cast::<u8>(), n) };
            0
        }
    }

    pub(crate) unsafe fn uptime_ms() -> u64 {
        with(|game| game.now_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A handler `cmp dword [rcx+10h], 0; js cold` with the cold block storing `id`.
    fn handler(text: &mut Vec<u8>, id: u64, long_js: bool) -> u32 {
        let begin = text.len() as u32;
        text.extend_from_slice(&[0x83, 0x79, 0x10, 0x00]);
        let js_at = text.len();
        if long_js {
            text.extend_from_slice(&[0x0F, 0x88, 0, 0, 0, 0]);
        } else {
            text.extend_from_slice(&[0x78, 0]);
        }
        let body_end = text.len();
        text.extend_from_slice(&[0x90; 16]);
        text.push(0xC3);
        let cold = text.len();
        if long_js {
            let d = (cold - body_end) as i32;
            text[js_at + 2..js_at + 6].copy_from_slice(&d.to_le_bytes());
        } else {
            text[js_at + 1] = (cold - body_end) as u8;
        }
        text.extend_from_slice(&[0x48, 0xB8]);
        text.extend_from_slice(&id.to_le_bytes());
        text.extend_from_slice(&[0x90; 16]);
        text.push(0xC3);
        begin
    }

    fn pdata(entries: &[(u32, u32)]) -> Vec<u8> {
        entries.iter().flat_map(|&(b, e)| [b.to_le_bytes(), e.to_le_bytes(), 0u32.to_le_bytes()].concat()).collect()
    }

    #[test]
    fn commands_bind_by_the_id_in_their_cold_block() {
        let t0 = 0x1000;
        let mut text = Vec::new();
        let a = handler(&mut text, 0x1111_2222_3333_4444, false);
        let a_end = text.len() as u32;
        let b = handler(&mut text, id::PLAYER_PED_ID, true);
        let b_end = text.len() as u32;
        let map = scan_natives_in(&pdata(&[(t0 + a, t0 + a_end), (t0 + b, t0 + b_end)]), &text, t0);
        assert_eq!(map.get(&0x1111_2222_3333_4444), Some(&(t0 + a)));
        assert_eq!(map.get(&id::PLAYER_PED_ID), Some(&(t0 + b)));
    }

    #[test]
    fn an_id_seen_twice_is_never_bound() {
        let t0 = 0x1000;
        let mut text = Vec::new();
        let a = handler(&mut text, 7, false);
        let a_end = text.len() as u32;
        let b = handler(&mut text, 7, true);
        let b_end = text.len() as u32;
        let map = scan_natives_in(&pdata(&[(t0 + a, t0 + a_end), (t0 + b, t0 + b_end)]), &text, t0);
        assert!(map.is_empty());
    }

    #[test]
    fn functions_outside_the_text_are_skipped() {
        let mut text = Vec::new();
        let a = handler(&mut text, 9, false);
        let a_end = text.len() as u32;
        // RVAs as if `.text` began elsewhere: nothing found, nothing read out of bounds.
        assert!(scan_natives_in(&pdata(&[(a, a_end)]), &text, 0x10_0000).is_empty());
    }

    #[test]
    fn the_site_globals_are_where_their_instructions_point() {
        // `mov ecx, [rip+X]` at the clear site: the held weather's index.
        let s = &WEATHER_CLEAR_PERSIST;
        assert_eq!(rip_target(s.rva, s.bytes, 18, 26), 0x0237_0E70 + 26 + 0x087D_5342);
        let s = &RAIN_WRITE;
        assert_eq!(rip_target(s.rva, s.bytes, 22, 26), 0x0237_1230 + 26 + 0x087D_4FBA);
        for s in SITES {
            assert!(s.bytes.len() >= 23, "{}", s.name);
        }
    }

    const COMMAND: usize = 0x1000;
    const INDEX: usize = 0x2000;
    const RESET: usize = 0x3000;
    const SET: usize = 0x4000;
    const CLEAR: usize = 0x5000;

    fn game_with(faulting: &[(usize, u64)]) -> (Natives, Engine, Faults) {
        fake::with(|game| {
            *game = fake::Game {
                answers: HashMap::from([(COMMAND, 2)]),
                faulting: faulting.iter().copied().collect(),
                ..fake::Game::default()
            }
        });
        let natives = Natives::new(HashMap::from([(id::GET_SEASON, COMMAND)]));
        let faults = natives.faults.clone();
        let eng = Engine {
            index_fn: Some(INDEX),
            reset_forced_fn: Some(RESET),
            set_now_persist_fn: Some(SET),
            clear_persist_fn: Some(CLEAR),
            types: None,
            persist: None,
            threads: None,
            seasons: None,
            rain: None,
            faults: faults.clone(),
        };
        (natives, eng, faults)
    }

    fn calls_made() -> Vec<(usize, u64)> {
        fake::with(|game| game.calls.clone())
    }

    #[test]
    fn commands_and_engine_functions_spend_one_fault_budget_and_nothing_is_called_past_it() {
        let round = [(COMMAND, 0), (INDEX, 7), (RESET, 1), (CLEAR, 0)];
        let (mut natives, eng, faults) = game_with(&round);
        for made in 1..=5 {
            assert_eq!(unsafe { natives.call(id::GET_SEASON, &[]) }, None);
            assert_eq!(eng.weather_index(7), None);
            assert!(!eng.hold(3));
            assert!(!eng.clear());
            assert_eq!(faults.seen(), 4 * made);
            assert_eq!(faults.spent(), made == 5);
        }
        assert_eq!(faults.seen(), MAX_FAULTS);
        assert_eq!(calls_made(), round.repeat(5));

        assert_eq!(unsafe { natives.call(id::GET_SEASON, &[]) }, None);
        assert_eq!(eng.weather_index(7), None);
        assert_eq!(eng.weather_index(9), None);
        assert!(!eng.hold(3));
        assert!(!eng.clear());
        assert_eq!(faults.seen(), MAX_FAULTS);
        assert_eq!(calls_made(), round.repeat(5));
    }

    #[test]
    fn calls_that_do_not_fault_are_made_and_never_counted() {
        let (mut natives, eng, faults) = game_with(&[]);
        for _ in 0..MAX_FAULTS + 5 {
            assert_eq!(unsafe { natives.call(id::GET_SEASON, &[]) }, Some([2, 0, 0, 0]));
            assert_eq!(eng.weather_index(7), Some(7));
            assert!(eng.hold(3));
            assert!(eng.clear());
        }
        assert_eq!(faults.seen(), 0);
        assert!(!faults.spent());
        let round = [(COMMAND, 0), (INDEX, 7), (RESET, 1), (SET, 3), (CLEAR, 0)];
        assert_eq!(calls_made(), round.repeat(MAX_FAULTS as usize + 5));
    }

    #[test]
    fn a_fault_in_the_hold_itself_is_counted_once() {
        let (_, eng, faults) = game_with(&[(SET, 3)]);
        assert!(!eng.hold(3));
        assert_eq!(faults.seen(), 1);
        assert_eq!(calls_made(), [(RESET, 1), (SET, 3)]);
    }

    #[cfg(windows)]
    fn page(protect: u32, code: &[u8]) -> usize {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualProtect};
        unsafe {
            let p = VirtualAlloc(std::ptr::null(), 0x1000, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
            assert!(!p.is_null());
            std::ptr::copy_nonoverlapping(code.as_ptr(), p as *mut u8, code.len());
            let mut old = 0u32;
            assert_ne!(VirtualProtect(p, 0x1000, protect, &mut old), 0);
            p as usize
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_fault_in_game_memory_or_code_comes_back_as_its_exception_code() {
        use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READ, PAGE_NOACCESS};
        let value = 0x1122_3344_5566_7788u64;
        assert_eq!(read::<u64>(&value as *const u64 as usize), Some(value));
        let closed = page(PAGE_NOACCESS, &[]);
        assert_eq!(read::<u64>(closed), None);
        assert_eq!(read_bytes(closed, 32), None);
        let mut zeroed = [0xAAu8; 8];
        let code = unsafe { larp_weather_read(zeroed.as_mut_ptr() as *mut c_void, closed as *const c_void, 8) };
        assert_eq!(code as u32, 0xC000_0005);
        assert_eq!(zeroed, [0; 8]);

        let ret = page(PAGE_EXECUTE_READ, &[0xC3]);
        assert_eq!(unsafe { larp_weather_call_void(ret as *mut c_void) }, 0);
        let ud2 = page(PAGE_EXECUTE_READ, &[0x0F, 0x0B]);
        assert_eq!(unsafe { larp_weather_call_void(ud2 as *mut c_void) } as u32, 0xC000_001D);
        assert_eq!(unsafe { larp_weather_call_void_u8(ud2 as *mut c_void, 1) } as u32, 0xC000_001D);
        assert_eq!(unsafe { larp_weather_call_void_u32_u8(ud2 as *mut c_void, 1, 0) } as u32, 0xC000_001D);
        let mut out = 7;
        assert_eq!(unsafe { larp_weather_call_i32_u32(ud2 as *mut c_void, 1, &mut out) } as u32, 0xC000_001D);
        assert_eq!(out, -1);
        let mut args = [0u64; 4];
        let mut rets = [0u64; 4];
        let mut ctx = NativeCtx { args: args.as_mut_ptr(), ret: rets.as_mut_ptr(), argc: 0, retc: 4 };
        assert_eq!(unsafe { larp_weather_call_native(ud2 as *mut c_void, &mut ctx) } as u32, 0xC000_001D);
    }
}
