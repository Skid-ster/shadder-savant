//! The v2 of [`crate::draw`]'s root-bind dedup ([`FastSent`]).
//!
//! [`crate::draw`]'s legacy `Sent` keeps a heap `Vec` per root parameter and
//! compares `(kind, value)`; it knows nothing of render-target or topology
//! repeats, and a GPU write to a bound view cannot forget just the parameters
//! it touched. `FastSent` is fixed-size and zero-allocation: bitmasks of the
//! valid parameters, root-view slots and constant allocations per bind point,
//! partial-constant spans, content keys for the output merger and topology,
//! and epochs that forget only the parameters a texture, buffer or
//! acceleration-structure write can have changed.
//!
//! `LARP_V2_BIND_DEDUP` chooses it. Unlike the upstream switch it is off
//! unless set (`1`, `true`, `on`, `yes`), so the legacy path stays what runs
//! by default.
#![deny(unsafe_code)]

use std::sync::{
    OnceLock,
    atomic::{AtomicU8, Ordering::Relaxed},
};

static ENV_STATE: AtomicU8 = AtomicU8::new(0);

/// Whether the v2 bind dedup is on (`LARP_V2_BIND_DEDUP`, default off).
#[inline(always)]
pub(crate) fn enabled() -> bool {
    #[cfg(test)]
    match TEST_BIND_DEDUP_OVERRIDE.load(Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    match ENV_STATE.load(Relaxed) {
        1 => false,
        2 => true,
        _ => init_env_enabled(),
    }
}

#[cold]
#[inline(never)]
fn init_env_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    let enabled = *ENABLED.get_or_init(|| {
        let enabled = std::env::var("LARP_V2_BIND_DEDUP").is_ok_and(|value| {
            let value = value.trim();
            ["1", "true", "on", "yes"].iter().any(|on| value.eq_ignore_ascii_case(on))
        });
        tracing::info!(enabled, "command lists: v2 redundant bind dedup (LARP_V2_BIND_DEDUP, off unless set)");
        enabled
    });
    ENV_STATE.store(if enabled { 2 } else { 1 }, Relaxed);
    enabled
}

#[cfg(test)]
pub(crate) static TEST_BIND_DEDUP_OVERRIDE: AtomicU8 = AtomicU8::new(0);

#[cfg(test)]
pub(crate) struct BindDedupOverride {
    previous: u8,
    _guard: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl BindDedupOverride {
    pub(crate) fn new(enabled: bool) -> Self {
        Self::set(if enabled { 2 } else { 1 })
    }

    pub(crate) fn use_env() -> Self {
        Self::set(0)
    }

    fn set(mode: u8) -> Self {
        use std::sync::{Mutex, atomic::Ordering::Relaxed};
        static LOCK: Mutex<()> = Mutex::new(());
        let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let previous = TEST_BIND_DEDUP_OVERRIDE.swap(mode, Relaxed);
        Self { previous, _guard: guard }
    }
}

#[cfg(test)]
impl Drop for BindDedupOverride {
    fn drop(&mut self) {
        TEST_BIND_DEDUP_OVERRIDE.store(self.previous, Relaxed);
    }
}

pub(crate) const MAX_ROOT_PARAMS: usize = 64;
pub(crate) const MAX_ROOT_DWORDS: usize = 64;
pub(crate) const MAX_RTVS: usize = 8;
// The output-merger and root-view-epoch parts are wired only where the host
// exposes those hooks; kept with their tests until then.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const CBV_MOST_BYTES: u64 = 65536;
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const ALL_ROOT_VIEWS: (u64, u64) = (0, u64::MAX);

fn range_mask(base: usize, len: usize) -> u64 {
    match len {
        0 => 0,
        64 => u64::MAX,
        _ => ((1 << len) - 1) << base,
    }
}

/// One bind point's root arguments: which parameters are known, which are
/// root views, and the slice of [`const_values`](Self::const_values) each
/// parameter's constants live in.
#[derive(Clone, Copy)]
pub(crate) struct SentPoint {
    param_valid: u64,
    slot_set: u64,
    const_alloc: u64,
    slot_kinds: [u8; MAX_ROOT_PARAMS],
    slot_values: [u64; MAX_ROOT_PARAMS],
    const_values: [u32; MAX_ROOT_DWORDS],
    const_valid: u64,
    const_base: [u8; MAX_ROOT_PARAMS],
    const_len: [u8; MAX_ROOT_PARAMS],
    const_cursor: u8,
}

#[cfg_attr(not(test), allow(dead_code))]
impl SentPoint {
    pub(crate) const EMPTY: Self = Self {
        param_valid: 0,
        slot_set: 0,
        const_alloc: 0,
        slot_kinds: [0; MAX_ROOT_PARAMS],
        slot_values: [0; MAX_ROOT_PARAMS],
        const_values: [0; MAX_ROOT_DWORDS],
        const_valid: 0,
        const_base: [0; MAX_ROOT_PARAMS],
        const_len: [0; MAX_ROOT_PARAMS],
        const_cursor: 0,
    };

    pub(crate) fn clear(&mut self) {
        self.param_valid = 0;
        self.slot_set = 0;
        self.const_alloc = 0;
        self.const_valid = 0;
        self.const_cursor = 0;
    }

    pub(crate) fn current_cbv(&self, param: u32, cbv_kind: u8) -> Option<u64> {
        let p = param as usize;
        if p < MAX_ROOT_PARAMS && self.param_valid & (1 << p) != 0 && self.slot_kinds[p] == cbv_kind {
            Some(self.slot_values[p])
        } else {
            None
        }
    }

    pub(crate) fn forget(&mut self, param: u32, const_kind: u8) {
        let p = param as usize;
        if p < MAX_ROOT_PARAMS && self.param_valid & (1 << p) != 0 {
            self.param_valid &= !(1 << p);
            if self.slot_kinds[p] == const_kind && self.const_alloc & (1 << p) != 0 {
                // Keep const_base/const_len allocated so repeated forget + re-set
                // reuses the same slice instead of advancing const_cursor.
                self.const_valid &= !range_mask(self.const_base[p] as usize, self.const_len[p] as usize);
            }
        }
    }

    pub(crate) fn forget_root_views(&mut self) {
        self.param_valid &= !self.slot_set;
        self.slot_set = 0;
    }

    pub(crate) fn forget_mask(&mut self, mask: u64) {
        let clear = mask & self.slot_set;
        self.param_valid &= !clear;
        self.slot_set &= !clear;
    }

    pub(crate) fn forget_cbvs_in(&mut self, from: u64, len: u64, cbv_kind: u8) {
        let end = from.saturating_add(len);
        let mut set = self.slot_set;
        while set != 0 {
            let p = set.trailing_zeros() as usize;
            set &= set - 1;
            let view = self.slot_values[p];
            if self.slot_kinds[p] == cbv_kind && view < end && from < view.saturating_add(CBV_MOST_BYTES) {
                self.param_valid &= !(1 << p);
                self.slot_set &= !(1 << p);
            }
        }
    }

    fn clear_constants(&mut self, p: usize) {
        if self.const_alloc & (1 << p) != 0 {
            self.const_valid &= !range_mask(self.const_base[p] as usize, self.const_len[p] as usize);
        }
    }

    /// Whether the slot at `param` must be sent: false when the list already
    /// has the same kind and value there.
    pub(crate) fn check_and_update_slot(&mut self, param: u32, kind: u8, value: u64) -> bool {
        let p = param as usize;
        if p >= MAX_ROOT_PARAMS {
            return true;
        }
        let bit = 1 << p;
        if self.param_valid & bit != 0 {
            if self.slot_kinds[p] == kind && self.slot_values[p] == value {
                return false;
            }
            self.clear_constants(p);
        }
        self.param_valid |= bit;
        self.slot_set |= bit;
        self.slot_kinds[p] = kind;
        self.slot_values[p] = value;
        true
    }

    /// The span of `values` to send at `param`, or none when the list already
    /// has them all.
    pub(crate) fn check_and_update_constants(
        &mut self,
        param: u32,
        const_kind: u8,
        values: &[u32],
    ) -> Option<(usize, usize)> {
        let p = param as usize;
        let len = values.len();
        if len == 0 {
            return None;
        }
        if p >= MAX_ROOT_PARAMS {
            return Some((0, len));
        }
        let bit = 1u64 << p;
        self.slot_set &= !bit;
        let valid = self.param_valid & bit != 0;
        let allocated = self.const_alloc & bit != 0;
        if valid && allocated && self.slot_kinds[p] == const_kind && self.const_len[p] as usize == len {
            let base = self.const_base[p] as usize;
            let known = self.const_valid >> base;
            let mut diff = 0u64;
            for (i, (&old, &value)) in self.const_values[base..base + len].iter().zip(values).enumerate() {
                if known & (1 << i) == 0 || old != value {
                    diff |= 1 << i;
                }
            }
            if diff == 0 {
                return None;
            }
            let first = diff.trailing_zeros() as usize;
            let last = 63 - diff.leading_zeros() as usize;
            let count = last - first + 1;
            self.const_values[base + first..=base + last].copy_from_slice(&values[first..=last]);
            self.const_valid |= range_mask(base + first, count);
            return Some((first, count));
        }

        if allocated && self.const_len[p] as usize == len {
            let base = self.const_base[p] as usize;
            self.param_valid |= bit;
            self.slot_kinds[p] = const_kind;
            self.slot_values[p] = 0;
            self.const_values[base..base + len].copy_from_slice(values);
            self.const_valid |= range_mask(base, len);
            return Some((0, len));
        }

        if allocated {
            self.clear_constants(p);
            self.const_alloc &= !bit;
        }
        let base = self.const_cursor as usize;
        if len > MAX_ROOT_DWORDS - base {
            self.param_valid &= !bit;
            return Some((0, len));
        }
        self.const_cursor = (base + len) as u8;
        self.const_base[p] = base as u8;
        self.const_len[p] = len as u8;
        self.const_alloc |= bit;
        self.param_valid |= bit;
        self.slot_kinds[p] = const_kind;
        self.slot_values[p] = 0;
        self.const_values[base..base + len].copy_from_slice(values);
        self.const_valid |= range_mask(base, len);
        Some((0, len))
    }

    #[cold]
    pub(crate) fn patch_constant_dword(&mut self, param: u32, const_kind: u8, index: u32, value: u32) -> bool {
        let p = param as usize;
        let idx = index as usize;
        if p < MAX_ROOT_PARAMS {
            let bit = 1u64 << p;
            if self.param_valid & bit != 0
                && self.const_alloc & bit != 0
                && self.slot_kinds[p] == const_kind
                && idx < self.const_len[p] as usize
            {
                let at = self.const_base[p] as usize + idx;
                let vbit = 1u64 << at;
                if self.const_valid & vbit != 0 && self.const_values[at] == value {
                    return false;
                }
                self.const_values[at] = value;
                self.const_valid |= vbit;
                return true;
            }
            self.param_valid &= !bit;
        }
        true
    }
}

/// Content key for one bound render target view. Keyed by resolved host resource,
/// bounds, and view description rather than CPU descriptor handle address because
/// host scratch RTV/DSV descriptor slots are overwritten in place.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct OmTargetKey {
    pub(crate) host_resource: usize,
    pub(crate) bounds: (u32, u32),
    pub(crate) described: u32,
    pub(crate) desc: [u32; 6],
}

/// Content key for a bound depth-stencil view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct OmDepthKey {
    pub(crate) host_resource: usize,
    pub(crate) described: u32,
    pub(crate) desc: [u32; 6],
}

#[derive(Clone, Copy, Default)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct HostOmState {
    valid: bool,
    rtv_count: u8,
    rtvs: [OmTargetKey; MAX_RTVS],
    dsv: Option<OmDepthKey>,
}

#[cfg_attr(not(test), allow(dead_code))]
impl HostOmState {
    pub(crate) fn clear(&mut self) {
        self.valid = false;
    }

    pub(crate) fn set_empty(&mut self) {
        self.valid = true;
        self.rtv_count = 0;
        self.dsv = None;
    }

    pub(crate) fn check_and_update(&mut self, rtvs: &[OmTargetKey], dsv: Option<OmDepthKey>) -> bool {
        if rtvs.len() > MAX_RTVS {
            self.clear();
            return true;
        }
        if self.valid && self.rtv_count as usize == rtvs.len() && self.dsv == dsv && &self.rtvs[..rtvs.len()] == rtvs {
            return false;
        }
        self.valid = true;
        self.rtv_count = rtvs.len() as u8;
        self.rtvs[..rtvs.len()].copy_from_slice(rtvs);
        self.dsv = dsv;
        true
    }
}

/// The root binds, output merger and topology a bind point has, deduplicated.
#[derive(Clone, Copy)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct FastSent {
    points: [SentPoint; 2],
    om: HostOmState,
    topology: Option<i32>,
    gpu_write_epoch: (u64, u64),
    /// Per-bind-point `(list_id, texture_writes, rt_write_epoch)`.
    epochs: [(u64, u64, u64); 2],
    static_dirty: [u64; 2],
    rt_dirty: [u64; 2],
    #[cfg(test)]
    pub(crate) elisions: Elisions,
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Elisions {
    pub(crate) slots: u64,
    pub(crate) constants: u64,
    pub(crate) om: u64,
    pub(crate) topology: u64,
}

#[cfg_attr(not(test), allow(dead_code))]
impl FastSent {
    pub(crate) fn new() -> Self {
        Self {
            points: [SentPoint::EMPTY; 2],
            om: HostOmState::default(),
            topology: None,
            gpu_write_epoch: (0, 0),
            epochs: [(0, 0, 0); 2],
            static_dirty: [0; 2],
            rt_dirty: [0; 2],
            #[cfg(test)]
            elisions: Elisions::default(),
        }
    }

    pub(crate) fn begin(&mut self, compute: bool) {
        let bp = usize::from(compute);
        self.points[bp].clear();
        self.epochs[bp] = (0, 0, 0);
        self.static_dirty[bp] = 0;
        self.rt_dirty[bp] = 0;
    }

    pub(crate) fn begin_at(&mut self, compute: bool, epochs: (u64, u64, u64)) {
        let bp = usize::from(compute);
        self.points[bp].clear();
        self.epochs[bp] = epochs;
        self.static_dirty[bp] = 0;
        self.rt_dirty[bp] = 0;
    }

    pub(crate) fn sync_epochs(
        &mut self,
        compute: bool,
        epochs: (u64, u64, u64),
        static_data_params: u64,
        rtas_params: u64,
    ) {
        let bp = usize::from(compute);
        let prev = self.epochs[bp];
        if prev.0 != epochs.0 {
            if prev.0 == 0 {
                self.epochs[bp] = epochs;
            } else {
                self.begin_at(compute, epochs);
                return;
            }
        } else {
            if prev.1 != epochs.1 {
                self.static_dirty[bp] = u64::MAX;
            }
            if prev.2 != epochs.2 {
                self.rt_dirty[bp] = u64::MAX;
            }
            self.epochs[bp] = epochs;
        }
        let stale_static = self.static_dirty[bp] & static_data_params;
        if stale_static != 0 {
            self.points[bp].forget_mask(stale_static);
            self.static_dirty[bp] &= !stale_static;
        }
        let stale_rt = self.rt_dirty[bp] & rtas_params;
        if stale_rt != 0 {
            self.points[bp].forget_mask(stale_rt);
            self.rt_dirty[bp] &= !stale_rt;
        }
    }

    pub(crate) fn invalidate_all(&mut self) {
        self.begin(false);
        self.begin(true);
        self.om.clear();
        self.topology = None;
    }

    #[cfg(test)]
    pub(crate) fn invalidate_compute(&mut self) {
        self.begin(true);
    }

    pub(crate) fn invalidate_root_views(&mut self) {
        for point in &mut self.points {
            point.forget_root_views();
        }
    }

    pub(crate) fn gpu_writes_seen(&self, epoch: (u64, u64)) -> bool {
        self.gpu_write_epoch == epoch
    }

    pub(crate) fn sync_gpu_writes(&mut self, log: u64, writes: &[(u64, u64)], cbv_kind: u8) {
        let epoch = (log, writes.len() as u64);
        if self.gpu_write_epoch == epoch {
            return;
        }
        let (seen_log, seen) = self.gpu_write_epoch;
        match writes.get(seen as usize..) {
            Some(new) if seen_log == log => {
                for &(from, len) in new {
                    if (from, len) == ALL_ROOT_VIEWS {
                        self.invalidate_root_views();
                    } else {
                        for point in &mut self.points {
                            point.forget_cbvs_in(from, len, cbv_kind);
                        }
                    }
                }
            }
            _ => self.invalidate_root_views(),
        }
        self.gpu_write_epoch = epoch;
    }

    pub(crate) fn check_and_update_om(&mut self, rtvs: &[OmTargetKey], dsv: Option<OmDepthKey>) -> bool {
        let emit = self.om.check_and_update(rtvs, dsv);
        #[cfg(test)]
        if !emit {
            self.elisions.om += 1;
        }
        emit
    }

    pub(crate) fn set_om_empty(&mut self) {
        self.om.set_empty();
    }

    pub(crate) fn clear_om(&mut self) {
        self.om.clear();
    }

    pub(crate) fn check_and_update_topology(&mut self, host_topo: i32) -> bool {
        let emit = self.topology != Some(host_topo);
        self.topology = Some(host_topo);
        #[cfg(test)]
        if !emit {
            self.elisions.topology += 1;
        }
        emit
    }

    pub(crate) fn current_cbv(&self, compute: bool, param: u32, cbv_kind: u8, epoch: (u64, u64)) -> Option<u64> {
        if !self.gpu_writes_seen(epoch) {
            return None;
        }
        self.points[usize::from(compute)].current_cbv(param, cbv_kind)
    }

    pub(crate) fn forget(&mut self, compute: bool, param: u32, const_kind: u8) {
        self.points[usize::from(compute)].forget(param, const_kind);
    }

    pub(crate) fn check_and_update_slot(&mut self, compute: bool, param: u32, kind: u8, value: u64) -> bool {
        let emit = self.points[usize::from(compute)].check_and_update_slot(param, kind, value);
        #[cfg(test)]
        if !emit {
            self.elisions.slots += 1;
        }
        emit
    }

    pub(crate) fn check_and_update_constants(
        &mut self,
        compute: bool,
        param: u32,
        const_kind: u8,
        values: &[u32],
    ) -> Option<(usize, usize)> {
        let span = self.points[usize::from(compute)].check_and_update_constants(param, const_kind, values);
        #[cfg(test)]
        if span.is_none() && !values.is_empty() {
            self.elisions.constants += 1;
        }
        span
    }

    #[cold]
    pub(crate) fn patch_constant_dword(
        &mut self,
        compute: bool,
        param: u32,
        const_kind: u8,
        index: u32,
        value: u32,
    ) -> bool {
        let emit = self.points[usize::from(compute)].patch_constant_dword(param, const_kind, index, value);
        #[cfg(test)]
        if !emit {
            self.elisions.constants += 1;
        }
        emit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRV: u8 = 1;
    const CBV: u8 = 2;
    const CONSTANTS: u8 = 5;

    /// RED first: a repeated root set and a repeated constant block within one
    /// epoch must be elided (the legacy path has no fixed-size, epoch-aware
    /// store to do it with).
    #[test]
    fn repeated_root_set_and_constants_within_epoch_are_elided() {
        let mut sent = FastSent::new();
        sent.begin_at(false, (7, 0, 0));
        assert!(sent.check_and_update_slot(false, 1, CBV, 0x1000));
        assert!(!sent.check_and_update_slot(false, 1, CBV, 0x1000), "repeated root set must be elided");
        let words = [1, 2, 3, 4, 5];
        assert_eq!(sent.check_and_update_constants(false, 2, CONSTANTS, &words), Some((0, 5)));
        assert_eq!(
            sent.check_and_update_constants(false, 2, CONSTANTS, &words),
            None,
            "repeated constants must be elided"
        );
        assert_eq!(sent.elisions.slots, 1);
        assert_eq!(sent.elisions.constants, 1);
    }

    #[test]
    fn fast_sent_dedups_slots_and_partial_constants_zero_alloc() {
        const { assert!(!std::mem::needs_drop::<FastSent>()) };
        let mut sent = FastSent::new();
        let (srv, cbv, uav, table, constants) = (SRV, CBV, 3, 4, CONSTANTS);
        for (param, kind) in [srv, cbv, uav, table].into_iter().enumerate() {
            let param = param as u32;
            assert!(sent.check_and_update_slot(false, param, kind, 256));
            assert!(!sent.check_and_update_slot(false, param, kind, 256));
        }
        assert_eq!(sent.current_cbv(false, 1, cbv, (0, 0)), Some(256));
        assert_eq!(sent.current_cbv(true, 1, cbv, (0, 0)), None);
        assert!(sent.check_and_update_slot(true, 1, cbv, 512));
        assert!(sent.check_and_update_slot(false, 1, srv, 256));
        assert_eq!(sent.current_cbv(false, 1, cbv, (0, 0)), None);
        assert!(sent.check_and_update_slot(false, 1, cbv, 256));

        let mut words = [1, 2, 3, 4, 5, 6];
        assert_eq!(sent.check_and_update_constants(false, 4, constants, &words), Some((0, 6)));
        assert_eq!(sent.check_and_update_constants(false, 4, constants, &words), None);
        words[2] = 42;
        words[4] = 99;
        assert_eq!(sent.check_and_update_constants(false, 4, constants, &words), Some((2, 3)));
        assert_eq!(sent.check_and_update_constants(false, 4, constants, &words), None);
        assert_eq!(sent.check_and_update_constants(false, 4, constants, &[]), None);
        // Repeated forget + re-set reuses the allocated constant slice without exhausting const_cursor.
        for _ in 0..32 {
            sent.forget(false, 4, constants);
            assert_eq!(sent.check_and_update_constants(false, 4, constants, &words), Some((0, 6)));
            assert_eq!(sent.check_and_update_constants(false, 4, constants, &words), None);
        }
        sent.forget(false, 1, constants);
        assert!(sent.check_and_update_slot(false, 1, cbv, 256));

        let rt_a = OmTargetKey { host_resource: 0x1000, bounds: (1920, 1080), described: 1, desc: [28, 4, 0, 0, 0, 0] };
        let rt_a_mip1 = OmTargetKey { desc: [28, 4, 1, 0, 0, 0], ..rt_a };
        let rt_b = OmTargetKey { host_resource: 0x2000, ..rt_a };
        let dsv_a = OmDepthKey { host_resource: 0x3000, described: 1, desc: [40, 3, 0, 0, 0, 0] };
        let dsv_a_ro = OmDepthKey { desc: [40, 3, 1, 0, 0, 0], ..dsv_a };
        let dsv_b = OmDepthKey { host_resource: 0x4000, ..dsv_a };
        assert!(sent.check_and_update_om(&[rt_a, rt_b], Some(dsv_a)));
        assert!(!sent.check_and_update_om(&[rt_a, rt_b], Some(dsv_a)));
        // Changing mip, depth target, or read-only flag must never elide even when scratch handles match.
        assert!(sent.check_and_update_om(&[rt_a_mip1, rt_b], Some(dsv_a)));
        assert!(sent.check_and_update_om(&[rt_a_mip1, rt_b], Some(dsv_a_ro)));
        assert!(sent.check_and_update_om(&[rt_a_mip1, rt_b], Some(dsv_b)));
        assert!(sent.check_and_update_om(&[rt_b, rt_a], Some(dsv_a)));
        assert!(sent.check_and_update_om(&[rt_b, rt_a], None));
        assert!(sent.check_and_update_om(&[OmTargetKey::default(); MAX_RTVS + 1], None));
        assert!(sent.check_and_update_om(&[rt_b, rt_a], None));
        sent.set_om_empty();
        assert!(!sent.check_and_update_om(&[], None));
        assert!(sent.check_and_update_topology(4));
        assert!(!sent.check_and_update_topology(4));

        sent.begin(false);
        assert_eq!(sent.check_and_update_constants(false, 4, constants, &words), Some((0, 6)));
        assert!(!sent.check_and_update_slot(true, 1, cbv, 512));
        sent.begin(true);
        assert!(sent.check_and_update_slot(true, 1, cbv, 512));
        sent.invalidate_compute();
        assert!(sent.check_and_update_slot(true, 1, cbv, 512));
        assert_eq!(sent.check_and_update_constants(false, 4, constants, &words), None);
        assert!(!sent.check_and_update_om(&[], None));
        assert!(!sent.check_and_update_topology(4));
        sent.invalidate_all();
        assert!(sent.check_and_update_slot(true, 1, cbv, 512));
        assert!(sent.check_and_update_om(&[], None));
        assert!(sent.check_and_update_topology(4));

        assert!(sent.check_and_update_slot(false, 64, srv, 256));
        assert!(sent.check_and_update_slot(false, 64, srv, 256));
        assert_eq!(sent.check_and_update_constants(false, 64, constants, &words), Some((0, 6)));
        let mut full = [9; 64];
        assert_eq!(sent.check_and_update_constants(false, 63, constants, &full), Some((0, 64)));
        full[63] = 8;
        assert_eq!(sent.check_and_update_constants(false, 63, constants, &full), Some((63, 1)));
        assert_eq!(sent.check_and_update_constants(false, 2, constants, &words), Some((0, 6)));
        assert_eq!(sent.check_and_update_constants(false, 63, constants, &full), None);
        assert_eq!(sent.check_and_update_constants(false, 63, constants, &[9; 65]), Some((0, 65)));
        assert_eq!(sent.check_and_update_constants(false, 63, constants, &full), Some((0, 64)));
    }

    #[test]
    fn fast_sent_rt_write_epoch_invalidates_only_rtas_params_even_across_non_rt_pipelines() {
        let mut sent = FastSent::new();
        let (srv, cbv, table) = (SRV, CBV, 4);
        sent.begin_at(true, (10, 0, 0));
        assert!(sent.check_and_update_slot(true, 1, cbv, 0x1000));
        assert!(sent.check_and_update_slot(true, 2, table, 0x2000));
        assert!(sent.check_and_update_slot(true, 4, srv, 0x4000));

        // RT write bumps rt_write_epoch 0 -> 1. Intervening non-RT pipeline (rtas=0)
        // keeps non-RT params cached while leaving param 4 dirty for the next RT pipeline.
        sent.sync_epochs(true, (10, 0, 1), 1 << 2, 0);
        assert!(!sent.check_and_update_slot(true, 1, cbv, 0x1000));
        assert!(!sent.check_and_update_slot(true, 2, table, 0x2000));

        // Next RT pipeline re-emits param 4 while keeping params 1 & 2 cached.
        sent.sync_epochs(true, (10, 0, 1), 1 << 2, 1 << 4);
        assert!(!sent.check_and_update_slot(true, 1, cbv, 0x1000));
        assert!(!sent.check_and_update_slot(true, 2, table, 0x2000));
        assert!(sent.check_and_update_slot(true, 4, srv, 0x4000));

        // Texture write bumps texture_writes 0 -> 1 -> invalidates only static_data_params (bit 2).
        sent.sync_epochs(true, (10, 1, 1), 1 << 2, 1 << 4);
        assert!(!sent.check_and_update_slot(true, 1, cbv, 0x1000));
        assert!(sent.check_and_update_slot(true, 2, table, 0x2000));
        assert!(!sent.check_and_update_slot(true, 4, srv, 0x4000));

        // New list id clears the bind point.
        sent.sync_epochs(true, (11, 0, 0), 1 << 2, 1 << 4);
        assert!(sent.check_and_update_slot(true, 1, cbv, 0x1000));
    }

    const LOG: u64 = 1;

    #[test]
    fn in_list_rtas_write_reemits_same_va_root_views_but_keeps_constants() {
        let mut sent = FastSent::new();
        let (srv, cbv, uav, table, constants) = (SRV, CBV, 3, 4, CONSTANTS);
        let words = [1, 2, 3, 4];
        let mut writes = Vec::new();
        sent.sync_gpu_writes(LOG, &writes, cbv);
        for compute in [false, true] {
            assert!(sent.check_and_update_slot(compute, 0, srv, 0x1000));
            assert!(sent.check_and_update_slot(compute, 1, cbv, 0x2000));
            assert!(sent.check_and_update_slot(compute, 2, uav, 0x3000));
            assert!(sent.check_and_update_slot(compute, 3, table, 0x4000));
            assert_eq!(sent.check_and_update_constants(compute, 4, constants, &words), Some((0, 4)));
        }
        sent.sync_gpu_writes(LOG, &writes, cbv);
        for compute in [false, true] {
            assert!(!sent.check_and_update_slot(compute, 0, srv, 0x1000));
            assert!(!sent.check_and_update_slot(compute, 1, cbv, 0x2000));
        }
        writes.push(ALL_ROOT_VIEWS);
        assert!(!sent.gpu_writes_seen((LOG, 1)));
        sent.sync_gpu_writes(LOG, &writes, cbv);
        assert!(sent.gpu_writes_seen((LOG, 1)));
        for compute in [false, true] {
            assert!(sent.check_and_update_slot(compute, 0, srv, 0x1000), "RTAS root SRV at the same VA must be set again");
            assert!(sent.check_and_update_slot(compute, 1, cbv, 0x2000));
            assert!(sent.check_and_update_slot(compute, 2, uav, 0x3000));
            assert!(sent.check_and_update_slot(compute, 3, table, 0x4000));
            assert_eq!(sent.check_and_update_constants(compute, 4, constants, &words), None);
            assert!(!sent.check_and_update_slot(compute, 0, srv, 0x1000));
        }
        sent.sync_gpu_writes(LOG, &writes, cbv);
        assert!(!sent.check_and_update_slot(true, 1, cbv, 0x2000));
    }

    #[test]
    fn in_list_buffer_write_reemits_only_overlapping_root_cbvs() {
        let mut sent = FastSent::new();
        let (srv, cbv) = (SRV, CBV);
        let mut writes = Vec::new();
        sent.sync_gpu_writes(LOG, &writes, cbv);
        for compute in [false, true] {
            assert!(sent.check_and_update_slot(compute, 0, cbv, 0x10_0000));
            assert!(sent.check_and_update_slot(compute, 1, cbv, 0x20_0000));
            assert!(sent.check_and_update_slot(compute, 2, srv, 0x10_0000));
        }
        writes.push((0x10_0000 + CBV_MOST_BYTES - 4, 4));
        sent.sync_gpu_writes(LOG, &writes, cbv);
        for compute in [false, true] {
            assert!(sent.check_and_update_slot(compute, 0, cbv, 0x10_0000), "canonical root CBV written in place must be set again");
            assert!(!sent.check_and_update_slot(compute, 1, cbv, 0x20_0000));
            assert!(!sent.check_and_update_slot(compute, 2, srv, 0x10_0000));
        }
        writes.push((0x10_0000 + CBV_MOST_BYTES, 0x1000));
        writes.push((0x1F_0000, 0x1_0000));
        writes.push((0x0F_0000, 0x1_0000));
        sent.sync_gpu_writes(LOG, &writes, cbv);
        for compute in [false, true] {
            assert!(!sent.check_and_update_slot(compute, 0, cbv, 0x10_0000));
            assert!(!sent.check_and_update_slot(compute, 1, cbv, 0x20_0000));
        }
        writes.push((0x1F_FFFF, 2));
        sent.sync_gpu_writes(LOG, &writes, cbv);
        assert!(!sent.check_and_update_slot(false, 0, cbv, 0x10_0000));
        assert!(sent.check_and_update_slot(false, 1, cbv, 0x20_0000));
        assert!(sent.check_and_update_slot(true, 1, cbv, 0x20_0000));
    }

    #[test]
    fn a_new_write_log_invalidates_every_root_view_even_at_the_same_length() {
        let mut sent = FastSent::new();
        let cbv = CBV;
        sent.sync_gpu_writes(LOG, &[(0x9000_0000, 4)], cbv);
        assert!(sent.check_and_update_slot(true, 1, cbv, 0x2000));
        assert!(!sent.check_and_update_slot(true, 1, cbv, 0x2000));
        assert!(!sent.gpu_writes_seen((LOG + 1, 1)));
        sent.sync_gpu_writes(LOG + 1, &[(0x9000_1000, 4)], cbv);
        assert!(sent.gpu_writes_seen((LOG + 1, 1)));
        assert!(sent.check_and_update_slot(true, 1, cbv, 0x2000));
        sent.sync_gpu_writes(LOG + 2, &[], cbv);
        assert!(sent.check_and_update_slot(true, 1, cbv, 0x2000));
    }

    #[test]
    fn current_cbv_ignores_an_address_cached_before_an_unsynced_gpu_write() {
        let mut sent = FastSent::new();
        let cbv = CBV;
        let mut writes = vec![(0x9000_0000, 4)];
        sent.sync_gpu_writes(LOG, &writes, cbv);
        assert!(sent.check_and_update_slot(true, 1, cbv, 0x2000));
        assert_eq!(sent.current_cbv(true, 1, cbv, (LOG, 1)), Some(0x2000));
        assert_eq!(sent.current_cbv(true, 1, cbv, (LOG + 1, 1)), None);
        writes.push((0x2000, 4));
        assert_eq!(sent.current_cbv(true, 1, cbv, (LOG, 2)), None);
        sent.sync_gpu_writes(LOG, &writes, cbv);
        assert_eq!(sent.current_cbv(true, 1, cbv, (LOG, 2)), None);
        assert!(sent.check_and_update_slot(true, 1, cbv, 0x2000));
        assert_eq!(sent.current_cbv(true, 1, cbv, (LOG, 2)), Some(0x2000));
    }

    #[test]
    fn constants_taking_over_a_view_slot_survive_root_view_invalidation() {
        let mut sent = FastSent::new();
        let (srv, constants) = (SRV, CONSTANTS);
        assert!(sent.check_and_update_slot(false, 0, srv, 0x1000));
        assert_eq!(sent.check_and_update_constants(false, 0, constants, &[7, 8]), Some((0, 2)));
        sent.invalidate_root_views();
        assert_eq!(sent.check_and_update_constants(false, 0, constants, &[7, 8]), None);
        assert!(sent.check_and_update_slot(false, 0, srv, 0x1000));
        sent.invalidate_root_views();
        assert!(sent.check_and_update_slot(false, 0, srv, 0x1000));
    }

    #[test]
    fn fast_sent_patch_constant_dword_updates_and_dedups() {
        let mut sent = FastSent::new();
        let const_kind = CONSTANTS;
        assert_eq!(sent.check_and_update_constants(false, 0, const_kind, &[10, 20, 30, 40]), Some((0, 4)));
        // Same value is deduped.
        assert!(!sent.patch_constant_dword(false, 0, const_kind, 2, 30));
        // New value emits and updates cached dword.
        assert!(sent.patch_constant_dword(false, 0, const_kind, 2, 99));
        // Repeating the patched value is deduped.
        assert!(!sent.patch_constant_dword(false, 0, const_kind, 2, 99));
        // Whole-slice check sees the patched value without re-emitting.
        assert_eq!(sent.check_and_update_constants(false, 0, const_kind, &[10, 20, 99, 40]), None);
        // Uncached param emits and stays safe.
        assert!(sent.patch_constant_dword(false, 7, const_kind, 0, 123));
    }
}
