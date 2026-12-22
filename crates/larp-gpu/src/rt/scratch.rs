//! Per-thread scratch vector reuse for `rt::record_jobs` (`LARP_RT_RECORD_SCRATCH`,
//! default OFF here; `1`/`on`/`true`/`yes` enables. Ported from upstream
//! `rt/scratch.rs`, where it is on by default).
//!
//! Lifetimes: every vector is cleared (in reverse declaration order, matching local
//! drop order) before being returned to TLS so no `ID3D12Resource`, `Arc<Holds>`,
//! `Arc<Range>`, or `Arc<Span>` lives past the call. The TLS slot is only borrowed
//! during `take()` and `give()`, so re-entrant calls on the same thread cleanly
//! allocate fresh lists without panicking.

use std::cell::RefCell;
use std::sync::{Arc, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;

use super::{Holds, Range, Span};

/// An instance table of `record_jobs` (job index, (instances GPU VA, holds, ranges)).
pub(super) type Table = (usize, (u64, Arc<Holds>, Arc<Vec<Arc<Range>>>));
/// A build of `record_jobs` (description, job index, compacted size qword slot).
pub(super) type Desc = (D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC, usize, Option<u32>);
/// Per-build scratch location, scratch byte size, and result byte size (`BuildBatch`).
pub(super) type BuildMem = (Result<u64, u64>, u64, u64);
/// A top level built (dest, buffer, address, span, holds).
pub(super) type Top = (u64, ID3D12Resource, u64, Option<Arc<Span>>, Option<Arc<Holds>>);

/// `record_jobs`' reusable lists.
#[derive(Default)]
pub(super) struct Lists {
    pub(super) written: Vec<ID3D12Resource>,
    pub(super) tables: Vec<Table>,
    pub(super) descs: Vec<Desc>,
    pub(super) scratch_at: Vec<BuildMem>,
    pub(super) writes: Vec<(usize, Arc<Range>)>,
    pub(super) tops: Vec<Top>,
}

thread_local! {
    static KEPT: RefCell<Lists> = RefCell::new(Lists::default());
}

/// Parse a default-OFF opt-in boolean (`1`/`on`/`true`/`yes` enable; all else disables).
fn parse(value: Option<&str>) -> bool {
    value.map(str::trim).is_some_and(|v| {
        matches!(v.to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes")
    })
}

/// Whether `LARP_RT_RECORD_SCRATCH` is enabled (default OFF here).
pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| parse(std::env::var("LARP_RT_RECORD_SCRATCH").ok().as_deref()))
}

/// Takes this thread's cached lists from its last call (or fresh ones if off / re-entrant).
fn take_when(enabled: bool) -> Lists {
    if !enabled {
        return Lists::default();
    }
    KEPT.try_with(|k| k.try_borrow_mut().map(|mut g| std::mem::take(&mut *g)).unwrap_or_default())
        .unwrap_or_default()
}

/// Takes this thread's lists for `record_jobs`.
pub(super) fn take() -> Lists {
    take_when(on())
}

impl Lists {
    /// Clears all lists in reverse declaration order so no GPU resources or `Arc`s
    /// outlive the call, then returns their heap allocations to TLS.
    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    fn give_when(
        mut self,
        enabled: bool,
        written: Vec<ID3D12Resource>,
        tables: Vec<Table>,
        descs: Vec<Desc>,
        scratch_at: Vec<BuildMem>,
        writes: Vec<(usize, Arc<Range>)>,
        tops: Vec<Top>,
    ) {
        (self.written, self.tables, self.descs) = (written, tables, descs);
        (self.scratch_at, self.writes, self.tops) = (scratch_at, writes, tops);
        self.tops.clear();
        self.writes.clear();
        self.scratch_at.clear();
        self.descs.clear();
        self.tables.clear();
        self.written.clear();
        if enabled {
            let _ = KEPT.try_with(|k| {
                if let Ok(mut g) = k.try_borrow_mut() {
                    *g = self;
                }
            });
        }
    }

    /// Gives `record_jobs`' lists back to this thread.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn give(
        self,
        written: Vec<ID3D12Resource>,
        tables: Vec<Table>,
        descs: Vec<Desc>,
        scratch_at: Vec<BuildMem>,
        writes: Vec<(usize, Arc<Range>)>,
        tops: Vec<Top>,
    ) {
        self.give_when(on(), written, tables, descs, scratch_at, writes, tops);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desc(n: usize) -> Desc {
        (D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC::default(), n, Some(1))
    }

    fn reset() {
        KEPT.with(|k| *k.borrow_mut() = Lists::default());
    }

    #[test]
    fn flag_parsing_is_opt_in() {
        assert!(!parse(None));
        assert!(!parse(Some("")));
        assert!(!parse(Some("0")));
        assert!(!parse(Some("off")));
        assert!(!parse(Some("2")));
        assert!(parse(Some("1")));
        assert!(parse(Some(" ON ")));
        assert!(parse(Some("true")));
        assert!(parse(Some("YES")));
    }

    #[test]
    fn on_keeps_capacity_but_no_contents() {
        reset();
        let mut descs = Vec::with_capacity(8);
        descs.push(desc(7));
        let cap = descs.capacity();
        take_when(true).give_when(true, Vec::new(), Vec::new(), descs, Vec::new(), Vec::new(), Vec::new());
        let next = take_when(true);
        assert!(next.descs.is_empty(), "contents must not outlive the call");
        assert!(next.descs.capacity() >= cap, "heap capacity is reused with the flag on");
    }

    #[test]
    fn off_keeps_nothing() {
        reset();
        let mut descs = Vec::with_capacity(8);
        descs.push(desc(7));
        take_when(true).give_when(false, Vec::new(), Vec::new(), descs, Vec::new(), Vec::new(), Vec::new());
        assert_eq!(take_when(true).descs.capacity(), 0, "flag off drops instead of keeping");
    }

    #[test]
    fn off_take_is_always_fresh_even_with_kept_lists() {
        reset();
        let mut descs = Vec::with_capacity(8);
        descs.push(desc(7));
        take_when(true).give_when(true, Vec::new(), Vec::new(), descs, Vec::new(), Vec::new(), Vec::new());
        assert_eq!(take_when(false).descs.capacity(), 0, "flag off never hands out kept lists");
    }
}
