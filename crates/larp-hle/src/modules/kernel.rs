//! Overrides of shared Windows APIs whose console meaning differs.
//!
//! Only the differences live here; everything else passes through to the
//! host (see `HostPolicy`).
#![allow(non_snake_case)]
// Title code calls these through its import table, passing pointers the real
// API would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{CStr, c_void};
use std::sync::OnceLock;

use windows_sys::Win32::System::SystemInformation::{
    CACHE_DESCRIPTOR, CACHE_RELATIONSHIP, GROUP_AFFINITY, GROUP_RELATIONSHIP,
    NUMA_NODE_RELATIONSHIP, PROCESSOR_RELATIONSHIP, SYSTEM_INFO,
    SYSTEM_LOGICAL_PROCESSOR_INFORMATION, SYSTEM_LOGICAL_PROCESSOR_INFORMATION_0_0,
    SYSTEM_LOGICAL_PROCESSOR_INFORMATION_0_1, SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
};

use crate::modules::files::host;
use crate::{HleModule, HostPolicy, hle_export, registry, runtime};

/// `GetModuleHandleW(NULL)` must return the title's image, not our exe;
/// title images and our console modules are found by name.
pub extern "system" fn GetModuleHandleW(name: *const u16) -> *mut c_void {
    if name.is_null() {
        return runtime::main_image().unwrap_or(0) as *mut c_void;
    }
    find_module(&wide(name), false).unwrap_or_else(|| host::get_module_handle_w(name))
}

/// See [`GetModuleHandleW`].
pub extern "system" fn GetModuleHandleA(name: *const u8) -> *mut c_void {
    if name.is_null() {
        return runtime::main_image().unwrap_or(0) as *mut c_void;
    }
    find_module(&narrow(name), false).unwrap_or_else(|| host::get_module_handle_a(name))
}

/// A NUL-terminated string from the title.
fn narrow(text: *const u8) -> String {
    // SAFETY: the title passes a NUL-terminated string.
    unsafe { CStr::from_ptr(text.cast()) }
        .to_string_lossy()
        .into_owned()
}

/// See [`narrow`].
fn wide(text: *const u16) -> String {
    // SAFETY: the title passes a NUL-terminated string.
    unsafe {
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
    }
}

/// A title image's path is its original file, not our cache copy;
/// `NULL` means the title's exe.
pub extern "system" fn GetModuleFileNameW(module: *mut c_void, out: *mut u16, size: u32) -> u32 {
    let Some(path) = title_path(module) else {
        return host::get_module_file_name_w(module, out, size);
    };
    let wide: Vec<u16> = path.encode_utf16().collect();
    // SAFETY: the title passes a buffer of `size` characters.
    copy_truncated(&wide, unsafe {
        std::slice::from_raw_parts_mut(out, size as usize)
    })
}

/// See [`GetModuleFileNameW`].
pub extern "system" fn GetModuleFileNameA(module: *mut c_void, out: *mut u8, size: u32) -> u32 {
    let Some(path) = title_path(module) else {
        return host::get_module_file_name_a(module, out, size);
    };
    // SAFETY: the title passes a buffer of `size` bytes.
    copy_truncated(path.as_bytes(), unsafe {
        std::slice::from_raw_parts_mut(out, size as usize)
    })
}

fn title_path(module: *mut c_void) -> Option<String> {
    let base = if module.is_null() {
        runtime::main_image()?
    } else {
        module as usize
    };
    Some(runtime::image_path(base)?.to_string_lossy().into_owned())
}

/// `GetModuleFileName`'s contract: copy with a NUL; if it does not fit,
/// truncate to the buffer, report `ERROR_INSUFFICIENT_BUFFER` and return
/// the buffer size.
fn copy_truncated<T: Copy + Default>(text: &[T], out: &mut [T]) -> u32 {
    let Some(room) = out.len().checked_sub(1) else {
        host::set_last_error(ERROR_INSUFFICIENT_BUFFER);
        return 0;
    };
    let n = text.len().min(room);
    out[..n].copy_from_slice(&text[..n]);
    out[n] = T::default();
    if n < text.len() {
        host::set_last_error(ERROR_INSUFFICIENT_BUFFER);
        return out.len() as u32;
    }
    n as u32
}

const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

/// Console-only DLLs we implement load as a pseudo handle (titles load
/// `xgameruntime.dll` this way), the title's DLLs as the images we map
/// (on first use if nothing imports them); anything else loads on the host.
pub extern "system" fn LoadLibraryExA(
    name: *const u8,
    file: *mut c_void,
    flags: u32,
) -> *mut c_void {
    if !name.is_null()
        && let Some(handle) = find_module(&narrow(name), runs_code(flags))
    {
        return handle;
    }
    host::load_library_ex_a(name, file, flags)
}

/// See [`LoadLibraryExA`].
pub extern "system" fn LoadLibraryExW(
    name: *const u16,
    file: *mut c_void,
    flags: u32,
) -> *mut c_void {
    if !name.is_null()
        && let Some(handle) = find_module(&wide(name), runs_code(flags))
    {
        return handle;
    }
    host::load_library_ex_w(name, file, flags)
}

/// False for loads as data or resources (`DONT_RESOLVE_DLL_REFERENCES`,
/// `LOAD_LIBRARY_AS_DATAFILE(_EXCLUSIVE)`, `AS_IMAGE_RESOURCE`): those run
/// no code, so a title DLL we have not mapped can go to the host.
fn runs_code(flags: u32) -> bool {
    flags & (0x1 | 0x2 | 0x20 | 0x40) == 0
}

pub extern "system" fn LoadLibraryA(name: *const u8) -> *mut c_void {
    LoadLibraryExA(name, std::ptr::null_mut(), 0)
}

pub extern "system" fn LoadLibraryW(name: *const u16) -> *mut c_void {
    LoadLibraryExW(name, std::ptr::null_mut(), 0)
}

/// Looks up our implementations behind a pseudo handle; real modules go to
/// the host.
pub extern "system" fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void {
    // `NULL` is the process's exe, which for the title is its own image.
    let module = if module.is_null() {
        runtime::main_image().unwrap_or(0) as *mut c_void
    } else {
        module
    };
    let Some(m) = registry().iter().find(|m| handle(m) == module) else {
        return host_override(module, name).unwrap_or_else(|| host::get_proc_address(module, name));
    };
    // Values below 0x10000 are ordinals; we export by name only. A miss
    // fails as the host's does, with the last error set.
    if (name as usize) < 0x1_0000 {
        tracing::warn!(
            module = m.name,
            ordinal = name as usize,
            "GetProcAddress: by ordinal, not supported"
        );
        host::set_last_error(ERROR_PROC_NOT_FOUND);
        return std::ptr::null_mut();
    }
    // SAFETY: not an ordinal, so the title passes a NUL-terminated name.
    let name = unsafe { CStr::from_ptr(name.cast()) }.to_string_lossy();
    match m.exports.iter().find(|e| e.name == name) {
        Some(e) => e.address as *mut c_void,
        None => {
            tracing::warn!(module = m.name, %name, "GetProcAddress: not implemented");
            host::set_last_error(ERROR_PROC_NOT_FOUND);
            std::ptr::null_mut()
        }
    }
}

/// What a host module's `name` (or ordinal) is bound to at import binding
/// when we override it: a title that looks a function up by name must not
/// get past our overrides (the network guard, path rewriting).
fn host_override(module: *mut c_void, name: *const u8) -> Option<*mut c_void> {
    if module.is_null() || runtime::image_path(module as usize).is_some() {
        return None;
    }
    let symbol = if (name as usize) < 0x1_0000 {
        format!("#{}", name as usize)
    } else {
        narrow(name)
    };
    let mut path = [0u16; 260];
    let len = host::get_module_file_name_w(module, path.as_mut_ptr(), path.len() as u32) as usize;
    let path = String::from_utf16_lossy(&path[..len.min(path.len())]);
    let file = path.rsplit('\\').next()?;
    crate::registry::lookup(file, &symbol).map(|address| address as *mut c_void)
}

/// Our pseudo modules and the title's images stay loaded: `LoadLibrary`
/// took no reference on them, so the host's count must not drop.
pub extern "system" fn FreeLibrary(module: *mut c_void) -> i32 {
    if registry().iter().any(|m| handle(m) == module)
        || runtime::image_path(module as usize).is_some()
    {
        return 1;
    }
    host::free_library(module)
}

/// Title images hear of thread starts and ends from us, not from the
/// Windows loader (`larp_loader::disable_thread_calls`).
pub extern "system" fn DisableThreadLibraryCalls(module: *mut c_void) -> i32 {
    host::disable_thread_library_calls(module)
}

/// Title debug output goes to our log (no debugger needs to be attached).
pub extern "system" fn OutputDebugStringA(text: *const u8) {
    if !text.is_null() {
        let text = narrow(text);
        host::note_title_output(text.trim());
        tracing::info!(target: "title", "{}", text.trim_end());
    }
}

/// See [`OutputDebugStringA`].
pub extern "system" fn OutputDebugStringW(text: *const u16) {
    if !text.is_null() {
        let text = wide(text);
        host::note_title_output(text.trim());
        tracing::info!(target: "title", "{}", text.trim_end());
    }
}

/// The CRT's `exit`, through which the title's entry point returns: logs
/// the code and the caller, then exits on the host.
pub extern "C" fn exit(code: i32) -> ! {
    tracing::info!(code, from = %host::callers(), "title: exits");
    super::lifecycle::drain_saves();
    super::gameinput::shutdown();
    larp_gpu::pipeline::save_pipeline_cache();
    host::exit(code)
}

/// Saves compiled pipelines if the Windows console's default handler exits.
pub fn save_pipelines_on_console_close() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<extern "system" fn(u32) -> i32>, add: i32) -> i32;
    }

    extern "system" fn on_console_event(event: u32) -> i32 {
        // CTRL_C_EVENT, CTRL_BREAK_EVENT, or CTRL_CLOSE_EVENT.
        if event <= 2 {
            super::xgamesave::flush_on_console_event();
            larp_gpu::pipeline::save_pipeline_cache();
        }
        0
    }

    // SAFETY: the handler has the Win32 callback ABI and static lifetime.
    unsafe { SetConsoleCtrlHandler(Some(on_console_event), 1) };
}

/// The CRT's `abort` (also reached from `terminate`): logged like [`exit`].
pub extern "C" fn abort() -> ! {
    tracing::error!(from = %host::callers(), "title: aborts");
    host::abort()
}

/// The CRT's `terminate` and the STL's invalid-argument exit: logged, then
/// the host's `abort`.
pub extern "C" fn terminate() -> ! {
    tracing::error!(from = %host::callers(), "title: calls terminate");
    host::abort()
}

/// See [`terminate`].
pub extern "C" fn _invalid_parameter_noinfo_noreturn() -> ! {
    tracing::error!(from = %host::callers(), "title: passed an invalid parameter");
    host::abort()
}

/// Logs where the host C runtime's `abort` was called from: an exit with
/// code 3 that the title's own hooks above never see, from inside a host
/// DLL the title passes through to (its C++ runtime terminating on an
/// exception nothing catches, a library's own fatal check) or from ours.
/// Under Proton the title vanished this way during its first load with
/// nothing in any log. The handler returns, and the abort goes on.
pub fn report_host_aborts() {
    use windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
    unsafe extern "C" {
        fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    }
    extern "C" fn on_abort(_: i32) {
        let mut frames = [std::ptr::null_mut(); 40];
        // SAFETY: fills at most `frames.len()` return addresses.
        let n = unsafe {
            RtlCaptureStackBackTrace(0, frames.len() as u32, frames.as_mut_ptr(), std::ptr::null_mut())
        };
        let stack: Vec<_> = frames[..usize::from(n)]
            .iter()
            .map(|&f| larp_loader::locate(f as usize))
            .collect();
        let thread = std::thread::current();
        larp_loader::log_crash(&format!(
            "host abort (the process exits with code 3) on thread {:?} ({}): {}",
            thread.id(),
            thread.name().unwrap_or("unnamed"),
            stack.join(" < ")
        ));
    }
    const SIGABRT: i32 = 22;
    // SAFETY: the C runtime's `signal` with a handler of the right type.
    unsafe { signal(SIGABRT, on_abort) };
}

/// The title's unhandled-exception filter. Ours stands in front of it and
/// reports the crash first; the title still gets its own back.
static TITLE_FILTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub extern "system" fn SetUnhandledExceptionFilter(filter: usize) -> usize {
    host::set_unhandled_exception_filter(report_unhandled);
    TITLE_FILTER.swap(filter, std::sync::atomic::Ordering::AcqRel)
}

extern "system" fn report_unhandled(info: *const c_void) -> i32 {
    host::report_unhandled(info);
    match TITLE_FILTER.load(std::sync::atomic::Ordering::Acquire) {
        0 => 0, // EXCEPTION_CONTINUE_SEARCH
        filter => {
            type Filter = extern "system" fn(*const c_void) -> i32;
            // SAFETY: the title registered this filter.
            let filter: Filter = unsafe { std::mem::transmute(filter) };
            filter(info)
        }
    }
}

/// See [`exit`]; only the current process is logged.
pub extern "system" fn TerminateProcess(process: *mut c_void, code: u32) -> i32 {
    if process as isize == -1 {
        tracing::info!(code, from = %host::callers(), "title: terminates the process");
        super::lifecycle::drain_saves();
        super::gameinput::shutdown();
    }
    host::terminate_process(process, code)
}

/// The pseudo handle of one of our modules: its address, never a real image.
fn handle(m: &HleModule) -> *mut c_void {
    m as *const HleModule as *mut c_void
}

/// The title's images and our console modules by name; `None` leaves the
/// name to the host, which only DLLs `HostPolicy` passes through get (as at
/// import binding); others fail. With `load`, a title DLL not mapped yet is
/// mapped now.
fn find_module(path: &str, load: bool) -> Option<*mut c_void> {
    let file = path.rsplit(['\\', '/']).next().unwrap_or(path);
    // As the Windows loader does, a name without extension means a DLL.
    let file = if file.contains('.') {
        file.to_owned()
    } else {
        format!("{file}.dll")
    };
    // Loads go through the title DLL loader first: it waits for a DLL that
    // another thread is still initialising, as the Windows loader lock does.
    if load {
        match runtime::load_title_dll(&file) {
            Ok(Some(base)) => return Some(base as *mut c_void),
            Ok(None) => {}
            // Not the host: it would load the unpatched DLL from the title's folder.
            Err(error) => {
                tracing::error!(dll = file, %error, "title DLL: mapping failed");
                host::set_last_error(ERROR_MOD_NOT_FOUND);
                return Some(std::ptr::null_mut());
            }
        }
    }
    if let Some(base) = runtime::image_named(&file) {
        return Some(base as *mut c_void);
    }
    // DLLs the host has too are real host modules, whatever `--strict` says.
    let host_dll = HostPolicy::default().allows(&file);
    if !host_dll && let Some(m) = registry().iter().find(|m| m.serves(&file)) {
        if load {
            tracing::debug!(dll = file, "pseudo module: loaded");
        }
        return Some(handle(m));
    }
    if host_dll {
        return None;
    }
    // Any other host DLL (wininet, urlmon, ...) is beyond what we guard, and
    // the console does not have it.
    refuse(&file);
    host::set_last_error(ERROR_MOD_NOT_FOUND);
    Some(std::ptr::null_mut())
}

/// Logs a DLL name the title is refused, once.
fn refuse(file: &str) {
    static REFUSED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let file = file.to_ascii_lowercase();
    let mut refused = REFUSED.lock().unwrap_or_else(|e| e.into_inner());
    if !refused.contains(&file) {
        tracing::warn!(dll = file, "host DLL: outside the host policy, refused");
        refused.push(file);
    }
}

/// The title's `main` arguments: the count and the vector the C runtime's
/// `__argc` and `__argv` would hold in a process of the title's own.
struct TitleArgs {
    argc: usize,
    argv: usize,
}

static TITLE_ARGS: std::sync::OnceLock<TitleArgs> = std::sync::OnceLock::new();

/// The title's executable and the arguments given for it. Set once, before
/// the title starts; without it the title reads ours from the host's C
/// runtime, where its first argument is our subcommand (the title compares
/// `argv[1]` alone with `-skipToIIS`, title+0x2216220).
pub fn set_title_args(exe: &std::path::Path, args: &[String]) {
    let strings: Vec<*mut std::ffi::c_char> = std::iter::once(exe.to_string_lossy().into_owned())
        .chain(args.iter().cloned())
        .filter_map(|arg| std::ffi::CString::new(arg).ok())
        .map(std::ffi::CString::into_raw)
        .collect();
    let argc = Box::leak(Box::new(strings.len() as i32));
    // The vector ends with a null pointer, as the C runtime's does.
    let vector: &'static mut [*mut std::ffi::c_char] = Box::leak(
        strings
            .into_iter()
            .chain(std::iter::once(std::ptr::null_mut()))
            .collect(),
    );
    let argv = Box::leak(Box::new(vector.as_mut_ptr()));
    let _ = TITLE_ARGS.set(TitleArgs {
        argc: std::ptr::from_mut(argc) as usize,
        argv: std::ptr::from_mut(argv) as usize,
    });
}

/// `int* __p___argc()`: the address of the title's argument count.
pub extern "C" fn __p___argc() -> *mut i32 {
    match TITLE_ARGS.get() {
        Some(args) => args.argc as *mut i32,
        None => host!("ucrtbase.dll", "__p___argc": extern "C" fn() -> *mut i32)(),
    }
}

/// `char*** __p___argv()`: the address of the title's argument vector.
pub extern "C" fn __p___argv() -> *mut *mut *mut std::ffi::c_char {
    match TITLE_ARGS.get() {
        Some(args) => args.argv as *mut *mut *mut std::ffi::c_char,
        None => {
            host!("ucrtbase.dll", "__p___argv": extern "C" fn() -> *mut *mut *mut std::ffi::c_char)()
        }
    }
}

/// `_register_thread_local_exe_atexit_callback`, which the title's C runtime
/// calls at its start with what runs the destructors of its executable's
/// thread-local objects: taken here and not handed to the host's C runtime.
/// That one keeps a single callback for the process and ends the process
/// at a second (`terminate`), and the host program's own start-up may have
/// registered one first (the build with the Tracy client does). The
/// title's is not called: it would run at the title's return from `main`,
/// where the process ends.
pub extern "C" fn _register_thread_local_exe_atexit_callback(_callback: usize) {}

const ERROR_MOD_NOT_FOUND: u32 = 126;
const ERROR_PROC_NOT_FOUND: u32 = 127;

/// Validates a BCP-47 locale override from `LARP_GAME_LANGUAGE` (e.g. `"es-MX"`,
/// `"zh-CN"`, `"fr-FR"`). Returns `None` for empty / `"auto"` / `"default"` / `"system"`.
fn parse_game_language(raw: Option<&str>) -> Option<String> {
    let tag = raw?.trim();
    if tag.is_empty()
        || tag.eq_ignore_ascii_case("auto")
        || tag.eq_ignore_ascii_case("default")
        || tag.eq_ignore_ascii_case("system")
    {
        return None;
    }
    if tag.len() <= 32
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Some(tag.replace('_', "-"))
    } else {
        tracing::warn!(value = tag, "LARP_GAME_LANGUAGE: invalid locale tag, ignoring");
        None
    }
}

/// Configured in-game language override from `LARP_GAME_LANGUAGE`, if any.
pub(crate) fn game_language_override() -> Option<&'static str> {
    static LANG: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    LANG.get_or_init(|| {
        let parsed = parse_game_language(std::env::var("LARP_GAME_LANGUAGE").ok().as_deref());
        if let Some(ref locale) = parsed {
            tracing::info!(locale = %locale, "game language: overriding system locale (LARP_GAME_LANGUAGE)");
        }
        parsed
    })
    .as_deref()
}

/// Writes `locale` as NUL-terminated UTF-16 into `out[..cap]`, returning the
/// number of UTF-16 code units written (including NUL) or `0` on insufficient buffer.
fn write_locale_wide(locale: &str, out: *mut u16, cap: i32) -> i32 {
    let wide: Vec<u16> = locale.encode_utf16().chain(Some(0)).collect();
    if out.is_null() || cap <= 0 || (cap as usize) < wide.len() {
        return 0;
    }
    // SAFETY: caller supplied `out` writable for `cap` UTF-16 code units.
    unsafe {
        std::ptr::copy_nonoverlapping(wide.as_ptr(), out, wide.len());
    }
    wide.len() as i32
}

/// `int GetUserDefaultLocaleName(LPWSTR lpLocaleName, int cchLocaleName)`:
/// GTA VI calls this at startup (followed by `LocaleNameToLCID`) to choose its
/// in-game text/subtitle language. Overrides with `LARP_GAME_LANGUAGE` when set.
pub extern "system" fn GetUserDefaultLocaleName(out: *mut u16, cap: i32) -> i32 {
    if let Some(locale) = game_language_override() {
        let written = write_locale_wide(locale, out, cap);
        if written == 0 {
            host::set_last_error(ERROR_INSUFFICIENT_BUFFER);
        }
        return written;
    }
    host!(
        "kernelbase.dll",
        "GetUserDefaultLocaleName": extern "system" fn(*mut u16, i32) -> i32
    )(out, cap)
}

// ---------------------------------------------------------------------------
// The console's CPU topology
// ---------------------------------------------------------------------------
//
// The console is uniform: eight cores of one kind, one of them the system's,
// seven the title's, each with two hardware threads -- fourteen logical
// processors in one group. The title asks how many processors it has and
// where they are (`GetSystemInfo`, `GetLogicalProcessorInformation(Ex)`, the
// count and group queries, its affinity mask), and without this it gets the
// host's answers: many more processors, of several kinds, perhaps in several
// groups. With `LARP_GUEST_CPU_TOPOLOGY` set, those answers describe the
// console instead; everything that is not the processor layout (page size,
// architecture, addresses, allocation granularity) stays the host's.
//
// Unset, every query is the host's, exactly as before. `console` (or empty,
// `auto`, `default`) is the console's seven cores with SMT, `smt-off` one
// thread per core, `<cores>c<threads>t` an explicit shape (one group: at
// most 64 logical processors), and `off`/`host` the host's own layout.

/// The console gives a title seven of its eight cores, two hardware threads
/// each (the count `placement::CONSOLE_PROCESSORS` also names).
const CONSOLE_CORES: u32 = 7;
const CONSOLE_THREADS_PER_CORE: u32 = 2;

/// `ALL_PROCESSOR_GROUPS`.
const ALL_PROCESSOR_GROUPS: u16 = 0xFFFF;

/// `ERROR_INVALID_PARAMETER`.
const ERROR_INVALID_PARAMETER: u32 = 87;

/// The processor layout the title is told it has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestTopology {
    /// Physical cores.
    pub cores: u32,
    /// Hardware threads of each core.
    pub threads: u32,
}

impl GuestTopology {
    /// The console's shape: seven cores of two threads.
    const CONSOLE: Self = Self {
        cores: CONSOLE_CORES,
        threads: CONSOLE_THREADS_PER_CORE,
    };

    /// The logical processors.
    fn logical(self) -> u32 {
        self.cores * self.threads
    }

    /// The processors the title may run on, as a mask.
    fn active_mask(self) -> u64 {
        match self.logical() {
            0 => 0,
            logical if logical >= 64 => u64::MAX,
            logical => (1u64 << logical) - 1,
        }
    }

    /// The processors of `core`: its hardware threads packed from bit 0,
    /// primary threads first (core 0 is bits 0 and 1, core 1 bits 2 and 3...).
    fn core_mask(self, core: u32) -> u64 {
        if self.threads == 0 || core >= self.cores {
            return 0;
        }
        let first = core * self.threads;
        if first >= 64 {
            return 0;
        }
        let width = self.threads.min(64 - first);
        match width {
            64 => u64::MAX,
            width => ((1u64 << width) - 1) << first,
        }
    }
}

/// What `LARP_GUEST_CPU_TOPOLOGY` asked for.
#[derive(Clone, Copy, Debug)]
struct GuestTopologySetting {
    /// Whether the console's layout is presented at all.
    enabled: bool,
    /// Whether the text could be read.
    valid: bool,
    topology: GuestTopology,
}

impl Default for GuestTopologySetting {
    fn default() -> Self {
        Self {
            enabled: true,
            valid: true,
            topology: GuestTopology::CONSOLE,
        }
    }
}

/// Reads a `LARP_GUEST_CPU_TOPOLOGY` value: `auto`/`console`/`default`/empty
/// is the console's shape, `off`/`host`/`none` the host's, `smt-off` one
/// thread per core, and `<cores>c<threads>t` an explicit shape (both numbers
/// plain decimals, the threads in 1..=64 and a whole multiple of the cores).
/// Unreadable text keeps the console shape, marked invalid.
fn parse_guest_topology(spec: &str) -> GuestTopologySetting {
    let text = spec.trim().to_ascii_lowercase();
    if text.is_empty() || matches!(text.as_str(), "auto" | "console" | "default") {
        return GuestTopologySetting::default();
    }
    if matches!(
        text.as_str(),
        "off" | "host" | "none" | "disable" | "disabled"
    ) {
        return GuestTopologySetting {
            enabled: false,
            ..GuestTopologySetting::default()
        };
    }
    if matches!(text.as_str(), "smt-off" | "nosmt" | "no-smt") {
        return GuestTopologySetting {
            topology: GuestTopology {
                threads: 1,
                ..GuestTopology::CONSOLE
            },
            ..GuestTopologySetting::default()
        };
    }
    let unreadable = GuestTopologySetting {
        valid: false,
        ..GuestTopologySetting::default()
    };
    let Some((cores, threads)) = text
        .split_once('c')
        .and_then(|(cores, rest)| rest.strip_suffix('t').map(|threads| (cores, threads)))
    else {
        return unreadable;
    };
    let (Ok(cores), Ok(threads)) = (cores.parse::<u32>(), threads.parse::<u32>()) else {
        return unreadable;
    };
    if cores == 0 || threads == 0 || threads < cores || threads > 64 || threads % cores != 0 {
        return unreadable;
    }
    GuestTopologySetting {
        topology: GuestTopology {
            cores,
            threads: threads / cores,
        },
        ..GuestTopologySetting::default()
    }
}

/// The console layout to present, or `None` for the host's own (the default:
/// unset keeps today's behaviour).
fn guest_topology() -> Option<GuestTopology> {
    static TOPOLOGY: OnceLock<Option<GuestTopology>> = OnceLock::new();
    *TOPOLOGY.get_or_init(|| {
        let spec = std::env::var("LARP_GUEST_CPU_TOPOLOGY").ok()?;
        let setting = parse_guest_topology(&spec);
        if !setting.valid {
            tracing::warn!(
                value = spec,
                "guest CPU topology: unreadable; the console's shape is used (NcMt, smt-off, console or off)"
            );
        }
        if !setting.enabled {
            tracing::info!(
                "guest CPU topology: the host's own processor layout is presented (LARP_GUEST_CPU_TOPOLOGY)"
            );
            return None;
        }
        let topology = setting.topology;
        tracing::info!(
            cores = topology.cores,
            threads_per_core = topology.threads,
            logical = topology.logical(),
            "guest CPU topology: the console's processor layout is presented to the title (LARP_GUEST_CPU_TOPOLOGY)"
        );
        Some(topology)
    })
}

/// Rewrites only what the console differs in: how many processors there are
/// and which are active. Page size, architecture, addresses and granularity
/// stay the host's (the console's pages are the host's to give).
fn present_system_info(info: &mut SYSTEM_INFO, topology: GuestTopology) {
    info.dwNumberOfProcessors = topology.logical();
    info.dwActiveProcessorMask = topology.active_mask() as usize;
}

/// A group's mask of processors: all in group 0.
fn group_affinity(mask: u64) -> GROUP_AFFINITY {
    GROUP_AFFINITY {
        Mask: mask as usize,
        Group: 0,
        Reserved: [0; 3],
    }
}

/// The bytes of `records`.
fn record_bytes<T>(records: &[T]) -> &[u8] {
    // SAFETY: the records are plain data, fully initialised.
    unsafe {
        std::slice::from_raw_parts(
            records.as_ptr().cast::<u8>(),
            std::mem::size_of_val(records),
        )
    }
}

/// `GetLogicalProcessorInformation`'s records: seven SMT cores, one NUMA
/// node, per-core 32 KiB L1 data and 512 KiB L2, one shared 8 MiB L3, one
/// package.
fn legacy_records(topology: GuestTopology) -> Vec<SYSTEM_LOGICAL_PROCESSOR_INFORMATION> {
    let all = topology.active_mask();
    let smt = topology.threads > 1;
    let mut records = Vec::new();
    for core in 0..topology.cores {
        let mut record: SYSTEM_LOGICAL_PROCESSOR_INFORMATION = unsafe { std::mem::zeroed() };
        record.ProcessorMask = topology.core_mask(core) as usize;
        record.Relationship = RELATION_PROCESSOR_CORE;
        record.Anonymous.ProcessorCore = SYSTEM_LOGICAL_PROCESSOR_INFORMATION_0_0 {
            Flags: u8::from(smt),
        };
        records.push(record);
    }
    {
        let mut record: SYSTEM_LOGICAL_PROCESSOR_INFORMATION = unsafe { std::mem::zeroed() };
        record.ProcessorMask = all as usize;
        record.Relationship = RELATION_NUMA_NODE;
        record.Anonymous.NumaNode = SYSTEM_LOGICAL_PROCESSOR_INFORMATION_0_1 { NodeNumber: 0 };
        records.push(record);
    }
    let mut cache = |level: u8, size: u32, kind: i32, mask: u64| {
        let mut record: SYSTEM_LOGICAL_PROCESSOR_INFORMATION = unsafe { std::mem::zeroed() };
        record.ProcessorMask = mask as usize;
        record.Relationship = RELATION_CACHE;
        record.Anonymous.Cache = CACHE_DESCRIPTOR {
            Level: level,
            Associativity: if level == 3 { 16 } else { 8 },
            LineSize: 64,
            Size: size,
            Type: kind,
        };
        records.push(record);
    };
    for core in 0..topology.cores {
        cache(1, CONSOLE_L1_BYTES, CACHE_DATA, topology.core_mask(core));
    }
    for core in 0..topology.cores {
        cache(2, CONSOLE_L2_BYTES, CACHE_UNIFIED, topology.core_mask(core));
    }
    cache(3, CONSOLE_L3_BYTES, CACHE_UNIFIED, all);
    {
        let mut record: SYSTEM_LOGICAL_PROCESSOR_INFORMATION = unsafe { std::mem::zeroed() };
        record.ProcessorMask = all as usize;
        record.Relationship = RELATION_PROCESSOR_PACKAGE;
        records.push(record);
    }
    records
}

/// The console's caches per Zen 2 core and across its single cache complex.
const CONSOLE_L1_BYTES: u32 = 32 * 1024;
const CONSOLE_L2_BYTES: u32 = 512 * 1024;
const CONSOLE_L3_BYTES: u32 = 8 * 1024 * 1024;

/// `LOGICAL_PROCESSOR_RELATIONSHIP` values.
const RELATION_PROCESSOR_CORE: i32 = 0;
const RELATION_NUMA_NODE: i32 = 1;
const RELATION_CACHE: i32 = 2;
const RELATION_PROCESSOR_PACKAGE: i32 = 3;
const RELATION_GROUP: i32 = 4;
const RELATION_PROCESSOR_DIE: i32 = 5;
const RELATION_NUMA_NODE_EX: i32 = 6;
const RELATION_PROCESSOR_MODULE: i32 = 7;
const RELATION_ALL: i32 = 0xFFFF;

/// `PROCESSOR_CACHE_TYPE`.
const CACHE_UNIFIED: i32 = 0;
const CACHE_DATA: i32 = 2;

/// Where a `SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX`'s union starts.
const EX_HEADER: usize =
    std::mem::offset_of!(SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX, Anonymous);

/// Appends `record`, exactly its `Size` bytes.
fn append_record(out: &mut Vec<u8>, record: &SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX) {
    // SAFETY: the record is plain data, fully initialised (it was zeroed),
    // and `Size` is no more than its own size.
    let bytes = unsafe {
        std::slice::from_raw_parts(
            record as *const SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX as *const u8,
            record.Size as usize,
        )
    };
    out.extend_from_slice(bytes);
}

/// `GetLogicalProcessorInformationEx`'s records for `requested`: cores,
/// NUMA node, caches, package, die, module and group, as the console has
/// them.
fn ex_records(topology: GuestTopology, requested: i32) -> Vec<u8> {
    let wants = |relation: i32| requested == RELATION_ALL || requested == relation;
    let all = topology.active_mask();
    let smt = topology.threads > 1;
    let mut out = Vec::new();
    let processor_size = EX_HEADER + std::mem::size_of::<PROCESSOR_RELATIONSHIP>();
    let package_or_above = |out: &mut Vec<u8>, relation: i32| {
        if !wants(relation) {
            return;
        }
        let mut record: SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX =
            unsafe { std::mem::zeroed() };
        record.Relationship = relation;
        record.Size = processor_size as u32;
        let mut processor = PROCESSOR_RELATIONSHIP::default();
        processor.Flags = u8::from(smt);
        processor.GroupCount = 1;
        processor.GroupMask[0] = group_affinity(all);
        record.Anonymous.Processor = processor;
        append_record(out, &record);
    };
    if wants(RELATION_PROCESSOR_CORE) {
        for core in 0..topology.cores {
            let mut record: SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX =
                unsafe { std::mem::zeroed() };
            record.Relationship = RELATION_PROCESSOR_CORE;
            record.Size = processor_size as u32;
            let mut processor = PROCESSOR_RELATIONSHIP::default();
            processor.Flags = u8::from(smt);
            processor.GroupCount = 1;
            processor.GroupMask[0] = group_affinity(topology.core_mask(core));
            record.Anonymous.Processor = processor;
            append_record(&mut out, &record);
        }
    }
    if matches!(requested, RELATION_NUMA_NODE | RELATION_NUMA_NODE_EX | RELATION_ALL) {
        let mut record: SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX = unsafe { std::mem::zeroed() };
        record.Relationship = if requested == RELATION_NUMA_NODE_EX {
            RELATION_NUMA_NODE_EX
        } else {
            RELATION_NUMA_NODE
        };
        record.Size = (EX_HEADER + std::mem::size_of::<NUMA_NODE_RELATIONSHIP>()) as u32;
        let mut node = NUMA_NODE_RELATIONSHIP::default();
        node.NodeNumber = 0;
        node.GroupCount = 1;
        node.Anonymous.GroupMask = group_affinity(all);
        record.Anonymous.NumaNode = node;
        append_record(&mut out, &record);
    }
    if wants(RELATION_CACHE) {
        let mut cache = |level: u8, associativity: u8, size: u32, kind: i32, mask: u64| {
            let mut record: SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX =
                unsafe { std::mem::zeroed() };
            record.Relationship = RELATION_CACHE;
            record.Size = (EX_HEADER + std::mem::size_of::<CACHE_RELATIONSHIP>()) as u32;
            let mut descriptor = CACHE_RELATIONSHIP::default();
            descriptor.Level = level;
            descriptor.Associativity = associativity;
            descriptor.LineSize = 64;
            descriptor.CacheSize = size;
            descriptor.Type = kind;
            descriptor.GroupCount = 1;
            descriptor.Anonymous.GroupMask = group_affinity(mask);
            record.Anonymous.Cache = descriptor;
            append_record(&mut out, &record);
        };
        for core in 0..topology.cores {
            cache(1, 8, CONSOLE_L1_BYTES, CACHE_DATA, topology.core_mask(core));
        }
        for core in 0..topology.cores {
            cache(2, 8, CONSOLE_L2_BYTES, CACHE_UNIFIED, topology.core_mask(core));
        }
        cache(3, 16, CONSOLE_L3_BYTES, CACHE_UNIFIED, all);
    }
    package_or_above(&mut out, RELATION_PROCESSOR_PACKAGE);
    package_or_above(&mut out, RELATION_PROCESSOR_DIE);
    package_or_above(&mut out, RELATION_PROCESSOR_MODULE);
    if wants(RELATION_GROUP) {
        let mut record: SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX = unsafe { std::mem::zeroed() };
        record.Relationship = RELATION_GROUP;
        record.Size = (EX_HEADER + std::mem::size_of::<GROUP_RELATIONSHIP>()) as u32;
        let mut group = GROUP_RELATIONSHIP::default();
        group.MaximumGroupCount = 1;
        group.ActiveGroupCount = 1;
        let logical = topology.logical().min(255) as u8;
        group.GroupInfo[0].MaximumProcessorCount = logical;
        group.GroupInfo[0].ActiveProcessorCount = logical;
        group.GroupInfo[0].ActiveProcessorMask = all as usize;
        record.Anonymous.Group = group;
        append_record(&mut out, &record);
    }
    out
}

/// Whether `relationship` is one the console answers.
fn supported_relationship(relationship: i32) -> bool {
    matches!(
        relationship,
        RELATION_PROCESSOR_CORE
            | RELATION_NUMA_NODE
            | RELATION_CACHE
            | RELATION_PROCESSOR_PACKAGE
            | RELATION_GROUP
            | RELATION_PROCESSOR_DIE
            | RELATION_NUMA_NODE_EX
            | RELATION_PROCESSOR_MODULE
            | RELATION_ALL
    )
}

/// Answers a topology query: with no buffer, or one too small, the required
/// size and `ERROR_INSUFFICIENT_BUFFER`; otherwise the records.
fn serve_guest_records(records: &[u8], buffer: *mut u8, returned_length: *mut u32) -> i32 {
    if returned_length.is_null() {
        host::set_last_error(ERROR_INVALID_PARAMETER);
        return 0;
    }
    let required = records.len() as u32;
    // SAFETY: checked above that the title gave a length output.
    if buffer.is_null() || unsafe { *returned_length } < required {
        // SAFETY: as above.
        unsafe {
            *returned_length = required;
        }
        host::set_last_error(ERROR_INSUFFICIENT_BUFFER);
        return 0;
    }
    // SAFETY: the title's buffer holds the length it gave, at least the
    // records' size.
    unsafe {
        std::ptr::copy_nonoverlapping(records.as_ptr(), buffer, records.len());
        *returned_length = required;
    }
    1
}

/// `GetSystemInfo`: the host's, with the console's processor count and mask.
pub extern "system" fn GetSystemInfo(info: *mut SYSTEM_INFO) {
    host::get_system_info(info);
    if let Some(topology) = guest_topology()
        && !info.is_null()
    {
        // SAFETY: the title passes a SYSTEM_INFO to write.
        unsafe { present_system_info(&mut *info, topology) };
    }
}

/// See [`GetSystemInfo`].
pub extern "system" fn GetNativeSystemInfo(info: *mut SYSTEM_INFO) {
    host::get_native_system_info(info);
    if let Some(topology) = guest_topology()
        && !info.is_null()
    {
        // SAFETY: the title passes a SYSTEM_INFO to write.
        unsafe { present_system_info(&mut *info, topology) };
    }
}

/// The console's processor records instead of one core's worth of the host's.
pub extern "system" fn GetLogicalProcessorInformation(
    buffer: *mut SYSTEM_LOGICAL_PROCESSOR_INFORMATION,
    returned_length: *mut u32,
) -> i32 {
    let Some(topology) = guest_topology() else {
        return host::get_logical_processor_information(buffer, returned_length);
    };
    let records = legacy_records(topology);
    serve_guest_records(
        record_bytes(&records),
        buffer.cast::<u8>(),
        returned_length,
    )
}

/// See [`GetLogicalProcessorInformation`].
pub extern "system" fn GetLogicalProcessorInformationEx(
    relationship: i32,
    buffer: *mut SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
    returned_length: *mut u32,
) -> i32 {
    let Some(topology) = guest_topology() else {
        return host::get_logical_processor_information_ex(
            relationship,
            buffer,
            returned_length,
        );
    };
    if !supported_relationship(relationship) {
        // Never answer an unsupported relationship from the host: its own
        // topology is what this is here to keep out of the title.
        host::set_last_error(ERROR_INVALID_PARAMETER);
        return 0;
    }
    serve_guest_records(
        &ex_records(topology, relationship),
        buffer.cast::<u8>(),
        returned_length,
    )
}

/// The console's one processor group.
pub extern "system" fn GetActiveProcessorCount(group: u16) -> u32 {
    match guest_topology() {
        None => host::get_active_processor_count(group),
        Some(topology) if group == 0 || group == ALL_PROCESSOR_GROUPS => topology.logical(),
        Some(_) => 0,
    }
}

/// See [`GetActiveProcessorCount`].
pub extern "system" fn GetMaximumProcessorCount(group: u16) -> u32 {
    match guest_topology() {
        None => host::get_maximum_processor_count(group),
        Some(topology) if group == 0 || group == ALL_PROCESSOR_GROUPS => topology.logical(),
        Some(_) => 0,
    }
}

/// See [`GetActiveProcessorCount`].
pub extern "system" fn GetActiveProcessorGroupCount() -> u16 {
    match guest_topology() {
        None => host::get_active_processor_group_count(),
        Some(_) => 1,
    }
}

/// See [`GetActiveProcessorCount`].
pub extern "system" fn GetMaximumProcessorGroupCount() -> u16 {
    match guest_topology() {
        None => host::get_maximum_processor_group_count(),
        Some(_) => 1,
    }
}

/// The console's mask, for both the process and the system. (The layout's
/// masks are what the title places its threads by; `placement` translates or
/// drops those on the way to the host.)
pub extern "system" fn GetProcessAffinityMask(
    process: *mut c_void,
    process_mask: *mut usize,
    system_mask: *mut usize,
) -> i32 {
    let Some(topology) = guest_topology() else {
        return host::get_process_affinity_mask(process, process_mask, system_mask);
    };
    if process_mask.is_null() || system_mask.is_null() {
        host::set_last_error(ERROR_INVALID_PARAMETER);
        return 0;
    }
    let mask = topology.active_mask() as usize;
    // SAFETY: checked above.
    unsafe {
        *process_mask = mask;
        *system_mask = mask;
    }
    1
}

/// A console processor number, the host's taken modulo the console's.
pub extern "system" fn GetCurrentProcessorNumber() -> u32 {
    let number = host::get_current_processor_number();
    match guest_topology() {
        None => number,
        Some(topology) if topology.logical() != 0 => number % topology.logical(),
        Some(_) => 0,
    }
}

/// `PROCESSOR_NUMBER` (in `Win32::System::Kernel`, whose feature this crate
/// does not enable).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ProcessorNumber {
    pub group: u16,
    pub number: u8,
    pub reserved: u8,
}

/// See [`GetCurrentProcessorNumber`].
pub extern "system" fn GetCurrentProcessorNumberEx(number: *mut ProcessorNumber) {
    host::get_current_processor_number_ex(number);
    let Some(topology) = guest_topology() else {
        return;
    };
    if number.is_null() {
        return;
    }
    let logical = topology.logical().min(255) as u8;
    // SAFETY: checked above.
    unsafe {
        (*number).group = 0;
        if logical != 0 {
            (*number).number %= logical;
        }
        (*number).reserved = 0;
    }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "kernel",
        dlls: &[
            "kernel32.dll",
            "kernelbase.dll",
            "api-ms-win-core-libraryloader-*",
            "api-ms-win-core-localization-*",
            "api-ms-win-core-processthreads-*",
            "api-ms-win-core-sysinfo-*",
            "api-ms-win-core-debug-*",
            "api-ms-win-core-errorhandling-*",
            "api-ms-win-crt-runtime-*",
        ],
        exports: vec![
            hle_export!(GetModuleHandleW),
            hle_export!(GetModuleHandleA),
            hle_export!(GetModuleFileNameW),
            hle_export!(GetModuleFileNameA),
            hle_export!(GetUserDefaultLocaleName),
            hle_export!(GetSystemInfo),
            hle_export!(GetNativeSystemInfo),
            hle_export!(GetLogicalProcessorInformation),
            hle_export!(GetLogicalProcessorInformationEx),
            hle_export!(GetActiveProcessorCount),
            hle_export!(GetMaximumProcessorCount),
            hle_export!(GetActiveProcessorGroupCount),
            hle_export!(GetMaximumProcessorGroupCount),
            hle_export!(GetProcessAffinityMask),
            hle_export!(GetCurrentProcessorNumber),
            hle_export!(GetCurrentProcessorNumberEx),
            hle_export!(LoadLibraryExA),
            hle_export!(LoadLibraryExW),
            hle_export!(LoadLibraryA),
            hle_export!(LoadLibraryW),
            hle_export!(GetProcAddress),
            hle_export!(FreeLibrary),
            hle_export!(DisableThreadLibraryCalls),
            hle_export!(OutputDebugStringA),
            hle_export!(OutputDebugStringW),
            hle_export!(exit),
            hle_export!(abort),
            hle_export!(terminate),
            hle_export!(_invalid_parameter_noinfo_noreturn),
            hle_export!(TerminateProcess),
            hle_export!(SetUnhandledExceptionFilter),
            hle_export!(__p___argc),
            hle_export!(__p___argv),
            hle_export!(_register_thread_local_exe_atexit_callback),
        ],
    }
}

/// The return addresses above the caller, as `module+rva`, for logs.
#[cfg(feature = "diagnostics")]
pub(crate) fn callers() -> String {
    host::callers()
}

mod host {
    use std::ffi::c_void;

    use windows_sys::Win32::Foundation::{FreeLibrary, SetLastError};
    use windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
    use windows_sys::Win32::System::LibraryLoader::{
        DisableThreadLibraryCalls, GetModuleFileNameA, GetModuleFileNameW, GetModuleHandleA,
        GetModuleHandleW, GetProcAddress, LoadLibraryExA, LoadLibraryExW,
    };
    use windows_sys::Win32::System::SystemInformation::{
        GetLogicalProcessorInformation, GetLogicalProcessorInformationEx, GetNativeSystemInfo,
        GetSystemInfo, SYSTEM_INFO, SYSTEM_LOGICAL_PROCESSOR_INFORMATION,
        SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
    };
    use windows_sys::Win32::System::Threading::{
        GetActiveProcessorCount, GetActiveProcessorGroupCount, GetCurrentProcessorNumber,
        GetMaximumProcessorCount, GetMaximumProcessorGroupCount, GetProcessAffinityMask,
        TerminateProcess,
    };

    unsafe extern "C" {
        #[link_name = "exit"]
        fn crt_exit(code: i32) -> !;
        #[link_name = "abort"]
        fn crt_abort() -> !;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcessorNumberEx(procnumber: *mut super::ProcessorNumber);
    }

    // SAFETY (every function): forwarding the title's own arguments to the
    // host API of the same name.

    pub(super) fn get_module_handle_w(name: *const u16) -> *mut c_void {
        // SAFETY: see above.
        unsafe { GetModuleHandleW(name) }
    }

    pub(super) fn get_module_handle_a(name: *const u8) -> *mut c_void {
        // SAFETY: see above.
        unsafe { GetModuleHandleA(name) }
    }

    pub(super) fn get_module_file_name_w(module: *mut c_void, out: *mut u16, size: u32) -> u32 {
        // SAFETY: see above.
        unsafe { GetModuleFileNameW(module, out, size) }
    }

    pub(super) fn get_module_file_name_a(module: *mut c_void, out: *mut u8, size: u32) -> u32 {
        // SAFETY: see above.
        unsafe { GetModuleFileNameA(module, out, size) }
    }

    pub(super) fn set_last_error(code: u32) {
        // SAFETY: see above.
        unsafe { SetLastError(code) }
    }

    pub(super) fn load_library_ex_a(name: *const u8, file: *mut c_void, flags: u32) -> *mut c_void {
        // SAFETY: see above.
        unsafe { LoadLibraryExA(name, file, flags) }
    }

    pub(super) fn load_library_ex_w(
        name: *const u16,
        file: *mut c_void,
        flags: u32,
    ) -> *mut c_void {
        // SAFETY: see above.
        unsafe { LoadLibraryExW(name, file, flags) }
    }

    pub(super) fn get_proc_address(module: *mut c_void, name: *const u8) -> *mut c_void {
        // SAFETY: see above.
        unsafe { GetProcAddress(module, name) }.map_or(std::ptr::null_mut(), |f| f as *mut c_void)
    }

    pub(super) fn free_library(module: *mut c_void) -> i32 {
        // SAFETY: see above.
        unsafe { FreeLibrary(module) }
    }

    pub(super) fn disable_thread_library_calls(module: *mut c_void) -> i32 {
        match larp_loader::disable_thread_calls(module as usize) {
            Some(done) => i32::from(done),
            // SAFETY: see above.
            None => unsafe { DisableThreadLibraryCalls(module) },
        }
    }

    pub(super) fn exit(code: i32) -> ! {
        // SAFETY: see above.
        unsafe { crt_exit(code) }
    }

    pub(super) fn abort() -> ! {
        // SAFETY: see above.
        unsafe { crt_abort() }
    }

    pub(super) fn terminate_process(process: *mut c_void, code: u32) -> i32 {
        // SAFETY: see above.
        unsafe { TerminateProcess(process, code) }
    }

    pub(super) fn get_system_info(info: *mut SYSTEM_INFO) {
        // SAFETY: see above.
        unsafe { GetSystemInfo(info) }
    }

    pub(super) fn get_native_system_info(info: *mut SYSTEM_INFO) {
        // SAFETY: see above.
        unsafe { GetNativeSystemInfo(info) }
    }

    pub(super) fn get_logical_processor_information(
        buffer: *mut SYSTEM_LOGICAL_PROCESSOR_INFORMATION,
        returned_length: *mut u32,
    ) -> i32 {
        // SAFETY: see above.
        unsafe { GetLogicalProcessorInformation(buffer, returned_length) }
    }

    pub(super) fn get_logical_processor_information_ex(
        relationship: i32,
        buffer: *mut SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
        returned_length: *mut u32,
    ) -> i32 {
        // SAFETY: see above.
        unsafe { GetLogicalProcessorInformationEx(relationship, buffer, returned_length) }
    }

    pub(super) fn get_active_processor_count(group: u16) -> u32 {
        // SAFETY: see above.
        unsafe { GetActiveProcessorCount(group) }
    }

    pub(super) fn get_maximum_processor_count(group: u16) -> u32 {
        // SAFETY: see above.
        unsafe { GetMaximumProcessorCount(group) }
    }

    pub(super) fn get_active_processor_group_count() -> u16 {
        // SAFETY: see above.
        unsafe { GetActiveProcessorGroupCount() }
    }

    pub(super) fn get_maximum_processor_group_count() -> u16 {
        // SAFETY: see above.
        unsafe { GetMaximumProcessorGroupCount() }
    }

    pub(super) fn get_process_affinity_mask(
        process: *mut c_void,
        process_mask: *mut usize,
        system_mask: *mut usize,
    ) -> i32 {
        // SAFETY: see above.
        unsafe { GetProcessAffinityMask(process, process_mask, system_mask) }
    }

    pub(super) fn get_current_processor_number() -> u32 {
        // SAFETY: see above.
        unsafe { GetCurrentProcessorNumber() }
    }

    pub(super) fn get_current_processor_number_ex(number: *mut super::ProcessorNumber) {
        // SAFETY: see above.
        unsafe { GetCurrentProcessorNumberEx(number) }
    }

    pub(super) fn set_unhandled_exception_filter(filter: extern "system" fn(*const c_void) -> i32) {
        // SAFETY: our filter takes the exception pointers as an opaque pointer.
        unsafe {
            windows_sys::Win32::System::Diagnostics::Debug::SetUnhandledExceptionFilter(
                std::mem::transmute::<
                    extern "system" fn(*const c_void) -> i32,
                    windows_sys::Win32::System::Diagnostics::Debug::LPTOP_LEVEL_EXCEPTION_FILTER,
                >(filter),
            )
        };
    }

    pub(super) fn report_unhandled(info: *const c_void) {
        // SAFETY: the system's exception pointers, passed to the filter.
        unsafe { larp_loader::report_unhandled(info.cast()) };
    }

    pub(super) fn note_title_output(line: &str) {
        larp_loader::note_title_output(line);
    }

    /// Our caller's callers, as `module+rva`.
    pub(super) fn callers() -> String {
        let mut frames = [std::ptr::null_mut(); 12];
        // SAFETY: fills at most `frames.len()` return addresses.
        let n = unsafe {
            RtlCaptureStackBackTrace(
                2,
                frames.len() as u32,
                frames.as_mut_ptr(),
                std::ptr::null_mut(),
            )
        };
        let names: Vec<_> = frames[..usize::from(n)]
            .iter()
            .map(|&f| larp_loader::locate(f as usize))
            .collect();
        names.join(" < ")
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_game_language, write_locale_wide};

    #[test]
    fn game_language_override_accepts_bcp47_and_ignores_auto_or_invalid() {
        assert_eq!(parse_game_language(None), None);
        assert_eq!(parse_game_language(Some("")), None);
        assert_eq!(parse_game_language(Some("auto")), None);
        assert_eq!(parse_game_language(Some("Default")), None);
        assert_eq!(parse_game_language(Some("system")), None);
        assert_eq!(parse_game_language(Some("es-MX")).as_deref(), Some("es-MX"));
        assert_eq!(parse_game_language(Some(" zh_CN ")).as_deref(), Some("zh-CN"));
        assert_eq!(parse_game_language(Some("bad locale!")), None);
    }

    #[test]
    fn locale_wide_writes_nul_terminated_utf16_and_checks_capacity() {
        let mut buf = [0u16; 16];
        let len = write_locale_wide("fr-FR", buf.as_mut_ptr(), buf.len() as i32);
        assert_eq!(len, 6);
        assert_eq!(String::from_utf16_lossy(&buf[..5]), "fr-FR");
        assert_eq!(buf[5], 0);
        assert_eq!(write_locale_wide("fr-FR", buf.as_mut_ptr(), 5), 0);
        assert_eq!(write_locale_wide("fr-FR", std::ptr::null_mut(), 16), 0);
    }
}

#[cfg(test)]
mod guest_cpu_tests {
    use std::mem::size_of;

    use windows_sys::Win32::System::SystemInformation::{
        SYSTEM_INFO, SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
    };

    use super::{
        GuestTopology, ex_records, legacy_records, parse_guest_topology, present_system_info,
        serve_guest_records,
    };

    const CONSOLE: GuestTopology = GuestTopology { cores: 7, threads: 2 };

    #[test]
    fn console_shape_is_seven_cores_with_two_threads_each() {
        let setting = parse_guest_topology("");
        assert!(setting.enabled && setting.valid);
        assert_eq!(setting.topology, CONSOLE);
        assert_eq!(CONSOLE.logical(), 14);
        assert_eq!(CONSOLE.active_mask(), 0x3FFF);
        assert_eq!(CONSOLE.core_mask(0), 0x3);
        assert_eq!(CONSOLE.core_mask(6), 0x3000);
        assert_eq!(CONSOLE.core_mask(7), 0);
        // The core masks cover the active mask exactly once.
        let covered = (0..CONSOLE.cores).fold(0, |all, core| all | CONSOLE.core_mask(core));
        assert_eq!(covered, CONSOLE.active_mask());
    }

    #[test]
    fn the_switch_reads_off_console_smt_off_and_an_explicit_shape() {
        for text in ["off", "host", "NONE", "disable", "disabled"] {
            let setting = parse_guest_topology(text);
            assert!(setting.valid, "{text}");
            assert!(!setting.enabled, "{text}");
        }
        for text in ["auto", "console", " default "] {
            let setting = parse_guest_topology(text);
            assert!(setting.valid && setting.enabled, "{text}");
            assert_eq!(setting.topology, CONSOLE, "{text}");
        }
        for text in ["smt-off", "nosmt", "no-smt"] {
            let setting = parse_guest_topology(text);
            assert!(setting.valid && setting.enabled, "{text}");
            assert_eq!(
                setting.topology,
                GuestTopology { cores: 7, threads: 1 },
                "{text}"
            );
            assert_eq!(setting.topology.active_mask(), 0x7F);
        }
        let wide = parse_guest_topology("8c16t");
        assert!(wide.valid && wide.enabled);
        assert_eq!(wide.topology, GuestTopology { cores: 8, threads: 2 });
        assert_eq!(wide.topology.active_mask(), 0xFFFF);
        let full = parse_guest_topology("64c64t");
        assert!(full.valid);
        assert_eq!(full.topology.active_mask(), u64::MAX);
        // Unreadable text keeps the console shape, as the console would.
        for text in [
            "many", "0c0t", "8c3t", "8c99t", "4c2", "c14t", "7c", "7c14tx", "65c65t", "7c0t",
            "8c0t",
        ] {
            let setting = parse_guest_topology(text);
            assert!(!setting.valid, "{text}");
            assert!(setting.enabled, "{text}");
            assert_eq!(setting.topology, CONSOLE, "{text}");
        }
    }

    #[test]
    fn system_info_presentation_keeps_everything_but_the_count_and_mask() {
        let mut info = SYSTEM_INFO::default();
        info.dwPageSize = 4096;
        info.dwAllocationGranularity = 65536;
        info.dwNumberOfProcessors = 32;
        info.dwActiveProcessorMask = 0xffff_ffff;
        present_system_info(&mut info, CONSOLE);
        assert_eq!(info.dwNumberOfProcessors, 14);
        assert_eq!(info.dwActiveProcessorMask, 0x3FFF);
        assert_eq!(info.dwPageSize, 4096);
        assert_eq!(info.dwAllocationGranularity, 65536);
    }

    #[test]
    fn legacy_records_describe_the_console() {
        let records = legacy_records(CONSOLE);
        assert_eq!(records.len(), 7 + 1 + 7 + 7 + 1 + 1);
        let (mut cores, mut numa, mut l1, mut l2, mut l3, mut packages) = (0, 0, 0, 0, 0, 0);
        let mut covered = 0usize;
        for record in &records {
            let mask = record.ProcessorMask as u64;
            match record.Relationship {
                0 => {
                    cores += 1;
                    assert_eq!(mask.count_ones(), 2);
                    assert_eq!(unsafe { record.Anonymous.ProcessorCore.Flags }, 1);
                    assert_eq!(covered as u64 & mask, 0);
                    covered |= mask as usize;
                }
                1 => {
                    numa += 1;
                    assert_eq!(mask, 0x3FFF);
                    assert_eq!(unsafe { record.Anonymous.NumaNode.NodeNumber }, 0);
                }
                2 => {
                    let cache = unsafe { record.Anonymous.Cache };
                    match cache.Level {
                        1 => {
                            l1 += 1;
                            assert_eq!(cache.Size, 32 * 1024);
                            assert_eq!(cache.Type, 2);
                            assert_eq!(mask.count_ones(), 2);
                        }
                        2 => {
                            l2 += 1;
                            assert_eq!(cache.Size, 512 * 1024);
                            assert_eq!(mask.count_ones(), 2);
                        }
                        3 => {
                            l3 += 1;
                            assert_eq!(cache.Size, 8 * 1024 * 1024);
                            assert_eq!(mask, 0x3FFF);
                        }
                        other => panic!("unexpected cache level {other}"),
                    }
                }
                3 => {
                    packages += 1;
                    assert_eq!(mask, 0x3FFF);
                }
                other => panic!("unexpected relationship {other}"),
            }
        }
        assert_eq!((cores, numa, l1, l2, l3, packages), (7, 1, 7, 7, 1, 1));
        assert_eq!(covered as u64, 0x3FFF);
    }

    fn walk_ex(bytes: &[u8]) -> Vec<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX> {
        let mut records = Vec::new();
        let mut at = 0;
        while at + 8 <= bytes.len() {
            let size = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
            assert!(size >= 8 && at + size <= bytes.len());
            let mut record: SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX = unsafe { std::mem::zeroed() };
            // SAFETY: the bytes are a record this module built; the copy is
            // bounded by both the record and the struct.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    bytes[at..].as_ptr(),
                    (&mut record as *mut SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX).cast::<u8>(),
                    size.min(size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>()),
                );
            }
            assert_eq!(record.Size as usize, size);
            records.push(record);
            at += size;
        }
        assert_eq!(at, bytes.len());
        records
    }

    #[test]
    fn ex_records_describe_the_console() {
        let all = walk_ex(&ex_records(CONSOLE, 65535));
        // 7 cores, 1 NUMA node, 15 caches, a package, a die, a module and a group.
        assert_eq!(all.len(), 7 + 1 + 15 + 1 + 1 + 1 + 1);
        let (mut cores, mut numa, mut l1, mut l2, mut l3, mut groups) = (0, 0, 0, 0, 0, 0);
        let mut covered = 0usize;
        for record in &all {
            match record.Relationship {
                0 => {
                    cores += 1;
                    let processor = unsafe { record.Anonymous.Processor };
                    assert_eq!(processor.Flags, 1);
                    assert_eq!(processor.GroupCount, 1);
                    assert_eq!(processor.GroupMask[0].Group, 0);
                    let mask = processor.GroupMask[0].Mask;
                    assert_eq!(mask.count_ones(), 2);
                    assert_eq!(covered & mask, 0);
                    covered |= mask;
                }
                1 => {
                    numa += 1;
                    let node = unsafe { record.Anonymous.NumaNode };
                    assert_eq!(node.NodeNumber, 0);
                    assert_eq!(node.GroupCount, 1);
                    assert_eq!(unsafe { node.Anonymous.GroupMask }.Mask, 0x3FFF);
                }
                2 => {
                    let cache = unsafe { record.Anonymous.Cache };
                    assert_eq!(cache.GroupCount, 1);
                    match cache.Level {
                        1 => {
                            l1 += 1;
                            assert_eq!(cache.CacheSize, 32 * 1024);
                            assert_eq!(cache.Type, 2);
                        }
                        2 => {
                            l2 += 1;
                            assert_eq!(cache.CacheSize, 512 * 1024);
                        }
                        3 => {
                            l3 += 1;
                            assert_eq!(cache.CacheSize, 8 * 1024 * 1024);
                            assert_eq!(unsafe { cache.Anonymous.GroupMask }.Mask, 0x3FFF);
                        }
                        other => panic!("unexpected cache level {other}"),
                    }
                }
                4 => {
                    groups += 1;
                    let group = unsafe { record.Anonymous.Group };
                    assert_eq!(group.MaximumGroupCount, 1);
                    assert_eq!(group.ActiveGroupCount, 1);
                    assert_eq!(group.GroupInfo[0].ActiveProcessorCount, 14);
                    assert_eq!(group.GroupInfo[0].MaximumProcessorCount, 14);
                    assert_eq!(group.GroupInfo[0].ActiveProcessorMask, 0x3FFF);
                }
                3 | 5 | 7 => {}
                other => panic!("unexpected relationship {other}"),
            }
        }
        assert_eq!((cores, numa, l1, l2, l3, groups), (7, 1, 7, 7, 1, 1));
        assert_eq!(covered, 0x3FFF);
        // One relationship alone answers only its records.
        assert_eq!(walk_ex(&ex_records(CONSOLE, 2)).len(), 15);
        assert_eq!(walk_ex(&ex_records(CONSOLE, 4)).len(), 1);
        assert_eq!(walk_ex(&ex_records(CONSOLE, 0)).len(), 7);
    }

    #[test]
    fn ex_core_records_without_smt_hold_one_processor_each() {
        let bytes = ex_records(GuestTopology { cores: 7, threads: 1 }, 0);
        let records = walk_ex(&bytes);
        assert_eq!(records.len(), 7);
        let mut covered = 0usize;
        for record in &records {
            let processor = unsafe { record.Anonymous.Processor };
            assert_eq!(processor.Flags, 0);
            let mask = processor.GroupMask[0].Mask;
            assert_eq!(mask.count_ones(), 1);
            covered |= mask;
        }
        assert_eq!(covered, 0x7F);
    }

    #[test]
    fn serving_records_checks_the_buffer_and_reports_the_size() {
        let bytes = ex_records(CONSOLE, 4);
        let mut length = 0u32;
        assert_eq!(
            serve_guest_records(&bytes, std::ptr::null_mut(), &mut length),
            0
        );
        assert_eq!(length as usize, bytes.len());
        let mut small = vec![0u8; bytes.len() - 1];
        length = small.len() as u32;
        assert_eq!(serve_guest_records(&bytes, small.as_mut_ptr(), &mut length), 0);
        assert_eq!(length as usize, bytes.len());
        let mut exact = vec![0u8; bytes.len()];
        length = exact.len() as u32;
        assert_eq!(serve_guest_records(&bytes, exact.as_mut_ptr(), &mut length), 1);
        assert_eq!(length as usize, bytes.len());
        assert_eq!(exact, bytes);
        assert_eq!(
            serve_guest_records(&bytes, exact.as_mut_ptr(), std::ptr::null_mut()),
            0
        );
    }
}
