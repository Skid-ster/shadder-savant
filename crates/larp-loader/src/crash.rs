//! Names the faulting code when title code crashes.
//!
//! A vectored handler sees every exception first, so it only prints the
//! kinds that end a process (access violations and the like, and
//! breakpoints: titles assert with `int3`, fatal without a debugger) as
//! first-chance, since a handler may still take them (ntdll's loader does
//! with its own probes). What nobody handles, of any kind (an uncaught C++
//! exception too), is reported from the unhandled-exception filter
//! (`report_unhandled`, which the runtime calls ahead of the title's own)
//! and appended to the crash log, with the title's last debug output, which
//! often states the reason, and a memory dump is written beside the log
//! (`crash_dump`). Panics of ours go to the crash log too.

use std::io::Write;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{
    EXCEPTION_ACCESS_VIOLATION, EXCEPTION_BREAKPOINT, EXCEPTION_ILLEGAL_INSTRUCTION,
    EXCEPTION_INT_DIVIDE_BY_ZERO, EXCEPTION_PRIV_INSTRUCTION, EXCEPTION_STACK_OVERFLOW, HMODULE,
};

use windows_sys::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, CONTEXT, EXCEPTION_POINTERS, M128A, RtlLookupFunctionEntry,
    RtlVirtualUnwind, SetUnhandledExceptionFilter, UNW_FLAG_NHANDLER,
};
use windows_sys::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleFileNameW, GetModuleHandleExW,
};
use windows_sys::Win32::System::Threading::GetCurrentThreadStackLimits;

const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
/// Frames listed per report.
pub(crate) const MAX_FRAMES: usize = 40;

/// The file crash reports are appended to, besides being printed.
static LOG: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Also appends every unhandled-exception report and panic to `file`, so a
/// crash can be read after the console is gone.
///
/// Also makes the thread that writes a crash's memory dump next to it
/// ([`crate::crash_dump::prepare`]).
pub fn log_crashes_to(file: std::path::PathBuf) {
    if let Some(folder) = file.parent() {
        crate::crash_dump::prepare(folder);
    }
    if LOG.set(file).is_ok() {
        let print = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            print(info);
            append_to_log(&format!(
                "larp: panic on thread {:?}: {info}\n{}",
                std::thread::current().name().unwrap_or("?"),
                title_output()
            ));
        }));
    }
}

/// Appends a failure that is not an exception (the host GPU's) to the crash
/// log, with the title's last debug output, and prints it.
pub fn log_crash(text: &str) {
    let text = format!("{text}
{}", title_output());
    let _ = std::io::stderr().write_all(text.as_bytes());
    append_to_log(&text);
}

fn append_to_log(text: &str) {
    let Some(file) = LOG.get() else { return };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let opened = std::fs::OpenOptions::new().create(true).append(true).open(file);
    if let Ok(mut f) = opened {
        let _ = write!(f, "unix time {now}, process {}\n{text}\n", std::process::id());
    }
}

/// The title's last lines of debug output, kept for crash reports.
static SAID: std::sync::Mutex<std::collections::VecDeque<String>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());
const SAID_LINES: usize = 8;

/// Keeps a line of the title's debug output for the next crash report.
pub fn note_title_output(line: &str) {
    if line.is_empty() {
        return;
    }
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.len() == SAID_LINES {
        said.pop_front();
    }
    said.push_back(line.to_owned());
}

/// The kept lines, one per report line; nothing if another thread holds
/// them (it may be the one that faulted).
fn title_output() -> String {
    let Ok(said) = SAID.try_lock() else {
        return String::new();
    };
    said.iter().map(|l| format!("  title said: {l}\n")).collect()
}

/// Install only the final crash reporter for tools that run the GPU driver
/// without loading the title. Do not intercept handled exceptions or emulate
/// any title instructions during offline shader compilation.
pub fn report_unhandled_crashes() {
    unsafe extern "system" fn filter(info: *const EXCEPTION_POINTERS) -> i32 {
        // SAFETY: the system passes the exception being dispatched.
        unsafe { report_unhandled(info) };
        EXCEPTION_CONTINUE_SEARCH
    }
    // SAFETY: the callback is valid until process exit and continues the
    // system's normal exception handling after reporting.
    unsafe { SetUnhandledExceptionFilter(Some(filter)) };
}

/// Installs the handlers; call once before running title code.
pub fn report_crashes() {
    // SAFETY: the handler stays valid for the process lifetime.
    unsafe { AddVectoredExceptionHandler(0, Some(handler)) };
    // The title later installs its own filter and calls report_unhandled first.
    report_unhandled_crashes();
    #[cfg(feature = "diagnostics")]
    crate::tls_watch::install();
}

/// What the vectored handler reports as it happens.
const FATAL: [i32; 6] = [
    EXCEPTION_ACCESS_VIOLATION,
    EXCEPTION_ILLEGAL_INSTRUCTION,
    EXCEPTION_PRIV_INSTRUCTION,
    EXCEPTION_INT_DIVIDE_BY_ZERO,
    EXCEPTION_STACK_OVERFLOW,
    EXCEPTION_BREAKPOINT,
];

/// Console CPUs are Zen 2: titles use AMD-only instructions Intel CPUs
/// lack. Does their job instead: `clzero` (`0f 01 fc`) zeroes the 64-byte
/// line at `rax`; `monitorx`/`mwaitx` (`0f 01 fa`/`fb`) are wait hints, so
/// a spin loop around them works with mwaitx as a yield.
unsafe fn emulate_amd_only(info: *mut EXCEPTION_POINTERS) -> bool {
    // SAFETY: the system passes valid exception pointers. The faulting
    // instruction's first byte was readable when the CPU fetched it, and
    // with it the rest of its page; that it still is rests on the title
    // not unmapping or protecting code another of its threads is running
    // (as `console_insn::emulate`, which reads it first, rests on it).
    unsafe {
        let record = &*(*info).ExceptionRecord;
        let context = &mut *(*info).ContextRecord;
        if record.ExceptionCode != EXCEPTION_ILLEGAL_INSTRUCTION {
            return false;
        }
        let code = context.Rip as *const u8;
        // Only bytes inside the faulting instruction's page are read, by
        // every form below: the next page may not be mapped, and an
        // instruction the CPU refused may be one byte long.
        let room = 0x1000 - (context.Rip as usize & 0xfff);
        let mut bytes = [0u8; 32];
        let n = room.min(bytes.len());
        std::ptr::copy_nonoverlapping(code, bytes.as_mut_ptr(), n);
        match bytes[..n] {
            [0x0f, 0x01, 0xfc, ..] => ((context.Rax & !63) as *mut u8).write_bytes(0, 64),
            [0x0f, 0x01, 0xfa, ..] => {}
            [0x0f, 0x01, 0xfb, ..] => std::thread::yield_now(),
            _ => {
                if let Some(pass) = clwb_loop(&bytes[..n])
                    && let Some(end) =
                        clwb_loop_end(*gpr(context, pass.base), *gpr(context, pass.limit))
                {
                    // A whole write-back loop in one exception (see `clwb_loop`).
                    let limit = *gpr(context, pass.limit);
                    *gpr(context, pass.base) = end;
                    let flags = cmp_flags(end, limit);
                    context.EFlags = context.EFlags & !CMP_FLAGS | flags;
                    context.Rip += pass.len as u64;
                    return true;
                }
                if let Some(len) = clwb_len(&bytes[..n]) {
                    // A write-back hint: the PC's memory is coherent, so it has nothing to do.
                    context.Rip += len as u64;
                    return true;
                }
                let Some(len) = sse4a(&bytes[..n], &mut context.Anonymous.FltSave.XmmRegisters) else {
                    return false;
                };
                context.Rip += len as u64;
                return true;
            }
        }
        context.Rip += 3;
    }
    true
}

/// `clwb m8` (`66 [rex] 0f ae /6`, a memory operand), which Intel CPUs before
/// Ice Lake lack: its length, or `None` for any other instruction or one
/// that does not end inside `code` (the bytes read of the faulting page).
fn clwb_len(code: &[u8]) -> Option<usize> {
    let at = if *code.get(1)? & 0xf0 == 0x40 { 2 } else { 1 };
    if *code.first()? != 0x66 || code.get(at..at + 2)? != [0x0f, 0xae] {
        return None;
    }
    let modrm = *code.get(at + 2)?;
    let (mode, rm) = (modrm >> 6, modrm & 7);
    if mode == 3 || (modrm >> 3) & 7 != 6 {
        return None;
    }
    let mut len = at + 3;
    let mut base = rm;
    if rm == 4 {
        base = *code.get(len)? & 7;
        len += 1;
    }
    len += match mode {
        0 if rm == 5 || (rm == 4 && base == 5) => 4,
        1 => 1,
        2 => 4,
        _ => 0,
    };
    (len <= code.len()).then_some(len)
}

/// A `clwb` write-back loop as the title's compilers build it, one cache line a
/// pass (`base` and `limit` any registers):
///
/// ```text
/// top: clwb [base]
///      add  base, 0x40
///      cmp  base, limit
///      jbe  top
/// ```
///
/// An exception costs about a microsecond and the title writes back whole
/// buffers this way while it loads, so the loop is done in one: `clwb` has
/// nothing to do on the PC, `base` ends past `limit` as the last pass leaves it.
struct ClwbLoop {
    base: u8,
    limit: u8,
    /// Bytes from `clwb` to the instruction after `jbe`.
    len: usize,
}

/// The `base` a [`clwb_loop`] leaves when it ends without `add base, 0x40`
/// carrying past `u64::MAX`, or `None` if it would (the loop is then left to
/// the processor, its `clwb` done alone).
fn clwb_loop_end(base: u64, limit: u64) -> Option<u64> {
    let step = if base <= limit {
        ((limit - base) / 64 + 1).checked_mul(64)?
    } else {
        64
    };
    let end = base.checked_add(step)?;
    (end > limit).then_some(end)
}

fn clwb_loop(code: &[u8]) -> Option<ClwbLoop> {
    // clwb [base]: 66 [40|41] 0f ae, ModRM mod 00, reg 6, no SIB or displacement.
    let (rex, at) = match code.get(1)? {
        0x40 | 0x41 => (code[1], 2),
        _ => (0, 1),
    };
    if *code.first()? != 0x66 || code.get(at..at + 2)? != [0x0f, 0xae] {
        return None;
    }
    let modrm = *code.get(at + 2)?;
    let rm = modrm & 7;
    if modrm >> 6 != 0 || (modrm >> 3) & 7 != 6 || rm == 4 || rm == 5 {
        return None;
    }
    let base = rm | (rex & 1) << 3;
    // add base, 0x40: REX.W(+B) 83 /0 ib.
    let add = at + 3;
    if *code.get(add..add + 4)? != [0x48 | base >> 3, 0x83, 0xc0 | (base & 7), 0x40] {
        return None;
    }
    // cmp base, limit: REX.W 39 /r with base in r/m.
    let cmp = add + 4;
    let &[cmp_rex @ 0x48..=0x4f, 0x39, cmp_modrm] = code.get(cmp..cmp + 3)? else {
        return None;
    };
    if cmp_modrm >> 6 != 3 || (cmp_modrm & 7 | (cmp_rex & 1) << 3) != base {
        return None;
    }
    let limit = (cmp_modrm >> 3) & 7 | (cmp_rex & 4) << 1;
    // jbe top.
    let jump = cmp + 3;
    let len = jump + 2;
    if *code.get(jump)? != 0x76 || i64::from(*code.get(jump + 1)? as i8) != -(len as i64) {
        return None;
    }
    (limit != base).then_some(ClwbLoop { base, limit, len })
}

/// The general register numbered `n` as instructions encode it.
fn gpr(context: &mut CONTEXT, n: u8) -> &mut u64 {
    match n & 15 {
        0 => &mut context.Rax,
        1 => &mut context.Rcx,
        2 => &mut context.Rdx,
        3 => &mut context.Rbx,
        4 => &mut context.Rsp,
        5 => &mut context.Rbp,
        6 => &mut context.Rsi,
        7 => &mut context.Rdi,
        8 => &mut context.R8,
        9 => &mut context.R9,
        10 => &mut context.R10,
        11 => &mut context.R11,
        12 => &mut context.R12,
        13 => &mut context.R13,
        14 => &mut context.R14,
        _ => &mut context.R15,
    }
}

/// The status flags `cmp a, b` leaves (CF, PF, AF, ZF, SF, OF) as `EFLAGS` bits.
fn cmp_flags(a: u64, b: u64) -> u32 {
    let r = a.wrapping_sub(b);
    u32::from(a < b)
        | u32::from((r as u8).count_ones().is_multiple_of(2)) << 2
        | (((a ^ b ^ r) >> 4) as u32 & 1) << 4
        | u32::from(r == 0) << 6
        | ((r >> 63) as u32) << 7
        | ((((a ^ b) & (a ^ r)) >> 63) as u32) << 11
}
const CMP_FLAGS: u32 = 0x8d5;

/// SSE4a's `extrq`/`insertq` (register forms, the only ones there are) on
/// the saved XMM registers; returns the instruction's length, or `None`
/// for any other instruction or one that does not end inside `code` (the
/// bytes read of the faulting page).
fn sse4a(code: &[u8], xmm: &mut [M128A; 16]) -> Option<usize> {
    let b = |i: usize| code.get(i).copied();
    let prefix = b(0)?;
    if !matches!(prefix, 0x66 | 0xf2) {
        return None;
    }
    let (rex, at) = if b(1)? & 0xf0 == 0x40 {
        (b(1)?, 2)
    } else {
        (0, 1)
    };
    if b(at)? != 0x0f || !matches!(b(at + 1)?, 0x78 | 0x79) {
        return None;
    }
    let modrm = b(at + 2)?;
    if modrm >> 6 != 3 {
        return None;
    }
    let dst = usize::from((modrm >> 3) & 7 | (rex & 4) << 1);
    let src = usize::from(modrm & 7 | (rex & 1) << 3);
    let immediate = b(at + 1)? == 0x78;
    let (fields, len) = if immediate {
        ((b(at + 3)?, b(at + 4)?), at + 5)
    } else {
        // extrq reads its fields from src's low half, insertq from its high.
        let f = if prefix == 0x66 { xmm[src].Low } else { xmm[src].High as u64 };
        ((f as u8, (f >> 8) as u8), at + 3)
    };
    let (n, at_bit) = (u32::from(fields.0 & 63), u32::from(fields.1 & 63));
    let bits = if n == 0 { 64 } else { n };
    let mask = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
    if prefix == 0x66 {
        // extrq: register form takes its fields from src, works on dst.
        if immediate && (modrm >> 3) & 7 != 0 {
            return None;
        }
        let target = if immediate { src } else { dst };
        xmm[target].Low = (xmm[target].Low >> at_bit) & mask;
    } else {
        let value = (xmm[src].Low & mask) << at_bit;
        xmm[dst].Low = xmm[dst].Low & !(mask << at_bit) | value;
    }
    Some(len)
}

pub(crate) unsafe extern "system" fn handler(info: *mut EXCEPTION_POINTERS) -> i32 {
    // SAFETY: the system passes valid exception pointers.
    let fault = unsafe { &*(*info).ExceptionRecord };
    if fault.ExceptionCode == EXCEPTION_ACCESS_VIOLATION
        // SAFETY: the faulting thread's context for this exception.
        && crate::parachute_guard::recover(fault, unsafe { &mut *(*info).ContextRecord })
    {
        return -1; // EXCEPTION_CONTINUE_EXECUTION
    }
    // an instruction of the console's CPU this one lacks: emulated, the title goes on
    if fault.ExceptionCode == EXCEPTION_ILLEGAL_INSTRUCTION {
        // SAFETY: the faulting thread's context, for the exception being dispatched.
        let r = unsafe { crate::console_insn::emulate(&mut *(*info).ContextRecord) };
        if r != 0 {
            return r;
        }
    }
    // SAFETY: the system passes valid exception pointers.
    if unsafe { emulate_amd_only(info) } {
        return -1; // EXCEPTION_CONTINUE_EXECUTION
    }
    if FATAL.contains(&fault.ExceptionCode) {
        // SAFETY: as above.
        unsafe { report("first-chance exception", info, false) };
    }
    EXCEPTION_CONTINUE_SEARCH
}

/// For an unhandled-exception filter: reports the exception that is about
/// to end the process, and appends it to the crash log.
///
/// # Safety
/// `info` comes from the system, for an exception being dispatched.
pub unsafe fn report_unhandled(info: *const EXCEPTION_POINTERS) {
    // SAFETY: forwarded from the caller.
    unsafe { report("unhandled exception", info, true) };
    // SAFETY: as above.
    unsafe { dump(info) };
}

/// Writes a memory dump next to the crash log (`LARP_CRASH_DUMP`, see
/// [`crate::crash_dump`]) and says where, on the console and in the log.
///
/// # Safety
/// See [`report_unhandled`].
unsafe fn dump(info: *const EXCEPTION_POINTERS) {
    // SAFETY: forwarded from the caller.
    let line = match unsafe { crate::crash_dump::write(info) } {
        Ok((path, size)) => format!("larp: memory dump written: {} ({} MB)", path.display(), size >> 20),
        Err(why) => format!("larp: no memory dump: {why}"),
    };
    eprintln!("{line}");
    append_to_log(&line);
}

/// Diagnostic pointers may be stale. Let Windows check the source range and
/// discard partial reads instead of faulting again inside the crash reporter.
fn diagnostic_read(address: usize, bytes: &mut [u8]) -> bool {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    if address == 0 || address.checked_add(bytes.len()).is_none() {
        return false;
    }
    let mut copied = 0;
    // SAFETY: the destination is a writable slice. Windows checks the source.
    let ok = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            address as *const _,
            bytes.as_mut_ptr().cast(),
            bytes.len(),
            &mut copied,
        )
    };
    ok != 0 && copied == bytes.len()
}

fn diagnostic_bytes<const N: usize>(address: usize) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    diagnostic_read(address, &mut bytes).then_some(bytes)
}

/// Up to one x86 instruction, without probing beyond the faulting page.
fn instruction_bytes(at: usize) -> String {
    let mut buffer = [0; 15];
    let n = (0x1000 - (at & 0xfff)).min(buffer.len());
    let bytes = &mut buffer[..n];
    if !diagnostic_read(at, bytes) {
        return "unreadable".into();
    }
    let hex: Vec<_> = bytes.iter().map(|b| format!("{b:02x}")).collect();
    hex.join(" ")
}

/// Look for the NUL terminator in bounded chunks, never probing the next
/// page until we know we need it.
fn diagnostic_string(mut at: usize) -> Option<String> {
    const LIMIT: usize = 1024;
    let mut text = Vec::new();
    let mut chunk = [0; 64];
    while text.len() < LIMIT {
        let n = chunk.len().min(LIMIT - text.len()).min(0x1000 - (at & 0xfff));
        if !diagnostic_read(at, &mut chunk[..n]) {
            return None;
        }
        if let Some(end) = chunk[..n].iter().position(|&b| b == 0) {
            text.extend_from_slice(&chunk[..end]);
            return Some(String::from_utf8_lossy(&text).into_owned());
        }
        text.extend_from_slice(&chunk[..n]);
        at = at.checked_add(n)?;
    }
    None
}

/// MSVC's code for a C++ throw, and its magic first parameter.
const CPP_EXCEPTION: i32 = 0xE06D_7363_u32 as i32;
const CPP_MAGIC: usize = 0x1993_0520;

/// MSVC rethrows have no ThrowInfo. Otherwise use the first catchable
/// type for the name, even when the object or an optional base is unreadable.
fn thrown(p: &[usize]) -> String {
    let [CPP_MAGIC, object, info, image, ..] = *p else {
        return "unknown type".into();
    };
    if info == 0 {
        return "rethrow".into();
    }
    if image == 0 {
        return "unknown type".into();
    }
    throw_detail(object, info, image).unwrap_or_else(|| "unknown type".into())
}

fn throw_detail(object: usize, info: usize, image: usize) -> Option<String> {
    let word = |at| diagnostic_bytes(at).map(u32::from_le_bytes);
    let rva = |at| {
        let offset = word(at)?;
        if offset == 0 {
            return None;
        }
        image.checked_add(offset as usize)
    };
    // ThrowInfo +12 names the catchable type array (count, then RVAs).
    let types = rva(info.checked_add(12)?)?;
    let count = word(types)? as usize;
    if count == 0 {
        return None;
    }
    let catchable = |i: usize| {
        let kind = rva(types.checked_add(4 + 4 * i)?)?;
        let descriptor = rva(kind.checked_add(4)?)?;
        let name = diagnostic_string(descriptor.checked_add(16)?)?;
        Some((kind, name))
    };
    let (kind, mut first) = catchable(0)?;
    if object == 0 {
        return Some(first);
    }
    if matches!(first.as_str(), ".H" | ".I" | ".J" | ".K") {
        if let Some(value) = word(object) {
            first.push_str(&format!(" = {value:#010x}"));
        }
        return Some(first);
    }

    // Bound the search even if the array count was damaged. A derived type
    // may have another base before std::exception. Its PMD gives the byte
    // displacement (+8). Skip virtual bases (+12 != -1) and their tables.
    const STD_EXCEPTION: &str = ".?AVexception@std@@";
    let message = || {
        let base = if first == STD_EXCEPTION {
            kind
        } else {
            (1..count.min(64)).find_map(|i| {
                let (base, name) = catchable(i)?;
                (name == STD_EXCEPTION).then_some(base)
            })?
        };
        if word(base.checked_add(12)?)? != u32::MAX {
            return None;
        }
        let displacement = word(base.checked_add(8)?)? as i32;
        let message_ptr = object
            .checked_add_signed(displacement as isize)?
            .checked_add(size_of::<usize>())?;
        diagnostic_string(usize::from_le_bytes(diagnostic_bytes(message_ptr)?))
    };
    if let Some(text) = message() {
        first.push_str(": ");
        first.push_str(&text);
    }
    Some(first)
}

// A closed stderr pipe must not panic in an exception callback or lose the file report.
fn report_line(stderr: &mut impl Write, text: &mut String, line: &str) {
    text.push_str(line);
    text.push('\n');
    let _ = writeln!(stderr, "{line}");
}

/// # Safety
/// See [`report_unhandled`].
unsafe fn report(what: &str, info: *const EXCEPTION_POINTERS, to_file: bool) {
    // SAFETY: the system passes valid exception pointers.
    let (record, context) = unsafe { (&*(*info).ExceptionRecord, &*(*info).ContextRecord) };
    let code = record.ExceptionCode;
    let at = record.ExceptionAddress as usize;
    let p = record.ExceptionInformation;
    let detail = if code == EXCEPTION_ACCESS_VIOLATION {
        let kind = match p[0] {
            0 => "read",
            1 => "write",
            _ => "execute",
        };
        format!(" ({kind} {:#x}: {})", p[1], memory_at(p[1]))
    } else if code == CPP_EXCEPTION && record.NumberParameters >= 4 && p[0] == CPP_MAGIC {
        format!(" (C++ {} thrown)", thrown(&p))
    } else if code == EXCEPTION_ILLEGAL_INSTRUCTION || code == EXCEPTION_PRIV_INSTRUCTION {
        format!(" (code {})", instruction_bytes(at))
    } else {
        String::new()
    };
    // Printed line by line (a fault while unwinding must not lose the
    // lines before it), and kept for the file.
    let mut text = String::new();
    let mut stderr = std::io::stderr();
    let mut line = |l: String| report_line(&mut stderr, &mut text, &l);
    line(format!(
        "larp: {what} {:#010x} at {}{detail}",
        code as u32,
        locate(at)
    ));
    line(format!(
        "  rax {:#x} rbx {:#x} rcx {:#x} rdx {:#x} rsi {:#x} rdi {:#x} rsp {:#x} rbp {:#x}",
        context.Rax,
        context.Rbx,
        context.Rcx,
        context.Rdx,
        context.Rsi,
        context.Rdi,
        context.Rsp,
        context.Rbp
    ));
    line(format!(
        "  r8 {:#x} r9 {:#x} r10 {:#x} r11 {:#x} r12 {:#x} r13 {:#x} r14 {:#x} r15 {:#x}",
        context.R8,
        context.R9,
        context.R10,
        context.R11,
        context.R12,
        context.R13,
        context.R14,
        context.R15
    ));
    for (i, pc) in unwind(*context).into_iter().enumerate() {
        line(format!("  #{i:<2} {}", locate(pc as usize)));
    }
    // A breakpoint is a title assertion. One of them fires on a pointer
    // read from the thread's static block (the texture-request job's lists
    // at +0x188 to +0x1C8): the words
    // there say how wide the write that spoiled it was.
    if code as u32 == 0x8000_0003 {
        if let Some(index) = crate::tls::title_tls_index() {
            let array: usize;
            // SAFETY: the thread's TLS array pointer, a plain load.
            unsafe { std::arch::asm!("mov {}, gs:[0x58]", out(reg) array, options(nostack, readonly, preserves_flags)) };
            // SAFETY: the array has the title's slot; its block, if the
            // thread has one, is larger than the words read.
            let block = if array == 0 { 0 } else { unsafe { ((array + index as usize * 8) as *const usize).read() } };
            if block != 0 {
                // SAFETY: as above.
                let words: Vec<String> =
                    (0x180..0x1D0).step_by(8).map(|at| format!("{:#x}", unsafe { ((block + at) as *const u64).read() })).collect();
                line(format!("  the title's thread-local block at {block:#x}, +0x180 to +0x1c8: {}", words.join(" ")));
                #[cfg(feature = "diagnostics")]
                line(crate::tls_watch::at_assertion(block));
            }
        }
    }
    if to_file {
        let said = title_output();
        text.push_str(&said);
        let _ = stderr.write_all(said.as_bytes());
        append_to_log(&text);
    }
}

/// Return addresses of the faulting thread's frames, from the faulting
/// instruction up, by the unwind data of each image (the Windows loader
/// registered it for title images too). Code without unwind data (our
/// thunks, leaf functions) is taken to have its return address at `rsp`.
pub(crate) fn unwind(context: CONTEXT) -> Vec<u64> {
    let (mut low, mut high) = (0, 0);
    // SAFETY: writes the current thread's stack bounds.
    unsafe { GetCurrentThreadStackLimits(&mut low, &mut high) };
    let mut frames = Vec::with_capacity(MAX_FRAMES);
    unwind_into(context, low, high, &mut frames);
    frames
}

/// A `CONTEXT` at the 16-byte alignment the unwind and capture functions need.
#[repr(C, align(16))]
pub(crate) struct Aligned16(pub(crate) CONTEXT);

/// [`unwind`] for any thread of the process, its stack being `low..high`;
/// pushes no more than `MAX_FRAMES`, so it does not allocate when `frames`
/// has that capacity (another thread may be suspended holding the heap).
pub(crate) fn unwind_into(context: CONTEXT, low: usize, high: usize, frames: &mut Vec<u64>) {
    // `RtlVirtualUnwind` writes the context with 16-byte aligned stores, and
    // windows-sys declares `CONTEXT` without that alignment: a by-value copy on
    // the stack can land 8 bytes off and fault (seen in a debug build).
    let mut aligned = Aligned16(context);
    let context = &mut aligned.0;
    frames.push(context.Rip);
    while frames.len() < MAX_FRAMES {
        // Stop where reading the stack would fault inside this handler.
        let rsp = context.Rsp as usize;
        if rsp < low || rsp + 8 > high {
            break;
        }
        let mut image = 0;
        // SAFETY: looks up the function table entry covering `Rip`, if any.
        let entry = unsafe { RtlLookupFunctionEntry(context.Rip, &mut image, null_mut()) };
        if entry.is_null() {
            // SAFETY: `rsp` is inside this thread's stack.
            context.Rip = unsafe { (rsp as *const u64).read() };
            context.Rsp += 8;
        } else {
            let (mut data, mut frame) = (null_mut(), 0);
            // SAFETY: `entry` belongs to `image`; the context is our copy.
            unsafe {
                RtlVirtualUnwind(
                    UNW_FLAG_NHANDLER,
                    image,
                    context.Rip,
                    entry,
                    context,
                    &mut data,
                    &mut frame,
                    null_mut(),
                )
            };
        }
        if context.Rip == 0 {
            break;
        }
        frames.push(context.Rip);
    }
}

/// `module+rva`, followed by the nearest export and the offset from it when
/// the module has one at or below the address; the bare address when it is
/// in no module.
pub fn locate(address: usize) -> String {
    let Some((name, base)) = module_at(address) else {
        return format!("{address:#x}");
    };
    let rva = address - base;
    let Ok(rva32) = u32::try_from(rva) else {
        return format!("{name}+{rva:#x}");
    };
    let mut symbol = [0u8; MAX_EXPORT_NAME];
    match nearest_export(base, rva32, &mut symbol) {
        // A static fallback for a non-UTF-8 name: `from_utf8` allocates nothing.
        Some((len, export)) => {
            let symbol = std::str::from_utf8(&symbol[..len]).unwrap_or("<export>");
            format!("{name}+{rva:#x} {symbol}+{:#x}", rva32 - export)
        }
        None => format!("{name}+{rva:#x}"),
    }
}

/// The module containing `address`: its file name and base address.
fn module_at(address: usize) -> Option<(String, usize)> {
    let mut module: HMODULE = std::ptr::null_mut();
    // SAFETY: looks up the module containing `address`; no reference taken.
    let found = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            address as *const u16,
            &mut module,
        )
    };
    if found == 0 {
        return None;
    }
    let mut path = [0u16; 260];
    // SAFETY: `module` is a loaded module; the buffer length is passed.
    let len = unsafe { GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32) };
    let path = String::from_utf16_lossy(&path[..len as usize]);
    let name = path.rsplit('\\').next().unwrap_or(&path).to_owned();
    Some((name, module as usize))
}

/// `module+rva`, without a symbol (for the memory map's prose).
fn module_of(address: usize) -> Option<String> {
    let (name, base) = module_at(address)?;
    Some(format!("{name}+{:#x}", address - base))
}

/// Longest export name kept for a report; longer ones are cut, and the
/// offset after them is still exact.
const MAX_EXPORT_NAME: usize = 128;

/// Where the PE32+ optional header keeps its fields.
const OPTIONAL_MAGIC: usize = 0;
const OPTIONAL_SIZE_OF_IMAGE: usize = 56;
const OPTIONAL_DIRECTORIES: usize = 112;
const PE32_PLUS_MAGIC: u16 = 0x20b;
/// The export directory is data directory 0.
const EXPORT_DIRECTORY_INDEX: usize = 0;
/// `IMAGE_EXPORT_DIRECTORY` fields used here.
const EXPORT_NUMBER_OF_NAMES: usize = 0x18;
const EXPORT_ADDRESS_OF_FUNCTIONS: usize = 0x1c;
const EXPORT_ADDRESS_OF_NAMES: usize = 0x20;
const EXPORT_ADDRESS_OF_NAME_ORDINALS: usize = 0x24;
/// A loaded image's PE headers are mapped in its first page.
const HEADER_ROOM: usize = 0x1000;

fn read_u8(base: usize, size: usize, at: usize) -> Option<u8> {
    if at >= size {
        return None;
    }
    let address = base.checked_add(at)?;
    // SAFETY: `at` is inside the module's image, which is mapped and readable.
    Some(unsafe { (address as *const u8).read() })
}

fn read_u16(base: usize, size: usize, at: usize) -> Option<u16> {
    if at.checked_add(2)? > size {
        return None;
    }
    let address = base.checked_add(at)?;
    // SAFETY: as in `read_u8`; the two bytes are inside the image.
    Some(unsafe { (address as *const u16).read_unaligned() })
}

fn read_u32(base: usize, size: usize, at: usize) -> Option<u32> {
    if at.checked_add(4)? > size {
        return None;
    }
    let address = base.checked_add(at)?;
    // SAFETY: as in `read_u8`; the four bytes are inside the image.
    Some(unsafe { (address as *const u32).read_unaligned() })
}

/// The named export with the largest RVA at or below `rva` in the module at
/// `base`, written (NUL-terminated, cut to `name`) into `name`; returns its
/// stored length and RVA.
///
/// Walks the image's own export directory using only stack locals, so it
/// allocates nothing on the fault path, and bounds every read against
/// `SizeOfImage`, so a damaged directory yields `None` instead of a wild read.
fn nearest_export(base: usize, rva: u32, name: &mut [u8]) -> Option<(usize, u32)> {
    let pe = read_u32(base, HEADER_ROOM, 0x3c)? as usize;
    if read_u32(base, HEADER_ROOM, pe)? != 0x0000_4550 {
        return None;
    }
    let optional = pe.checked_add(24)?;
    if read_u16(base, HEADER_ROOM, optional.checked_add(OPTIONAL_MAGIC)?)? != PE32_PLUS_MAGIC {
        return None;
    }
    let size =
        read_u32(base, HEADER_ROOM, optional.checked_add(OPTIONAL_SIZE_OF_IMAGE)?)? as usize;
    let directory = optional.checked_add(OPTIONAL_DIRECTORIES + EXPORT_DIRECTORY_INDEX * 8)?;
    let export_rva = read_u32(base, size, directory)? as usize;
    if export_rva == 0 {
        return None;
    }
    let header = |field: usize| read_u32(base, size, export_rva.checked_add(field)?);
    let number_of_names = header(EXPORT_NUMBER_OF_NAMES)? as usize;
    let functions = header(EXPORT_ADDRESS_OF_FUNCTIONS)? as usize;
    let names = header(EXPORT_ADDRESS_OF_NAMES)? as usize;
    let ordinals = header(EXPORT_ADDRESS_OF_NAME_ORDINALS)? as usize;
    // A damaged count cannot spin the walk: the name table must fit the image.
    let max_names = size.checked_sub(names).map_or(0, |room| room / 4);
    let count = number_of_names.min(max_names);
    let mut best: Option<(u32, u32)> = None; // (function rva, name rva)
    for i in 0..count {
        let Some(name_rva) = read_u32(base, size, names + i * 4) else {
            continue;
        };
        let Some(ordinal) = read_u16(base, size, ordinals + i * 2) else {
            continue;
        };
        let Some(function) = read_u32(base, size, functions + ordinal as usize * 4) else {
            continue;
        };
        if function == 0 || function > rva {
            continue;
        }
        if best.is_none_or(|(best, _)| function > best) {
            best = Some((function, name_rva));
        }
    }
    let (function, name_rva) = best?;
    let stored = copy_export_name(base, size, name_rva as usize, name)?;
    Some((stored, function))
}

/// Copies the NUL-terminated export name at `name_rva` into `out`, cut to fit
/// with a terminator; returns how many bytes were stored. Stops at the buffer's
/// end, so a damaged name cannot make it walk the whole image.
fn copy_export_name(base: usize, size: usize, mut at: usize, out: &mut [u8]) -> Option<usize> {
    if out.len() < 2 {
        return None;
    }
    let mut stored = 0;
    while stored + 1 < out.len() {
        let byte = read_u8(base, size, at)?;
        if byte == 0 {
            break;
        }
        out[stored] = byte;
        stored += 1;
        at = at.checked_add(1)?;
    }
    if stored == 0 {
        return None;
    }
    out[stored] = 0;
    Some(stored)
}

/// What is at `address`, for an access violation there: nothing, memory
/// reserved but never committed, a guard page, or the protection the access
/// broke (with the module, for an image's pages). Each points at a different
/// cause: a wild pointer, an allocation whose commit failed, a stack
/// overrun, a write to code or constants.
fn memory_at(address: usize) -> String {
    use windows_sys::Win32::System::Memory::{
        MEM_FREE, MEM_IMAGE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE,
        PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, PAGE_GUARD,
        PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY, VirtualQuery,
    };
    // SAFETY: a zeroed MEMORY_BASIC_INFORMATION is valid.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: reads the address space's bookkeeping, not `address` itself.
    let n = unsafe { VirtualQuery(address as *const _, &mut info, size_of_val(&info)) };
    if n == 0 {
        // Above the process's address space: Windows reports a
        // non-canonical address as all ones.
        return "outside the address space".into();
    }
    let protect = match info.State {
        MEM_FREE => return "nothing mapped there".into(),
        MEM_RESERVE => return "reserved, never committed".into(),
        _ if info.Protect & PAGE_GUARD != 0 => return "a guard page".into(),
        _ => match info.Protect & 0xff {
            PAGE_NOACCESS => "no access".into(),
            PAGE_READONLY => "read-only".into(),
            PAGE_READWRITE => "read-write".into(),
            PAGE_WRITECOPY => "copy-on-write".into(),
            PAGE_EXECUTE => "execute-only".into(),
            PAGE_EXECUTE_READ => "read-execute".into(),
            PAGE_EXECUTE_READWRITE => "read-write-execute".into(),
            PAGE_EXECUTE_WRITECOPY => "copy-on-write, executable".into(),
            _ => format!("protection {:#x}", info.Protect),
        },
    };
    match module_of(address) {
        Some(module) if info.Type == MEM_IMAGE => format!("{protect}, in {module}"),
        _ => protect,
    }
}

#[cfg(test)]
mod clwb_loop_tests {
    use super::*;
    use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, EXCEPTION_RECORD};

    #[repr(align(32))]
    struct AlignedCode([u8; 32]);

    #[repr(align(16))]
    struct AlignedContext(CONTEXT);

    /// `base` and `limit` through one exception at the loop: the bytes
    /// stepped over and `base` after.
    fn run_loop(base: u64, limit: u64) -> (u64, u64) {
        // clwb [rax]; add rax, 0x40; cmp rax, rdx; jbe -13
        let mut code = AlignedCode([0xcc; 32]);
        let loop_bytes = [
            0x66, 0x0f, 0xae, 0x30, 0x48, 0x83, 0xc0, 0x40, 0x48, 0x39, 0xd0, 0x76, 0xf3,
        ];
        code.0[..loop_bytes.len()].copy_from_slice(&loop_bytes);

        let mut record: EXCEPTION_RECORD = unsafe { std::mem::zeroed() };
        record.ExceptionCode = EXCEPTION_ILLEGAL_INSTRUCTION;

        let mut ctx = AlignedContext(unsafe { std::mem::zeroed() });
        ctx.0.Rip = code.0.as_ptr() as u64;
        ctx.0.Rax = base;
        ctx.0.Rdx = limit;

        let mut ptrs = EXCEPTION_POINTERS {
            ExceptionRecord: &mut record,
            ContextRecord: &mut ctx.0,
        };

        assert!(unsafe { emulate_amd_only(&mut ptrs) });
        (ctx.0.Rip - code.0.as_ptr() as u64, ctx.0.Rax)
    }

    /// A loop whose last `add` would carry past `u64::MAX` is not done in
    /// one (the processor would go round again from a small `base`): its
    /// `clwb` alone is stepped over and the processor runs the rest.
    #[test]
    fn clwb_loop_does_not_overflow_near_u64_max() {
        assert_eq!(run_loop(0x1000, 0x1080), (13, 0x10c0));
        assert_eq!(run_loop(0x10c0, 0x1080), (13, 0x1100));
        assert_eq!(run_loop(0, u64::MAX - 63), (4, 0));
        assert_eq!(run_loop(0, u64::MAX - 10), (4, 0));
        assert_eq!(run_loop(u64::MAX - 16, 0x100), (4, u64::MAX - 16));
    }

    /// One exception at the last `code.len()` bytes of a page whose next
    /// page is reserved and not committed: whether it was emulated, and the
    /// bytes stepped over. A read past the page would fault here.
    fn at_page_end(code: &[u8]) -> (bool, u64) {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };
        // SAFETY: two pages reserved, the first committed; released below.
        let pages = unsafe { VirtualAlloc(std::ptr::null(), 0x2000, MEM_RESERVE, PAGE_NOACCESS) } as *mut u8;
        assert!(!pages.is_null());
        // SAFETY: the first page of the reservation.
        assert!(!unsafe { VirtualAlloc(pages.cast(), 0x1000, MEM_COMMIT, PAGE_READWRITE) }.is_null());
        // SAFETY: inside the committed page.
        let start = unsafe { pages.add(0x1000 - code.len()) };
        // SAFETY: as above, `code.len()` bytes to the page's end.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), start, code.len()) };

        // SAFETY: plain data, for which all zeros is a value.
        let mut record: EXCEPTION_RECORD = unsafe { std::mem::zeroed() };
        record.ExceptionCode = EXCEPTION_ILLEGAL_INSTRUCTION;
        // SAFETY: as above.
        let mut ctx = AlignedContext(unsafe { std::mem::zeroed() });
        ctx.0.Rip = start as u64;
        ctx.0.Rax = 0x1000;
        let mut ptrs = EXCEPTION_POINTERS {
            ExceptionRecord: &mut record,
            ContextRecord: &mut ctx.0,
        };
        // SAFETY: valid exception pointers, and `Rip` at readable bytes
        // that run to the end of their page, which is what the handler is
        // given by the system.
        let done = unsafe { emulate_amd_only(&mut ptrs) };
        let stepped = ctx.0.Rip - start as u64;
        // SAFETY: the reservation made above.
        unsafe { VirtualFree(pages.cast(), 0, MEM_RELEASE) };
        (done, stepped)
    }

    /// A whole `clwb` in the last four bytes of a page is emulated: the
    /// bytes left in the page are what is read, not a fixed count.
    #[test]
    fn a_clwb_at_the_end_of_a_page_is_emulated() {
        assert_eq!(at_page_end(&[0x66, 0x0f, 0xae, 0x30]), (true, 4)); // clwb [rax]
        assert_eq!(at_page_end(&[0x66, 0x41, 0x0f, 0xae, 0x31]), (true, 5)); // clwb [r9]
    }

    /// An instruction the CPU refused in the last bytes of a page, with
    /// the next page not there, is read no further than the page: no fault
    /// of the handler's own, and nothing emulated.
    #[test]
    fn a_short_refused_instruction_at_the_end_of_a_page_is_not_read_past() {
        for code in [&[0x06][..], &[0x66], &[0x0f], &[0xf2], &[0x0f, 0x01], &[0x66, 0x0f], &[0x66, 0x41, 0x0f, 0x78]] {
            assert_eq!(at_page_end(code), (false, 0), "{code:02x?}");
        }
    }

    #[test]
    fn sse4a_needs_all_immediate_bytes_before_advancing() {
        let insertq = [0xf2, 0x45, 0x0f, 0x78, 0xc1, 8, 16];
        for n in 1..insertq.len() {
            assert_eq!(at_page_end(&insertq[..n]), (false, 0));
        }
        assert_eq!(at_page_end(&insertq), (true, 7));
        assert_eq!(at_page_end(&[0x66, 0x0f, 0x79, 0xc1]), (true, 4));
    }

    #[test]
    fn clwb_loop_ends_are_checked() {
        assert_eq!(clwb_loop_end(0x1000, 0x1080), Some(0x10c0));
        assert_eq!(clwb_loop_end(0x10c0, 0x1080), Some(0x1100));
        assert_eq!(clwb_loop_end(0, u64::MAX - 10), None);
        assert_eq!(clwb_loop_end(u64::MAX - 16, 0x100), None);
        assert_eq!(clwb_loop_end(u64::MAX - 63, u64::MAX), None);
        assert_eq!(clwb_loop_end(u64::MAX - 127, u64::MAX - 64), Some(u64::MAX - 63));
    }

    #[test]
    fn clwb_lengths_stay_inside_the_bytes_read() {
        assert_eq!(clwb_len(&[0x66, 0x41, 0x0f, 0xae, 0x31]), Some(5)); // clwb [r9]
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0x30]), Some(4)); // clwb [rax]
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0x70, 0x40]), Some(5)); // clwb [rax+0x40]
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0xb0, 0, 1, 0, 0]), Some(8)); // [rax+disp32]
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0x34, 0x24]), Some(5)); // clwb [rsp]
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0x35, 0, 0, 0, 0]), Some(8)); // [rip+disp32]
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0x38]), None); // clflushopt, /7
        assert_eq!(clwb_len(&[0x0f, 0xae, 0x30]), None); // xsaveopt, no 66
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0xf0]), None); // register form
        // Cut off by the end of the page: no length past the bytes read.
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0xb0, 0, 1]), None);
        assert_eq!(clwb_len(&[0x66, 0x0f, 0xae, 0x34]), None);
        assert_eq!(clwb_len(&[0x66, 0x41, 0x0f]), None);
        assert_eq!(clwb_len(&[]), None);
    }
}

#[cfg(test)]
mod report_tests {
    use super::*;

    #[test]
    fn closed_stderr_pipe_preserves_report_lines() {
        let (reader, mut broken) = std::io::pipe().unwrap();
        drop(reader);
        assert!(broken.write_all(b"probe").is_err());

        let mut text = String::new();
        report_line(&mut broken, &mut text, "larp: unhandled exception");
        report_line(&mut broken, &mut text, "  #0  module+0x10");
        assert_eq!(text, "larp: unhandled exception\n  #0  module+0x10\n");
    }

    /// A module image as an MSVC throw describes it: `ThrowInfo` at +0x100,
    /// its catchable type array at +0x200, the types from +0x300 and their
    /// descriptors from +0x400 (64 bytes each). Each type: its decorated
    /// name and the displacement of that base in the thrown object.
    fn throw_image(types: &[(&str, i32)]) -> Vec<u8> {
        let mut image = vec![0u8; 0x1000];
        let mut put = |at: usize, v: u32| image[at..at + 4].copy_from_slice(&v.to_le_bytes());
        put(0x100 + 12, 0x200);
        put(0x200, types.len() as u32);
        for (i, &(_, mdisp)) in types.iter().enumerate() {
            let (kind, descriptor) = (0x300 + 0x20 * i, 0x400 + 0x40 * i);
            put(0x200 + 4 + 4 * i, kind as u32);
            put(kind + 4, descriptor as u32);
            put(kind + 8, mdisp as u32);
            put(kind + 12, u32::MAX); // pdisp -1: no virtual base
        }
        for (i, &(name, _)) in types.iter().enumerate() {
            let at = 0x400 + 0x40 * i + 16;
            image[at..at + name.len()].copy_from_slice(name.as_bytes());
        }
        image
    }

    fn parameters(image: &[u8], object: usize) -> [usize; 15] {
        let mut p = [0usize; 15];
        p[0] = CPP_MAGIC;
        p[1] = object;
        p[2] = image.as_ptr() as usize + 0x100;
        p[3] = image.as_ptr() as usize;
        p
    }

    #[test]
    fn thrown_integer_is_named_with_its_value() {
        let image = throw_image(&[(".J", 0)]);
        let value = 0x8007_000e_u32;
        let p = parameters(&image, &raw const value as usize);
        assert_eq!(thrown(&p), ".J = 0x8007000e");
    }

    #[test]
    fn thrown_standard_exception_is_named_with_its_message() {
        let image = throw_image(&[(".?AVruntime_error@std@@", 0), (".?AVexception@std@@", 0)]);
        let object: [usize; 3] = [0, c"invalid value".as_ptr() as usize, 0];
        let p = parameters(&image, object.as_ptr() as usize);
        assert_eq!(thrown(&p), ".?AVruntime_error@std@@: invalid value");
    }

    /// A class whose `std::exception` base is not its first (Boost's
    /// `wrapexcept<E>` has `clone_base` ahead of `E`): the message pointer
    /// follows the table pointer of that base, not of the object.
    #[test]
    fn thrown_standard_exception_is_read_at_its_base() {
        let image = throw_image(&[(".?AVwrapped@@", 0), (".?AVexception@std@@", 8)]);
        let object: [usize; 4] = [0, 0, c"late base".as_ptr() as usize, 0];
        let p = parameters(&image, object.as_ptr() as usize);
        assert_eq!(thrown(&p), ".?AVwrapped@@: late base");
    }

    #[test]
    fn negative_or_wrapping_base_displacements_are_checked() {
        let image = throw_image(&[(".?AVwrapped@@", 0), (".?AVexception@std@@", -8)]);
        let object: [usize; 3] = [0, c"earlier base".as_ptr() as usize, 0];
        let p = parameters(&image, object.as_ptr() as usize + 8);
        assert_eq!(thrown(&p), ".?AVwrapped@@: earlier base");
        assert_eq!(thrown(&parameters(&image, 1)), ".?AVwrapped@@");
    }

    /// A virtual `std::exception` base is found through the object's own
    /// tables, which the report does not walk.
    #[test]
    fn thrown_virtual_standard_exception_has_no_message() {
        let mut image = throw_image(&[(".?AVvirtual@@", 0), (".?AVexception@std@@", 0)]);
        image[0x320 + 12..0x320 + 16].copy_from_slice(&8u32.to_le_bytes()); // pdisp
        let object: [usize; 3] = [0, c"must not appear".as_ptr() as usize, 0];
        let p = parameters(&image, object.as_ptr() as usize);
        assert_eq!(thrown(&p), ".?AVvirtual@@");
    }

    #[test]
    fn rethrows_and_invalid_throw_info_are_safe_to_report() {
        assert_eq!(thrown(&[CPP_MAGIC, 0, 0, 0]), "rethrow");
        assert_eq!(thrown(&[CPP_MAGIC, 0, 1, 0]), "unknown type");
        assert_eq!(thrown(&[CPP_MAGIC, 0, 1, 1]), "unknown type");
        assert_eq!(thrown(&[CPP_MAGIC, 0, usize::MAX, 1]), "unknown type");
        assert_eq!(thrown(&[]), "unknown type");

        let mut image = throw_image(&[(".H", 0)]);
        let mut p = parameters(&image, 1);
        assert_eq!(thrown(&p), ".H");
        p[3] = usize::MAX;
        assert_eq!(thrown(&p), "unknown type");
        image[0x200..0x204].fill(0);
        assert_eq!(thrown(&parameters(&image, 0)), "unknown type");
    }

    #[test]
    fn damaged_or_absent_objects_keep_the_exception_type() {
        let image = throw_image(&[(".?AVexception@std@@", 0)]);
        let object: [usize; 3] = [0, 1, 0];
        for address in [0, 1, usize::MAX, object.as_ptr() as usize] {
            assert_eq!(thrown(&parameters(&image, address)), ".?AVexception@std@@");
        }
        let message = [b'x'; 1025];
        assert!(diagnostic_string(message.as_ptr() as usize).is_none());
    }

    #[test]
    fn diagnostic_reads_respect_the_last_accessible_byte() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE,
            VirtualAlloc, VirtualFree,
        };

        // SAFETY: reserve two pages, commit just the first, and initialize its last bytes.
        let pages = unsafe { VirtualAlloc(null_mut(), 8192, MEM_RESERVE, PAGE_NOACCESS) };
        assert!(!pages.is_null());
        // SAFETY: the first page is within the reservation.
        assert!(!unsafe { VirtualAlloc(pages, 4096, MEM_COMMIT, PAGE_READWRITE) }.is_null());
        let end = pages as usize + 4096;
        // SAFETY: the last four bytes of the committed page.
        unsafe { (pages.cast::<u8>().add(4092).cast::<[u8; 4]>()).write([b'x', 0, 0x0f, 0x01]) };
        assert_eq!(instruction_bytes(end - 2), "0f 01");
        assert_eq!(instruction_bytes(end), "unreadable");
        assert_eq!(diagnostic_string(end - 4).as_deref(), Some("x"));
        assert!(diagnostic_string(end - 2).is_none());
        assert!(diagnostic_bytes::<4>(end - 2).is_none());
        // SAFETY: release the entire reservation.
        assert_ne!(unsafe { VirtualFree(pages, 0, MEM_RELEASE) }, 0);
    }
}

#[cfg(test)]
mod export_tests {
    use super::*;

    /// A minimal PE32+ image in memory with one export directory: `exports`
    /// as (name, function rva) in table order. RVAs equal buffer offsets.
    fn export_image(exports: &[(&str, u32)]) -> Vec<u8> {
        const LFANEW: usize = 0x80;
        const OPTIONAL: usize = LFANEW + 24;
        const DIRECTORIES: usize = OPTIONAL + 112;
        const EXPORT_DIR: usize = 0x200;
        const NAMES: usize = 0x300;
        const ORDINALS: usize = 0x400;
        const FUNCTIONS: usize = 0x500;
        const STRINGS: usize = 0x600;
        let mut image = vec![0u8; 0x2000];
        let put = |image: &mut [u8], at: usize, v: u32| {
            image[at..at + 4].copy_from_slice(&v.to_le_bytes());
        };
        put(&mut image, 0x3c, LFANEW as u32);
        image[LFANEW..LFANEW + 4].copy_from_slice(b"PE\0\0");
        image[OPTIONAL..OPTIONAL + 2].copy_from_slice(&0x20bu16.to_le_bytes());
        put(&mut image, OPTIONAL + 56, 0x2000); // SizeOfImage
        put(&mut image, OPTIONAL + 108, 16); // NumberOfRvaAndSizes
        if exports.is_empty() {
            return image;
        }
        put(&mut image, DIRECTORIES, EXPORT_DIR as u32);
        put(&mut image, DIRECTORIES + 4, 0x40);
        put(&mut image, EXPORT_DIR + 0x14, exports.len() as u32);
        put(&mut image, EXPORT_DIR + 0x18, exports.len() as u32);
        put(&mut image, EXPORT_DIR + 0x1c, FUNCTIONS as u32);
        put(&mut image, EXPORT_DIR + 0x20, NAMES as u32);
        put(&mut image, EXPORT_DIR + 0x24, ORDINALS as u32);
        let mut string_at = STRINGS;
        for (i, &(name, rva)) in exports.iter().enumerate() {
            put(&mut image, NAMES + i * 4, string_at as u32);
            image[ORDINALS + i * 2..ORDINALS + i * 2 + 2]
                .copy_from_slice(&(i as u16).to_le_bytes());
            put(&mut image, FUNCTIONS + i * 4, rva);
            image[string_at..string_at + name.len()].copy_from_slice(name.as_bytes());
            string_at += name.len() + 1; // the NUL terminator stays zero
        }
        image
    }

    fn nearest(image: &[u8], rva: u32, capacity: usize) -> Option<(String, u32)> {
        let mut name = vec![0u8; capacity];
        let (len, export) = nearest_export(image.as_ptr() as usize, rva, &mut name)?;
        Some((String::from_utf8_lossy(&name[..len]).into_owned(), export))
    }

    #[test]
    fn nearest_export_picks_the_highest_export_at_or_below() {
        let image = export_image(&[("alpha", 0x100), ("gamma", 0x150), ("beta", 0x200)]);
        assert_eq!(nearest(&image, 0x180, 64), Some(("gamma".into(), 0x150)));
        assert_eq!(nearest(&image, 0x200, 64), Some(("beta".into(), 0x200)));
        assert_eq!(nearest(&image, 0x1000, 64), Some(("beta".into(), 0x200)));
    }

    #[test]
    fn nearest_export_below_every_export_finds_nothing() {
        let image = export_image(&[("alpha", 0x100)]);
        assert_eq!(nearest(&image, 0x50, 64), None);
    }

    #[test]
    fn nearest_export_without_a_directory_finds_nothing() {
        let image = export_image(&[]);
        assert_eq!(nearest(&image, 0x180, 64), None);
    }

    #[test]
    fn a_long_export_name_is_truncated_and_terminated() {
        let long = "x".repeat(300);
        let image = export_image(&[(long.as_str(), 0x100)]);
        let mut name = [0u8; 8];
        let (len, export) = nearest_export(image.as_ptr() as usize, 0x180, &mut name).unwrap();
        assert_eq!(export, 0x100);
        assert_eq!(len, 7);
        assert_eq!(&name[..7], b"xxxxxxx");
        assert_eq!(name[7], 0);
    }

    #[test]
    fn garbage_headers_find_nothing() {
        let image = vec![0u8; 0x1000];
        assert_eq!(nearest(&image, 0x180, 64), None);
    }
}
