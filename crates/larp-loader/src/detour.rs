//! Detours: our code in place of a title function, which stays callable.
//!
//! ```text
//! function:  jmp relay              ; E9 rel32, over its first instructions
//! relay:     jmp [rip+0]; <hook>    ; FF 25 00000000, imm64
//! original:  <the instructions the jump displaced>
//!            jmp [rip+0]; <function + their length>
//! ```
//!
//! The relay and the copy lie in a page of ours within reach of a 32-bit
//! jump of the function (as the TLS thunks do, `crate::tls`); the hook may
//! lie anywhere. Calling `original` runs the function as it was: no
//! register is touched on either way, and from the end of the displaced
//! instructions on the function's frame and unwind data are its own (a
//! stack walk from inside it passes through the hook's frame to the
//! title's caller). The copy itself has no unwind data: a walk of a thread
//! caught in those few instructions reads it as a leaf.
//!
//! shortcut: there is no instruction decoder here. The caller names the
//! displaced bytes (whole instructions, five bytes or more, from the
//! disassembly of the one build the hook is for), and they are compared
//! with the image before anything is written, so another build is refused
//! and not broken. A moved instruction needs one thing changed, a
//! RIP-relative displacement, and the caller says where those lie.
//! Relative branches and calls cannot be displaced, nor can instructions
//! another branch of the function jumps to.

// `#[path]`: this stays a submodule of `detour`, declared in `lib.rs` already, so
// no crate-root change is needed. The items are public but not yet re-exported
// from `lib.rs` (which this patch does not touch): hence the allow.
#[path = "prologue.rs"]
#[allow(dead_code)]
pub mod prologue;

pub use prologue::{Entry, Prologue, PrologueError};

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, VirtualProtect};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// `jmp [rip+0]`, followed by the address.
const JUMP: [u8; 6] = [0xFF, 0x25, 0, 0, 0, 0];
const JUMP_LEN: usize = JUMP.len() + 8;
/// The most bytes a detour displaces: a five-byte jump can end inside an
/// instruction of up to fifteen.
const MAX_DISPLACED: usize = 19;
/// One detour's room in a page: the relay, the copy and the jump back.
const SLOT: usize = (JUMP_LEN + MAX_DISPLACED + JUMP_LEN).next_multiple_of(16);
const PAGE: usize = 0x1000;
/// How far from a function a page of an earlier detour may lie to serve it
/// too. A new page lies within 1 GiB (`crate::tls::near`), and a 32-bit
/// displacement reaches 2 GiB: the rest is for what the displaced
/// instructions address, elsewhere in the function's image.
const REACH: usize = 0x6000_0000;

/// Our pages and how much of each is used.
static PAGES: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

/// A slot of ours in a page within reach of `target`: its address. The slot
/// stays used even if the caller then fails.
fn reserve(target: usize) -> Result<usize, DetourError> {
    let mut pages = PAGES.lock().unwrap_or_else(|e| e.into_inner());
    let serves = |&(page, used): &(usize, usize)| page.abs_diff(target) <= REACH && used + SLOT <= PAGE;
    let index = match pages.iter().position(serves) {
        Some(index) => index,
        None => {
            let page = crate::tls::near(target, 0).map_err(|_| DetourError::NoRoom(target))?;
            pages.push((page as usize, 0));
            pages.len() - 1
        }
    };
    let (page, used) = pages[index];
    pages[index].1 = used + SLOT;
    Ok(page + used)
}

#[derive(Debug, thiserror::Error)]
pub enum DetourError {
    #[error("a detour displaces 5 to {MAX_DISPLACED} bytes and a patch as many as it replaces, not {0}")]
    Length(usize),
    #[error("a displacement at {0} is not inside the displaced bytes")]
    Displacement(usize),
    #[error("the code at {0:#x} is not the code the hook was written for")]
    OtherCode(usize),
    #[error("no free page near {0:#x}")]
    NoRoom(usize),
    #[error("{0:#x} is out of reach of a 32-bit displacement")]
    Reach(usize),
    #[error("the code at {0:#x} cannot be made writable")]
    Protect(usize),
    #[error("the prologue at {0:#x} cannot be moved: {1}")]
    Prologue(usize, PrologueError),
}

/// Puts `hook` in place of the function at `target`, whose first bytes are
/// `displaced`, and stores in `original` what to call for the function as
/// it was (same signature), before the first call can reach the hook.
/// `rip_relative` holds the offsets in `displaced` of the 32-bit
/// displacements of RIP-relative operands. On an error the function is as
/// it was.
///
/// # Safety
/// `target` is the start of a function in mapped code whose first
/// `displaced.len()` bytes are whole instructions that no branch targets and
/// that hold no relative branch; `hook` has the function's signature and
/// lives as long as the process; no thread is executing those bytes (the
/// write over them is not atomic: detours go in before the title runs).
pub unsafe fn detour(
    target: usize,
    displaced: &[u8],
    rip_relative: &[usize],
    hook: usize,
    original: &AtomicUsize,
) -> Result<(), DetourError> {
    let len = displaced.len();
    if !(5..=MAX_DISPLACED).contains(&len) {
        return Err(DetourError::Length(len));
    }
    if let Some(&at) = rip_relative.iter().find(|&&at| at + 4 > len) {
        return Err(DetourError::Displacement(at));
    }
    // SAFETY: mapped code, by contract.
    if unsafe { std::slice::from_raw_parts(target as *const u8, len) } != displaced {
        return Err(DetourError::OtherCode(target));
    }
    let relay = reserve(target)?;
    let copy = relay + JUMP_LEN;

    let mut code = Vec::with_capacity(SLOT);
    code.extend_from_slice(&JUMP);
    code.extend_from_slice(&(hook as u64).to_le_bytes());
    code.extend_from_slice(displaced);
    for &at in rip_relative {
        // The operand is where it was; the instruction is not.
        let field = JUMP_LEN + at;
        let old = i32::from_le_bytes(code[field..field + 4].try_into().expect("four bytes"));
        let aimed = (target + at + 4).wrapping_add_signed(old as isize);
        let new = i32::try_from(aimed as i64 - (copy + at + 4) as i64)
            .map_err(|_| DetourError::Reach(aimed))?;
        code[field..field + 4].copy_from_slice(&new.to_le_bytes());
    }
    code.extend_from_slice(&JUMP);
    code.extend_from_slice(&((target + len) as u64).to_le_bytes());
    let jump = i32::try_from(relay as i64 - (target + 5) as i64)
        .map_err(|_| DetourError::Reach(relay))?;

    // SAFETY: the displaced bytes, by contract not running, are whole instructions.
    unsafe { install(target, len, relay, &code, jump, original) }?;
    tracing::trace!(
        target = format_args!("{target:#x}"),
        relay = format_args!("{relay:#x}"),
        hook = format_args!("{hook:#x}"),
        "detour: placed"
    );
    Ok(())
}

/// [`detour`] with the instructions it displaces decoded from the prologue of
/// the function at `target` (whose end is `end`) instead of named by the
/// caller: whole instructions of five bytes or more, with RIP-relative
/// operands, stack operands and direct branches moved where they must be (see
/// [`Prologue`]). What the prologue cannot be moved with is refused, and
/// nothing is written.
///
/// # Safety
/// `[target, end)` is a whole function of mapped code that starts at an
/// instruction; `hook` has the function's signature and lives as long as the
/// process; no thread is executing the prologue (detours go in before the
/// title runs).
#[allow(dead_code)] // not re-exported from lib.rs yet (this patch does not touch it)
pub unsafe fn detour_prologue(
    target: usize,
    end: usize,
    hook: usize,
    original: &AtomicUsize,
) -> Result<(), DetourError> {
    if end.saturating_sub(target) < 5 {
        return Err(DetourError::Length(end.saturating_sub(target)));
    }
    // SAFETY: mapped code, by contract.
    let code = unsafe { std::slice::from_raw_parts(target as *const u8, end - target) };
    let prologue = Prologue::decode(target, code, 5, Entry::Call)
        .map_err(|e| DetourError::Prologue(target, e))?;
    let len = prologue.len();
    let relay = reserve(target)?;
    let copy = relay + JUMP_LEN;
    let mut bytes = Vec::with_capacity(SLOT);
    bytes.extend_from_slice(&JUMP);
    bytes.extend_from_slice(&(hook as u64).to_le_bytes());
    prologue.emit(copy, &mut bytes).map_err(|e| DetourError::Prologue(target, e))?;
    if bytes.len() + JUMP_LEN > SLOT {
        return Err(DetourError::Length(bytes.len() + JUMP_LEN));
    }
    bytes.extend_from_slice(&JUMP);
    bytes.extend_from_slice(&((target + len) as u64).to_le_bytes());
    let jump = i32::try_from(relay as i64 - (target + 5) as i64)
        .map_err(|_| DetourError::Reach(relay))?;
    tracing::trace!(
        target = format_args!("{target:#x}"),
        relay = format_args!("{relay:#x}"),
        hook = format_args!("{hook:#x}"),
        reach = format_args!("{:#x?}", prologue.reach()),
        calls = prologue.calls(),
        "detour: prologue decoded"
    );
    // SAFETY: the prologue's bytes, by contract not running, are whole instructions.
    unsafe { install(target, len, relay, &bytes, jump, original) }
}

/// Writes `code` (a relay and its copy) at the slot `relay`, publishes the
/// copy in `original`, and puts the jump `jump` over the `len` bytes at
/// `target`.
///
/// # Safety
/// `relay` is a slot of ours reserved for `target` and `code` fits it; the
/// `len` bytes at `target` are whole instructions no thread is executing.
unsafe fn install(
    target: usize,
    len: usize,
    relay: usize,
    code: &[u8],
    jump: i32,
    original: &AtomicUsize,
) -> Result<(), DetourError> {
    // SAFETY: our page, executable whenever a detour in it can run (other
    // slots of it may be running now); then the function's first bytes, by
    // contract, made writable for the jump and given their protection back.
    unsafe {
        let mut old = 0u32;
        if VirtualProtect(relay as *const _, code.len(), PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Err(DetourError::Protect(relay));
        }
        std::ptr::copy_nonoverlapping(code.as_ptr(), relay as *mut u8, code.len());
        VirtualProtect(relay as *const _, code.len(), PAGE_EXECUTE_READ, &mut old);
        FlushInstructionCache(GetCurrentProcess(), relay as *const _, code.len());
        original.store(relay + JUMP_LEN, Ordering::Release);

        if VirtualProtect(target as *const _, len, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Err(DetourError::Protect(target));
        }
        let entry = std::slice::from_raw_parts_mut(target as *mut u8, len);
        // The jump, and traps over what is left of the last instruction.
        entry[0] = 0xE9;
        entry[1..5].copy_from_slice(&jump.to_le_bytes());
        entry[5..].fill(0xCC);
        VirtualProtect(target as *const _, len, old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), target as *const _, len);
    }
    Ok(())
}

/// The 32-bit displacement that takes a five-byte jump or call at `target`
/// to `hook`: to the hook itself where it is in reach, else to a relay
/// (`jmp [rip+0]; <hook>`) in a page of ours near `target`.
fn reach(target: usize, hook: usize) -> Result<i32, DetourError> {
    let aim = |to: usize| i32::try_from(to as i64 - (target + 5) as i64).ok();
    if let Some(jump) = aim(hook) {
        return Ok(jump);
    }
    let relay = reserve(target)?;
    let jump = aim(relay).ok_or(DetourError::Reach(relay))?;
    let mut code = Vec::with_capacity(JUMP_LEN);
    code.extend_from_slice(&JUMP);
    code.extend_from_slice(&(hook as u64).to_le_bytes());
    // SAFETY: our page, executable whenever a detour in it can run.
    unsafe {
        let mut old = 0u32;
        if VirtualProtect(relay as *const _, JUMP_LEN, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Err(DetourError::Protect(relay));
        }
        std::ptr::copy_nonoverlapping(code.as_ptr(), relay as *mut u8, code.len());
        VirtualProtect(relay as *const _, JUMP_LEN, PAGE_EXECUTE_READ, &mut old);
        FlushInstructionCache(GetCurrentProcess(), relay as *const _, code.len());
    }
    Ok(jump)
}

/// Puts `hook` in place of the function at `target` for good: the
/// function's entry jumps to the hook (directly, or through a relay in a
/// page of ours when the hook is out of a 32-bit jump's reach) and nothing
/// that can run the function as it was is kept. `entry` names the
/// function's first bytes, compared with the image before anything is
/// written, so another build is refused and not broken. On an error the
/// function is as it was.
///
/// The bytes the jump covers are never run again, so unlike [`detour`]'s
/// they may hold a relative call or branch, or a RIP-relative operand. What
/// is still required: `entry` is whole instructions of five bytes or more
/// (the jump's five, with traps over the rest of the last), no thread is
/// inside them while they are written, and the function is at least as long
/// as the jump.
///
/// # Safety
/// `target` is the start of a function in mapped code, at least five bytes
/// long, whose first bytes are `entry`; `hook` has the function's signature
/// and does all the function did that its callers rely on, and lives as long
/// as the process; no thread is executing those bytes (replacements go in
/// before the title runs).
pub unsafe fn replace(target: usize, entry: &[u8], hook: usize) -> Result<(), DetourError> {
    let len = entry.len();
    if !(5..=MAX_DISPLACED).contains(&len) {
        return Err(DetourError::Length(len));
    }
    // SAFETY: mapped code, by contract.
    if unsafe { std::slice::from_raw_parts(target as *const u8, len) } != entry {
        return Err(DetourError::OtherCode(target));
    }
    let jump = reach(target, hook)?;
    // SAFETY: the function's first bytes, by contract, made writable for the
    // jump and given their protection back.
    unsafe {
        let mut old = 0u32;
        if VirtualProtect(target as *const _, len, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            return Err(DetourError::Protect(target));
        }
        let bytes = std::slice::from_raw_parts_mut(target as *mut u8, len);
        bytes[0] = 0xE9;
        bytes[1..5].copy_from_slice(&jump.to_le_bytes());
        bytes[5..].fill(0xCC);
        VirtualProtect(target as *const _, len, old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), target as *const _, len);
    }
    tracing::trace!(
        target = format_args!("{target:#x}"),
        hook = format_args!("{hook:#x}"),
        "replacement: placed"
    );
    Ok(())
}

/// Makes the call at `target` (the five bytes `old`: `E8` and a 32-bit
/// displacement) call `hook` in place of the function it named; the
/// arguments and the return are the instruction's own, so `hook` has the
/// signature of the function it stands in for at this one site. On an error
/// the code is as it was.
///
/// # Safety
/// `target` is a direct call in mapped code whose bytes are `old`; `hook`
/// may be called there and lives as long as the process; no thread is
/// executing those bytes (they go in before the title runs).
pub unsafe fn call_site(target: usize, old: &[u8; 5], hook: usize) -> Result<(), DetourError> {
    if old[0] != 0xE8 {
        return Err(DetourError::OtherCode(target));
    }
    // SAFETY: mapped code, by contract.
    if unsafe { std::slice::from_raw_parts(target as *const u8, 5) } != old {
        return Err(DetourError::OtherCode(target));
    }
    let to = reach(target, hook)?;
    let mut new = [0xE8u8; 5];
    new[1..].copy_from_slice(&to.to_le_bytes());
    // SAFETY: as this function's contract.
    unsafe { patch(target, old, &new) }
}

/// `len` zeroed, writable bytes of ours that a 32-bit displacement in code
/// near `target` reaches, for a table of the title's moved out of its
/// image ([`patch`] then aims the instructions that address it). Never
/// freed.
pub fn near_data(target: usize, len: usize) -> Result<usize, DetourError> {
    crate::tls::near_block(target, 0, len).map(|p| p as usize).map_err(|_| DetourError::NoRoom(target))
}

/// Writes `new` over the bytes `old` of title code at `target` (whole
/// instructions of the same length). On an error the code is as it was.
///
/// # Safety
/// `target` is mapped code whose bytes `old` are whole instructions, and
/// `new` is code that may stand there; no thread is executing those bytes
/// (patches go in before the title runs).
pub unsafe fn patch(target: usize, old: &[u8], new: &[u8]) -> Result<(), DetourError> {
    let len = old.len();
    if len == 0 || new.len() != len {
        return Err(DetourError::Length(new.len()));
    }
    // SAFETY: mapped code, by contract; made writable for the write and
    // given its protection back.
    unsafe {
        if std::slice::from_raw_parts(target as *const u8, len) != old {
            return Err(DetourError::OtherCode(target));
        }
        let mut before = 0u32;
        if VirtualProtect(target as *const _, len, PAGE_EXECUTE_READWRITE, &mut before) == 0 {
            return Err(DetourError::Protect(target));
        }
        std::ptr::copy_nonoverlapping(new.as_ptr(), target as *mut u8, len);
        VirtualProtect(target as *const _, len, before, &mut before);
        FlushInstructionCache(GetCurrentProcess(), target as *const _, len);
    }
    Ok(())
}

/// Puts `stub` (position-independent code that ends in `ret` and leaves
/// every register the title's code at `target` still needs) in a page of
/// ours near `target` and writes a call to it over the instructions `old`
/// there (whole instructions, five bytes or more; what is left of them
/// becomes no-ops). The stub does what `old` did, and more. On an error the
/// code is as it was.
///
/// # Safety
/// `target` is mapped code whose bytes `old` are whole instructions that no
/// branch enters but at their first; `stub` may run in their place; no
/// thread is executing those bytes (stubs go in before the title runs).
pub unsafe fn call_stub(target: usize, old: &[u8], stub: &[u8]) -> Result<(), DetourError> {
    if !(5..=MAX_DISPLACED).contains(&old.len()) {
        return Err(DetourError::Length(old.len()));
    }
    if stub.len() > SLOT {
        return Err(DetourError::Length(stub.len()));
    }
    let at = reserve(target)?;
    // SAFETY: our page, executable whenever code in it can run.
    unsafe {
        let mut was = 0u32;
        if VirtualProtect(at as *const _, stub.len(), PAGE_EXECUTE_READWRITE, &mut was) == 0 {
            return Err(DetourError::Protect(at));
        }
        std::ptr::copy_nonoverlapping(stub.as_ptr(), at as *mut u8, stub.len());
        VirtualProtect(at as *const _, stub.len(), PAGE_EXECUTE_READ, &mut was);
        FlushInstructionCache(GetCurrentProcess(), at as *const _, stub.len());
    }
    let to = i32::try_from(at as i64 - (target + 5) as i64).map_err(|_| DetourError::Reach(at))?;
    let mut new = vec![0x90u8; old.len()];
    new[0] = 0xE8;
    new[1..5].copy_from_slice(&to.to_le_bytes());
    // SAFETY: as this function's contract.
    unsafe { patch(target, old, &new) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};

    /// A page of ours holding `code`, read and execute.
    fn code_page(code: &[u8]) -> usize {
        // SAFETY: a fresh allocation of ours.
        unsafe {
            let page = VirtualAlloc(std::ptr::null(), PAGE, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE)
                as usize;
            assert_ne!(page, 0);
            std::ptr::copy_nonoverlapping(code.as_ptr(), page as *mut u8, code.len());
            let mut old = 0u32;
            assert_ne!(VirtualProtect(page as *const _, PAGE, PAGE_EXECUTE_READ, &mut old), 0);
            page
        }
    }

    static ORIGINAL: AtomicUsize = AtomicUsize::new(0);

    /// Calls the function as it was and adds one, so a test tells the hook ran.
    unsafe extern "win64" fn hooked(rcx: usize) -> usize {
        // SAFETY: the trampoline `detour_prologue` stored, with the function's signature.
        let original = unsafe {
            std::mem::transmute::<usize, unsafe extern "win64" fn(usize) -> usize>(
                ORIGINAL.load(Ordering::Acquire),
            )
        };
        // SAFETY: the function as it was.
        (unsafe { original(rcx) }) + 1
    }

    #[test]
    fn a_detour_finds_the_prologue_and_the_hook_runs_after_it() {
        // sub rsp, 0x28; mov rax, rcx; add rsp, 0x28; ret
        let function = [0x48, 0x83, 0xEC, 0x28, 0x48, 0x8B, 0xC1, 0x48, 0x83, 0xC4, 0x28, 0xC3];
        let at = code_page(&function);
        // SAFETY: the page above holds a win64 function of one integer argument.
        let call = |x| unsafe {
            std::mem::transmute::<usize, unsafe extern "win64" fn(usize) -> usize>(at)(x)
        };
        assert_eq!(call(5), 5);
        // SAFETY: the function just written, idle, starting with whole instructions.
        unsafe {
            detour_prologue(at, at + function.len(), hooked as *const () as usize, &ORIGINAL)
        }
        .unwrap();
        assert_eq!(call(5), 6, "the hook ran after the moved prologue");
        // SAFETY: the patched prologue: a five-byte jump then traps.
        let entry = unsafe { std::slice::from_raw_parts(at as *const u8, 7) };
        assert_eq!((entry[0], &entry[5..]), (0xE9, &[0xCC, 0xCC][..]));
    }

    #[test]
    fn a_prologue_that_cannot_be_moved_is_refused_and_nothing_is_written() {
        // push rbp; mov rbp, rsp; sub rsp, 0x28; mov rax, rcx; leave; ret
        let function = [
            0x55, 0x48, 0x89, 0xE5, 0x48, 0x83, 0xEC, 0x28, 0x48, 0x8B, 0xC1, 0xC9, 0xC3,
        ];
        let at = code_page(&function);
        let unused = AtomicUsize::new(0);
        // SAFETY: the page above, idle.
        let refused = unsafe {
            detour_prologue(at, at + function.len(), hooked as *const () as usize, &unused)
        };
        assert!(matches!(
            refused,
            Err(DetourError::Prologue(_, PrologueError::Unsupported { at: 1, .. }))
        ));
        // SAFETY: the page above, untouched.
        assert_eq!(
            unsafe { std::slice::from_raw_parts(at as *const u8, function.len()) },
            function
        );
        assert_eq!(unused.load(Ordering::Relaxed), 0);
    }
}
