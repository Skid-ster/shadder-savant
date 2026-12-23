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
//!
//! With `LARP_RESIDENCY_DEMOTION` on as well (default off), a committed
//! texture is not only tagged once at creation: it is tracked and re-tiered at
//! frame boundaries by the card's budget. Ported from blackwall's
//! `ResidencyPriorityPolicy::OnFrameBoundary`
//! (`src/gpu/residency_policy.cpp:269-356`): under budget pressure streaming
//! textures are lowered first, then the other demotable classes, one rung at a
//! time and never below `MINIMUM`; a protected frame class (render target,
//! depth stencil, frame constant) is never demoted and is raised back to its
//! class priority at every boundary; once the card is back under budget every
//! texture the policy lowered is restored.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use windows::Win32::Foundation::{E_NOINTERFACE, E_NOTIMPL};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_PROPERTIES, D3D12_RESIDENCY_PRIORITY, D3D12_RESIDENCY_PRIORITY_HIGH,
    D3D12_RESIDENCY_PRIORITY_LOW, D3D12_RESIDENCY_PRIORITY_MAXIMUM, D3D12_RESIDENCY_PRIORITY_MINIMUM,
    D3D12_RESIDENCY_PRIORITY_NORMAL, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER,
    D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ID3D12Device, ID3D12Device1, ID3D12Heap, ID3D12Pageable,
    ID3D12Resource,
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
    /// The creation-time tier on the residency ladder.
    #[inline]
    const fn rung(self) -> Rung {
        match self {
            Self::Critical => Rung::High,
            Self::Elevated => Rung::Elevated,
            Self::Low => Rung::Low,
        }
    }

    #[inline]
    pub(crate) const fn raw(self) -> D3D12_RESIDENCY_PRIORITY {
        self.rung().raw()
    }

    #[inline]
    const fn bucket(self) -> usize {
        self.rung().bucket()
    }
}

/// The flags `for_texture_flags` reads.
const ALLOW_RENDER_TARGET: u32 = 0x1;
const ALLOW_DEPTH_STENCIL: u32 = 0x2;
const ALLOW_UNORDERED_ACCESS: u32 = 0x4;

/// One step on the D3D12 residency ladder, lowest first. The boundary policy
/// moves a texture one step at a time and never below [`Rung::Minimum`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Rung {
    Minimum,
    Low,
    Normal,
    Elevated,
    High,
    Maximum,
}

impl Rung {
    const LADDER: [Rung; 6] = [
        Rung::Minimum,
        Rung::Low,
        Rung::Normal,
        Rung::Elevated,
        Rung::High,
        Rung::Maximum,
    ];

    pub(crate) const fn raw(self) -> D3D12_RESIDENCY_PRIORITY {
        match self {
            Self::Minimum => D3D12_RESIDENCY_PRIORITY_MINIMUM,
            Self::Low => D3D12_RESIDENCY_PRIORITY_LOW,
            Self::Normal => D3D12_RESIDENCY_PRIORITY_NORMAL,
            Self::Elevated => PRIORITY_ELEVATED,
            Self::High => D3D12_RESIDENCY_PRIORITY_HIGH,
            Self::Maximum => D3D12_RESIDENCY_PRIORITY_MAXIMUM,
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Minimum => 0,
            Self::Low => 1,
            Self::Normal => 2,
            Self::Elevated => 3,
            Self::High => 4,
            Self::Maximum => 5,
        }
    }

    /// The next step down; `Minimum` stays put.
    const fn next_lower(self) -> Rung {
        match self.index() {
            0 => Rung::Minimum,
            i => Rung::LADDER[i - 1],
        }
    }

    /// The `COUNTS` band this rung is counted in.
    const fn bucket(self) -> usize {
        match self {
            Self::High | Self::Maximum => 0,
            Self::Normal | Self::Elevated => 1,
            Self::Low => 2,
            Self::Minimum => 3,
        }
    }
}

/// The largest upload-heap buffer the policy treats as a frame constant, as
/// upstream's `kFrameConstantMaxBytes` (`residency_policy.h:56`).
const FRAME_CONSTANT_MAX_BYTES: u64 = 1 << 20;

/// The heap types that are CPU-visible upload memory: `D3D12_HEAP_TYPE_UPLOAD`
/// (2) and the console's GPU upload type (5, `host.rs:3339`).
const UPLOAD_HEAP_TYPES: [u32; 2] = [2, 5];

/// A committed resource's role, as upstream's `ResidencyResourceClass`
/// (`residency_policy.h:70-76`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Class {
    RenderTarget,
    DepthStencil,
    FrameConstant,
    Streaming,
    Other,
}

impl Class {
    /// The tier a resource of this class belongs at, as upstream's
    /// `PriorityForClass` (`residency_policy.cpp:105-114`).
    pub(crate) const fn priority(self) -> Rung {
        match self {
            Self::RenderTarget | Self::DepthStencil => Rung::High,
            Self::FrameConstant => Rung::Maximum,
            Self::Streaming => Rung::Low,
            Self::Other => Rung::Normal,
        }
    }

    /// A frame class the policy never demotes, as upstream's
    /// `ResidencyPriorityIsFrameProtected` (`residency_policy.cpp:142-146`).
    pub(crate) const fn protected(self) -> bool {
        matches!(self, Self::RenderTarget | Self::DepthStencil | Self::FrameConstant)
    }
}

/// Applied residency priority calls by ladder band (`[High and Maximum,
/// Normal and Elevated, Low, Minimum]`) plus failures.
static COUNTS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
const FAILURES: usize = 4;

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
        set_pageable(device, &pageable, priority.raw(), priority.bucket());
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
        set_pageable(device, &pageable, priority.raw(), priority.bucket());
    }
}

/// Applies `priority` to one pageable. `false` only on a real host failure
/// (an unsupported runtime is not a failure: it turns the path off).
fn set_pageable(
    device: &ID3D12Device,
    pageable: &ID3D12Pageable,
    priority: D3D12_RESIDENCY_PRIORITY,
    bucket: usize,
) -> bool {
    let Ok(device1) = device.cast::<ID3D12Device1>() else {
        if SUPPORTED.swap(false, Ordering::Relaxed) {
            tracing::info!("residency: ID3D12Device1 unavailable; leaving default residency priorities");
        }
        return true;
    };
    let objects = [Some(pageable.clone())];
    let priorities = [priority];
    // SAFETY: `objects` and `priorities` are valid 1-element arrays backed by
    // a live pageable.
    let result = unsafe { device1.SetResidencyPriority(1, objects.as_ptr(), priorities.as_ptr()) };
    match result {
        Ok(()) => {
            COUNTS[bucket].fetch_add(1, Ordering::Relaxed);
            true
        }
        Err(e) if e.code() == E_NOTIMPL || e.code() == E_NOINTERFACE => {
            if SUPPORTED.swap(false, Ordering::Relaxed) {
                tracing::info!(error = %e, "residency: SetResidencyPriority unsupported; leaving default priorities");
            }
            true
        }
        Err(e) => {
            COUNTS[FAILURES].fetch_add(1, Ordering::Relaxed);
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Ordering::Relaxed) {
                tracing::debug!(error = %e, ?priority, "residency: SetResidencyPriority failed (said once)");
            }
            false
        }
    }
}

/// One tracked texture's recorded state, as upstream's
/// `ResidencyResourceRecord` (`residency_policy.h:115-127`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Record {
    class: Class,
    bytes: u64,
    applied: Rung,
    /// The policy itself lowered this one, so a boundary may restore it.
    policy_demoted: bool,
}

/// Boundary counters, as upstream's `ResidencyPriorityStats`
/// (`residency_policy.h:129-148`) for the fields this port keeps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Stats {
    frame_boundaries: u64,
    pressure_frames: u64,
    demotions: u64,
    demoted_bytes: u64,
    restorations: u64,
    host_failures: u64,
}

impl Stats {
    const ZERO: Stats = Stats {
        frame_boundaries: 0,
        pressure_frames: 0,
        demotions: 0,
        demoted_bytes: 0,
        restorations: 0,
        host_failures: 0,
    };
}

/// One priority change decided at a boundary, as upstream's
/// `ResidencyPriorityChange` (`residency_policy.h:152-160`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Change {
    id: u64,
    class: Class,
    from: Rung,
    to: Rung,
    demotion: bool,
}

/// What one boundary decided, as upstream's `ResidencyPolicyDecision`
/// (`residency_policy.h:167-182`).
#[derive(Debug, Default)]
struct Decision {
    over_budget: bool,
    overshoot: u64,
    unmet: u64,
    demoted_bytes: u64,
    protected_bytes: u64,
    streaming_bytes: u64,
    changes: Vec<Change>,
}

/// The device-free half of the demotion policy: what each tracked texture is,
/// and what a frame boundary does to it. A direct port of blackwall's
/// `ResidencyPriorityPolicy` boundary logic
/// (`src/gpu/residency_policy.cpp:232-356`).
#[derive(Debug)]
struct Policy {
    records: BTreeMap<u64, Record>,
    stats: Stats,
}

impl Policy {
    const NEW: Policy = Policy { records: BTreeMap::new(), stats: Stats::ZERO };

    #[cfg(test)]
    fn new() -> Policy {
        Policy::NEW
    }

    fn register(&mut self, id: u64, class: Class, bytes: u64) {
        let record = Record { class, bytes, applied: class.priority(), policy_demoted: false };
        self.records.insert(id, record);
    }

    fn retain(&mut self, alive: &BTreeSet<u64>) {
        self.records.retain(|id, _| alive.contains(id));
    }

    fn note_host_failure(&mut self) {
        self.stats.host_failures += 1;
    }

    /// Applies `to` to `id`, recording a change when the tier actually moves
    /// (upstream's `ApplyLocked`, `residency_policy.cpp:232-247`).
    fn apply(&mut self, id: u64, to: Rung) -> Option<Change> {
        let record = self.records.get_mut(&id)?;
        if record.applied == to {
            return None;
        }
        let change = Change { id, class: record.class, from: record.applied, to, demotion: to < record.applied };
        record.applied = to;
        Some(change)
    }

    /// One frame boundary, as upstream's `OnFrameBoundary`
    /// (`residency_policy.cpp:269-356`): raise protected frame classes, restore
    /// what the policy demoted once the card is back under budget, or under
    /// pressure demote streaming first and then the other classes, one rung
    /// each and never below `MINIMUM`.
    fn on_frame_boundary(&mut self, budget: u64, used: u64) -> Decision {
        self.stats.frame_boundaries += 1;
        let mut decision = Decision::default();
        for record in self.records.values() {
            if record.class.protected() {
                decision.protected_bytes += record.bytes;
            }
            if record.class == Class::Streaming {
                decision.streaming_bytes += record.bytes;
            }
        }

        // A zero budget means the host answered no budget: as upstream, that
        // is never "over".
        let over_budget = budget > 0 && used > budget;
        decision.over_budget = over_budget;

        // RaiseProtectedAtBoundary (`residency_policy.cpp:249-267`): a
        // protected frame class never sits below its class priority at a
        // boundary, tight or not.
        let ids: Vec<u64> = self.records.keys().copied().collect();
        for id in &ids {
            let Some(record) = self.records.get(id) else { continue };
            if !record.class.protected() || record.applied >= record.class.priority() {
                continue;
            }
            if let Some(change) = self.apply(*id, record.class.priority()) {
                decision.changes.push(change);
            }
        }

        if !over_budget {
            // Restore every texture the policy demoted under an earlier
            // pressure decision (`residency_policy.cpp:294-316`).
            for id in &ids {
                let Some(record) = self.records.get(id) else { continue };
                if !record.policy_demoted {
                    continue;
                }
                if record.applied == record.class.priority() {
                    self.records.get_mut(id).expect("checked above").policy_demoted = false;
                    continue;
                }
                if let Some(change) = self.apply(*id, record.class.priority()) {
                    decision.changes.push(change);
                    self.records.get_mut(id).expect("checked above").policy_demoted = false;
                    self.stats.restorations += 1;
                }
            }
            return decision;
        }

        self.stats.pressure_frames += 1;
        decision.overshoot = used - budget;
        let mut remaining = decision.overshoot;

        // Two passes: streaming first, then every other demotable class
        // (`residency_policy.cpp:323-353`).
        for pass in [Class::Streaming, Class::Other] {
            if remaining == 0 {
                break;
            }
            for id in &ids {
                if remaining == 0 {
                    break;
                }
                let Some(record) = self.records.get(id) else { continue };
                if record.class != pass || record.class.protected() {
                    continue;
                }
                if record.applied == Rung::Minimum {
                    continue;
                }
                let lowered = record.applied.next_lower();
                if lowered == record.applied {
                    continue;
                }
                if let Some(change) = self.apply(*id, lowered) {
                    let record = self.records.get_mut(id).expect("checked above");
                    record.policy_demoted = true;
                    decision.changes.push(change);
                    decision.demoted_bytes += record.bytes;
                    self.stats.demotions += 1;
                    self.stats.demoted_bytes += record.bytes;
                    remaining = if record.bytes >= remaining { 0 } else { remaining - record.bytes };
                }
            }
        }
        decision.unmet = remaining;
        decision
    }
}

/// The live textures the boundary policy tracks, by interface address, with
/// the device-free policy. One reference to each is held here and released
/// once the title lets its own go (see `prune`).
struct Registry {
    policy: Policy,
    objects: BTreeMap<u64, ID3D12Resource>,
    last_frame: u64,
}

static REGISTRY: Mutex<Registry> = Mutex::new(Registry {
    policy: Policy::NEW,
    objects: BTreeMap::new(),
    last_frame: u64::MAX,
});

fn registry() -> std::sync::MutexGuard<'static, Registry> {
    REGISTRY.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Bytes the device allocates for `desc`, the same query as
/// `resource::host_bytes` (`resource.rs:1871-1877`).
fn allocation_bytes(desc: &D3D12_RESOURCE_DESC) -> u64 {
    crate::host::host().map_or(0, |host| {
        // SAFETY: a plain query on the live device; the slice is one desc.
        unsafe { host.device.GetResourceAllocationInfo(0, std::slice::from_ref(desc)).SizeInBytes }
    })
}

/// A resource's class and size, as upstream's `ClassifyResidencyResource`
/// (`residency_policy.cpp:116-128`).
fn classify(desc: &D3D12_RESOURCE_DESC, upload: bool, bytes: u64) -> Class {
    let flags = desc.Flags.0 as u32;
    let is_buffer = desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER;
    if flags & ALLOW_DEPTH_STENCIL != 0 {
        Class::DepthStencil
    } else if flags & ALLOW_RENDER_TARGET != 0 {
        Class::RenderTarget
    } else if is_buffer && upload && bytes > 0 && bytes <= FRAME_CONSTANT_MAX_BYTES {
        Class::FrameConstant
    } else if desc.Layout != D3D12_TEXTURE_LAYOUT_ROW_MAJOR || (!is_buffer && desc.MipLevels != 1) {
        Class::Streaming
    } else {
        Class::Other
    }
}

/// The COM reference count after one `AddRef` on `resource`'s interface: 2
/// means this registry holds the object's only reference, so the title has
/// let it go and the entry may be dropped.
fn refs_after_probe(resource: &ID3D12Resource) -> u32 {
    // SAFETY: `as_raw` is a live COM interface pointer and every COM vtable
    // begins with IUnknown's QueryInterface/AddRef/Release, so the prologue
    // cast to `IUnknown_Vtbl` is valid; the AddRef is matched by the Release.
    unsafe {
        let raw = resource.as_raw();
        let vtbl = &**(raw as *mut *mut windows::core::IUnknown_Vtbl);
        let count = (vtbl.AddRef)(raw);
        (vtbl.Release)(raw);
        count
    }
}

/// Drops tracked textures whose only remaining reference is this registry's,
/// then the policy records of those gone.
fn prune(reg: &mut Registry) {
    reg.objects.retain(|_, resource| refs_after_probe(resource) > 2);
    let alive: BTreeSet<u64> = reg.objects.keys().copied().collect();
    reg.policy.retain(&alive);
}

/// Tracks a freshly created texture and applies its class priority.
fn track(device: &ID3D12Device, resource: &ID3D12Resource) {
    // SAFETY: a live committed resource; the description is copied out.
    let desc = unsafe { resource.GetDesc() };
    let mut heap = D3D12_HEAP_PROPERTIES::default();
    // SAFETY: a plain query of a live resource.
    let upload = unsafe { resource.GetHeapProperties(Some(&mut heap), None) }.is_ok()
        && UPLOAD_HEAP_TYPES.contains(&(heap.Type.0 as u32));
    let bytes = allocation_bytes(&desc);
    let class = classify(&desc, upload, bytes);
    let id = resource.as_raw() as usize as u64;

    let mut reg = registry();
    if reg.objects.contains_key(&id) {
        return;
    }
    reg.policy.register(id, class, bytes);
    reg.objects.insert(id, resource.clone());
    if let Ok(pageable) = resource.cast::<ID3D12Pageable>() {
        let priority = class.priority();
        set_pageable(device, &pageable, priority.raw(), priority.bucket());
    }
}

/// Runs the boundary policy once per frame, on the first texture tagged in a
/// new frame. `crate::frame::current` is the frame counter the rest of the
/// layer steps (`cardmem.rs:180`).
fn maybe_frame_boundary(device: &ID3D12Device) {
    let frame = crate::frame::current();
    if registry().last_frame == frame {
        return;
    }
    let figures = crate::cardmem::figures();
    let mut reg = registry();
    if reg.last_frame == frame {
        return;
    }
    reg.last_frame = frame;
    let Some(figures) = figures else { return };
    prune(&mut reg);
    let decision = reg.policy.on_frame_boundary(figures.budget, figures.used);
    let mut failures = 0u64;
    for change in &decision.changes {
        let Some(resource) = reg.objects.get(&change.id) else {
            failures += 1;
            continue;
        };
        match resource.cast::<ID3D12Pageable>() {
            Ok(pageable) => {
                if !set_pageable(device, &pageable, change.to.raw(), change.to.bucket()) {
                    failures += 1;
                }
            }
            Err(_) => failures += 1,
        }
    }
    for _ in 0..failures {
        reg.policy.note_host_failure();
    }
    if !decision.changes.is_empty() {
        tracing::debug!(
            over_budget = decision.over_budget,
            overshoot_mb = decision.overshoot >> 20,
            demoted_mb = decision.demoted_bytes >> 20,
            unmet_mb = decision.unmet >> 20,
            changes = decision.changes.len(),
            "residency: frame boundary"
        );
    }
}

/// Whether frame-boundary demotion is asked for: the main switch must be on,
/// and `LARP_RESIDENCY_DEMOTION` must say so. Default off.
fn demotion() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = enabled() && demotion_word(std::env::var_os("LARP_RESIDENCY_DEMOTION").as_deref());
        tracing::info!(
            on,
            "residency: frame-boundary demotion (LARP_RESIDENCY_DEMOTION=0|1, default off)"
        );
        on
    })
}

fn demotion_word(value: Option<&std::ffi::OsStr>) -> bool {
    const WORDS: [&str; 8] = ["1", "on", "true", "yes", "0", "off", "false", "no"];
    matches!(word(value, &WORDS), Some("1" | "on" | "true" | "yes"))
}

/// Tags a committed texture by its resource flags, if priorities are on.
pub(crate) fn tag_resource(device: &ID3D12Device, resource: &ID3D12Resource) {
    if !enabled() {
        return;
    }
    if demotion() {
        maybe_frame_boundary(device);
        track(device, resource);
        return;
    }
    // SAFETY: a live committed resource; the description is copied out.
    let flags = unsafe { resource.GetDesc() }.Flags.0 as u32;
    if let Some(priority) = for_texture_flags(flags) {
        set_resource(device, resource, priority);
    }
}

#[cfg(test)]
pub(crate) fn counts() -> [u64; 5] {
    COUNTS.each_ref().map(|c| c.load(Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use windows::Win32::Graphics::Direct3D12::{
        D3D12_RESIDENCY_PRIORITY_HIGH, D3D12_RESIDENCY_PRIORITY_LOW, D3D12_RESIDENCY_PRIORITY_MAXIMUM,
        D3D12_RESIDENCY_PRIORITY_MINIMUM, D3D12_RESIDENCY_PRIORITY_NORMAL,
    };

    use super::{Class, Mode, Policy, Priority, Rung, decide, demotion_word, for_texture_flags, mode};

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

    #[test]
    fn demotion_switch_reads_on_off_words_and_defaults_off() {
        assert!(!demotion_word(None));
        assert!(!demotion_word(Some(OsStr::new(""))));
        assert!(!demotion_word(Some(OsStr::new("maybe"))));
        for on in ["1", "on", "ON", "true", "TRUE", "yes", "YES", " 1 ", "on\r\n"] {
            assert!(demotion_word(Some(OsStr::new(on))), "{on:?} should ask for demotion");
        }
        for off in ["0", "off", "OFF", "false", "FALSE", "no", "NO", " 0 ", "off\r\n"] {
            assert!(!demotion_word(Some(OsStr::new(off))), "{off:?} should leave demotion off");
        }
    }

    /// The ladder must rise with the D3D12 words the runtime defines, or a
    /// "demotion" could name a higher priority.
    #[test]
    fn rung_order_matches_the_d3d12_priority_words() {
        let raws: Vec<u32> = Rung::LADDER.iter().map(|r| r.raw().0 as u32).collect();
        assert!(raws.windows(2).all(|w| w[0] < w[1]), "{raws:x?}");
        assert_eq!(Rung::Minimum.next_lower(), Rung::Minimum);
        for r in &Rung::LADDER[1..] {
            assert_eq!(r.next_lower().index() + 1, r.index());
        }
    }

    /// Mirrors upstream `TestBudgetPressureDecision`
    /// (`tests/test_i578_residency_policy.cpp:203-304`). 144 MiB protected,
    /// 400 MiB streaming, 100 MiB other.
    #[test]
    fn boundary_demotes_streaming_first_then_other_and_never_protected() {
        const MIB: u64 = 1 << 20;
        let mut p = Policy::new();
        p.register(1, Class::RenderTarget, 64 * MIB);
        p.register(2, Class::DepthStencil, 16 * MIB);
        p.register(3, Class::FrameConstant, 64 * MIB);
        p.register(4, Class::Streaming, 400 * MIB);
        p.register(5, Class::Other, 100 * MIB);
        let used = (64 + 16 + 64 + 400 + 100) * MIB;

        // Under budget: nothing changes, and the totals are reported.
        let d = p.on_frame_boundary(2000 * MIB, used);
        assert!(!d.over_budget);
        assert!(d.changes.is_empty());
        assert_eq!(d.protected_bytes, 144 * MIB);
        assert_eq!(d.streaming_bytes, 400 * MIB);

        // One byte over: streaming is demoted first (LOW to MINIMUM) and the
        // other-class texture is left alone.
        let d = p.on_frame_boundary(used - 1, used);
        assert!(d.over_budget);
        assert_eq!(d.overshoot, 1);
        assert_eq!(d.unmet, 0);
        assert_eq!(d.demoted_bytes, 400 * MIB);
        assert_eq!(d.changes.len(), 1);
        assert_eq!(d.changes[0].id, 4);
        assert!(d.changes[0].demotion);
        assert_eq!(d.changes[0].from, Rung::Low);
        assert_eq!(d.changes[0].to, Rung::Minimum);
        assert!(p.records[&4].policy_demoted);
        assert_eq!(p.records[&5].applied, Rung::Normal);
        assert_eq!(p.records[&1].applied, Rung::High);
        assert_eq!(p.records[&3].applied, Rung::Maximum);
        assert_eq!(p.stats.demotions, 1);
        assert_eq!(p.stats.pressure_frames, 1);

        // Under budget again: streaming is restored to LOW.
        let d = p.on_frame_boundary(2000 * MIB, used);
        assert!(!d.over_budget);
        assert_eq!(d.changes.len(), 1);
        assert_eq!(d.changes[0].id, 4);
        assert!(!d.changes[0].demotion);
        assert_eq!(d.changes[0].to, Rung::Low);
        assert_eq!(p.records[&4].applied, Rung::Low);
        assert!(!p.records[&4].policy_demoted);
        assert_eq!(p.stats.restorations, 1);

        // A deep overuse demotes streaming to MINIMUM and then the other-class
        // texture one step (NORMAL to LOW), never a protected class.
        let d = p.on_frame_boundary(used - 450 * MIB, used);
        assert!(d.over_budget);
        assert_eq!(d.overshoot, 450 * MIB);
        assert_eq!(d.unmet, 0);
        assert_eq!(d.changes.len(), 2);
        assert_eq!(d.changes[0].id, 4);
        assert_eq!(d.changes[1].id, 5);
        assert_eq!(d.changes[1].from, Rung::Normal);
        assert_eq!(d.changes[1].to, Rung::Low);
        assert_eq!(p.records[&5].applied, Rung::Low);
    }

    /// A title that lowered a protected class is raised back at the boundary,
    /// mirrors upstream `test_i578_residency_policy.cpp:286-303`.
    #[test]
    fn boundary_raises_a_protected_class_back_to_its_class_priority() {
        const MIB: u64 = 1 << 20;
        let mut p = Policy::new();
        p.register(2, Class::DepthStencil, 16 * MIB);
        p.records.get_mut(&2).unwrap().applied = Rung::Minimum;

        let d = p.on_frame_boundary(2000 * MIB, 16 * MIB);
        assert_eq!(d.changes.len(), 1);
        assert_eq!(d.changes[0].id, 2);
        assert!(!d.changes[0].demotion);
        assert_eq!(d.changes[0].to, Rung::High);
        assert_eq!(p.records[&2].applied, Rung::High);
    }

    /// Protected-only over budget: nothing may be demoted and the overuse is
    /// reported unmet. Mirrors upstream `TestProtectedOnlyOverBudget`
    /// (`test_i578_residency_policy.cpp:306-327`).
    #[test]
    fn boundary_with_only_protected_textures_reports_the_overshoot_unmet() {
        const MIB: u64 = 1 << 20;
        let mut p = Policy::new();
        p.register(1, Class::RenderTarget, 32 * MIB);
        p.register(2, Class::DepthStencil, 8 * MIB);
        p.register(3, Class::FrameConstant, 1 * MIB);
        let d = p.on_frame_boundary(16 * MIB, 41 * MIB);
        assert!(d.over_budget);
        assert!(d.changes.is_empty());
        assert_eq!(d.unmet, 25 * MIB);
        assert_eq!(p.records[&1].applied, Rung::High);
        assert_eq!(p.records[&2].applied, Rung::High);
        assert_eq!(p.records[&3].applied, Rung::Maximum);
    }

    /// At MINIMUM a texture cannot be lowered further, so the next pressure
    /// boundary leaves the overuse unmet instead of looping.
    #[test]
    fn boundary_stops_at_minimum_and_reports_unmet() {
        const MIB: u64 = 1 << 20;
        let mut p = Policy::new();
        p.register(4, Class::Streaming, 10 * MIB);
        let d = p.on_frame_boundary(1, 100 * MIB);
        assert_eq!(d.changes[0].to, Rung::Minimum);
        let d = p.on_frame_boundary(1, 100 * MIB);
        assert!(d.changes.is_empty());
        assert_eq!(d.unmet, 100 * MIB - 1);
    }

    /// A zero budget is "the host answered no budget", never pressure, so the
    /// boundary only restores.
    #[test]
    fn boundary_with_no_budget_is_under_budget() {
        let mut p = Policy::new();
        p.register(4, Class::Streaming, 10);
        p.records.get_mut(&4).unwrap().applied = Rung::Minimum;
        p.records.get_mut(&4).unwrap().policy_demoted = true;
        let d = p.on_frame_boundary(0, 1 << 40);
        assert!(!d.over_budget);
        assert_eq!(d.changes.len(), 1);
        assert_eq!(d.changes[0].to, Rung::Low);
        assert!(!p.records[&4].policy_demoted);
    }

    /// Only what the policy lowered is restored: a title's own lower priority
    /// stays its own.
    #[test]
    fn boundary_leaves_a_title_lowered_texture_alone() {
        let mut p = Policy::new();
        p.register(5, Class::Other, 10);
        p.records.get_mut(&5).unwrap().applied = Rung::Low;
        let d = p.on_frame_boundary(1000, 10);
        assert!(d.changes.is_empty());
        assert_eq!(p.records[&5].applied, Rung::Low);
    }
}
