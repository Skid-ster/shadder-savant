//! XPackage: the title's own installation, complete and launchable, with
//! every chunk ready; no other package (content, add-ons) is installed.
//! The package is the folder of the title's executable (`G:` to the title).
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::xasync::{self, AsyncBlock};
use super::xgameruntime::{
    Guid, HRESULT, Interface, Methods, Object, S_OK, add_ref, missing, put, put_string, text, token,
};
use crate::runtime;

/// `HRESULT_FROM_WIN32(ERROR_INVALID_HANDLE)`.
pub const E_HANDLE: HRESULT = 0x8007_0006_u32 as i32;

pub const PROVIDER: Guid = Guid::new(
    0xaf40_6016,
    0xe850,
    0x4aa8,
    [0xa8, 0x8d, 0x2f, 0x3d, 0xcb, 0x9d, 0xac, 0x7e],
);

/// As the title (2026) asks for it. Its slots up to 0xd0 take the
/// arguments the public API lists in the same order; 0x110 uninstalls a
/// package, 0x128/0x130 mount one with UI, 0x138 enumerates packages.
pub const IID_2026: Guid = Guid::new(
    0x0b9d_556e,
    0xab70,
    0x43f4,
    [0xba, 0xa0, 0x99, 0x99, 0xac, 0x4c, 0xb0, 0x40],
);

pub static OBJECT: Object = Object::new("package", &VTABLE);
pub const INTERFACES: &[Interface] = &[(PROVIDER, IID_2026, &OBJECT)];

/// The documented "could not resolve an identifier for the package".
pub const NO_PACKAGE: HRESULT = 0x8924_5208_u32 as i32;

/// Our installation's identifier: the title id in hex (titles keep it in 33
/// bytes and hand it back to us).
pub fn identifier() -> String {
    format!("{:08X}", runtime::title().id)
}

fn is_ours(id: *const c_char) -> bool {
    text(id).is_some_and(|id| id == identifier())
}

/// Bytes in the package folder, counted once.
fn package_bytes() -> u64 {
    fn size(dir: &Path) -> u64 {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        entries
            .flatten()
            .map(|e| match e.metadata() {
                Ok(m) if m.is_dir() => size(&e.path()),
                Ok(m) => m.len(),
                Err(_) => 0,
            })
            .sum()
    }
    static BYTES: OnceLock<u64> = OnceLock::new();
    *BYTES.get_or_init(|| package_root().map_or(0, |root| size(&root)))
}

/// The folder of the title's executable, when the image is known.
fn package_root() -> Option<PathBuf> {
    let exe = runtime::main_image().and_then(runtime::image_path)?;
    exe.parent().map(Path::to_path_buf)
}

type This = *const Object;

extern "system" fn current_identifier(_: This, size: usize, buffer: *mut u8) -> HRESULT {
    put_string(&identifier(), size, buffer, std::ptr::null_mut())
}

extern "system" fn is_packaged(_: This) -> bool {
    true
}

/// Installation monitors all watch the same finished installation, so the
/// handle is a fixed address.
static MONITOR: u8 = 0;
fn monitor() -> *const c_void {
    (&raw const MONITOR).cast()
}

extern "system" fn create_monitor(
    _: This,
    id: *const c_char,
    _selector_count: u32,
    _selectors: *const c_void,
    _interval_ms: u32,
    _queue: *const c_void,
    out: *mut *const c_void,
) -> HRESULT {
    if !is_ours(id) {
        return NO_PACKAGE;
    }
    put(out, monitor())
}
extern "system" fn close_monitor(_: This, _: *const c_void) {}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub total_bytes: u64,
    pub installed_bytes: u64,
    pub launch_bytes: u64,
    pub launchable: bool,
    pub completed: bool,
}

extern "system" fn progress(_: This, _: *const c_void, out: *mut Progress) {
    let bytes = package_bytes();
    put(
        out,
        Progress {
            total_bytes: bytes,
            installed_bytes: bytes,
            launch_bytes: bytes,
            launchable: true,
            completed: true,
        },
    );
}

/// The installation is complete, so progress never changes.
extern "system" fn register_progress(
    _: This,
    _monitor: *const c_void,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    put(out, token())
}

/// A refresh of a finished installation changes nothing.
extern "system" fn update_monitor(_: This, monitor_handle: *const c_void) -> HRESULT {
    if monitor_handle == monitor() {
        S_OK
    } else {
        E_HANDLE
    }
}

/// The registration's token, as `register_progress` handed it out.
extern "system" fn unregister_progress(_: This, token: u64, _wait: bool) -> bool {
    token != 0
}

/// 0: ready.
// shortcut: every selector counts as installed, including ones the
// package's layout does not have (the console answers those with an
// invalid-selector error); the title asks only about its own
// chunks, which a full install has.
extern "system" fn find_availability(
    _: This,
    id: *const c_char,
    _selector_count: u32,
    _selectors: *const c_void,
    out: *mut u32,
) -> HRESULT {
    if !is_ours(id) {
        return NO_PACKAGE;
    }
    put(out, 0)
}

/// One chunk selector as the API lays it out.
#[repr(C)]
pub struct ChunkSelector {
    pub kind: u32,
    pub id: u32,
    pub name: *const c_char,
}
/// `XPackageChunkAvailability`: installed and readable.
const READY: u32 = 0;
type ChunkCallback = extern "system" fn(*mut c_void, *const ChunkSelector, u32) -> bool;

/// Every chunk of our fully installed package is ready; with no selectors the
/// package's one chunk is reported.
extern "system" fn enumerate_chunks(
    _: This,
    id: *const c_char,
    count: u32,
    selectors: *const c_void,
    context: *mut c_void,
    callback: *const c_void,
) -> HRESULT {
    if !is_ours(id) {
        return NO_PACKAGE;
    }
    if callback.is_null() {
        return xasync::E_INVALIDARG;
    }
    // SAFETY: the title passes a function pointer of the documented type.
    let invoke: ChunkCallback = unsafe { std::mem::transmute(callback) };
    if count == 0 || selectors.is_null() {
        let chunk = ChunkSelector {
            kind: 2, // ChunkId
            id: 1,
            name: std::ptr::null(),
        };
        invoke(context, &chunk, READY);
        return S_OK;
    }
    // SAFETY: the title passes `count` selectors.
    let list = unsafe { std::slice::from_raw_parts(selectors.cast::<ChunkSelector>(), count as usize) };
    for selector in list {
        if !invoke(context, selector, READY) {
            break;
        }
    }
    S_OK
}

extern "system" fn change_order(
    _: This,
    id: *const c_char,
    _count: u32,
    _selectors: *const c_void,
) -> HRESULT {
    if is_ours(id) { S_OK } else { NO_PACKAGE }
}

static INSTALL: u8 = 0;

/// Everything is installed: done at once, the result is a monitor.
extern "system" fn install_chunks_async(
    _: This,
    id: *const c_char,
    _count: u32,
    _selectors: *const c_void,
    _interval_ms: u32,
    _suppress_confirmation: bool,
    block: *mut AsyncBlock,
) -> HRESULT {
    let result = if is_ours(id) {
        Ok(xasync::bytes(monitor()))
    } else {
        Err(NO_PACKAGE)
    };
    xasync::finished_with(block, (&raw const INSTALL).cast(), result)
}
extern "system" fn install_chunks_result(
    _: This,
    block: *mut AsyncBlock,
    out: *mut *const c_void,
) -> HRESULT {
    xasync::result(block, (&raw const INSTALL).cast(), out)
}

/// Blocking form of the install: everything is installed, so the monitor is
/// handed back at once; another package does not exist.
#[allow(clippy::too_many_arguments)]
extern "system" fn install_chunks(
    _: This,
    id: *const c_char,
    _count: u32,
    _selectors: *const c_void,
    _interval_ms: u32,
    _suppress_confirmation: bool,
    _queue: *const c_void,
    out: *mut *const c_void,
) -> HRESULT {
    if !is_ours(id) {
        return NO_PACKAGE;
    }
    put(out, monitor())
}

/// Nothing to download.
extern "system" fn estimate_download(
    _: This,
    id: *const c_char,
    _count: u32,
    _selectors: *const c_void,
    bytes: *mut u64,
    confirm: *mut bool,
) -> HRESULT {
    if !is_ours(id) {
        return NO_PACKAGE;
    }
    if !confirm.is_null() {
        // SAFETY: checked non-null.
        unsafe { confirm.write(false) };
    }
    put(bytes, 0)
}

// shortcut: accepted but nothing is removed (the package folder is the
// user's), so the chunks stay ready; the title's one call site
// (title+0x293b4b0, its chunk manager) would then see them still installed.
extern "system" fn uninstall_chunks(
    _: This,
    id: *const c_char,
    _count: u32,
    _selectors: *const c_void,
) -> HRESULT {
    if is_ours(id) { S_OK } else { NO_PACKAGE }
}

/// The only mountable package is ours, so its handle is a fixed address.
static MOUNT_HANDLE: u8 = 0;
fn mount_handle() -> *const c_void {
    (&raw const MOUNT_HANDLE).cast()
}

extern "system" fn mount(_: This, id: *const c_char, out: *mut *const c_void) -> HRESULT {
    if !is_ours(id) {
        return NO_PACKAGE;
    }
    put(out, mount_handle())
}
extern "system" fn mount_path_size(_: This, handle: *const c_void, out: *mut usize) -> HRESULT {
    if handle != mount_handle() {
        return E_HANDLE;
    }
    let Some(root) = package_root() else {
        return E_HANDLE;
    };
    put(out, root.to_string_lossy().len() + 1)
}
extern "system" fn mount_path(
    _: This,
    handle: *const c_void,
    size: usize,
    buffer: *mut u8,
) -> HRESULT {
    if handle != mount_handle() {
        return E_HANDLE;
    }
    let Some(root) = package_root() else {
        return E_HANDLE;
    };
    put_string(&root.to_string_lossy(), size, buffer, std::ptr::null_mut())
}
extern "system" fn close_mount(_: This, _: *const c_void) {}

/// Nothing is installed while the title runs, so the callback is never
/// called; the registration only hands out a token.
extern "system" fn register_installed(
    _: This,
    _queue: *const c_void,
    _context: *mut c_void,
    callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    if callback.is_null() {
        return xasync::E_INVALIDARG;
    }
    put(out, token())
}
extern "system" fn unregister_installed(_: This, token: u64, _wait: bool) -> bool {
    token != 0
}


/// Only other packages are uninstalled this way, and none is installed.
extern "system" fn uninstall_package(_: This, id: *const c_char) -> bool {
    tracing::debug!(
        id = text(id).unwrap_or_default(),
        "package uninstall: refused"
    );
    false
}

static MOUNT: u8 = 0;

static MOUNT_ASYNC: u8 = 0;
extern "system" fn mount_async(_: This, id: *const c_char, block: *mut AsyncBlock) -> HRESULT {
    tracing::debug!(
        id = text(id).unwrap_or_default(),
        "package mount: not installed"
    );
    xasync::finished(block, (&raw const MOUNT_ASYNC).cast(), NO_PACKAGE)
}
extern "system" fn mount_result(
    _: This,
    block: *mut AsyncBlock,
    out: *mut *const c_void,
) -> HRESULT {
    xasync::result(block, (&raw const MOUNT_ASYNC).cast(), out)
}

/// Titles enumerate content packages (kind 1); there are none.
// shortcut: the game kind (0) also lists nothing, not this installation;
// The title enumerates only content (kind 1, title+0x2937bf0).
extern "system" fn enumerate(
    _: This,
    kind: u32,
    _scope: u32,
    _context: *mut c_void,
    _callback: *const c_void,
) -> HRESULT {
    tracing::debug!(kind, "packages: enumerated, none installed");
    S_OK
}

/// `XPackageGetUserLocale(size_t localeSize, char* locale)`: returns the
/// overridden game locale (`LARP_GAME_LANGUAGE`) or the host Windows user locale.
extern "system" fn user_locale(_: This, size: usize, out: *mut c_char) -> HRESULT {
    let locale = if let Some(override_locale) = super::kernel::game_language_override() {
        override_locale.to_owned()
    } else {
        let mut buf = [0u16; 85];
        let len = super::kernel::GetUserDefaultLocaleName(buf.as_mut_ptr(), buf.len() as i32);
        if len > 1 {
            String::from_utf16_lossy(&buf[..(len as usize - 1)])
        } else {
            "en-US".to_owned()
        }
    };
    put_string(&locale, size, out.cast::<u8>(), std::ptr::null_mut())
}

static VTABLE: Methods<40> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    current_identifier as *const (),    // 0x18
    is_packaged as *const (),           // 0x20
    create_monitor as *const (),        // 0x28
    close_monitor as *const (),         // 0x30
    progress as *const (),              // 0x38
    update_monitor as *const (),        // 0x40 update a monitor
    register_progress as *const (),     // 0x48
    unregister_progress as *const (),   // 0x50 unregister it
    user_locale as *const (),           // 0x58 user locale
    find_availability as *const (),     // 0x60
    enumerate_chunks as *const (),      // 0x68 enumerate chunk availability
    change_order as *const (),          // 0x70
    install_chunks as *const (),        // 0x78 install chunks
    install_chunks_async as *const (),  // 0x80
    install_chunks_result as *const (), // 0x88
    estimate_download as *const (),     // 0x90
    uninstall_chunks as *const (),      // 0x98
    enumerate as *const (),             // 0xa0 enumerate packages
    register_installed as *const (),    // 0xa8 package installed
    unregister_installed as *const (),  // 0xb0
    mount as *const (),                 // 0xb8 mount (deprecated)
    mount_path_size as *const (),       // 0xc0 mount path size
    mount_path as *const (),            // 0xc8
    close_mount as *const (),           // 0xd0
    missing::<27> as *const (),         // 0xd8
    enumerate as *const (),             // 0xe0 enumerate packages (older)
    missing::<29> as *const (),         // 0xe8
    missing::<30> as *const (),         // 0xf0
    missing::<31> as *const (),         // 0xf8
    missing::<32> as *const (),         // 0x100
    missing::<33> as *const (),         // 0x108
    uninstall_package as *const (),     // 0x110
    missing::<35> as *const (),         // 0x118
    missing::<36> as *const (),         // 0x120
    mount_async as *const (),           // 0x128
    mount_result as *const (),          // 0x130
    enumerate as *const (),             // 0x138
]);

#[cfg(test)]
mod tests {
    use super::*;

    /// The function in `VTABLE` slot `index`, as the signature the API
    /// documents for it.
    fn slot<T: Copy>(index: usize) -> T {
        assert!(index < VTABLE.0.len());
        // SAFETY: a method table entry is a function address; the caller gives
        // the matching signature for the slot it asks for.
        unsafe { std::mem::transmute_copy(&VTABLE.0[index]) }
    }

    extern "system" fn count_chunks(context: *mut c_void, _: *const ChunkSelector, _: u32) -> bool {
        // SAFETY: the test passes a live counter as the context.
        unsafe { *context.cast::<u32>() += 1 };
        true
    }

    #[test]
    fn the_identified_slots_answer_instead_of_refusing() {
        let this = &OBJECT as *const Object;
        let id = c"00000000".as_ptr(); // the default title id
        let callback = count_chunks as ChunkCallback as *const ();

        // 0x40 update a monitor, 0x50 unregister the progress registration.
        let update: extern "system" fn(*const Object, *const c_void) -> HRESULT = slot(8);
        assert_eq!(update(this, monitor()), S_OK);
        assert_eq!(update(this, std::ptr::null()), E_HANDLE);
        let unregister: extern "system" fn(*const Object, u64, bool) -> bool = slot(10);
        assert!(unregister(this, 1, false));
        assert!(!unregister(this, 0, false));

        // 0x68 enumerate chunk availability: one chunk without selectors,
        // each given selector otherwise.
        let chunks: extern "system" fn(
            *const Object, *const c_char, u32, *const c_void, *mut c_void, *const c_void,
        ) -> HRESULT = slot(13);
        let mut counted = 0u32;
        assert_eq!(
            chunks(this, id, 0, std::ptr::null(), (&raw mut counted).cast(), callback.cast()),
            S_OK
        );
        assert_eq!(counted, 1);
        let selectors = [
            ChunkSelector { kind: 1, id: 0, name: std::ptr::null() },
            ChunkSelector { kind: 3, id: 0, name: std::ptr::null() },
        ];
        counted = 0;
        assert_eq!(
            chunks(
                this,
                id,
                selectors.len() as u32,
                selectors.as_ptr().cast(),
                (&raw mut counted).cast(),
                callback.cast()
            ),
            S_OK
        );
        assert_eq!(counted, 2);
        assert_eq!(
            chunks(this, c"DEADBEEF".as_ptr(), 0, std::ptr::null(), (&raw mut counted).cast(), callback.cast()),
            NO_PACKAGE
        );

        // 0x78 install chunks (blocking): the finished installation's monitor.
        let install: extern "system" fn(
            *const Object, *const c_char, u32, *const c_void, u32, bool, *const c_void,
            *mut *const c_void,
        ) -> HRESULT = slot(15);
        let mut installed = std::ptr::null();
        assert_eq!(
            install(this, id, 0, std::ptr::null(), 0, false, std::ptr::null(), &mut installed),
            S_OK
        );
        assert_eq!(installed, monitor());
        assert_eq!(
            install(this, c"DEADBEEF".as_ptr(), 0, std::ptr::null(), 0, false, std::ptr::null(), &mut installed),
            NO_PACKAGE
        );

        // 0xa0/0xa8/0xb0 enumerate, register and unregister installs.
        let enumerate_slot: extern "system" fn(
            *const Object, u32, u32, *mut c_void, *const c_void,
        ) -> HRESULT = slot(20);
        assert_eq!(enumerate_slot(this, 1, 0, std::ptr::null_mut(), std::ptr::null()), S_OK);
        let register: extern "system" fn(
            *const Object, *const c_void, *mut c_void, *const c_void, *mut u64,
        ) -> HRESULT = slot(21);
        let mut token = 0;
        assert_eq!(
            register(this, std::ptr::null(), std::ptr::null_mut(), callback.cast(), &mut token),
            S_OK
        );
        assert_ne!(token, 0);
        let unregister_slot: extern "system" fn(*const Object, u64, bool) -> bool = slot(22);
        assert!(unregister_slot(this, token, false));

        // 0xb8/0xc0/0xc8 mount, its path size and path.
        let mount_slot: extern "system" fn(
            *const Object, *const c_char, *mut *const c_void,
        ) -> HRESULT = slot(23);
        let mut mounted = std::ptr::null();
        assert_eq!(mount_slot(this, id, &mut mounted), S_OK);
        assert_eq!(mounted, mount_handle());
        assert_eq!(mount_slot(this, c"DEADBEEF".as_ptr(), &mut mounted), NO_PACKAGE);
        let size_slot: extern "system" fn(
            *const Object, *const c_void, *mut usize,
        ) -> HRESULT = slot(24);
        let mut size = 0;
        // No image is mapped in a unit test, so the mount has no path to report.
        assert_eq!(size_slot(this, mount_handle(), &mut size), E_HANDLE);
        assert_eq!(size_slot(this, std::ptr::null(), &mut size), E_HANDLE);
        let path_slot: extern "system" fn(
            *const Object, *const c_void, usize, *mut u8,
        ) -> HRESULT = slot(25);
        assert_eq!(path_slot(this, mount_handle(), 0, std::ptr::null_mut()), E_HANDLE);

        // 0xe0 enumerate packages (older) answers like 0x138.
        let older: extern "system" fn(
            *const Object, u32, u32, *mut c_void, *const c_void,
        ) -> HRESULT = slot(28);
        assert_eq!(older(this, 1, 0, std::ptr::null_mut(), std::ptr::null()), S_OK);
    }
}

