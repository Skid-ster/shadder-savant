//! Persistent TLAS (`LARP_PTLAS=1`, strictly default-OFF).
//!
//! Ported from upstream `rt/ptlas.rs` (v0.8.1). The pure state machine, env
//! parsing, slot table and counters live here behind the strictly default-OFF
//! `LARP_PTLAS` switch, and [`plan`] is what our `rt.rs` build path consumes
//! (through `rt::ptlas_build`, tested without a device). Activation needs a
//! layer-owned inert stand-in BLAS ([`can_activate`]) so no instance can become
//! inactive across an in-place `PERFORM_UPDATE`: [`build_inert_blas`] builds it
//! with real D3D12 calls once, and a device that rejects it leaves activation
//! failing closed. The `INSTANCES_PTLAS` swap in the instance pass and the
//! hardware tests stay deferred (see `wire-ptlas.md`).
//!
//! `scarlett.exe` creates and rebuilds its 4 per-partition TLASes from scratch every frame
//! (`scene=0, partitions 0..3`, zero `ALLOW_UPDATE`), reusing the same guest destination VAs
//! (`job.dest`) across frames. When `LARP_PTLAS=1` is explicitly enabled, this state machine:
//! - Adds `ALLOW_UPDATE` on initial / refresh full builds when destination and scratch budgets
//!   satisfy the `ALLOW_UPDATE` prebuild requirements.
//! - Converts steady-state subsequent builds at the same `guest_dest_va` with identical
//!   `num_descs`, compatible flags, and a resident prior TLAS into in-place `PERFORM_UPDATE`
//!   (`SourceAccelerationStructureData = DestAccelerationStructureData`, `ALLOW_UPDATE | PERFORM_UPDATE`).
//! - Periodically forces a clean SAH full rebuild every `LARP_PTLAS_REBUILD_EVERY` frames
//!   (default `30`).
//! - Strictly fails closed to a normal non-`ALLOW_UPDATE` full build if `dest_size` or
//!   `scratch_size` cannot fit the `ALLOW_UPDATE` prebuild requirements.

// The instance-translation shader and its root-constant count are kept for the
// deferred instance-pass swap (hardware-only, see `wire-ptlas.md`), and the slot
// rollback and shutdown log for the deferred recording-rollback and shutdown hook.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32G32B32_FLOAT;
use windows::core::Interface;

pub(super) const ALLOW_UPDATE: u32 =
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0 as u32;
pub(super) const PERFORM_UPDATE: u32 =
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PERFORM_UPDATE.0 as u32;
pub(super) const DEFAULT_REBUILD_EVERY: u32 = 30;
const MAX_REBUILD_EVERY: u32 = 10_000;
/// Root constants count for [`INSTANCES_PTLAS`]: `(count, entries, bias, unused, inert_lo, inert_hi)`.
pub(super) const INSTANCES_PTLAS_CONSTANTS: u32 = 6;

/// PTLAS-only variant of [`super::INSTANCES`].
///
/// DXR forbids an instance in a TLAS from transitioning between inactive (`AccelerationStructure == 0`)
/// and active across in-place `PERFORM_UPDATE` builds. Whenever `LARP_PTLAS=1` is active, this pass
/// substitutes a layer-owned inert stand-in BLAS (`inert_lo | (inert_hi << 32)`, containing one NaN-x
/// inactive triangle) with `InstanceMask = 0` on both `Live`-table misses AND null title BLAS
/// addresses so every instance in every PTLAS-tracked TLAS keeps a valid non-null BLAS pointer across
/// full builds and updates.
pub(super) const INSTANCES_PTLAS: &str = r"
cbuffer C : register(b0) {
    uint count; uint entries; uint bias; uint unused;
    uint inert_lo; uint inert_hi;
};
ByteAddressBuffer src : register(t0);
ByteAddressBuffer table : register(t1);
RWByteAddressBuffer outb : register(u0);
RWByteAddressBuffer misses : register(u1);
ByteAddressBuffer copies : register(t2);
RWByteAddressBuffer arrayb : register(u2);
bool before(uint2 a, uint2 b) { return a.y < b.y || (a.y == b.y && a.x < b.x); }
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint i = id.x;
    if (i >= count) return;
    uint at = bias + 64u * i;
    uint4 d0 = src.Load4(at);
    uint4 d1 = src.Load4(at + 16u);
    uint4 d2 = src.Load4(at + 32u);
    uint4 d3 = src.Load4(at + 48u);
    // Of the flags byte only the four D3D12 instance flags: the title's can hold 0xC0.
    d3.y &= 0x0FFFFFFFu;
    uint2 blas = d3.zw;
    uint copy = 4294967295u;
    if (blas.x != 0u || blas.y != 0u) {
        uint lo = 0u;
        uint hi = entries;
        while (lo < hi) {
            uint mid = (lo + hi) / 2u;
            if (before(table.Load2(16u * mid), blas)) lo = mid + 1u; else hi = mid;
        }
        bool found = false;
        uint2 found_gpu = uint2(0u, 0u);
        if (lo < entries) {
            uint4 entry = table.Load4(16u * lo);
            found = entry.x == blas.x && entry.y == blas.y;
            found_gpu = entry.zw;
        }
        if (found) {
            d3.zw = found_gpu;
            copy = copies.Load(4u * lo);
        } else {
            d3.x &= 0x00FFFFFFu;
            d3.zw = uint2(inert_lo, inert_hi);
            uint was;
            misses.InterlockedAdd(0, 1u, was);
        }
    } else {
        d3.x &= 0x00FFFFFFu;
        d3.zw = uint2(inert_lo, inert_hi);
    }
    outb.Store4(64u * i, d0);
    outb.Store4(64u * i + 16u, d1);
    outb.Store4(64u * i + 32u, d2);
    outb.Store4(64u * i + 48u, d3);
    arrayb.Store(4u * i, copy);
}
";

/// Whether persistent TLAS promotion is allowed to activate: requires `LARP_PTLAS=1` AND a valid
/// non-null layer-owned inert stand-in BLAS GPU VA so no instance can ever become inactive (`0`).
#[inline]
pub(super) fn can_activate(is_enabled: bool, inert_blas_gpu: Option<u64>) -> bool {
    is_enabled && inert_blas_gpu.is_some_and(|gpu| gpu != 0)
}

/// The device's answer to an inert stand-in BLAS build, without the resource: pure, so the
/// activation decision is testable with a mocked answer and no hardware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InertAnswer {
    /// Built, at this GPU VA.
    Built(u64),
    /// Rejected, for this reason (logged by [`inert_gpu`]).
    Rejected(&'static str),
}

/// The GPU VA activation takes from the device's answer: the stand-in BLAS's address when it
/// was built at a non-null one, else `None` (the reason is logged) so [`can_activate`] fails
/// closed and the build path stays an ordinary full build.
pub(super) fn inert_gpu(answer: InertAnswer) -> Option<u64> {
    match answer {
        InertAnswer::Built(gpu) if gpu != 0 => Some(gpu),
        InertAnswer::Built(gpu) => {
            tracing::warn!(
                gpu,
                "host ray tracing: the PTLAS inert stand-in BLAS has a null GPU address; LARP_PTLAS cannot activate"
            );
            None
        }
        InertAnswer::Rejected(why) => {
            tracing::warn!(
                why,
                "host ray tracing: the device rejected the PTLAS inert stand-in BLAS; LARP_PTLAS cannot activate"
            );
            None
        }
    }
}

/// A layer-owned inert stand-in BLAS build's outcome: the device's answer (pure, so activation
/// is testable with a mocked one) and the resource to keep alive when it was built.
pub(super) struct InertBuild {
    /// What the device answered.
    pub(super) answer: InertAnswer,
    /// The stand-in BLAS, `Some` exactly when `answer` is [`InertAnswer::Built`].
    pub(super) resource: Option<ID3D12Resource>,
}

/// Builds the layer-owned inert stand-in BLAS with real D3D12 calls: one triangle whose first
/// vertex component is NaN, which DXR treats as an inactive primitive. The caller keeps it
/// alive for the process lifetime so PTLAS instances can swap between real BLASes and this
/// stand-in under `PERFORM_UPDATE` without ever writing a null address. Every failure is an
/// [`InertAnswer::Rejected`] with its reason, so the caller logs it through [`inert_gpu`] and
/// activation fails closed instead of failing the whole ray-tracing set-up.
pub(super) fn build_inert_blas(
    host: &'static crate::host::Host,
    device: &ID3D12Device5,
) -> InertBuild {
    fn rejected(why: &'static str) -> InertBuild {
        InertBuild { answer: InertAnswer::Rejected(why), resource: None }
    }
    let Some((verts, vptr)) = host.upload_buffer(crate::hostmem::Pool::RayTracing, 36) else {
        return rejected("no upload buffer for the stand-in triangle");
    };
    let nan_tri: [f32; 9] = [f32::NAN, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
    // SAFETY: 36 bytes mapped in `verts`.
    unsafe { std::ptr::copy_nonoverlapping(nan_tri.as_ptr().cast::<u8>(), vptr, 36) };
    let geometry = D3D12_RAYTRACING_GEOMETRY_DESC {
        Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
        Flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE,
        Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
            Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                VertexCount: 3,
                VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                    // SAFETY: `verts` is live through the build's completion.
                    StartAddress: unsafe { verts.GetGPUVirtualAddress() },
                    StrideInBytes: 12,
                },
                ..Default::default()
            },
        },
    };
    let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
        Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE,
        NumDescs: 1,
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
            pGeometryDescs: &geometry,
        },
    };
    let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    // SAFETY: `geometry` lives through the prebuild query.
    unsafe { device.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info) };
    if info.ResultDataMaxSizeInBytes == 0 {
        return rejected("the device reported no room for the stand-in BLAS");
    }
    let Some(structure) = super::buffer(
        info.ResultDataMaxSizeInBytes,
        D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
        "ray tracing PTLAS inert stand-in BLAS",
    ) else {
        return rejected("no structure buffer for the stand-in BLAS");
    };
    let Some(scratch) = super::buffer(
        info.ScratchDataSizeInBytes.max(256),
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        "ray tracing PTLAS inert stand-in scratch",
    ) else {
        return rejected("no scratch buffer for the stand-in BLAS");
    };
    crate::host::name(&structure, || "host ray tracing: PTLAS inert stand-in BLAS".into());
    let Ok(list) = host.new_list() else {
        return rejected("no command list for the stand-in BLAS");
    };
    let Ok(l4) = list.list.cast::<ID3D12GraphicsCommandList4>() else {
        return rejected("the command list is not a graphics command list 4");
    };
    list.note_gpu_work();
    // SAFETY: an open list of ours and live buffers held by the list until `host.execute`.
    // The list holds only this build, run on its own, so it needs no barrier against others
    // (as `make_empty`'s).
    let gpu = unsafe {
        let gpu = structure.GetGPUVirtualAddress();
        let desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: gpu,
            Inputs: inputs,
            SourceAccelerationStructureData: 0,
            ScratchAccelerationStructureData: scratch.GetGPUVirtualAddress(),
        };
        l4.BuildRaytracingAccelerationStructure(&desc, None);
        gpu
    };
    list.keep(&verts);
    list.keep(&scratch);
    list.close();
    host.execute(&[&list]);
    InertBuild { answer: InertAnswer::Built(gpu), resource: Some(structure) }
}

/// Pure CPU mirror of [`INSTANCES_PTLAS`] word-3 translation for unit tests.
#[cfg(test)]
fn translate_instance_word3(
    mut d3: [u32; 4],
    lookup: Option<(u64, u32)>,
    inert_blas_gpu: u64,
) -> ([u32; 4], u32, bool) {
    d3[1] &= 0x0FFF_FFFF;
    let blas = u64::from(d3[2]) | (u64::from(d3[3]) << 32);
    let mut copy = u32::MAX;
    let mut missed = false;
    if blas != 0 {
        if let Some((host_gpu, offset)) = lookup {
            d3[2] = host_gpu as u32;
            d3[3] = (host_gpu >> 32) as u32;
            copy = offset;
        } else {
            d3[0] &= 0x00FF_FFFF;
            d3[2] = inert_blas_gpu as u32;
            d3[3] = (inert_blas_gpu >> 32) as u32;
            missed = true;
        }
    } else {
        d3[0] &= 0x00FF_FFFF;
        d3[2] = inert_blas_gpu as u32;
        d3[3] = (inert_blas_gpu >> 32) as u32;
    }
    (d3, copy, missed)
}

/// Parse a strictly default-OFF opt-in boolean (`1`/`on`/`true`/`yes` enable; all else disables).
pub(super) fn parse_enabled(value: Option<&str>) -> bool {
    value.map(str::trim).is_some_and(|v| {
        v == "1"
            || v.eq_ignore_ascii_case("on")
            || v.eq_ignore_ascii_case("true")
            || v.eq_ignore_ascii_case("yes")
    })
}

/// Parse `LARP_PTLAS_REBUILD_EVERY` (default `30`, clamped to `1..=10_000`).
pub(super) fn parse_rebuild_every(value: Option<&str>) -> u32 {
    value
        .and_then(|v| v.trim().parse::<u32>().ok())
        .map_or(DEFAULT_REBUILD_EVERY, |n| n.clamp(1, MAX_REBUILD_EVERY))
}

/// Whether `LARP_PTLAS=1` is enabled (strictly default-OFF).
#[inline]
pub(super) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    if let Some(&on) = ON.get() {
        return on;
    }
    enabled_init(&ON)
}

#[cold]
#[inline(never)]
fn enabled_init(cell: &OnceLock<bool>) -> bool {
    *cell.get_or_init(|| {
        let on = parse_enabled(std::env::var("LARP_PTLAS").ok().as_deref());
        if on {
            let every = rebuild_every();
            tracing::info!(
                every,
                "host ray tracing: persistent TLAS (LARP_PTLAS=1) enabled; SAH full rebuild every {every} frames"
            );
        }
        on
    })
}

/// Periodic SAH full-rebuild cadence (`LARP_PTLAS_REBUILD_EVERY`, default `30`).
#[inline]
pub(super) fn rebuild_every() -> u32 {
    static EVERY: OnceLock<u32> = OnceLock::new();
    *EVERY.get_or_init(|| {
        parse_rebuild_every(std::env::var("LARP_PTLAS_REBUILD_EVERY").ok().as_deref())
    })
}

/// Resident persistent TLAS slot keyed by `guest_dest_va`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Slot {
    pub(super) num_descs: u32,
    /// Host build flags without `PERFORM_UPDATE` (with `ALLOW_UPDATE` set).
    pub(super) base_flags: u32,
    /// Host GPU VA where the TLAS is resident.
    pub(super) gpu: u64,
    /// Consecutive `PERFORM_UPDATE`s completed since the last full `ALLOW_UPDATE` build.
    pub(super) updates_since_rebuild: u32,
    /// Recording ID that created/updated this slot (for unsubmitted-recording rollback).
    pub(super) record_id: u64,
}

/// Summary of the currently mapped host acceleration structure at `guest_dest_va`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Resident {
    pub(super) top: bool,
    pub(super) updatable: bool,
    pub(super) gpu: u64,
    pub(super) ready: bool,
}

/// Buffer room and `ALLOW_UPDATE` prebuild size requirements checked before promoting a TLAS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SizeBudget {
    /// Available destination buffer room in bytes (`None` if unbounded/host-slab).
    pub(super) dest_size: Option<u64>,
    /// Available scratch buffer room in bytes (`None` if layer-allocated scratch).
    pub(super) scratch_size: Option<u64>,
    /// `ResultDataMaxSizeInBytes` returned by `GetRaytracingAccelerationStructurePrebuildInfo` with `ALLOW_UPDATE`.
    pub(super) result_bytes: u64,
    /// `ScratchDataSizeInBytes` returned by `GetRaytracingAccelerationStructurePrebuildInfo` with `ALLOW_UPDATE`.
    pub(super) build_scratch_bytes: u64,
    /// `UpdateScratchDataSizeInBytes` returned by `GetRaytracingAccelerationStructurePrebuildInfo` with `ALLOW_UPDATE`.
    pub(super) update_scratch_bytes: u64,
}

impl SizeBudget {
    /// True when the destination buffer fits `ResultDataMaxSizeInBytes` and the scratch buffer
    /// fits `UpdateScratchDataSizeInBytes` (and, for full builds, `ScratchDataSizeInBytes`).
    #[inline]
    pub(super) fn fits_for(&self, is_update: bool) -> bool {
        let dest_ok = self.dest_size.is_none_or(|room| room >= self.result_bytes);
        let update_scratch_ok = self.scratch_size.is_none_or(|room| room >= self.update_scratch_bytes);
        let build_scratch_ok =
            is_update || self.scratch_size.is_none_or(|room| room >= self.build_scratch_bytes);
        dest_ok && update_scratch_ok && build_scratch_ok
    }
}

/// Why a full `ALLOW_UPDATE` rebuild was chosen instead of `PERFORM_UPDATE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FullReason {
    /// First build for this slot, or no ready resident TLAS at `guest_dest_va`.
    Initial,
    /// `num_descs` changed relative to the resident slot.
    CountChanged,
    /// Periodic SAH cadence (`updates_since_rebuild + 1 >= rebuild_every`) expired.
    CadenceRefresh,
    /// Build flags or host GPU address changed relative to the resident slot.
    Incompatible,
}

/// Per-build persistent TLAS decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Decision {
    /// Convert full build into in-place `PERFORM_UPDATE` (`ALLOW_UPDATE | PERFORM_UPDATE`, `Source == Dest`).
    PerformUpdate { next_updates: u32 },
    /// Perform a full rebuild with `ALLOW_UPDATE` so subsequent frames can refit in place.
    FullAllowUpdate(FullReason),
    /// Fail closed to a normal full build WITHOUT `ALLOW_UPDATE` (insufficient dest or scratch size).
    FallbackNormalFull,
}

/// Pure state-machine transition for one top-level acceleration structure build.
pub(super) fn decide(
    prev: Option<Slot>,
    resident: Option<Resident>,
    num_descs: u32,
    raw_flags: u32,
    sizes: SizeBudget,
    every: u32,
) -> Decision {
    let want_base_flags = (raw_flags & !PERFORM_UPDATE) | ALLOW_UPDATE;
    let cadence = every.max(1);

    if let (Some(slot), Some(res)) = (prev, resident)
        && res.top
        && res.updatable
        && res.ready
    {
        if slot.num_descs != num_descs {
            return if sizes.fits_for(false) {
                Decision::FullAllowUpdate(FullReason::CountChanged)
            } else {
                Decision::FallbackNormalFull
            };
        }
        if slot.gpu != res.gpu || slot.base_flags != want_base_flags {
            return if sizes.fits_for(false) {
                Decision::FullAllowUpdate(FullReason::Incompatible)
            } else {
                Decision::FallbackNormalFull
            };
        }
        if slot.updates_since_rebuild.saturating_add(1) >= cadence {
            return if sizes.fits_for(false) {
                Decision::FullAllowUpdate(FullReason::CadenceRefresh)
            } else {
                Decision::FallbackNormalFull
            };
        }
        return if sizes.fits_for(true) {
            Decision::PerformUpdate { next_updates: slot.updates_since_rebuild + 1 }
        } else {
            Decision::FallbackNormalFull
        };
    }

    if sizes.fits_for(false) {
        Decision::FullAllowUpdate(FullReason::Initial)
    } else {
        Decision::FallbackNormalFull
    }
}

/// What the build path takes from one [`Decision`]: the build flags to record with and,
/// when the destination keeps a slot, how many updates it has since its last full build
/// (`None`: fail-closed, no slot kept).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Plan {
    pub(super) decision: Decision,
    pub(super) flags: u32,
    pub(super) updates_since_rebuild: Option<u32>,
}

/// Maps a [`Decision`] to the flags the build path records and the slot it keeps after it:
/// `PerformUpdate` adds `ALLOW_UPDATE | PERFORM_UPDATE` (the build becomes in place),
/// `FullAllowUpdate` keeps `ALLOW_UPDATE` alone, and `FallbackNormalFull` strips both so
/// the build is the ordinary full one. Pure: the build path and its tests take the same.
pub(super) fn plan(
    prev: Option<Slot>,
    resident: Option<Resident>,
    num_descs: u32,
    raw_flags: u32,
    sizes: SizeBudget,
    every: u32,
) -> Plan {
    let decision = decide(prev, resident, num_descs, raw_flags, sizes, every);
    let base_flags = (raw_flags & !PERFORM_UPDATE) | ALLOW_UPDATE;
    match decision {
        Decision::PerformUpdate { next_updates } => Plan {
            decision,
            flags: base_flags | PERFORM_UPDATE,
            updates_since_rebuild: Some(next_updates),
        },
        Decision::FullAllowUpdate(_) => Plan {
            decision,
            flags: base_flags,
            updates_since_rebuild: Some(0),
        },
        Decision::FallbackNormalFull => Plan {
            decision,
            flags: raw_flags & !(ALLOW_UPDATE | PERFORM_UPDATE),
            updates_since_rebuild: None,
        },
    }
}

/// Slot table keyed by `guest_dest_va`.
static SLOTS: Mutex<Option<HashMap<u64, Slot>>> = Mutex::new(None);
/// Lock-free fast gate so `put`/`gone` never contend on `SLOTS` while `LARP_PTLAS` is off.
static HAS_SLOTS: AtomicBool = AtomicBool::new(false);

pub(super) fn get(dest: u64) -> Option<Slot> {
    if !HAS_SLOTS.load(Ordering::Acquire) {
        return None;
    }
    SLOTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|m| m.get(&dest).copied())
}

pub(super) fn note(dest: u64, slot: Option<Slot>) {
    if slot.is_none() && !HAS_SLOTS.load(Ordering::Acquire) {
        return;
    }
    let mut guard = SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    match slot {
        Some(s) => {
            guard.get_or_insert_with(HashMap::new).insert(dest, s);
            HAS_SLOTS.store(true, Ordering::Release);
        }
        None => {
            if let Some(m) = guard.as_mut() {
                m.remove(&dest);
                if m.is_empty() {
                    HAS_SLOTS.store(false, Ordering::Release);
                }
            }
        }
    }
}

pub(super) fn cancel_recording(record_id: u64, dests: &[u64]) {
    if dests.is_empty() {
        return;
    }
    let mut guard = SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(m) = guard.as_mut() {
        for &dest in dests {
            if m.get(&dest).is_some_and(|s| s.record_id == record_id) {
                m.remove(&dest);
            }
        }
    }
}

// ---- Atomic counters ----

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Counters {
    pub(super) ptlas_updates: u64,
    pub(super) ptlas_full_rebuilds: u64,
    pub(super) ptlas_size_fallbacks: u64,
    pub(super) ptlas_cadence_refreshes: u64,
    pub(super) ptlas_count_change_rebuilds: u64,
}

static PTLAS_UPDATES: AtomicU64 = AtomicU64::new(0);
static PTLAS_FULL_REBUILDS: AtomicU64 = AtomicU64::new(0);
static PTLAS_SIZE_FALLBACKS: AtomicU64 = AtomicU64::new(0);
static PTLAS_CADENCE_REFRESHES: AtomicU64 = AtomicU64::new(0);
static PTLAS_COUNT_CHANGE_REBUILDS: AtomicU64 = AtomicU64::new(0);
static SHUTDOWN_LOGGED: AtomicBool = AtomicBool::new(false);

pub(super) fn record_decision(decision: Decision) {
    match decision {
        Decision::PerformUpdate { .. } => {
            PTLAS_UPDATES.fetch_add(1, Ordering::Relaxed);
        }
        Decision::FullAllowUpdate(reason) => {
            PTLAS_FULL_REBUILDS.fetch_add(1, Ordering::Relaxed);
            match reason {
                FullReason::CadenceRefresh => {
                    PTLAS_CADENCE_REFRESHES.fetch_add(1, Ordering::Relaxed);
                }
                FullReason::CountChanged => {
                    PTLAS_COUNT_CHANGE_REBUILDS.fetch_add(1, Ordering::Relaxed);
                }
                FullReason::Initial | FullReason::Incompatible => {}
            }
        }
        Decision::FallbackNormalFull => {
            PTLAS_SIZE_FALLBACKS.fetch_add(1, Ordering::Relaxed);
        }
    }
}

pub(super) fn record_size_fallback() {
    PTLAS_SIZE_FALLBACKS.fetch_add(1, Ordering::Relaxed);
}

pub(super) fn snapshot_counters() -> Counters {
    Counters {
        ptlas_updates: PTLAS_UPDATES.load(Ordering::Relaxed),
        ptlas_full_rebuilds: PTLAS_FULL_REBUILDS.load(Ordering::Relaxed),
        ptlas_size_fallbacks: PTLAS_SIZE_FALLBACKS.load(Ordering::Relaxed),
        ptlas_cadence_refreshes: PTLAS_CADENCE_REFRESHES.load(Ordering::Relaxed),
        ptlas_count_change_rebuilds: PTLAS_COUNT_CHANGE_REBUILDS.load(Ordering::Relaxed),
    }
}

/// Logs persistent TLAS counters once at shutdown (only when `LARP_PTLAS=1` or any counter > 0).
pub(super) fn log_shutdown() {
    let c = snapshot_counters();
    let any = c.ptlas_updates
        | c.ptlas_full_rebuilds
        | c.ptlas_size_fallbacks
        | c.ptlas_cadence_refreshes
        | c.ptlas_count_change_rebuilds;
    if (!enabled() && any == 0) || SHUTDOWN_LOGGED.swap(true, Ordering::AcqRel) {
        return;
    }
    tracing::info!(
        rebuild_every = rebuild_every(),
        ptlas_updates = c.ptlas_updates,
        ptlas_full_rebuilds = c.ptlas_full_rebuilds,
        ptlas_size_fallbacks = c.ptlas_size_fallbacks,
        ptlas_cadence_refreshes = c.ptlas_cadence_refreshes,
        ptlas_count_change_rebuilds = c.ptlas_count_change_rebuilds,
        "host ray tracing: persistent TLAS (LARP_PTLAS) shutdown counters"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn generous_sizes() -> SizeBudget {
        SizeBudget {
            dest_size: Some(1 << 20),
            scratch_size: Some(1 << 20),
            result_bytes: 256 << 10,
            build_scratch_bytes: 128 << 10,
            update_scratch_bytes: 64 << 10,
        }
    }

    fn resident(gpu: u64) -> Resident {
        Resident { top: true, updatable: true, gpu, ready: true }
    }

    #[test]
    fn default_off_and_env_parsing() {
        // Strictly default-OFF when unset or falsy.
        assert!(!parse_enabled(None));
        assert!(!parse_enabled(Some("")));
        assert!(!parse_enabled(Some("0")));
        assert!(!parse_enabled(Some("off")));
        assert!(!parse_enabled(Some("false")));
        assert!(!parse_enabled(Some("no")));
        assert!(!parse_enabled(Some("2")));
        // Explicit opt-in enables.
        assert!(parse_enabled(Some("1")));
        assert!(parse_enabled(Some(" 1 ")));
        assert!(parse_enabled(Some("on")));
        assert!(parse_enabled(Some("TRUE")));
        assert!(parse_enabled(Some("yes")));
        // Default cadence is 30, clamped to [1, 10_000].
        assert_eq!(parse_rebuild_every(None), 30);
        assert_eq!(parse_rebuild_every(Some("invalid")), 30);
        assert_eq!(parse_rebuild_every(Some("0")), 1);
        assert_eq!(parse_rebuild_every(Some("15")), 15);
        assert_eq!(parse_rebuild_every(Some("999999")), 10_000);
    }

    #[test]
    fn initial_then_perform_update_then_cadence_refresh() {
        let sizes = generous_sizes();
        let gpu = 0x1_0000_0000;
        let raw_flags = 0x4; // PREFER_FAST_TRACE, no ALLOW_UPDATE

        // Frame 0: initial build -> FullAllowUpdate(Initial).
        let d0 = decide(None, None, 2829, raw_flags, sizes, 4);
        assert_eq!(d0, Decision::FullAllowUpdate(FullReason::Initial));
        let mut slot = Slot {
            num_descs: 2829,
            base_flags: raw_flags | ALLOW_UPDATE,
            gpu,
            updates_since_rebuild: 0,
            record_id: 1,
        };

        // Frames 1, 2, 3: 3 consecutive PERFORM_UPDATEs (every = 4 -> 1 full + 3 updates).
        for expected_updates in 1..=3 {
            let d = decide(Some(slot), Some(resident(gpu)), 2829, raw_flags, sizes, 4);
            assert_eq!(d, Decision::PerformUpdate { next_updates: expected_updates });
            slot.updates_since_rebuild = expected_updates;
        }

        // Frame 4: cadence expired (3 + 1 >= 4) -> FullAllowUpdate(CadenceRefresh).
        let d4 = decide(Some(slot), Some(resident(gpu)), 2829, raw_flags, sizes, 4);
        assert_eq!(d4, Decision::FullAllowUpdate(FullReason::CadenceRefresh));
    }

    #[test]
    fn num_descs_change_triggers_full_rebuild() {
        let sizes = generous_sizes();
        let gpu = 0x2_0000_0000;
        let slot = Slot {
            num_descs: 2829,
            base_flags: 0x4 | ALLOW_UPDATE,
            gpu,
            updates_since_rebuild: 2,
            record_id: 10,
        };
        assert_eq!(
            decide(Some(slot), Some(resident(gpu)), 2830, 0x4, sizes, 30),
            Decision::FullAllowUpdate(FullReason::CountChanged)
        );
        assert_eq!(
            decide(Some(slot), Some(resident(gpu)), 2806, 0x4, sizes, 30),
            Decision::FullAllowUpdate(FullReason::CountChanged)
        );
    }

    #[test]
    fn incompatible_flags_gpu_or_unready_resident_forces_full_rebuild() {
        let sizes = generous_sizes();
        let gpu = 0x3_0000_0000;
        let slot = Slot {
            num_descs: 2829,
            base_flags: 0x4 | ALLOW_UPDATE,
            gpu,
            updates_since_rebuild: 1,
            record_id: 20,
        };
        // Different preference flag (0x8 FAST_BUILD vs 0x4 FAST_TRACE) -> Incompatible.
        assert_eq!(
            decide(Some(slot), Some(resident(gpu)), 2829, 0x8, sizes, 30),
            Decision::FullAllowUpdate(FullReason::Incompatible)
        );
        // Moved GPU VA -> Incompatible.
        assert_eq!(
            decide(Some(slot), Some(resident(gpu + 0x1000)), 2829, 0x4, sizes, 30),
            Decision::FullAllowUpdate(FullReason::Incompatible)
        );
        // Negative controls: resident not ready / not updatable / not top -> Initial rebuild.
        assert_eq!(
            decide(Some(slot), Some(Resident { ready: false, ..resident(gpu) }), 2829, 0x4, sizes, 30),
            Decision::FullAllowUpdate(FullReason::Initial)
        );
        assert_eq!(
            decide(Some(slot), Some(Resident { updatable: false, ..resident(gpu) }), 2829, 0x4, sizes, 30),
            Decision::FullAllowUpdate(FullReason::Initial)
        );
        assert_eq!(
            decide(Some(slot), Some(Resident { top: false, ..resident(gpu) }), 2829, 0x4, sizes, 30),
            Decision::FullAllowUpdate(FullReason::Initial)
        );
    }

    #[test]
    fn insufficient_dest_or_scratch_size_fails_closed_to_normal_full_build() {
        let gpu = 0x4_0000_0000;
        let slot = Slot {
            num_descs: 2829,
            base_flags: 0x4 | ALLOW_UPDATE,
            gpu,
            updates_since_rebuild: 1,
            record_id: 30,
        };

        // Negative control 1: dest_size < ResultDataMaxSizeInBytes on initial build.
        let short_dest = SizeBudget { dest_size: Some((256 << 10) - 1), ..generous_sizes() };
        assert_eq!(decide(None, None, 2829, 0x4, short_dest, 30), Decision::FallbackNormalFull);
        // And on attempted update:
        assert_eq!(
            decide(Some(slot), Some(resident(gpu)), 2829, 0x4, short_dest, 30),
            Decision::FallbackNormalFull
        );

        // Negative control 2: scratch_size < UpdateScratchDataSizeInBytes.
        let short_update_scratch = SizeBudget {
            scratch_size: Some((64 << 10) - 1),
            build_scratch_bytes: 32 << 10,
            update_scratch_bytes: 64 << 10,
            ..generous_sizes()
        };
        assert_eq!(
            decide(Some(slot), Some(resident(gpu)), 2829, 0x4, short_update_scratch, 30),
            Decision::FallbackNormalFull
        );
        assert_eq!(
            decide(None, None, 2829, 0x4, short_update_scratch, 30),
            Decision::FallbackNormalFull
        );

        // Negative control 3: scratch_size fits UpdateScratchDataSizeInBytes (64 KiB)
        // but NOT BuildScratchDataSizeInBytes (128 KiB):
        // - Update succeeds (only needs update scratch!)
        // - Full rebuild (initial / count change / cadence) fails closed!
        let update_only_scratch = SizeBudget {
            scratch_size: Some(64 << 10),
            build_scratch_bytes: 128 << 10,
            update_scratch_bytes: 64 << 10,
            ..generous_sizes()
        };
        assert_eq!(
            decide(Some(slot), Some(resident(gpu)), 2829, 0x4, update_only_scratch, 30),
            Decision::PerformUpdate { next_updates: 2 }
        );
        assert_eq!(
            decide(None, None, 2829, 0x4, update_only_scratch, 30),
            Decision::FallbackNormalFull
        );
        assert_eq!(
            decide(Some(slot), Some(resident(gpu)), 2830, 0x4, update_only_scratch, 30),
            Decision::FallbackNormalFull
        );
        assert_eq!(
            decide(
                Some(Slot { updates_since_rebuild: 29, ..slot }),
                Some(resident(gpu)),
                2829,
                0x4,
                update_only_scratch,
                30
            ),
            Decision::FallbackNormalFull
        );
    }

    #[test]
    fn slot_store_rollback_and_counters_track_transitions() {
        let dest_a = 0xDEAD_BEEF_0000_1000;
        let dest_b = 0xDEAD_BEEF_0000_2000;
        let rec1 = 900_001;
        let rec2 = 900_002;
        note(dest_a, Some(Slot { num_descs: 10, base_flags: 0x5, gpu: 0x1000, updates_since_rebuild: 0, record_id: rec1 }));
        note(dest_b, Some(Slot { num_descs: 10, base_flags: 0x5, gpu: 0x2000, updates_since_rebuild: 0, record_id: rec2 }));
        cancel_recording(rec1, &[dest_a, dest_b]);
        assert!(get(dest_a).is_none(), "discarded recording must drop its own slot");
        assert_eq!(get(dest_b).map(|s| s.record_id), Some(rec2), "newer owner must survive rollback");
        note(dest_b, None);

        let before = snapshot_counters();
        record_decision(Decision::FullAllowUpdate(FullReason::Initial));
        record_decision(Decision::PerformUpdate { next_updates: 1 });
        record_decision(Decision::FullAllowUpdate(FullReason::CountChanged));
        record_decision(Decision::FullAllowUpdate(FullReason::CadenceRefresh));
        record_decision(Decision::FallbackNormalFull);
        let after = snapshot_counters();
        assert_eq!(after.ptlas_updates - before.ptlas_updates, 1);
        assert_eq!(after.ptlas_full_rebuilds - before.ptlas_full_rebuilds, 3);
        assert_eq!(after.ptlas_count_change_rebuilds - before.ptlas_count_change_rebuilds, 1);
        assert_eq!(after.ptlas_cadence_refreshes - before.ptlas_cadence_refreshes, 1);
        assert_eq!(after.ptlas_size_fallbacks - before.ptlas_size_fallbacks, 1);
    }

    #[test]
    fn ptlas_stand_in_keeps_all_instances_non_null_across_flips() {
        // Fail-closed activation gate: never activate without a non-zero inert BLAS GPU VA.
        assert!(!can_activate(false, Some(0xDEAD_0000)));
        assert!(!can_activate(true, None));
        assert!(!can_activate(true, Some(0)));
        assert!(can_activate(true, Some(0xDEAD_0000)));

        // Active -> Missing (inactive) -> Null (inactive) -> Active translation keeps BLAS != 0.
        let inert_gpu: u64 = 0x0000_0001_2345_0000;
        let real_gpu: u64 = 0x0000_0002_ABCD_0000;
        let title_blas: u64 = 0x0000_0000_8888_0000;
        let active_d3 = [0xFF00_0007u32, 0xC000_0001u32, title_blas as u32, (title_blas >> 32) as u32];

        // Hit (active): preserves mask, writes host BLAS GPU VA, strips high title flags.
        let (out_hit, copy_hit, missed_hit) =
            translate_instance_word3(active_d3, Some((real_gpu, 42)), inert_gpu);
        assert_eq!(out_hit[0], 0xFF00_0007);
        assert_eq!(out_hit[1], 0x0000_0001);
        assert_eq!(u64::from(out_hit[2]) | (u64::from(out_hit[3]) << 32), real_gpu);
        assert_eq!(copy_hit, 42);
        assert!(!missed_hit);

        // Miss (active -> inactive): zeroes mask, writes non-null inert BLAS, counts miss.
        let (out_miss, copy_miss, missed_miss) = translate_instance_word3(active_d3, None, inert_gpu);
        assert_eq!(out_miss[0] >> 24, 0, "miss must zero InstanceMask");
        assert_eq!(out_miss[0] & 0x00FF_FFFF, 7, "InstanceID preserved");
        assert_eq!(u64::from(out_miss[2]) | (u64::from(out_miss[3]) << 32), inert_gpu);
        assert_eq!(copy_miss, u32::MAX);
        assert!(missed_miss);

        // Null title BLAS (inactive): zeroes mask, writes non-null inert BLAS, does not count miss.
        let null_d3 = [0xFF00_0009u32, 0, 0, 0];
        let (out_null, copy_null, missed_null) = translate_instance_word3(null_d3, None, inert_gpu);
        assert_eq!(out_null[0] >> 24, 0, "null BLAS must zero InstanceMask");
        assert_eq!(u64::from(out_null[2]) | (u64::from(out_null[3]) << 32), inert_gpu);
        assert_eq!(copy_null, u32::MAX);
        assert!(!missed_null);

        // State machine continues promoting steady-count frames cleanly to PERFORM_UPDATE.
        let sizes = generous_sizes();
        let tlas_gpu = 0x5_0000_0000;
        let mut slot = Slot {
            num_descs: 1,
            base_flags: 0x8 | ALLOW_UPDATE,
            gpu: tlas_gpu,
            updates_since_rebuild: 0,
            record_id: 1,
        };
        for expected in 1..=3 {
            assert_eq!(
                decide(Some(slot), Some(resident(tlas_gpu)), 1, 0x8, sizes, 30),
                Decision::PerformUpdate { next_updates: expected }
            );
            slot.updates_since_rebuild = expected;
        }
    }

    #[test]
    fn instances_ptlas_shader_compiles() {
        use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
        use windows::Win32::Graphics::Direct3D::ID3DBlob;
        use windows::core::{PCSTR, s};

        let src = INSTANCES_PTLAS;
        let mut code: Option<ID3DBlob> = None;
        let mut errors: Option<ID3DBlob> = None;
        // SAFETY: static source string and entry/target literals live for the call.
        let res = unsafe {
            D3DCompile(
                src.as_ptr().cast(),
                src.len(),
                PCSTR::null(),
                None,
                None,
                s!("main"),
                s!("cs_5_1"),
                0,
                0,
                &mut code,
                Some(&mut errors),
            )
        };
        assert!(res.is_ok(), "INSTANCES_PTLAS shader failed to compile: {res:?}");
        let blob = code.expect("compiled DXBC blob");
        // SAFETY: valid COM blob returned by D3DCompile.
        assert!(unsafe { blob.GetBufferSize() } > 0);
    }
}
