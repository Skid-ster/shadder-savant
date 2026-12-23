//! XUser: one offline local user, signed in, never a guest, with every
//! privilege. Served as the user provider's objects from `QueryApiImpl`;
//! adding a user completes through `xasync` like any other async call. No
//! input device is associated with the user (there are none, `gameinput`).
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{c_char, c_void};

use super::xasync::{self, AsyncBlock, ProviderData};
use super::xgameruntime::{
    Guid, HRESULT, Interface, Methods, Object, S_OK, add_ref, missing, put, put_string, text, token,
};

/// The user provider.
pub const PROVIDER: Guid = Guid {
    data1: 0x01ac_d177,
    data2: 0x91f9,
    data3: 0x4763,
    data4: [0xa3, 0x8e, 0xcc, 0xbb, 0x55, 0xce, 0x32, 0xe0],
};

/// Its main interface.
pub const IID: Guid = Guid {
    data1: 0xeb9b_f948,
    data2: 0x18dc,
    data3: 0x4d82,
    data4: [0xbb, 0xcc, 0x40, 0xe0, 0xa8, 0x09, 0xc4, 0xc0],
};

/// The interface titles ask for to read a gamertag.
pub const GAMERTAG_IID: Guid = Guid {
    data1: 0xcef4_fac0,
    data2: 0x7676,
    data3: 0x4a94,
    data4: [0xa1, 0x19, 0x4c, 0x43, 0xf9, 0xeb, 0x5b, 0x74],
};

/// The user's devices and audio endpoints.
pub const DEVICE_PROVIDER: Guid = Guid::new(
    0x7d82_4997,
    0x10dc,
    0x45ab,
    [0x86, 0xb7, 0x27, 0x37, 0x76, 0x7c, 0x0b, 0xf1],
);

/// The device interface as Minecraft (2022) asks for it.
pub const DEVICE_IID: Guid = Guid::new(
    0x0cc6_a956,
    0xe7e1,
    0x4fdf,
    [0x93, 0x41, 0x9d, 0x5d, 0xa6, 0x49, 0xeb, 0xc8],
);

/// The documented "no such user" error.
pub const USER_NOT_FOUND: HRESULT = 0x8924_5104_u32 as i32;

pub const XUID: u64 = 0x0009_0000_0000_0001;
pub const LOCAL_ID: u64 = 1;
const GAMERTAG: &str = "Player";

/// The only user; a handle is its address, duplicating and closing are free.
pub struct User;
static USER: User = User;
type Handle = *const User;

fn user() -> Handle {
    &USER
}

fn found(found: bool, out: *mut Handle) -> HRESULT {
    if found {
        put(out, user())
    } else {
        USER_NOT_FOUND
    }
}

pub static OBJECT: Object = Object::new("user", &VTABLE);
pub static GAMERTAG_OBJECT: Object = Object::new("user gamertag", &GAMERTAG_VTABLE);
pub static DEVICE_OBJECT: Object = Object::new("user devices", &DEVICE_VTABLE);

pub const INTERFACES: &[Interface] = &[
    (PROVIDER, IID, &OBJECT),
    // The title (2026) asks with the provider's id; its thunks call
    // the same slots with the same arguments (0x108/0x110 change events).
    (PROVIDER, PROVIDER, &OBJECT),
    (PROVIDER, GAMERTAG_IID, &GAMERTAG_OBJECT),
    (DEVICE_PROVIDER, DEVICE_IID, &DEVICE_OBJECT),
];

type This = *const Object;
extern "system" fn duplicate(_: This, _: Handle, out: *mut Handle) -> HRESULT {
    put(out, user())
}
extern "system" fn close(_: This, _: Handle) {}
extern "system" fn compare(_: This, a: Handle, b: Handle) -> i32 {
    i32::from(a != b)
}

/// The console allows this many signed-in users.
extern "system" fn get_max_users(_: This, out: *mut u32) -> HRESULT {
    put(out, 16)
}

/// The async provider for adding a user: done at once, the result is a
/// handle.
extern "system" fn add_provider(op: u32, data: *const ProviderData) -> HRESULT {
    const BEGIN: u32 = 0;
    const GET_RESULT: u32 = 2;
    // SAFETY: the async runtime passes valid provider data.
    let data = unsafe { &*data };
    match op {
        BEGIN => xasync::XAsyncComplete(data.block, S_OK, size_of::<Handle>()),
        GET_RESULT => return put(data.buffer.cast::<Handle>(), user()),
        _ => {}
    }
    S_OK
}

/// Tells our add calls apart from other async calls on the same block.
static ADD: u8 = 0;

/// Any options add the one user, silently.
extern "system" fn add_async(_: This, options: u32, block: *mut AsyncBlock) -> HRESULT {
    tracing::debug!(options, "XUserAddAsync: the offline local user");
    xasync::XAsyncBegin(
        block,
        std::ptr::null_mut(),
        (&raw const ADD).cast(),
        std::ptr::null(),
        Some(add_provider),
    )
}
extern "system" fn add_result(_: This, block: *mut AsyncBlock, out: *mut Handle) -> HRESULT {
    xasync::XAsyncGetResult(
        block,
        (&raw const ADD).cast(),
        size_of::<Handle>(),
        out.cast(),
        std::ptr::null_mut(),
    )
}
extern "system" fn get_local_id(_: This, _: Handle, out: *mut u64) -> HRESULT {
    put(out, LOCAL_ID)
}
extern "system" fn find_by_local_id(_: This, id: u64, out: *mut Handle) -> HRESULT {
    found(id == LOCAL_ID, out)
}
extern "system" fn get_id(_: This, _: Handle, out: *mut u64) -> HRESULT {
    put(out, XUID)
}
extern "system" fn find_by_id(_: This, id: u64, out: *mut Handle) -> HRESULT {
    found(id == XUID, out)
}
extern "system" fn get_is_guest(_: This, _: Handle, out: *mut bool) -> HRESULT {
    put(out, false)
}
/// 0: signed in.
extern "system" fn get_state(_: This, _: Handle, out: *mut u32) -> HRESULT {
    put(out, 0)
}
/// The user's gamertag as the component asked for (`XUserGamertagComponent`):
/// it has no suffix, so the modern suffix is empty and every other component
/// (classic, modern, unique modern) is the name itself.
extern "system" fn get_gamertag(
    _: This,
    _: Handle,
    component: u32,
    size: usize,
    buffer: *mut u8,
    used: *mut usize,
) -> HRESULT {
    const MODERN_SUFFIX: u32 = 2;
    let text = match component {
        MODERN_SUFFIX => "",
        _ => GAMERTAG,
    };
    put_string(text, size, buffer, used)
}

static PICTURE: u8 = 0;
/// A 1x1 RGBA PNG: the placeholder picture of a user with no custom one.
const PICTURE_PNG: [u8; 67] = [
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

/// The user has no custom picture, so the default one is handed back whole:
/// done at once, no network.
extern "system" fn get_picture_async(
    _: This,
    _: Handle,
    _size: u32,
    block: *mut AsyncBlock,
) -> HRESULT {
    xasync::finished_with(block, (&raw const PICTURE).cast(), Ok(PICTURE_PNG.to_vec()))
}
extern "system" fn picture_size(_: This, block: *mut AsyncBlock, out: *mut usize) -> HRESULT {
    xasync::XAsyncGetResultSize(block, out)
}
extern "system" fn picture_result(
    _: This,
    block: *mut AsyncBlock,
    size: usize,
    buffer: *mut c_void,
    used: *mut usize,
) -> HRESULT {
    xasync::XAsyncGetResult(block, (&raw const PICTURE).cast(), size, buffer, used)
}
/// Granted; deny reason 0 (none).
extern "system" fn check_privilege(
    _: This,
    _: Handle,
    _options: u32,
    _privilege: u32,
    has: *mut bool,
    reason: *mut u32,
) -> HRESULT {
    if !reason.is_null() {
        // SAFETY: checked non-null.
        unsafe { reason.write(0) };
    }
    put(has, true)
}

/// 3: adult.
extern "system" fn get_age_group(_: This, _: Handle, out: *mut u32) -> HRESULT {
    put(out, 3)
}

static RESOLVE: u8 = 0;
static TOKEN: u8 = 0;

/// Every privilege is granted, so there is nothing to resolve.
extern "system" fn resolve_privilege_async(
    _: This,
    _: Handle,
    _options: u32,
    _privilege: u32,
    block: *mut AsyncBlock,
) -> HRESULT {
    xasync::finished(block, (&raw const RESOLVE).cast(), S_OK)
}
extern "system" fn resolve_privilege_result(_: This, block: *mut AsyncBlock) -> HRESULT {
    let none = std::ptr::null_mut();
    xasync::XAsyncGetResult(block, (&raw const RESOLVE).cast(), 0, none, none.cast())
}

static RESOLVE_ISSUE: u8 = 0;
static RESOLVE_ISSUE_UTF16: u8 = 0;

/// Offline there is no service issue behind the URL and no UI to show:
/// the call completes as the console does when no action is needed.
extern "system" fn resolve_issue_async(
    _: This,
    _: Handle,
    url: *const c_char,
    block: *mut AsyncBlock,
) -> HRESULT {
    tracing::debug!(url = text(url).unwrap_or_default(), "resolve issue: no UI offline");
    xasync::finished(block, (&raw const RESOLVE_ISSUE).cast(), S_OK)
}
extern "system" fn resolve_issue_result(_: This, block: *mut AsyncBlock) -> HRESULT {
    let none = std::ptr::null_mut();
    xasync::XAsyncGetResult(block, (&raw const RESOLVE_ISSUE).cast(), 0, none, none.cast())
}
extern "system" fn resolve_issue_utf16_async(
    _: This,
    _: Handle,
    _url: *const u16,
    block: *mut AsyncBlock,
) -> HRESULT {
    tracing::debug!("resolve issue (UTF-16): no UI offline");
    xasync::finished(block, (&raw const RESOLVE_ISSUE_UTF16).cast(), S_OK)
}
extern "system" fn resolve_issue_utf16_result(_: This, block: *mut AsyncBlock) -> HRESULT {
    let none = std::ptr::null_mut();
    xasync::XAsyncGetResult(block, (&raw const RESOLVE_ISSUE_UTF16).cast(), 0, none, none.cast())
}

/// The documented "failed to get token": tokens come from the service.
pub const FAILED_TO_GET_TOKEN: HRESULT = 0x8924_5111_u32 as i32;

#[allow(clippy::too_many_arguments)]
extern "system" fn token_async(
    _: This,
    _: Handle,
    _options: u32,
    _method: *const c_char,
    url: *const c_char,
    _header_count: usize,
    _headers: *const c_void,
    _body_size: usize,
    _body: *const c_void,
    block: *mut AsyncBlock,
) -> HRESULT {
    tracing::debug!(
        url = text(url).unwrap_or_default(),
        "token and signature: offline"
    );
    xasync::finished(block, (&raw const TOKEN).cast(), FAILED_TO_GET_TOKEN)
}
extern "system" fn token_size(_: This, block: *mut AsyncBlock, out: *mut usize) -> HRESULT {
    xasync::XAsyncGetResultSize(block, out)
}
extern "system" fn token_result(
    _: This,
    block: *mut AsyncBlock,
    size: usize,
    buffer: *mut c_void,
    _data: *mut *const c_void,
    used: *mut usize,
) -> HRESULT {
    xasync::XAsyncGetResult(block, (&raw const TOKEN).cast(), size, buffer, used)
}

static UTF16_TOKEN: u8 = 0;

/// The UTF-16 form of [`token_async`]: the same offline answer, as the
/// service is the only source of tokens.
#[allow(clippy::too_many_arguments)]
extern "system" fn token_utf16_async(
    _: This,
    _: Handle,
    _options: u32,
    _method: *const u16,
    _url: *const u16,
    _header_count: usize,
    _headers: *const c_void,
    _body_size: usize,
    _body: *const c_void,
    block: *mut AsyncBlock,
) -> HRESULT {
    tracing::debug!("token and signature (UTF-16): offline");
    xasync::finished(block, (&raw const UTF16_TOKEN).cast(), FAILED_TO_GET_TOKEN)
}
extern "system" fn token_utf16_size(_: This, block: *mut AsyncBlock, out: *mut usize) -> HRESULT {
    xasync::XAsyncGetResultSize(block, out)
}
extern "system" fn token_utf16_result(
    _: This,
    block: *mut AsyncBlock,
    size: usize,
    buffer: *mut c_void,
    _data: *mut *const c_void,
    used: *mut usize,
) -> HRESULT {
    xasync::XAsyncGetResult(block, (&raw const UTF16_TOKEN).cast(), size, buffer, used)
}

/// The user never changes and no device is ever associated, so these
/// callbacks are never called.
extern "system" fn register(
    _: This,
    _queue: *const c_void,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    put(out, token())
}
extern "system" fn unregister(_: This, _token: u64, _wait: bool) -> bool {
    true
}

/// No input device belongs to a user.
extern "system" fn find_for_device(_: This, _device: *const c_void, _: *mut Handle) -> HRESULT {
    USER_NOT_FOUND
}

// Every slot the public XUser.h declares for this interface version is
// answered: the user never changes and no device is associated offline, so
// event, picture and issue slots complete at once.
static VTABLE: Methods<35> = Methods([
    missing::<0> as *const (),             // 0x00 QueryInterface
    add_ref as *const (),                  // 0x08 AddRef
    add_ref as *const (),                  // 0x10 Release: the object is static
    duplicate as *const (),                // 0x18
    close as *const (),                    // 0x20
    compare as *const (),                  // 0x28
    get_max_users as *const (),            // 0x30 maximum users
    add_async as *const (),                // 0x38
    add_result as *const (),               // 0x40
    get_local_id as *const (),             // 0x48
    find_by_local_id as *const (),         // 0x50
    get_id as *const (),                   // 0x58
    find_by_id as *const (),               // 0x60
    get_is_guest as *const (),             // 0x68
    get_state as *const (),                // 0x70
    get_gamertag as *const (),             // 0x78 older gamertag slot
    get_picture_async as *const (),        // 0x80 gamer picture: begin
    picture_size as *const (),             // 0x88 result size
    picture_result as *const (),           // 0x90 result
    get_age_group as *const (),            // 0x98
    check_privilege as *const (),          // 0xa0
    resolve_privilege_async as *const (),  // 0xa8 with UI
    resolve_privilege_result as *const (), // 0xb0
    token_async as *const (),              // 0xb8 token and signature
    token_size as *const (),               // 0xc0
    token_result as *const (),             // 0xc8
    token_utf16_async as *const (),        // 0xd0 the same, UTF-16: begin
    token_utf16_size as *const (),         // 0xd8 result size
    token_utf16_result as *const (),       // 0xe0 result
    resolve_issue_async as *const (),      // 0xe8 resolve issue with UI: begin
    resolve_issue_result as *const (),     // 0xf0 result
    resolve_issue_utf16_async as *const (), // 0xf8 the same, UTF-16: begin
    resolve_issue_utf16_result as *const (), // 0x100 result
    register as *const (),                 // 0x108 change event
    unregister as *const (),               // 0x110
]);

static GAMERTAG_VTABLE: Methods<4> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    get_gamertag as *const (), // 0x18
]);

static DEVICE_VTABLE: Methods<6> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    find_for_device as *const (), // 0x18
    register as *const (),        // 0x20 device association changed
    unregister as *const (),      // 0x28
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

    fn block() -> AsyncBlock {
        AsyncBlock {
            queue: std::ptr::null(),
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        }
    }

    #[test]
    fn every_public_slot_answers_instead_of_refusing() {
        let this = &OBJECT as *const Object;
        let user = &USER as Handle;

        // 0x30 maximum users.
        let max_users: extern "system" fn(*const Object, *mut u32) -> HRESULT = slot(6);
        let mut max = 0;
        assert_eq!(max_users(this, &mut max), S_OK);
        assert_eq!(max, 16);

        // 0x80/0x88/0x90 gamer picture: the default one, done at once.
        let picture: extern "system" fn(
            *const Object, Handle, u32, *mut AsyncBlock,
        ) -> HRESULT = slot(16);
        let mut picture_block = block();
        assert_eq!(picture(this, user, 0, &mut picture_block), S_OK);
        assert_eq!(xasync::XAsyncGetStatus(&mut picture_block, true), S_OK);
        let picture_size: extern "system" fn(
            *const Object, *mut AsyncBlock, *mut usize,
        ) -> HRESULT = slot(17);
        let mut size = 0;
        assert_eq!(picture_size(this, &mut picture_block, &mut size), S_OK);
        assert_eq!(size, PICTURE_PNG.len());
        let picture_result: extern "system" fn(
            *const Object, *mut AsyncBlock, usize, *mut c_void, *mut usize,
        ) -> HRESULT = slot(18);
        let mut buffer = [0u8; 128];
        let mut used = 0;
        assert_eq!(
            picture_result(
                this,
                &mut picture_block,
                buffer.len(),
                buffer.as_mut_ptr().cast(),
                &mut used
            ),
            S_OK
        );
        assert_eq!(used, PICTURE_PNG.len());
        assert_eq!(&buffer[..used], &PICTURE_PNG);

        // 0xd0/0xd8/0xe0 the UTF-16 token calls: offline, no service token.
        let token: extern "system" fn(
            *const Object, Handle, u32, *const u16, *const u16, usize,
            *const c_void, usize, *const c_void, *mut AsyncBlock,
        ) -> HRESULT = slot(26);
        let mut token_block = block();
        assert_eq!(
            token(
                this, user, 0, std::ptr::null(), std::ptr::null(), 0,
                std::ptr::null(), 0, std::ptr::null(), &mut token_block
            ),
            S_OK
        );
        assert_eq!(
            xasync::XAsyncGetStatus(&mut token_block, true),
            FAILED_TO_GET_TOKEN
        );
        let token_size: extern "system" fn(
            *const Object, *mut AsyncBlock, *mut usize,
        ) -> HRESULT = slot(27);
        let mut token_len = 0;
        assert_eq!(token_size(this, &mut token_block, &mut token_len), FAILED_TO_GET_TOKEN);

        // 0xe8/0xf0 and 0xf8/0x100 issue resolution: no UI offline, done.
        for (begin, result) in [(29, 30), (31, 32)] {
            let resolve: extern "system" fn(
                *const Object, Handle, *const c_char, *mut AsyncBlock,
            ) -> HRESULT = slot(begin);
            let mut resolve_block = block();
            assert_eq!(
                resolve(this, user, c"https://example.invalid/".as_ptr(), &mut resolve_block),
                S_OK
            );
            assert_eq!(xasync::XAsyncGetStatus(&mut resolve_block, true), S_OK);
            let result: extern "system" fn(*const Object, *mut AsyncBlock) -> HRESULT = slot(result);
            assert_eq!(result(this, &mut resolve_block), S_OK);
        }
    }

    #[test]
    fn the_utf16_issue_slot_takes_a_wide_url() {
        let this = &OBJECT as *const Object;
        let user = &USER as Handle;
        let begin: extern "system" fn(
            *const Object, Handle, *const u16, *mut AsyncBlock,
        ) -> HRESULT = slot(31);
        let wide: Vec<u16> = "https://example.invalid/\0".encode_utf16().collect();
        let mut block = block();
        assert_eq!(begin(this, user, wide.as_ptr(), &mut block), S_OK);
        assert_eq!(xasync::XAsyncGetStatus(&mut block, true), S_OK);
    }
}

