//! Static TLS of an executable mapped as a DLL.
//!
//! An exe always gets TLS index 0, so title code reaches its thread-local
//! block as `mov r64, gs:[0x58]` (the thread's TLS array) followed by
//! `[r64]`, without reading `_tls_index`. Mapped as a DLL, the image gets
//! another index. Every such load is turned into a call to a thunk that
//! yields `&array[index]` instead, and the image's `_tls_index` (which CRT
//! code does read, and adds to the array pointer) is set to 0.

use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::ops::Bound;

use anyhow::{Result, bail};
use iced_x86::{
    Decoder, DecoderOptions, FlowControl, Instruction, Mnemonic, RflagsBits,
};
use larp_pe::ImageInfo;
use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_READWRITE,
    VirtualAlloc, VirtualProtect,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

const SCN_MEM_EXECUTE: u32 = 0x2000_0000;
const TLS64_ADDRESS_OF_INDEX: usize = 16;
/// `mov r64, gs:[0x58]` is `65 REX 8B ModRM 25 58 00 00 00`.
const LOAD_LEN: usize = 9;
const THUNK_SIZE: usize = 32;

/// Arithmetic flags tested and written by `cmp byte ptr [blk+8], 0`.
const ARITH_EFLAGS: u32 = RflagsBits::CF
    | RflagsBits::PF
    | RflagsBits::AF
    | RflagsBits::ZF
    | RflagsBits::SF
    | RflagsBits::OF;

/// The TLS index the OS gave the title's image (`u32::MAX`: none yet).
static TITLE_INDEX: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);

/// The slot of the thread's TLS array that holds the title's static TLS
/// block (`gs:[0x58]` then `[index]`): what the title's `[gs:58h][0]`
/// reads once its loads are redirected. `None` before the image is mapped,
/// or if it has no static TLS.
pub fn title_tls_index() -> Option<u32> {
    let index = TITLE_INDEX.load(std::sync::atomic::Ordering::Relaxed);
    (index != u32::MAX).then_some(index)
}

/// Redirects the image's TLS-array loads if the OS gave it an index other
/// than 0. Returns the number of loads patched.
///
/// # Safety
/// `base` is the image `info` describes, mapped and not yet running.
pub(crate) unsafe fn redirect(base: usize, info: &ImageInfo) -> Result<usize> {
    let Some(tls) = &info.tls else { return Ok(0) };
    // SAFETY: the TLS directory and the index it points to are in the image;
    // the OS relocated the pointer and wrote the index.
    let index_at = unsafe {
        ((base + tls.directory_rva as usize + TLS64_ADDRESS_OF_INDEX) as *const usize).read()
    } as *mut u32;
    // SAFETY: as above.
    let index = unsafe { index_at.read() };
    TITLE_INDEX.store(index, std::sync::atomic::Ordering::Relaxed);
    if index == 0 {
        return Ok(0);
    }
    let thunks = thunks(near(base, info.size_of_image as usize)?, index)?;
    // Stage-one elision is opt-in and runs before the loads are redirected.
    let elide = elide_enabled();
    // SAFETY: the image is mapped and no title code has run.
    let funcs = if elide {
        unsafe { image_pdata_funcs(base, info) }
    } else {
        Vec::new()
    };
    let mut elided = 0usize;
    let mut patched = 0;
    for section in info
        .sections
        .iter()
        .filter(|s| s.characteristics & SCN_MEM_EXECUTE != 0)
    {
        let start = base + section.rva as usize;
        let len = section.virtual_size as usize;
        let mut old = 0;
        // SAFETY: the section is part of the mapped image.
        if unsafe { VirtualProtect(start as _, len, PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
            bail!(
                "VirtualProtect(code) failed: {}",
                std::io::Error::last_os_error()
            );
        }
        // SAFETY: writable now, and no title code runs yet.
        let code = unsafe { std::slice::from_raw_parts_mut(start as *mut u8, len) };
        if elide {
            let (stats, _init_rva) =
                elide_dyn_tls_guards(code, section.rva as usize, &tls.callback_rvas, &funcs);
            elided += stats.guards_skipped;
        }
        patched += patch(code, start, thunks);
        // SAFETY: restoring the protection we changed; flushing our own code.
        unsafe {
            VirtualProtect(start as _, len, old, &mut old);
            FlushInstructionCache(GetCurrentProcess(), start as _, len);
        }
    }
    // SAFETY: see `index_at`; `.data` is writable.
    unsafe { index_at.write(0) };
    tracing::debug!(index, patched, elided, "static TLS: redirected");
    Ok(patched)
}

/// Rewrites each `mov r64, gs:[0x58]` in `code` (at address `at`) as
/// `call thunks[r]; nop4`. `thunks` must be within 2 GiB of `code`.
fn patch(code: &mut [u8], at: usize, thunks: usize) -> usize {
    let mut count = 0;
    let mut i = 0;
    while i + LOAD_LEN <= code.len() {
        let c = &code[i..i + LOAD_LEN];
        let rex = c[1];
        let reg = usize::from((c[3] >> 3) & 7) | if rex & 4 != 0 { 8 } else { 0 };
        // shortcut: a byte match, not a decode. In the title all
        // 53,246 hits are instruction starts and none is missed (checked
        // against a full disassembly); decode .text if a title shows one.
        if c[0] == 0x65
            && (rex == 0x48 || rex == 0x4C)
            && c[2] == 0x8B
            && c[3] & 0xC7 == 0x04
            && c[4..] == [0x25, 0x58, 0, 0, 0]
            && reg != 4
        {
            let rel = (thunks + reg * THUNK_SIZE) as i64 - (at + i + 5) as i64;
            code[i] = 0xE8;
            code[i + 1..i + 5].copy_from_slice(&(rel as i32).to_le_bytes());
            code[i + 5..i + 9].copy_from_slice(&[0x0F, 0x1F, 0x40, 0x00]);
            count += 1;
            i += LOAD_LEN;
        } else {
            i += 1;
        }
    }
    count
}

/// Fills `block` with one thunk per register: `mov r, gs:[0x58];
/// lea r, [r + index * 8]; ret` (flags untouched, like the load it replaces).
fn thunks(block: *mut u8, index: u32) -> Result<usize> {
    let disp = (index * 8).to_le_bytes();
    for reg in 0..16u8 {
        let (r, low) = (reg >> 3, reg & 7);
        let mut code = vec![0x65, 0x48 | r << 2, 0x8B, low << 3 | 4, 0x25, 0x58, 0, 0, 0];
        code.extend([0x48 | r << 2 | r, 0x8D, 0x80 | low << 3 | low]);
        if low == 4 {
            code.push(0x24); // SIB: [r12 + disp32]
        }
        code.extend(disp);
        code.push(0xC3);
        // SAFETY: `block` holds 16 thunks and is still writable.
        unsafe {
            std::ptr::copy_nonoverlapping(
                code.as_ptr(),
                block.add(usize::from(reg) * THUNK_SIZE),
                code.len(),
            )
        };
    }
    let mut old = 0;
    // SAFETY: `block` is our allocation of one page.
    if unsafe { VirtualProtect(block as _, 4096, PAGE_EXECUTE_READ, &mut old) } == 0 {
        bail!(
            "VirtualProtect(TLS thunks) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(block as usize)
}

/// Signature of MSVC's `__dyn_tls_on_demand_init` thunk (`0x55db994` in
/// Scarlett): `xor r8d, r8d; xor ecx, ecx; lea edx, [r8 + 2]; jmp rel32 __dyn_tls_init`.
const DYN_TLS_INIT_SIG: [u8; 10] = [0x45, 0x33, 0xC0, 0x33, 0xC9, 0x41, 0x8D, 0x50, 0x02, 0xE9];

/// What [`elide_dyn_tls_guards`] changed.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct ElideStats {
    /// Guards proven dead and removed.
    guards_skipped: usize,
    /// Of those, the ones removed at the `cmp` (as opposed to a slide-inline).
    cmp_je_nopped: usize,
}

/// Default-OFF flag: enabled only for `1`/`true`/`on`/`yes`.
fn elide_flag(value: Option<&str>) -> bool {
    matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "on" | "yes")
    )
}

/// Whether `LARP_TLS_ELIDE` is enabled (default OFF: stage one is opt-in).
fn elide_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| elide_flag(std::env::var("LARP_TLS_ELIDE").ok().as_deref()))
}

/// Elides dead MSVC `__dyn_tls_on_demand_init` guards on `code` (mapped at
/// `section_rva`). Stage one: only the `cmp <tls-block flag>, 0` + `je`/`jne`
/// guard whose arithmetic flags are provably dead afterwards, and only when
/// the thunk's `jmp __dyn_tls_init` target is a registered TLS callback and
/// no branch targets the span. Returns the stats and the verified callback RVA.
fn elide_dyn_tls_guards(
    code: &mut [u8],
    section_rva: usize,
    tls_callback_rvas: &[u32],
    pdata_funcs: &[(u32, u32)],
) -> (ElideStats, Option<u32>) {
    let mut stats = ElideStats::default();
    let n = code.len();
    let sec_end_rva = section_rva + n;

    // 1. Locate the `__dyn_tls_on_demand_init` thunk and verify its jump
    //    target is a registered TLS directory callback.
    let Some(init_off) = code
        .windows(DYN_TLS_INIT_SIG.len())
        .position(|w| w == DYN_TLS_INIT_SIG)
    else {
        return (stats, None);
    };
    if init_off + DYN_TLS_INIT_SIG.len() + 4 > n {
        return (stats, None);
    }
    let jmp_rel = i32::from_le_bytes(
        code[init_off + DYN_TLS_INIT_SIG.len()..init_off + DYN_TLS_INIT_SIG.len() + 4]
            .try_into()
            .unwrap(),
    ) as isize;
    let Some(cb_rva_usize) =
        (section_rva + init_off + DYN_TLS_INIT_SIG.len() + 4).checked_add_signed(jmp_rel)
    else {
        return (stats, None);
    };
    let Ok(cb_rva) = u32::try_from(cb_rva_usize) else {
        return (stats, None);
    };
    if !tls_callback_rvas.contains(&cb_rva) {
        tracing::warn!(
            cb_rva = format_args!("{cb_rva:#x}"),
            "static TLS: __dyn_tls_init target not in TLS callback directory; skipping elision"
        );
        return (stats, None);
    }
    let init_rva = (section_rva + init_off) as u64;

    // 2. The `.pdata` functions containing a `call __dyn_tls_on_demand_init`.
    let mut target_funcs: Vec<(u32, u32)> = Vec::new();
    let mut pos = 0usize;
    while pos + 5 <= n {
        if code[pos] == 0xE8 {
            let rel = i32::from_le_bytes(code[pos + 1..pos + 5].try_into().unwrap()) as isize;
            if (pos + 5).checked_add_signed(rel) == Some(init_off) {
                let call_rva = (section_rva + pos) as u32;
                let idx = pdata_funcs.partition_point(|&(b, _)| b <= call_rva);
                if idx > 0 {
                    let (fb, fe) = pdata_funcs[idx - 1];
                    if call_rva >= fb
                        && call_rva < fe
                        && (fb as usize) >= section_rva
                        && (fe as usize) <= sec_end_rva
                    {
                        target_funcs.push((fb, fe));
                    }
                }
            }
        }
        pos += 1;
    }
    target_funcs.sort_unstable();
    target_funcs.dedup();

    // 3. Decode each candidate function and drop verified guards (flags dead).
    let section_targets = collect_section_branch_targets(code, section_rva, pdata_funcs);
    let mut insns: Vec<Instruction> = Vec::with_capacity(512);
    let mut addr_to_idx: HashMap<u64, usize> = HashMap::new();
    for (fb, fe) in target_funcs {
        let fb_off = (fb as usize) - section_rva;
        let fe_off = (fe as usize) - section_rva;
        insns.clear();
        addr_to_idx.clear();
        let mut decoder =
            Decoder::with_ip(64, &code[fb_off..fe_off], fb as u64, DecoderOptions::NONE);
        let mut has_indirect_branch = false;
        while decoder.can_decode() {
            let ins = decoder.decode();
            if ins.is_invalid() {
                break;
            }
            let idx = insns.len();
            addr_to_idx.insert(ins.ip(), idx);
            if ins.flow_control() == FlowControl::IndirectBranch {
                has_indirect_branch = true;
            }
            insns.push(ins);
        }
        // Jump tables / computed jumps make liveness unprovable.
        if insns.len() < 3 || has_indirect_branch {
            continue;
        }

        let mut patched_until = 0usize;
        for k in 0..insns.len() - 1 {
            if k < patched_until {
                continue;
            }
            let cmp_ins = &insns[k];
            if cmp_ins.mnemonic() != Mnemonic::Cmp {
                continue;
            }
            let cmp_off = (cmp_ins.ip() as usize) - section_rva;
            if match_tls_guard_cmp(code, cmp_off, cmp_ins.len()).is_none() {
                continue;
            }
            let j_ins = &insns[k + 1];
            let guard = match j_ins.mnemonic() {
                Mnemonic::Jne => {
                    let after_addr = j_ins.near_branch_target();
                    let Some(&after_idx) = addr_to_idx.get(&after_addr) else {
                        continue;
                    };
                    if after_idx <= k + 2 {
                        continue;
                    }
                    let mut saw_init = false;
                    let mut pure_cold = true;
                    for c_ins in &insns[k + 2..after_idx] {
                        match c_ins.flow_control() {
                            FlowControl::Next => {}
                            FlowControl::Call if c_ins.near_branch_target() == init_rva => {
                                saw_init = true;
                            }
                            _ => {
                                pure_cold = false;
                                break;
                            }
                        }
                    }
                    if !saw_init || !pure_cold {
                        continue;
                    }
                    Some((true, after_idx, after_addr))
                }
                Mnemonic::Je => {
                    let cold_addr = j_ins.near_branch_target();
                    let Some(&cold_idx) = addr_to_idx.get(&cold_addr) else {
                        continue;
                    };
                    let cold_ins = &insns[cold_idx];
                    if cold_ins.flow_control() != FlowControl::Call
                        || cold_ins.near_branch_target() != init_rva
                    {
                        continue;
                    }
                    Some((false, k + 2, j_ins.next_ip()))
                }
                _ => None,
            };
            let Some((is_inline_jne, after_idx, after_addr)) = guard else {
                continue;
            };
            // Never remove `cmp` if arithmetic flags are read later.
            if !is_eflags_dead_at(&insns, &addr_to_idx, after_idx) {
                continue;
            }
            if has_interior_target(&section_targets, cmp_ins.ip(), after_addr, None) {
                continue;
            }
            let after_off = (after_addr as usize) - section_rva;
            if is_inline_jne {
                emit_jmp_and_nop(code, cmp_off, after_off, after_off);
            } else {
                fill_nops(&mut code[cmp_off..after_off]);
            }
            stats.guards_skipped += 1;
            stats.cmp_je_nopped += 1;
            patched_until = after_idx;
        }
    }
    (stats, Some(cb_rva))
}

/// The `(begin, end)` code ranges of a `.pdata` table, unordered and padded
/// entries dropped.
fn pdata_entries(bytes: &[u8]) -> Vec<(u32, u32)> {
    let mut funcs: Vec<(u32, u32)> = bytes
        .chunks_exact(12)
        .filter_map(|c| {
            let begin = u32::from_le_bytes(c[0..4].try_into().unwrap());
            let end = u32::from_le_bytes(c[4..8].try_into().unwrap());
            (begin != 0 && end > begin).then_some((begin, end))
        })
        .collect();
    funcs.sort_unstable();
    funcs.dedup();
    funcs
}

/// The `.pdata` function ranges of the mapped image at `base`.
///
/// # Safety
/// `base` is `info`'s image, mapped and readable.
unsafe fn image_pdata_funcs(base: usize, info: &ImageInfo) -> Vec<(u32, u32)> {
    let Some(section) = info.sections.iter().find(|s| s.name == ".pdata") else {
        return Vec::new();
    };
    let len = section.virtual_size as usize;
    if len < 12 {
        return Vec::new();
    }
    // SAFETY: `.pdata` is a mapped section of the image, and the caller
    // promises the image is mapped and readable.
    let bytes =
        unsafe { std::slice::from_raw_parts((base + section.rva as usize) as *const u8, len) };
    pdata_entries(bytes)
}

/// `cmp byte ptr [reg+8], 0` (the MSVC TLS init guard), returning the base register.
fn match_tls_guard_cmp(code: &[u8], off: usize, len: usize) -> Option<u8> {
    if off + len > code.len() {
        return None;
    }
    if len == 7
        && code[off] == 0x80
        && (code[off + 1] & 0xF8) == 0xB8
        && code[off + 2..off + 7] == [0x08, 0, 0, 0, 0]
    {
        Some(code[off + 1] & 7)
    } else if len == 8
        && code[off] == 0x41
        && code[off + 1] == 0x80
        && (code[off + 2] & 0xF8) == 0xB8
        && code[off + 3..off + 8] == [0x08, 0, 0, 0, 0]
    {
        Some(8 | (code[off + 2] & 7))
    } else {
        None
    }
}

/// Fills `dst` with multi-byte NOPs.
fn fill_nops(mut dst: &mut [u8]) {
    const NOPS: [&[u8]; 9] = [
        &[0x90],
        &[0x66, 0x90],
        &[0x0F, 0x1F, 0x00],
        &[0x0F, 0x1F, 0x40, 0x00],
        &[0x0F, 0x1F, 0x44, 0x00, 0x00],
        &[0x66, 0x0F, 0x1F, 0x44, 0x00, 0x00],
        &[0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00],
        &[0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
        &[0x66, 0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
    ];
    while !dst.is_empty() {
        let take = dst.len().min(9);
        dst[..take].copy_from_slice(NOPS[take - 1]);
        dst = &mut dst[take..];
    }
}

/// Writes a `jmp` from `from` to `to` and NOPs up to `nop_end`.
fn emit_jmp_and_nop(code: &mut [u8], from: usize, to: usize, nop_end: usize) {
    let rel8 = (to as isize) - (from as isize + 2);
    let jmp_len = if (-128..=127).contains(&rel8) {
        code[from] = 0xEB;
        code[from + 1] = rel8 as i8 as u8;
        2
    } else {
        let rel32 = ((to as isize) - (from as isize + 5)) as i32;
        code[from] = 0xE9;
        code[from + 1..from + 5].copy_from_slice(&rel32.to_le_bytes());
        5
    };
    if from + jmp_len < nop_end {
        fill_nops(&mut code[from + jmp_len..nop_end]);
    }
}

/// Whether any direct branch target in the section lands strictly inside
/// `(start, end)`, allowing at most one internal edge equal to `ignore_one`.
fn has_interior_target(
    targets: &BTreeMap<u64, usize>,
    start: u64,
    end: u64,
    ignore_one: Option<u64>,
) -> bool {
    targets
        .range((Bound::Excluded(start), Bound::Excluded(end)))
        .any(|(&t, &cnt)| cnt > 1 || ignore_one != Some(t))
}

/// Every direct branch target (jump or call) and `.pdata` function entry of
/// the section, with a count so an externally reachable entry can never be
/// ignored by [`has_interior_target`].
fn collect_section_branch_targets(
    code: &[u8],
    section_rva: usize,
    pdata_funcs: &[(u32, u32)],
) -> BTreeMap<u64, usize> {
    let sec_end_rva = section_rva + code.len();
    let mut targets: BTreeMap<u64, usize> = BTreeMap::new();
    for &(fb, fe) in pdata_funcs {
        let fb_u = fb as usize;
        let fe_u = fe as usize;
        if fb_u < section_rva || fe_u > sec_end_rva || fe_u <= fb_u {
            continue;
        }
        *targets.entry(fb as u64).or_insert(0) += 2;
        let mut decoder = Decoder::with_ip(
            64,
            &code[(fb_u - section_rva)..(fe_u - section_rva)],
            fb as u64,
            DecoderOptions::NONE,
        );
        while decoder.can_decode() {
            let ins = decoder.decode();
            if ins.is_invalid() {
                break;
            }
            match ins.flow_control() {
                FlowControl::UnconditionalBranch
                | FlowControl::ConditionalBranch
                | FlowControl::Call => {
                    *targets.entry(ins.near_branch_target()).or_insert(0) += 1;
                }
                _ => {}
            }
        }
    }
    targets
}

/// Conservative whole-function forward DFS: every arithmetic flag written by
/// `cmp [blk+8], 0` is overwritten before it is read on every reachable path,
/// or discarded by `ret`/`call` (caller-clobbered on Win64).
fn is_eflags_dead_at(
    insns: &[Instruction],
    addr_to_idx: &HashMap<u64, usize>,
    start_idx: usize,
) -> bool {
    let mut visited = vec![0u32; insns.len()];
    let mut stack = vec![(start_idx, ARITH_EFLAGS)];
    while let Some((mut idx, mut live)) = stack.pop() {
        loop {
            if live == 0 {
                break;
            }
            if idx >= insns.len() {
                return false;
            }
            if (visited[idx] & live) == live {
                break;
            }
            visited[idx] |= live;
            let ins = &insns[idx];
            if (ins.rflags_read() & live) != 0 {
                return false;
            }
            let killed =
                ins.rflags_written() | ins.rflags_cleared() | ins.rflags_set() | ins.rflags_undefined();
            live &= !killed;
            if live == 0 {
                break;
            }
            match ins.flow_control() {
                FlowControl::Next => idx += 1,
                FlowControl::Return | FlowControl::Call => break,
                FlowControl::UnconditionalBranch => {
                    let Some(&tgt) = addr_to_idx.get(&ins.near_branch_target()) else {
                        return false;
                    };
                    idx = tgt;
                }
                FlowControl::ConditionalBranch => {
                    let Some(&tgt) = addr_to_idx.get(&ins.near_branch_target()) else {
                        return false;
                    };
                    stack.push((tgt, live));
                    idx += 1;
                }
                _ => return false,
            }
        }
    }
    true
}

/// One writable page within `rel32` reach of `[base, base + size)`. Leaked:
/// title code calls into it for the life of the process (these thunks, and
/// the blocks of `crate::detour`).
pub(crate) fn near(base: usize, size: usize) -> Result<*mut u8> {
    near_block(base, size, 4096)
}

/// `len` writable, zeroed bytes within `rel32` reach of `[base, base +
/// size)`, leaked like [`near`]'s page.
pub(crate) fn near_block(base: usize, size: usize, len: usize) -> Result<*mut u8> {
    const GRANULE: usize = 0x1_0000;
    // The search spans 1 GiB each side, so every call site stays in reach.
    if size >= 1 << 30 {
        bail!("image too large for a page of ours within rel32 reach");
    }
    let above = (base + size).next_multiple_of(GRANULE);
    for k in 0..(1usize << 14) {
        for hint in [
            base.checked_sub(len.next_multiple_of(GRANULE) + k * GRANULE),
            Some(above + k * GRANULE),
        ] {
            let Some(hint) = hint else { continue };
            // SAFETY: a fresh allocation at a free address, or null.
            let p = unsafe {
                VirtualAlloc(
                    hint as *const c_void,
                    len,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_READWRITE,
                )
            };
            if !p.is_null() {
                return Ok(p.cast());
            }
        }
    }
    bail!("no free page near the image")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECTION: usize = 0x1000;
    const CALLBACK: u32 = 0x1800;
    const FUNC: usize = 0x40;

    /// A section buffer whose `__dyn_tls_on_demand_init` thunk sits at 0 and
    /// whose `jmp` lands on `callback` (absolute RVA), filled with `int3`.
    fn section(callback: u32) -> Vec<u8> {
        let mut code = vec![0xCCu8; 0x100];
        code[..10].copy_from_slice(&DYN_TLS_INIT_SIG);
        let next = (SECTION + 14) as isize;
        code[10..14].copy_from_slice(&((callback as isize - next) as i32).to_le_bytes());
        code
    }

    fn write_call(code: &mut [u8], off: usize, target_off: usize) {
        code[off] = 0xE8;
        let rel = (SECTION + target_off) as isize - (SECTION + off + 5) as isize;
        code[off + 1..off + 5].copy_from_slice(&(rel as i32).to_le_bytes());
    }

    fn func_at(start: usize, end: usize) -> (u32, u32) {
        ((SECTION + start) as u32, (SECTION + end) as u32)
    }

    const GUARD_CMP: [u8; 7] = [0x80, 0xB8, 0x08, 0, 0, 0, 0]; // cmp byte ptr [rax+8], 0

    /// `cmp; jne after; call thunk; after: <tail>`, the guard shape.
    fn jne_guard(code: &mut [u8], tail: &[u8]) -> (usize, usize, usize) {
        let f = FUNC;
        code[f..f + 7].copy_from_slice(&GUARD_CMP);
        let call = f + 9;
        let after = call + 5;
        code[f + 7] = 0x75;
        code[f + 8] = (after - (f + 9)) as u8;
        write_call(code, call, 0);
        code[after..after + tail.len()].copy_from_slice(tail);
        (f, call, after)
    }

    #[test]
    fn dead_jne_guard_is_elided() {
        let mut code = section(CALLBACK);
        let (f, call, after) = jne_guard(&mut code, &[0x31, 0xC0, 0xC3]); // xor eax,eax; ret
        let funcs = [func_at(f, after + 3)];
        let (stats, cb) = elide_dyn_tls_guards(&mut code, SECTION, &[CALLBACK], &funcs);
        assert_eq!(cb, Some(CALLBACK));
        assert_eq!(stats.guards_skipped, 1);
        assert_eq!(stats.cmp_je_nopped, 1);
        assert_eq!(code[f], 0xEB, "guard cmp becomes a jump over the init call");
        let target = (f as isize + 2 + code[f + 1] as i8 as isize) as usize;
        assert_eq!(target, after, "the jump lands after the cold block");
        assert_ne!(code[call], 0xE8, "the skipped cold init call is nop'd out");
        assert_eq!(code[after], 0x31, "code after the guard is untouched");
    }

    #[test]
    fn guard_is_kept_when_flags_are_live_after() {
        let mut code = section(CALLBACK);
        let (f, _call, after) = jne_guard(&mut code, &[0x74, 0x00, 0xC3]); // jz reads ZF
        let funcs = [func_at(f, after + 3)];
        let (stats, cb) = elide_dyn_tls_guards(&mut code, SECTION, &[CALLBACK], &funcs);
        assert_eq!(cb, Some(CALLBACK));
        assert_eq!(stats.guards_skipped, 0);
        assert_eq!(code[f], 0x80, "cmp is kept when its flags are read later");
    }

    #[test]
    fn guard_is_kept_when_init_target_is_not_a_tls_callback() {
        let mut code = section(CALLBACK);
        let (f, _call, after) = jne_guard(&mut code, &[0x31, 0xC0, 0xC3]);
        let funcs = [func_at(f, after + 3)];
        let (stats, cb) = elide_dyn_tls_guards(&mut code, SECTION, &[0x999], &funcs);
        assert_eq!(cb, None, "an unverified init target is not reported");
        assert_eq!(stats.guards_skipped, 0);
        assert_eq!(code[f], 0x80);
    }

    #[test]
    fn guard_is_kept_when_the_cold_block_is_not_only_the_init_call() {
        let mut code = section(CALLBACK);
        let f = FUNC;
        code[f..f + 7].copy_from_slice(&GUARD_CMP);
        let call = f + 9;
        let after = call + 6;
        code[f + 7] = 0x75;
        code[f + 8] = (after - (f + 9)) as u8;
        write_call(&mut code, call, 0);
        code[call + 5] = 0xC3; // ret inside the "cold" span
        code[after..after + 3].copy_from_slice(&[0x31, 0xC0, 0xC3]);
        let funcs = [func_at(f, after + 3)];
        let (stats, _) = elide_dyn_tls_guards(&mut code, SECTION, &[CALLBACK], &funcs);
        assert_eq!(stats.guards_skipped, 0);
        assert_eq!(code[f], 0x80);
    }

    #[test]
    fn branch_into_the_guard_span_prevents_elision() {
        let mut code = section(CALLBACK);
        let (f, call, after) = jne_guard(&mut code, &[0x31, 0xC0, 0xC3]);
        // Another .pdata function jumps into the middle of the span.
        let g = 0x70;
        code[g] = 0xE9;
        let rel = (SECTION + call) as isize - (SECTION + g + 5) as isize;
        code[g + 1..g + 5].copy_from_slice(&(rel as i32).to_le_bytes());
        code[g + 5] = 0xC3;
        let funcs = [func_at(f, after + 3), func_at(g, g + 6)];
        let (stats, _) = elide_dyn_tls_guards(&mut code, SECTION, &[CALLBACK], &funcs);
        assert_eq!(stats.guards_skipped, 0);
        assert_eq!(code[f], 0x80);
    }

    #[test]
    fn je_guard_to_the_init_call_is_nopped() {
        let mut code = section(CALLBACK);
        let f = FUNC;
        code[f..f + 7].copy_from_slice(&GUARD_CMP);
        let call = f + 9;
        code[f + 7] = 0x74; // je to the call right after
        code[f + 8] = 0x00;
        write_call(&mut code, call, 0);
        let after = call + 5;
        code[after..after + 3].copy_from_slice(&[0x31, 0xC0, 0xC3]);
        let funcs = [func_at(f, after + 3)];
        let (stats, _) = elide_dyn_tls_guards(&mut code, SECTION, &[CALLBACK], &funcs);
        assert_eq!(stats.guards_skipped, 1);
        assert_ne!(code[f], 0x80, "cmp and je are replaced by nops");
        assert_eq!(code[call], 0xE8, "the init call stays");
    }

    #[test]
    fn pdata_entries_skip_padding_inverted_and_duplicate_records() {
        let mut bytes = vec![0u8; 12 * 4];
        bytes[0..4].copy_from_slice(&0x1000u32.to_le_bytes());
        bytes[4..8].copy_from_slice(&0x1100u32.to_le_bytes());
        bytes[12..16].copy_from_slice(&0x1000u32.to_le_bytes());
        bytes[16..20].copy_from_slice(&0x1100u32.to_le_bytes());
        bytes[36..40].copy_from_slice(&0x1200u32.to_le_bytes());
        bytes[40..44].copy_from_slice(&0x1200u32.to_le_bytes());
        assert_eq!(pdata_entries(&bytes), vec![(0x1000, 0x1100)]);
    }

    #[test]
    fn elide_flag_is_off_unless_explicitly_on() {
        assert!(!elide_flag(None));
        assert!(!elide_flag(Some("0")));
        assert!(!elide_flag(Some("off")));
        assert!(elide_flag(Some("1")));
        assert!(elide_flag(Some("TRUE")));
    }
}
