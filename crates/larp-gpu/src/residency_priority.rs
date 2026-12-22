//! WDDM video-memory residency priorities (`ID3D12Device1::SetResidencyPriority`).
//!
//! Ported from larp-more-better's `crates/larp-gpu/src/residency.rs` (that fork
//! keeps WDDM priorities and asynchronous paging in one file). Ours keeps
//! paging in [`crate::residency`], so the priority subsystem lives here under
//! its own name. See `gap-upstream-gpu.md`.
//!
//! By default every D3D12 heap and committed resource receives
//! `D3D12_RESIDENCY_PRIORITY_NORMAL`. On 6-12 GiB GPUs under memory pressure
//! WDDM's video memory manager treats render targets, depth-stencil buffers and
//! GPU work heaps like cold streamed textures, and evicts the hot ones across
//! PCIe.
//!
//! Off unless `LARP_RESIDENCY_PRIORITY` asks for it (default off, unlike
//! upstream's auto-on at 10 GiB): `1`/`on`/`true`/`yes` turns it on,
//! `0`/`off`/`false`/`no` off, and `auto` follows the adapter size (on from
//! 10 GiB).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use windows::Win32::Foundation::{E_NOINTERFACE, E_NOTIMPL};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_RESIDENCY_PRIORITY, D3D12_RESIDENCY_PRIORITY_HIGH, D3D12_RESIDENCY_PRIORITY_LOW, ID3D12Device,
    ID3D12Device1, ID3D12Heap, ID3D12Pageable, ID3D12Resource,
};
use windows::core::Interface;

/// Midpoint between `D3D12_RESIDENCY_PRIORITY_NORMAL` (`0x7800_0000`) and
/// `D3D12_RESIDENCY_PRIORITY_HIGH` (`0xA001_0000`).
const PRIORITY_ELEVATED: D3D12_RESIDENCY_PRIORITY = D3D12_RESIDENCY_PRIORITY(0x9000_0000_u32 as i32);

/// A card under this many bytes of its own memory is "low end"; `auto` leaves
/// it to WDDM. The same 10 GiB line as `crate::heaps`' `SMALL_CARD`.
const LOW_END: u64 = 10 << 30;

/// Residency tier for a committed resource or `ID3D12Heap`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Priority {
    /// Render targets, depth-stencil buffers and card-local buffer heaps
    /// (`D3D12_RESIDENCY_PRIORITY_HIGH`).
    Critical,
    /// Shader-writable UAV textures and CPU-visible VRAM (above `NORMAL`,
    /// below `Critical`).
    Elevated,
    /// System-memory upload, read-back and shared staging
    /// (`D3D12_RESIDENCY_PRIORITY_LOW`).
    Low,
}

impl Priority {
    #[inline]
    pub(crate) const fn raw(self) -> D3D12_RESIDENCY_PRIORITY {
        match self {
            Self::Critical => D3D12_RESIDENCY_PRIORITY_HIGH,
            Self::Elevated => PRIORITY_ELEVATED,
            Self::Low => D3D12_RESIDENCY_PRIORITY_LOW,
        }
    }

    #[inline]
    const fn bucket(self) -> usize {
        match self {
            Self::Critical => 0,
            Self::Elevated => 1,
            Self::Low => 2,
        }
    }
}

/// Applied residency priority calls by tier (`[Critical, Elevated, Low]`) plus
/// failures.
static COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Cleared once if the runtime reports `ID3D12Device1` /
/// `SetResidencyPriority` unsupported.
static SUPPORTED: AtomicBool = AtomicBool::new(true);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Auto,
    On,
    Off,
}

/// The one of `words` that `value` says, ignoring case and the whitespace cmd
/// keeps; `None` when unset, empty or not a word (with a warning, as
/// `larp_core::switch::word_in` does, which this crate cannot depend on).
fn word<'a>(value: Option<&std::ffi::OsStr>, words: &[&'a str]) -> Option<&'a str> {
    let raw = value?;
    let lossy = raw.to_string_lossy();
    let said = lossy.trim();
    if said.is_empty() {
        return None;
    }
    let found = words.iter().copied().find(|w| w.eq_ignore_ascii_case(said));
    if found.is_none() {
        tracing::warn!(
            "LARP_RESIDENCY_PRIORITY: {raw:?} is none of {}; ignored",
            words.join(", ")
        );
    }
    found
}

fn mode(value: Option<&std::ffi::OsStr>) -> Mode {
    const WORDS: [&str; 9] = ["auto", "1", "on", "true", "yes", "0", "off", "false", "no"];
    match word(value, &WORDS) {
        Some("1" | "on" | "true" | "yes") => Mode::On,
        Some("0" | "off" | "false" | "no") => Mode::Off,
        Some("auto") => Mode::Auto,
        _ => Mode::Off,
    }
}

fn low_end(dedicated: u64) -> bool {
    dedicated != 0 && dedicated < LOW_END
}

fn decide(mode: Mode, dedicated: u64) -> bool {
    match mode {
        Mode::On => true,
        Mode::Off => false,
        // An unknown adapter size leaves auto off: priorities are opt-in here.
        Mode::Auto => dedicated != 0 && !low_end(dedicated),
    }
}

/// Whether priorities are applied this run. Off by default.
#[inline]
pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    static MODE: std::sync::LazyLock<Mode> =
        std::sync::LazyLock::new(|| mode(std::env::var_os("LARP_RESIDENCY_PRIORITY").as_deref()));
    *ON.get_or_init(|| {
        let dedicated = match *MODE {
            Mode::Auto => crate::host::host().map_or(0, |host| host.adapter_memory()),
            Mode::On | Mode::Off => 0,
        };
        let on = decide(*MODE, dedicated);
        tracing::info!(
            on,
            mode = ?*MODE,
            dedicated_mb = dedicated >> 20,
            "residency: WDDM tiered residency priorities (LARP_RESIDENCY_PRIORITY=0|1|auto, default off)"
        );
        on
    })
}

/// Classifies a committed texture's `D3D12_RESOURCE_FLAGS` bitmask into a
/// residency tier, or `None` to leave read-only/streamed textures at WDDM's
/// default `NORMAL`.
///
/// `0x1` = `ALLOW_RENDER_TARGET`, `0x2` = `ALLOW_DEPTH_STENCIL`,
/// `0x4` = `ALLOW_UNORDERED_ACCESS`.
#[inline]
pub(crate) const fn for_texture_flags(flags: u32) -> Option<Priority> {
    const ALLOW_RENDER_TARGET: u32 = 1;
    const ALLOW_DEPTH_STENCIL: u32 = 2;
    const ALLOW_UNORDERED_ACCESS: u32 = 4;
    if flags & (ALLOW_RENDER_TARGET | ALLOW_DEPTH_STENCIL) != 0 {
        Some(Priority::Critical)
    } else if flags & ALLOW_UNORDERED_ACCESS != 0 {
        Some(Priority::Elevated)
    } else {
        None
    }
}

/// Sets the WDDM residency priority of a **committed** `ID3D12Resource`.
/// Never on placed resources: call [`set_heap`] on their owning heap.
pub(crate) fn set_resource(device: &ID3D12Device, resource: &ID3D12Resource, priority: Priority) {
    if !enabled() || !SUPPORTED.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(pageable) = resource.cast::<ID3D12Pageable>() {
        set_pageable(device, &pageable, priority);
    }
}

/// Sets the WDDM residency priority of an `ID3D12Heap`, covering every
/// resource placed in it.
#[allow(dead_code)] // Heap creation lives in `heaps`/`poolheap`, outside this port.
pub(crate) fn set_heap(device: &ID3D12Device, heap: &ID3D12Heap, priority: Priority) {
    if !enabled() || !SUPPORTED.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(pageable) = heap.cast::<ID3D12Pageable>() {
        set_pageable(device, &pageable, priority);
    }
}

fn set_pageable(device: &ID3D12Device, pageable: &ID3D12Pageable, priority: Priority) {
    let Ok(device1) = device.cast::<ID3D12Device1>() else {
        if SUPPORTED.swap(false, Ordering::Relaxed) {
            tracing::info!("residency: ID3D12Device1 unavailable; leaving default residency priorities");
        }
        return;
    };
    let objects = [Some(pageable.clone())];
    let priorities = [priority.raw()];
    // SAFETY: `objects` and `priorities` are valid 1-element arrays backed by
    // a live pageable.
    let result = unsafe { device1.SetResidencyPriority(1, objects.as_ptr(), priorities.as_ptr()) };
    match result {
        Ok(()) => {
            COUNTS[priority.bucket()].fetch_add(1, Ordering::Relaxed);
        }
        Err(e) if e.code() == E_NOTIMPL || e.code() == E_NOINTERFACE => {
            if SUPPORTED.swap(false, Ordering::Relaxed) {
                tracing::info!(error = %e, "residency: SetResidencyPriority unsupported; leaving default priorities");
            }
        }
        Err(e) => {
            COUNTS[3].fetch_add(1, Ordering::Relaxed);
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Ordering::Relaxed) {
                tracing::debug!(error = %e, ?priority, "residency: SetResidencyPriority failed (said once)");
            }
        }
    }
}

/// Tags a committed texture by its resource flags, if priorities are on.
pub(crate) fn tag_resource(device: &ID3D12Device, resource: &ID3D12Resource) {
    if !enabled() {
        return;
    }
    // SAFETY: a live committed resource; the description is copied out.
    let flags = unsafe { resource.GetDesc() }.Flags.0 as u32;
    if let Some(priority) = for_texture_flags(flags as u32) {
        set_resource(device, resource, priority);
    }
}

#[cfg(test)]
pub(crate) fn counts() -> [u64; 4] {
    COUNTS.each_ref().map(|c| c.load(Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use windows::Win32::Graphics::Direct3D12::{
        D3D12_RESIDENCY_PRIORITY_HIGH, D3D12_RESIDENCY_PRIORITY_LOW, D3D12_RESIDENCY_PRIORITY_MAXIMUM,
        D3D12_RESIDENCY_PRIORITY_MINIMUM, D3D12_RESIDENCY_PRIORITY_NORMAL,
    };

    use super::{Mode, Priority, decide, for_texture_flags, mode};

    #[test]
    fn env_mode_defaults_to_off_and_reads_on_off_words() {
        assert_eq!(mode(None), Mode::Off);
        assert_eq!(mode(Some(OsStr::new(""))), Mode::Off);
        assert_eq!(mode(Some(OsStr::new("maybe"))), Mode::Off);
        assert_eq!(mode(Some(OsStr::new("auto"))), Mode::Auto);
        for on in ["1", "on", "ON", "true", "TRUE", "yes", "YES", " 1 ", "on\r\n"] {
            assert_eq!(mode(Some(OsStr::new(on))), Mode::On, "{on:?} should force residency priorities on");
        }
        for off in ["0", "off", "OFF", "false", "FALSE", "no", "NO", " 0 ", "off\r\n", "\tfalse "] {
            assert_eq!(mode(Some(OsStr::new(off))), Mode::Off, "{off:?} should disable residency priorities");
        }
    }

    #[test]
    fn off_is_the_default_and_tags_nothing_on_any_card() {
        assert!(!decide(Mode::Off, 0));
        for gib in [1, 6, 8, 10, 12, 16, 32] {
            assert!(!decide(Mode::Off, gib << 30), "off at {gib} GiB");
        }
    }

    #[test]
    fn auto_tags_from_10_gib_and_forced_values_win_on_every_card() {
        let gib = |n: u64| n << 30;
        for (dedicated, auto) in [
            (gib(6), false),
            (gib(8), false),
            (gib(10) - 1, false),
            (gib(10), true),
            (gib(12), true),
            (gib(16), true),
            (gib(32), true),
        ] {
            assert_eq!(decide(Mode::Auto, dedicated), auto, "auto at {dedicated}");
            assert!(decide(Mode::On, dedicated), "forced on at {dedicated}");
            assert!(!decide(Mode::Off, dedicated), "forced off at {dedicated}");
        }
        assert!(!decide(Mode::Auto, 0), "unknown adapter leaves auto off");
    }

    #[test]
    fn priority_ordering_stays_within_d3d12_guaranteed_range() {
        let min = D3D12_RESIDENCY_PRIORITY_MINIMUM.0 as u32;
        let low = Priority::Low.raw().0 as u32;
        let normal = D3D12_RESIDENCY_PRIORITY_NORMAL.0 as u32;
        let elevated = Priority::Elevated.raw().0 as u32;
        let critical = Priority::Critical.raw().0 as u32;
        let max = D3D12_RESIDENCY_PRIORITY_MAXIMUM.0 as u32;

        assert_eq!(low, D3D12_RESIDENCY_PRIORITY_LOW.0 as u32);
        assert_eq!(critical, D3D12_RESIDENCY_PRIORITY_HIGH.0 as u32);
        assert!(min < low);
        assert!(low < normal);
        assert!(normal < elevated);
        assert!(elevated < critical);
        assert!(critical < max);
    }

    #[test]
    fn texture_flags_classify_targets_uavs_and_read_only_textures() {
        assert_eq!(for_texture_flags(0), None);
        assert_eq!(for_texture_flags(0x8), None);
        assert_eq!(for_texture_flags(0x1), Some(Priority::Critical));
        assert_eq!(for_texture_flags(0x2), Some(Priority::Critical));
        assert_eq!(for_texture_flags(0x1 | 0x4), Some(Priority::Critical));
        assert_eq!(for_texture_flags(0x2 | 0x4), Some(Priority::Critical));
        assert_eq!(for_texture_flags(0x4), Some(Priority::Elevated));
    }
}
