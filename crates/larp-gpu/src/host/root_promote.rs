//! Root-binding promotion and the promoted-binding cache.
//!
//! A console root signature names a single resource through a descriptor
//! table as readily as through a root descriptor, and the host answers every
//! table entry through the shader-visible heap: a descriptor indirection, a
//! heap window and the VRAM the heap costs. A binding the shader reflection
//! says is one view at one register has no reason to live in a table. It can
//! be promoted into a root descriptor of its own, which names the resource's
//! GPU address directly.
//!
//! This module is the decision and bookkeeping half, over plain values: it
//! runs without a device and without a title. It holds
//!
//! 1. the promotion planner ([`plan_root_binding_promotion`]), which answers
//!    every reflected binding with the reason it was or was not promoted and
//!    signs the decision into a policy and plan digest;
//! 2. the same-list pending-write tracker ([`PendingWriteRanges`]) and the
//!    promoted-binding cache ([`PromotedBindingCache`]) that refuses a cached
//!    GPU address once a write recorded after it overlaps its range, its
//!    snapshot generation has moved, or a sync has advanced the epoch.
//!
//! The bind path itself lives in `crate::draw`; wiring this module into it is
//! a separate hunk (see `state/proposals/impl-root-promotion.md`).
//!
//! The port is opt-in: `LARP_ROOT_BINDING_PROMOTION` must be set (the upstream
//! switch is an opt-out), because promotion changes the binding order for
//! every draw and the default path must stay byte-identical until an in-game
//! A/B proves it.
#![allow(dead_code)]

use std::sync::OnceLock;

// ---------------------------------------------------------------------------
// 1. Promotion of reflected bindings into root descriptors
// ---------------------------------------------------------------------------

/// The host's root-signature budget: 64 DWORDs in total, with a root
/// descriptor costing two and a descriptor table costing one.
pub const ROOT_SIGNATURE_COST_LIMIT_DWORDS: u32 = 64;
pub const ROOT_DESCRIPTOR_COST_DWORDS: u32 = 2;
/// A host root signature can hold no more parameters than the budget has
/// DWORDs, because every parameter costs at least one.
pub const ROOT_SIGNATURE_PARAMETER_LIMIT: u32 = 64;
pub const NO_ROOT_PARAMETER: u32 = u32::MAX;

/// The cache digest seed and prime the tree already uses for its cache keys.
pub const DIGEST_SEED: u64 = 1469598103934665603;
pub const DIGEST_PRIME: u64 = 1099511628211;

fn fold_digest(h: u64, value: u64) -> u64 {
    (h ^ value).wrapping_mul(DIGEST_PRIME)
}

/// The four descriptor classes a shader reflects, in the console descriptor
/// range type order (CBV, SRV, UAV, SAMPLER).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum ReflectedClass {
    #[default]
    Cbv = 0,
    Srv = 1,
    Uav = 2,
    Sampler = 3,
}

impl ReflectedClass {
    pub fn name(self) -> &'static str {
        match self {
            ReflectedClass::Cbv => "cbv",
            ReflectedClass::Srv => "srv",
            ReflectedClass::Uav => "uav",
            ReflectedClass::Sampler => "sampler",
        }
    }
}

/// The view shape a reflected binding names. A D3D12 root descriptor accepts a
/// constant buffer or a raw/structured buffer view only; a texture or a typed
/// buffer view stays in a descriptor table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum ReflectedViewShape {
    /// Reflection states no shape.
    #[default]
    Unknown = 0,
    ConstantBuffer = 1,
    RawBuffer = 2,
    StructuredBuffer = 3,
    /// A typed `Buffer<T>` view, not a root descriptor.
    TypedBuffer = 4,
    /// Any texture view, not a root descriptor.
    Texture = 5,
    /// Any other view, not a root descriptor.
    Other = 6,
}

/// One binding as shader reflection reports it. The caller fills the range size
/// from the resource the binding names, or leaves it zero when the range is not
/// known; the planner never promotes a range it cannot bound because the
/// same-list overlap check could not be exact for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReflectedBinding {
    pub cls: ReflectedClass,
    pub space: u32,
    pub base_register: u32,
    /// How many descriptors the binding's range spans. A root descriptor names
    /// exactly one view, so a range of more than one stays a table.
    pub count: u32,
    /// The console root parameter the binding came from, or
    /// [`NO_ROOT_PARAMETER`].
    pub root_slot: u32,
    /// A D3D12_SHADER_VISIBILITY; 0 is the host's ALL.
    pub visibility: u32,
    /// The bytes of the resource the binding covers, or 0 when unknown.
    pub byte_size: u64,
    pub view_shape: ReflectedViewShape,
    pub element_type: u32,
    pub components: u32,
    pub stride: u32,
    /// The binding is indexed at run time, so no single GPU address is known at
    /// record time.
    pub dynamic_index: bool,
    /// The console already names the binding as a root descriptor.
    pub already_root: bool,
}

impl Default for ReflectedBinding {
    fn default() -> Self {
        ReflectedBinding {
            cls: ReflectedClass::Cbv,
            space: 0,
            base_register: 0,
            count: 1,
            root_slot: NO_ROOT_PARAMETER,
            visibility: 0,
            byte_size: 0,
            view_shape: ReflectedViewShape::Unknown,
            element_type: 0,
            components: 0,
            stride: 0,
            dynamic_index: false,
            already_root: false,
        }
    }
}

/// Why one reflected binding was or was not promoted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum PromotionVerdict {
    #[default]
    Promoted = 0,
    AlreadyRoot = 1,
    Disabled = 2,
    Sampler = 3,
    RangeNotSingle = 4,
    DynamicIndex = 5,
    UnknownRange = 6,
    DuplicateRegister = 7,
    PromotionLimit = 8,
    CostBudget = 9,
    ViewNotBuffer = 10,
}

impl PromotionVerdict {
    pub fn name(self) -> &'static str {
        match self {
            PromotionVerdict::Promoted => "promoted",
            PromotionVerdict::AlreadyRoot => "already-root",
            PromotionVerdict::Disabled => "disabled",
            PromotionVerdict::Sampler => "sampler",
            PromotionVerdict::RangeNotSingle => "range-not-single",
            PromotionVerdict::DynamicIndex => "dynamic-index",
            PromotionVerdict::UnknownRange => "unknown-range",
            PromotionVerdict::DuplicateRegister => "duplicate-register",
            PromotionVerdict::PromotionLimit => "promotion-limit",
            PromotionVerdict::CostBudget => "cost-budget",
            PromotionVerdict::ViewNotBuffer => "view-not-buffer",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PromotionOptions {
    /// Off by default in this tree; `LARP_ROOT_BINDING_PROMOTION` opts in.
    pub enabled: bool,
    /// The DWORDs the signature's other parameters already reserve.
    pub reserved_cost_dwords: u32,
    /// The most bindings one plan promotes; 0 is no limit beyond the budget.
    pub max_promotions: u32,
    /// The host root parameter slot the first promoted parameter takes.
    pub first_root_parameter: u32,
    /// The visibility a promoted parameter takes when its binding states none.
    pub default_visibility: u32,
}

impl Default for PromotionOptions {
    fn default() -> Self {
        PromotionOptions {
            enabled: false,
            reserved_cost_dwords: 0,
            max_promotions: 0,
            first_root_parameter: 0,
            default_visibility: 0,
        }
    }
}

/// One binding the plan promoted. `root_parameter` is the host slot the caller
/// assigns it to in the signature it builds from the plan.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PromotedRootDescriptor {
    pub binding_index: u32,
    pub root_parameter: u32,
    pub cls: ReflectedClass,
    pub space: u32,
    pub shader_register: u32,
    pub visibility: u32,
    pub byte_size: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BindingDecision {
    pub binding_index: u32,
    pub verdict: PromotionVerdict,
}

/// What the promotion planner decided for one reflected binding table.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromotionPlan {
    pub promoted: Vec<PromotedRootDescriptor>,
    pub decisions: Vec<BindingDecision>,
    /// The DWORDs the promoted parameters cost, and the total with the reserved
    /// cost the caller stated.
    pub cost_dwords: u32,
    pub total_cost_dwords: u32,
    /// The policy digest the decision was made under, and the digest of the
    /// promoted set itself.
    pub policy_digest: u64,
    pub plan_digest: u64,
}

fn view_supports_root_descriptor(binding: &ReflectedBinding) -> bool {
    if binding.cls != ReflectedClass::Srv && binding.cls != ReflectedClass::Uav {
        return true;
    }
    matches!(
        binding.view_shape,
        ReflectedViewShape::RawBuffer | ReflectedViewShape::StructuredBuffer
    )
}

fn register_taken(plan: &PromotionPlan, binding: &ReflectedBinding) -> bool {
    plan.promoted.iter().any(|d| {
        d.cls == binding.cls && d.space == binding.space && d.shader_register == binding.base_register
    })
}

/// Walks the reflected bindings and fills the plan. Every input binding has one
/// decision, in input order, whether or not it was promoted.
pub fn plan_root_binding_promotion(
    bindings: &[ReflectedBinding],
    options: &PromotionOptions,
) -> PromotionPlan {
    let mut plan = PromotionPlan {
        policy_digest: root_binding_policy_digest(options),
        ..Default::default()
    };
    plan.decisions.reserve(bindings.len());

    for (i, binding) in bindings.iter().enumerate() {
        let mut verdict = PromotionVerdict::Promoted;
        let mut slot = 0u32;

        if !options.enabled {
            verdict = PromotionVerdict::Disabled;
        } else if binding.already_root {
            verdict = PromotionVerdict::AlreadyRoot;
        } else if binding.cls == ReflectedClass::Sampler {
            verdict = PromotionVerdict::Sampler;
        } else if !view_supports_root_descriptor(binding) {
            verdict = PromotionVerdict::ViewNotBuffer;
        } else if binding.count != 1 {
            verdict = PromotionVerdict::RangeNotSingle;
        } else if binding.dynamic_index {
            verdict = PromotionVerdict::DynamicIndex;
        } else if binding.byte_size == 0 {
            verdict = PromotionVerdict::UnknownRange;
        } else if register_taken(&plan, binding) {
            verdict = PromotionVerdict::DuplicateRegister;
        } else if options.max_promotions != 0
            && plan.promoted.len() as u32 >= options.max_promotions
        {
            verdict = PromotionVerdict::PromotionLimit;
        } else {
            let promoted = plan.promoted.len() as u32;
            let slot_ok = options.first_root_parameter < ROOT_SIGNATURE_PARAMETER_LIMIT
                && promoted < ROOT_SIGNATURE_PARAMETER_LIMIT - options.first_root_parameter;
            let cost = promoted * ROOT_DESCRIPTOR_COST_DWORDS;
            let reserved = options.reserved_cost_dwords;
            let budget_ok = reserved <= ROOT_SIGNATURE_COST_LIMIT_DWORDS
                && cost <= ROOT_SIGNATURE_COST_LIMIT_DWORDS - reserved
                && ROOT_DESCRIPTOR_COST_DWORDS
                    <= ROOT_SIGNATURE_COST_LIMIT_DWORDS - reserved - cost;
            if !slot_ok || !budget_ok {
                verdict = PromotionVerdict::CostBudget;
            } else {
                slot = options.first_root_parameter + promoted;
            }
        }

        if verdict == PromotionVerdict::Promoted {
            plan.promoted.push(PromotedRootDescriptor {
                binding_index: i as u32,
                root_parameter: slot,
                cls: binding.cls,
                space: binding.space,
                shader_register: binding.base_register,
                visibility: if binding.visibility != 0 {
                    binding.visibility
                } else {
                    options.default_visibility
                },
                byte_size: binding.byte_size,
            });
        }
        plan.decisions.push(BindingDecision {
            binding_index: i as u32,
            verdict,
        });
    }

    plan.cost_dwords = plan.promoted.len() as u32 * ROOT_DESCRIPTOR_COST_DWORDS;
    plan.total_cost_dwords = options.reserved_cost_dwords.saturating_add(plan.cost_dwords);
    plan.plan_digest = fold_root_binding_plan_digest(plan.policy_digest, &plan);
    plan
}

/// Whether an environment value means the run wants promotion. Opt-in in this
/// tree: only `1`, `true`, `on` or `yes` (trimmed) turn it on.
pub fn root_binding_promotion_switch_is_on(value: Option<&str>) -> bool {
    value.is_some_and(|v| matches!(v.trim(), "1" | "true" | "on" | "yes"))
}

/// The switch against `LARP_ROOT_BINDING_PROMOTION`, read once.
pub fn root_binding_promotion_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        root_binding_promotion_switch_is_on(std::env::var("LARP_ROOT_BINDING_PROMOTION").ok().as_deref())
    })
}

/// The options a default call uses: promotion on only when the run opted in.
pub fn default_promotion_options() -> PromotionOptions {
    PromotionOptions {
        enabled: root_binding_promotion_enabled(),
        ..Default::default()
    }
}

/// The cache digest of the promotion policy. Two runs that disagree about
/// promotion must not share a pipeline-cache entry or a lift contract.
pub fn root_binding_policy_digest(options: &PromotionOptions) -> u64 {
    let mut h = DIGEST_SEED;
    h = fold_digest(h, 0x524F_4F54); // domain tag "ROOT"
    h = fold_digest(h, u64::from(options.enabled));
    h = fold_digest(h, u64::from(options.reserved_cost_dwords));
    h = fold_digest(h, u64::from(options.max_promotions));
    h = fold_digest(h, u64::from(options.first_root_parameter));
    h = fold_digest(h, u64::from(options.default_visibility));
    h
}

/// Folds the promoted set into a cache digest, so a cached pipeline, lift or
/// state entry signed against one plan is never answered for another.
pub fn fold_root_binding_plan_digest(state_digest: u64, plan: &PromotionPlan) -> u64 {
    let mut h = fold_digest(state_digest, 0x524F_4C41); // domain tag "ROLA"
    h = fold_digest(h, plan.promoted.len() as u64);
    for d in &plan.promoted {
        h = fold_digest(h, u64::from(d.root_parameter));
        h = fold_digest(h, u64::from(d.cls as u8));
        h = fold_digest(h, u64::from(d.space));
        h = fold_digest(h, u64::from(d.shader_register));
        h = fold_digest(h, u64::from(d.visibility));
        h = fold_digest(h, d.byte_size);
    }
    h
}

// ---------------------------------------------------------------------------
// 2. Same-list pending writes: exact range-aware overlap
// ---------------------------------------------------------------------------

/// The most pending ranges one list tracks. A list that writes more distinct
/// ranges than this turns conservative rather than forget one.
pub const PENDING_WRITE_CAPACITY: usize = 64;

fn range_end(offset: u64, size: u64) -> u64 {
    if size == 0 {
        u64::MAX
    } else {
        offset.saturating_add(size)
    }
}

/// Two half-open ranges overlap when each starts before the other ends, so two
/// ranges that touch at one boundary do not overlap.
fn range_overlaps(a_offset: u64, a_size: u64, b_offset: u64, b_size: u64) -> bool {
    let a_end = range_end(a_offset, a_size);
    let b_end = range_end(b_offset, b_size);
    a_offset < b_end && b_offset < a_end
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PendingWrite {
    resource: u64,
    offset: u64,
    /// Zero names the rest of the resource (unbounded).
    size: u64,
    /// The sequence the write, or the newest write joined into this range, was
    /// recorded at.
    seq: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PendingWriteStats {
    /// `note_write` calls accepted.
    pub writes: u64,
    /// Writes joined with a pending range.
    pub coalesced: u64,
    /// `note_sync` calls that dropped at least one range.
    pub syncs: u64,
    /// Writes the bounded table had no room for.
    pub overflows: u64,
}

/// The byte ranges one command list wrote on the GPU and has not synced since.
///
/// The tracker is per list: it records what the list's own recorded ops wrote,
/// and a sync the list recorded drops what the sync covers. Two ranges are
/// checked as half-open intervals `[offset, offset + size)`, so two writes that
/// touch at a boundary do not overlap and a range that starts in the middle of
/// a write does. A size of zero names the rest of the resource and is read as
/// unbounded.
#[derive(Default)]
pub struct PendingWriteRanges {
    writes: Vec<PendingWrite>,
    overflowed: bool,
    sequence: u64,
    sync_epoch: u64,
    stats: PendingWriteStats,
}

impl PendingWriteRanges {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a write of `size` bytes at `offset` of `resource`. A range that
    /// overlaps or touches a pending write of the same resource is joined with
    /// it.
    pub fn note_write(&mut self, resource: u64, offset: u64, size: u64) {
        self.stats.writes += 1;
        self.sequence += 1;
        let seq = self.sequence;
        let mut low = offset;
        let mut end = range_end(offset, size);
        let mut joined = false;
        let mut changed = true;
        while changed {
            changed = false;
            let mut i = 0;
            while i < self.writes.len() {
                let pending = self.writes[i];
                if pending.resource != resource {
                    i += 1;
                    continue;
                }
                let pending_end = range_end(pending.offset, pending.size);
                if low <= pending_end && pending.offset <= end {
                    low = low.min(pending.offset);
                    end = end.max(pending_end);
                    self.writes.remove(i);
                    changed = true;
                    joined = true;
                } else {
                    i += 1;
                }
            }
        }
        if joined {
            self.stats.coalesced += 1;
        }
        if self.writes.len() >= PENDING_WRITE_CAPACITY {
            self.overflowed = true;
            self.stats.overflows += 1;
            return;
        }
        let merged_size = if end == u64::MAX { 0 } else { end - low };
        self.writes.push(PendingWrite {
            resource,
            offset: low,
            size: merged_size,
            seq,
        });
    }

    /// Records a sync covering `[offset, offset + size)` of `resource`: the
    /// pending writes wholly inside that range are dropped. A pending write
    /// that only partly overlaps is kept whole. A size of zero syncs the whole
    /// resource.
    pub fn note_sync(&mut self, resource: u64, offset: u64, size: u64) {
        let end = range_end(offset, size);
        let mut kept = 0;
        let mut dropped = false;
        for i in 0..self.writes.len() {
            let pending = self.writes[i];
            if pending.resource == resource {
                let pending_end = range_end(pending.offset, pending.size);
                if pending.offset >= offset && pending_end <= end {
                    dropped = true;
                    continue;
                }
            }
            self.writes[kept] = pending;
            kept += 1;
        }
        self.writes.truncate(kept);
        if dropped {
            self.stats.syncs += 1;
            self.sync_epoch += 1;
        }
    }

    pub fn note_sync_all(&mut self, resource: u64) {
        self.note_sync(resource, 0, 0);
    }

    /// Whether any pending write of `resource` overlaps
    /// `[offset, offset + size)`. After an overflow the answer is always true.
    pub fn overlaps(&self, resource: u64, offset: u64, size: u64) -> bool {
        self.overlaps_after(resource, offset, size, 0)
    }

    /// The same, considering only writes recorded after `since_sequence`.
    pub fn overlaps_after(&self, resource: u64, offset: u64, size: u64, since_sequence: u64) -> bool {
        if self.overflowed {
            return true;
        }
        let end = range_end(offset, size);
        self.writes.iter().any(|pending| {
            pending.resource == resource
                && pending.seq > since_sequence
                && offset < range_end(pending.offset, pending.size)
                && pending.offset < end
        })
    }

    /// A monotonic count of the writes recorded so far. Never reset.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    /// A monotonic count of the syncs that dropped a pending write. Never reset.
    pub fn sync_epoch(&self) -> u64 {
        self.sync_epoch
    }

    /// Forgets every pending write. A tracker that overflowed stops being
    /// conservative here and nowhere else.
    pub fn reset(&mut self) {
        self.writes.clear();
        self.overflowed = false;
        self.stats = PendingWriteStats::default();
        // `sequence` and `sync_epoch` are left alone: a binding cached against
        // an earlier sequence or epoch must not look newer than a write or sync
        // recorded after this reset.
    }

    pub fn overflowed(&self) -> bool {
        self.overflowed
    }

    pub fn pending_count(&self) -> usize {
        self.writes.len()
    }

    pub fn stats(&self) -> PendingWriteStats {
        self.stats
    }
}

// ---------------------------------------------------------------------------
// 2b. The cached promoted bindings of one list
// ---------------------------------------------------------------------------

/// The byte range of one resource a cached or promoted binding covers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BindingRange {
    pub resource: u64,
    pub offset: u64,
    pub size: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PromotedCacheStats {
    pub recorded: u64,
    pub hits: u64,
    pub misses: u64,
    pub invalidated_overlap: u64,
    pub invalidated_snapshot: u64,
    pub invalidated_sync: u64,
    pub evictions: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PromotedEntry {
    key: u32,
    range: BindingRange,
    pending_sequence: u64,
    snapshot_generation: u64,
    sync_epoch: u64,
    gpu_address: u64,
}

/// The cached promoted bindings of one command list.
///
/// A binding is cached together with the range it covers, the generation of
/// the CPU snapshot its GPU address was built from, the pending-write sequence
/// and the sync epoch at that moment. It may be used again only while no
/// pending write recorded after it overlaps its range, the snapshot generation
/// is still current, and no later sync has advanced the tracker's epoch.
#[derive(Default)]
pub struct PromotedBindingCache {
    entries: Vec<PromotedEntry>,
    stats: PromotedCacheStats,
}

impl PromotedBindingCache {
    pub const CAPACITY: usize = 32;

    pub fn new() -> Self {
        Self::default()
    }

    fn find(&self, key: u32) -> Option<usize> {
        self.entries.iter().position(|e| e.key == key)
    }

    /// Caches the GPU address of `key` over `range`, built from the CPU
    /// snapshot at `snapshot_generation`, against the pending writes `pending`
    /// holds now.
    pub fn record(
        &mut self,
        key: u32,
        range: BindingRange,
        pending: &PendingWriteRanges,
        snapshot_generation: u64,
        gpu_address: u64,
    ) {
        if let Some(i) = self.find(key) {
            let e = &mut self.entries[i];
            e.range = range;
            e.pending_sequence = pending.sequence();
            e.snapshot_generation = snapshot_generation;
            e.sync_epoch = pending.sync_epoch();
            e.gpu_address = gpu_address;
            self.stats.recorded += 1;
            return;
        }
        if self.entries.len() >= Self::CAPACITY {
            self.entries.remove(0);
            self.stats.evictions += 1;
        }
        self.entries.push(PromotedEntry {
            key,
            range,
            pending_sequence: pending.sequence(),
            snapshot_generation,
            sync_epoch: pending.sync_epoch(),
            gpu_address,
        });
        self.stats.recorded += 1;
    }

    /// Whether the cached binding may still be published.
    pub fn usable(
        &mut self,
        key: u32,
        pending: &PendingWriteRanges,
        current_generation: u64,
    ) -> bool {
        let Some(i) = self.find(key) else {
            self.stats.misses += 1;
            return false;
        };
        let e = self.entries[i];
        if e.snapshot_generation != current_generation {
            self.stats.invalidated_snapshot += 1;
            self.stats.misses += 1;
            return false;
        }
        if e.sync_epoch != pending.sync_epoch() {
            self.stats.invalidated_sync += 1;
            self.stats.misses += 1;
            return false;
        }
        if pending.overlaps_after(e.range.resource, e.range.offset, e.range.size, e.pending_sequence) {
            self.stats.invalidated_overlap += 1;
            self.stats.misses += 1;
            return false;
        }
        self.stats.hits += 1;
        true
    }

    /// The GPU address recorded for `key`, when the key is held.
    pub fn lookup(&self, key: u32) -> Option<u64> {
        self.find(key).map(|i| self.entries[i].gpu_address)
    }

    /// Forgets every cached binding whose range overlaps the given range and
    /// answers how many were dropped.
    pub fn invalidate_overlapping(&mut self, resource: u64, offset: u64, size: u64) -> u32 {
        let mut dropped = 0;
        let mut kept = 0;
        for i in 0..self.entries.len() {
            let e = self.entries[i];
            if e.range.resource == resource
                && range_overlaps(e.range.offset, e.range.size, offset, size)
            {
                dropped += 1;
                continue;
            }
            self.entries[kept] = e;
            kept += 1;
        }
        self.entries.truncate(kept);
        self.stats.invalidated_overlap += u64::from(dropped);
        dropped
    }

    /// Forgets every cached binding whose snapshot generation is not the
    /// current one and answers how many were dropped.
    pub fn invalidate_stale(&mut self, current_generation: u64) -> u32 {
        let mut dropped = 0;
        let mut kept = 0;
        for i in 0..self.entries.len() {
            let e = self.entries[i];
            if e.snapshot_generation != current_generation {
                dropped += 1;
                continue;
            }
            self.entries[kept] = e;
            kept += 1;
        }
        self.entries.truncate(kept);
        self.stats.invalidated_snapshot += u64::from(dropped);
        dropped
    }

    pub fn forget(&mut self, key: u32) {
        if let Some(i) = self.find(key) {
            self.entries.remove(i);
        }
    }

    pub fn reset(&mut self) {
        self.entries.clear();
        self.stats = PromotedCacheStats::default();
    }

    pub fn count(&self) -> usize {
        self.entries.len()
    }

    pub fn stats(&self) -> PromotedCacheStats {
        self.stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_srv(reg: u32) -> ReflectedBinding {
        ReflectedBinding {
            cls: ReflectedClass::Srv,
            base_register: reg,
            byte_size: 256,
            view_shape: ReflectedViewShape::RawBuffer,
            ..Default::default()
        }
    }

    fn cbv(reg: u32) -> ReflectedBinding {
        ReflectedBinding {
            cls: ReflectedClass::Cbv,
            base_register: reg,
            byte_size: 256,
            view_shape: ReflectedViewShape::ConstantBuffer,
            ..Default::default()
        }
    }

    fn on() -> PromotionOptions {
        PromotionOptions {
            enabled: true,
            ..Default::default()
        }
    }

    #[test]
    fn a_single_raw_srv_table_binding_is_promoted() {
        let plan = plan_root_binding_promotion(&[raw_srv(3)], &on());
        assert_eq!(plan.decisions.len(), 1);
        assert_eq!(plan.decisions[0].verdict, PromotionVerdict::Promoted);
        assert_eq!(plan.promoted.len(), 1);
        assert_eq!(plan.promoted[0].root_parameter, 0);
        assert_eq!(plan.promoted[0].shader_register, 3);
        assert_eq!(plan.promoted[0].cls, ReflectedClass::Srv);
        assert_eq!(plan.cost_dwords, ROOT_DESCRIPTOR_COST_DWORDS);
        assert_eq!(plan.total_cost_dwords, ROOT_DESCRIPTOR_COST_DWORDS);
        assert_ne!(plan.plan_digest, 0);
    }

    #[test]
    fn a_cbv_with_no_shape_is_promoted() {
        let b = ReflectedBinding {
            byte_size: 4096,
            view_shape: ReflectedViewShape::Unknown,
            ..cbv(0)
        };
        let plan = plan_root_binding_promotion(&[b], &on());
        assert_eq!(plan.decisions[0].verdict, PromotionVerdict::Promoted);
    }

    #[test]
    fn a_sampler_is_refused() {
        let b = ReflectedBinding {
            cls: ReflectedClass::Sampler,
            ..Default::default()
        };
        let plan = plan_root_binding_promotion(&[b], &on());
        assert_eq!(plan.decisions[0].verdict, PromotionVerdict::Sampler);
        assert!(plan.promoted.is_empty());
    }

    #[test]
    fn a_multi_descriptor_range_is_refused() {
        let b = ReflectedBinding {
            count: 2,
            ..raw_srv(0)
        };
        let plan = plan_root_binding_promotion(&[b], &on());
        assert_eq!(plan.decisions[0].verdict, PromotionVerdict::RangeNotSingle);
    }

    #[test]
    fn a_dynamic_index_is_refused() {
        let b = ReflectedBinding {
            dynamic_index: true,
            ..raw_srv(0)
        };
        let plan = plan_root_binding_promotion(&[b], &on());
        assert_eq!(plan.decisions[0].verdict, PromotionVerdict::DynamicIndex);
    }

    #[test]
    fn an_unknown_range_is_refused() {
        let b = ReflectedBinding {
            byte_size: 0,
            ..raw_srv(0)
        };
        let plan = plan_root_binding_promotion(&[b], &on());
        assert_eq!(plan.decisions[0].verdict, PromotionVerdict::UnknownRange);
    }

    #[test]
    fn a_texture_srv_is_refused() {
        let b = ReflectedBinding {
            view_shape: ReflectedViewShape::Texture,
            ..raw_srv(0)
        };
        let plan = plan_root_binding_promotion(&[b], &on());
        assert_eq!(plan.decisions[0].verdict, PromotionVerdict::ViewNotBuffer);
    }

    #[test]
    fn a_duplicate_register_is_refused() {
        let plan = plan_root_binding_promotion(&[raw_srv(1), raw_srv(1)], &on());
        assert_eq!(plan.decisions[0].verdict, PromotionVerdict::Promoted);
        assert_eq!(plan.decisions[1].verdict, PromotionVerdict::DuplicateRegister);
        assert_eq!(plan.promoted.len(), 1);
    }

    #[test]
    fn the_promotion_limit_is_honoured() {
        let opts = PromotionOptions {
            max_promotions: 1,
            ..on()
        };
        let plan = plan_root_binding_promotion(&[raw_srv(0), raw_srv(1)], &opts);
        assert_eq!(plan.decisions[0].verdict, PromotionVerdict::Promoted);
        assert_eq!(plan.decisions[1].verdict, PromotionVerdict::PromotionLimit);
    }

    #[test]
    fn the_root_signature_budget_is_honoured() {
        let opts = PromotionOptions {
            reserved_cost_dwords: 62,
            ..on()
        };
        let plan = plan_root_binding_promotion(&[raw_srv(0), raw_srv(1)], &opts);
        assert_eq!(plan.decisions[0].verdict, PromotionVerdict::Promoted);
        assert_eq!(plan.decisions[1].verdict, PromotionVerdict::CostBudget);
        assert_eq!(plan.total_cost_dwords, 64);
    }

    #[test]
    fn an_already_root_binding_is_refused() {
        let b = ReflectedBinding {
            already_root: true,
            ..raw_srv(0)
        };
        let plan = plan_root_binding_promotion(&[b], &on());
        assert_eq!(plan.decisions[0].verdict, PromotionVerdict::AlreadyRoot);
    }

    #[test]
    fn a_disabled_policy_promotes_nothing() {
        let plan = plan_root_binding_promotion(&[raw_srv(0)], &PromotionOptions::default());
        assert_eq!(plan.decisions[0].verdict, PromotionVerdict::Disabled);
        assert!(plan.promoted.is_empty());
        assert_eq!(plan.cost_dwords, 0);
    }

    #[test]
    fn the_first_root_parameter_offsets_the_slots() {
        let opts = PromotionOptions {
            first_root_parameter: 5,
            ..on()
        };
        let plan = plan_root_binding_promotion(&[raw_srv(0), cbv(1)], &opts);
        assert_eq!(plan.promoted[0].root_parameter, 5);
        assert_eq!(plan.promoted[1].root_parameter, 6);
    }

    #[test]
    fn the_policy_digest_tracks_the_options() {
        assert_eq!(root_binding_policy_digest(&on()), root_binding_policy_digest(&on()));
        assert_ne!(
            root_binding_policy_digest(&on()),
            root_binding_policy_digest(&PromotionOptions {
                max_promotions: 3,
                ..on()
            })
        );
    }

    #[test]
    fn the_plan_digest_changes_with_the_promoted_set() {
        let a = plan_root_binding_promotion(&[raw_srv(0)], &on());
        let b = plan_root_binding_promotion(&[raw_srv(1)], &on());
        assert_eq!(a.policy_digest, b.policy_digest);
        assert_ne!(a.plan_digest, b.plan_digest);
        let folded = fold_root_binding_plan_digest(a.policy_digest, &a);
        assert_ne!(folded, a.policy_digest);
    }

    #[test]
    fn the_switch_is_opt_in() {
        assert!(root_binding_promotion_switch_is_on(Some("1")));
        assert!(root_binding_promotion_switch_is_on(Some(" on ")));
        assert!(!root_binding_promotion_switch_is_on(Some("0")));
        assert!(!root_binding_promotion_switch_is_on(Some("")));
        assert!(!root_binding_promotion_switch_is_on(None));
    }

    // -- pending writes --------------------------------------------------

    #[test]
    fn an_overlapping_pending_write_is_seen_and_a_touching_one_is_not() {
        let mut p = PendingWriteRanges::new();
        p.note_write(7, 100, 100); // [100, 200)
        assert!(p.overlaps(7, 150, 10));
        assert!(p.overlaps(7, 0, 101));
        assert!(!p.overlaps(7, 200, 10), "touching at the end does not overlap");
        assert!(!p.overlaps(7, 90, 10), "touching at the start does not overlap");
        assert!(!p.overlaps(8, 100, 100), "another resource");
    }

    #[test]
    fn a_zero_size_is_unbounded() {
        let mut p = PendingWriteRanges::new();
        p.note_write(1, 100, 0);
        assert!(p.overlaps(1, 1 << 40, 4));
    }

    #[test]
    fn touching_writes_are_joined() {
        let mut p = PendingWriteRanges::new();
        p.note_write(1, 100, 10);
        p.note_write(1, 110, 10);
        assert_eq!(p.pending_count(), 1);
        assert!(p.overlaps(1, 119, 1));
        assert_eq!(p.stats().coalesced, 1);
    }

    #[test]
    fn an_overflow_turns_conservative() {
        let mut p = PendingWriteRanges::new();
        for i in 0..=(PENDING_WRITE_CAPACITY as u64) {
            p.note_write(1, i * 0x1_0000, 4);
        }
        assert!(p.overflowed());
        assert!(p.overlaps(1, 1 << 50, 4));
        p.reset();
        assert!(!p.overflowed());
        assert!(!p.overlaps(1, 1 << 50, 4));
    }

    #[test]
    fn a_sync_drops_wholly_covered_writes_and_advances_the_epoch() {
        let mut p = PendingWriteRanges::new();
        p.note_write(1, 100, 10);
        p.note_write(1, 500, 10);
        let before = p.sync_epoch();
        p.note_sync(1, 90, 30);
        assert_eq!(p.pending_count(), 1);
        assert!(p.sync_epoch() > before);
        assert!(!p.overlaps(1, 100, 10));
        assert!(p.overlaps(1, 500, 10));
    }

    #[test]
    fn a_partial_sync_keeps_the_write() {
        let mut p = PendingWriteRanges::new();
        p.note_write(1, 100, 100);
        let before = p.sync_epoch();
        p.note_sync(1, 150, 10);
        assert_eq!(p.pending_count(), 1);
        assert_eq!(p.sync_epoch(), before);
        assert!(p.overlaps(1, 100, 100));
    }

    #[test]
    fn overlaps_after_ignores_older_writes() {
        let mut p = PendingWriteRanges::new();
        p.note_write(1, 100, 10);
        let seq = p.sequence();
        p.note_write(1, 500, 10);
        assert!(!p.overlaps_after(1, 100, 10, seq));
        assert!(p.overlaps_after(1, 500, 10, seq));
    }

    // -- promoted cache --------------------------------------------------

    #[test]
    fn a_recorded_binding_is_usable_until_a_later_write_overlaps_it() {
        let mut p = PendingWriteRanges::new();
        let mut c = PromotedBindingCache::new();
        let range = BindingRange {
            resource: 9,
            offset: 0,
            size: 256,
        };
        c.record(1, range, &p, 0, 0xdead_0000);
        assert!(c.usable(1, &p, 0));
        assert_eq!(c.lookup(1), Some(0xdead_0000));
        // A write recorded after the binding, overlapping it.
        p.note_write(9, 128, 16);
        assert!(!c.usable(1, &p, 0));
        assert_eq!(c.stats().invalidated_overlap, 1);
    }

    #[test]
    fn a_write_before_the_binding_does_not_invalidate_it() {
        let mut p = PendingWriteRanges::new();
        p.note_write(9, 128, 16);
        let mut c = PromotedBindingCache::new();
        c.record(
            1,
            BindingRange {
                resource: 9,
                offset: 0,
                size: 256,
            },
            &p,
            0,
            0x1000,
        );
        assert!(c.usable(1, &p, 0));
    }

    #[test]
    fn a_new_snapshot_generation_invalidates() {
        let p = PendingWriteRanges::new();
        let mut c = PromotedBindingCache::new();
        c.record(
            1,
            BindingRange {
                resource: 1,
                offset: 0,
                size: 16,
            },
            &p,
            4,
            0x10,
        );
        assert!(!c.usable(1, &p, 5));
        assert_eq!(c.stats().invalidated_snapshot, 1);
    }

    #[test]
    fn a_sync_that_advances_the_epoch_invalidates() {
        let mut p = PendingWriteRanges::new();
        p.note_write(1, 0, 16);
        let mut c = PromotedBindingCache::new();
        c.record(
            1,
            BindingRange {
                resource: 1,
                offset: 0,
                size: 16,
            },
            &p,
            0,
            0x10,
        );
        p.note_sync(1, 0, 16);
        assert!(!c.usable(1, &p, 0));
        assert_eq!(c.stats().invalidated_sync, 1);
    }

    #[test]
    fn the_oldest_binding_is_evicted_at_capacity() {
        let p = PendingWriteRanges::new();
        let mut c = PromotedBindingCache::new();
        for key in 0..=PromotedBindingCache::CAPACITY as u32 {
            c.record(
                key,
                BindingRange {
                    resource: u64::from(key),
                    offset: 0,
                    size: 4,
                },
                &p,
                0,
                u64::from(key),
            );
        }
        assert_eq!(c.count(), PromotedBindingCache::CAPACITY);
        assert_eq!(c.lookup(0), None);
        assert_eq!(
            c.lookup(PromotedBindingCache::CAPACITY as u32),
            Some(PromotedBindingCache::CAPACITY as u64)
        );
        assert_eq!(c.stats().evictions, 1);
    }

    #[test]
    fn invalidate_overlapping_only_drops_what_overlaps() {
        let p = PendingWriteRanges::new();
        let mut c = PromotedBindingCache::new();
        for (key, offset) in [(1u32, 0u64), (2, 0x1000)] {
            c.record(
                key,
                BindingRange {
                    resource: 5,
                    offset,
                    size: 0x100,
                },
                &p,
                0,
                0x10,
            );
        }
        assert_eq!(c.invalidate_overlapping(5, 0x50, 0x10), 1);
        assert_eq!(c.lookup(1), None);
        assert!(c.lookup(2).is_some());
    }

    #[test]
    fn invalidate_stale_and_forget_and_reset() {
        let p = PendingWriteRanges::new();
        let mut c = PromotedBindingCache::new();
        c.record(
            1,
            BindingRange {
                resource: 1,
                offset: 0,
                size: 4,
            },
            &p,
            1,
            0x10,
        );
        c.record(
            2,
            BindingRange {
                resource: 2,
                offset: 0,
                size: 4,
            },
            &p,
            2,
            0x20,
        );
        assert_eq!(c.invalidate_stale(1), 1);
        assert_eq!(c.count(), 1);
        c.forget(1);
        assert_eq!(c.count(), 0);
        c.record(
            3,
            BindingRange {
                resource: 3,
                offset: 0,
                size: 4,
            },
            &p,
            1,
            0x30,
        );
        c.reset();
        assert_eq!(c.count(), 0);
        assert_eq!(c.stats(), PromotedCacheStats::default());
    }
}
