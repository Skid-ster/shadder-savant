//! Constant-value assumptions for specializing a guarded twin translation.
//!
//! Ported from upstream `crates/larp-shader/src/emit/const_fold.rs`
//! (`larp-more-better` v0.8.1). A caller that knows a root constant or a
//! table-CBV dword holds one value across a draw set can translate the
//! program once with that value folded in, then guard the assumption at
//! execution and fall back on a mismatch.
//!
//! The set normalizes by *location* `(kind, table_slot, entry_idx, byte_off)`:
//! a location seen with two different values is not constant and both
//! assumptions are dropped (the invalidation upstream `uber_spec.rs:258`
//! performs when building a profile). The value accessors and the scope are
//! ready for `lower.rs`, but nothing calls them yet: wiring the lowering
//! points is a later port.

#![allow(dead_code)] // the lower.rs consumers are a later port

use std::cell::RefCell;

use super::{HostShader, ShaderError};

/// Where an assumed constant lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ConstKind {
    /// A root-constant dword: `table_slot` is the root parameter, `byte_off` the dword index.
    Ud,
    /// A dword of a table constant buffer: entry `entry_idx` of root table `table_slot`, at `byte_off`.
    Cbv,
}

/// One word the translation may treat as the constant `value`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConstAssumption {
    pub kind: ConstKind,
    pub table_slot: u8,
    pub ud_index: u8,
    pub entry_idx: u16,
    pub byte_off: u32,
    pub value: u32,
}

impl ConstAssumption {
    /// Whether `self` and `other` denote the same word (the value is not part
    /// of a location). Mirrors upstream `const_fold.rs:26`.
    fn same_location(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.table_slot == other.table_slot
            && self.entry_idx == other.entry_idx
            && self.byte_off == other.byte_off
    }

    fn at(&self, kind: ConstKind, table_slot: u8, entry_idx: u16, byte_off: u32) -> bool {
        self.kind == kind && self.table_slot == table_slot && self.entry_idx == entry_idx && self.byte_off == byte_off
    }
}

/// The sorted assumptions one program is specialized to.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ConstAssumptions(Vec<ConstAssumption>);

impl ConstAssumptions {
    /// Normalizes `list`: sorted, one entry per location, and a location that
    /// appears with more than one value is dropped entirely.
    pub fn new(mut list: Vec<ConstAssumption>) -> Self {
        list.sort_unstable();
        let mut kept = Vec::with_capacity(list.len());
        let mut i = 0;
        while i < list.len() {
            let mut j = i + 1;
            while j < list.len() && list[j].same_location(&list[i]) {
                j += 1;
            }
            // `sort_unstable` groups equal locations; a group whose values all
            // agree is one constant, otherwise the location is not constant.
            if list[i..j].iter().all(|a| a.value == list[i].value) {
                kept.push(list[i]);
            }
            i = j;
        }
        ConstAssumptions(kept)
    }

    /// Records one observed word. A value that disagrees with the one already
    /// held for its location invalidates that location: the old assumption is
    /// removed, the new one is not added, and `false` is returned.
    pub fn record(&mut self, assumption: ConstAssumption) -> bool {
        if let Some(held) = self.0.iter().find(|a| a.same_location(&assumption)) {
            if held.value != assumption.value {
                self.0.retain(|a| !a.same_location(&assumption));
                return false;
            }
            return true;
        }
        self.0.push(assumption);
        self.0.sort_unstable();
        true
    }

    /// The assumed value of dword `byte_off` of entry `entry_idx` of root table `table_slot`.
    fn cbv(&self, table_slot: u8, entry_idx: u16, byte_off: u32) -> Option<u32> {
        self.0.iter().find(|a| a.at(ConstKind::Cbv, table_slot, entry_idx, byte_off)).map(|a| a.value)
    }

    /// The assumed value of root-constant dword `dword` of root parameter `table_slot`.
    fn ud(&self, table_slot: u8, dword: u32) -> Option<u32> {
        self.0.iter().find(|a| a.at(ConstKind::Ud, table_slot, 0, dword)).map(|a| a.value)
    }

    pub fn as_slice(&self) -> &[ConstAssumption] {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }
}

#[derive(Default)]
struct Scope {
    assumptions: ConstAssumptions,
    hits: u32,
}

thread_local! {
    static LOWERING: RefCell<Option<Scope>> = const { RefCell::new(None) };
}

pub(super) fn active() -> bool {
    LOWERING.with(|scope| scope.borrow().is_some())
}

fn lookup(value: impl FnOnce(&ConstAssumptions) -> Option<u32>) -> Option<u32> {
    LOWERING.with(|slot| {
        let mut slot = slot.borrow_mut();
        let scope = slot.as_mut()?;
        let value = value(&scope.assumptions)?;
        scope.hits = scope.hits.saturating_add(1);
        Some(value)
    })
}

pub(super) fn cbv_value(table_slot: u8, entry_idx: u16, byte_off: u32) -> Option<u32> {
    lookup(|a| a.cbv(table_slot, entry_idx, byte_off))
}

pub(super) fn ud_value(table_slot: u8, dword: u32) -> Option<u32> {
    lookup(|a| a.ud(table_slot, dword))
}

/// Installs `assumptions` for the duration of `f`, then restores the previous
/// scope (none for an ordinary translation). Returns `f`'s result and how many
/// lookups hit an assumption.
fn with_scope<T>(assumptions: &ConstAssumptions, f: impl FnOnce() -> T) -> (T, u32) {
    struct Restore(Option<Scope>);
    impl Drop for Restore {
        fn drop(&mut self) {
            LOWERING.with(|slot| slot.replace(self.0.take()));
        }
    }
    let _restore = Restore(LOWERING.with(|slot| slot.replace(Some(Scope {
        assumptions: assumptions.clone(),
        hits: 0,
    }))));
    let out = f();
    let hits = LOWERING.with(|slot| slot.borrow().as_ref().map_or(0, |scope| scope.hits));
    (out, hits)
}

/// Translates one guarded twin. The caller must validate its ABI and guard
/// every assumption at execution. Ordinary translations never install a scope.
pub fn translate_with_const_assumptions(
    container: &[u8],
    assumptions: &ConstAssumptions,
) -> (Result<HostShader, ShaderError>, u32) {
    with_scope(assumptions, || super::translate(container))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cbv(entry_idx: u16, byte_off: u32, value: u32) -> ConstAssumption {
        ConstAssumption { kind: ConstKind::Cbv, table_slot: 2, ud_index: 0, entry_idx, byte_off, value }
    }

    #[test]
    fn assumptions_match_exact_slot_entry_and_word() {
        let assumptions = ConstAssumptions::new(vec![ConstAssumption {
            kind: ConstKind::Cbv,
            table_slot: 2,
            ud_index: 0,
            entry_idx: 4,
            byte_off: 16,
            value: 23,
        }]);
        assert_eq!(assumptions.cbv(2, 4, 16), Some(23));
        assert_eq!(assumptions.cbv(2, 4, 12), None);
        assert_eq!(assumptions.cbv(2, 5, 16), None);
        assert_eq!(assumptions.ud(2, 16), None);
        assert_eq!(cbv_value(2, 4, 16), None);
    }

    #[test]
    fn a_changed_value_invalidates_the_assumption() {
        // Same location, two observed values: it is not constant, so neither
        // value may be assumed. Order must not matter.
        for list in [vec![cbv(4, 16, 23), cbv(4, 16, 99)], vec![cbv(4, 16, 99), cbv(4, 16, 23)]] {
            let assumptions = ConstAssumptions::new(list);
            assert_eq!(assumptions.cbv(2, 4, 16), None);
            assert!(assumptions.is_empty());
        }
    }

    #[test]
    fn recording_a_changed_value_invalidates_incrementally() {
        let mut assumptions = ConstAssumptions::default();
        assert!(assumptions.record(cbv(4, 16, 23)));
        assert_eq!(assumptions.cbv(2, 4, 16), Some(23));
        assert!(assumptions.record(cbv(4, 16, 23)));
        assert_eq!(assumptions.len(), 1);
        // A different value at the same location drops it and is not added.
        assert!(!assumptions.record(cbv(4, 16, 99)));
        assert_eq!(assumptions.cbv(2, 4, 16), None);
        assert!(assumptions.is_empty());
    }

    #[test]
    fn an_unchanged_value_stays_one_assumption() {
        let assumptions = ConstAssumptions::new(vec![cbv(4, 16, 23), cbv(4, 16, 23)]);
        assert_eq!(assumptions.as_slice(), &[cbv(4, 16, 23)]);
        assert_eq!(assumptions.cbv(2, 4, 16), Some(23));
    }

    #[test]
    fn a_scope_feeds_lookups_and_counts_hits() {
        let assumptions = ConstAssumptions::new(vec![cbv(4, 16, 23)]);
        let ((cbv_hit, cbv_miss, ud_miss), hits) =
            with_scope(&assumptions, || (cbv_value(2, 4, 16), cbv_value(2, 4, 12), ud_value(2, 0)));
        assert_eq!((cbv_hit, cbv_miss, ud_miss), (Some(23), None, None));
        assert_eq!(hits, 1);
        // The scope is gone afterwards.
        assert!(!active());
        assert_eq!(cbv_value(2, 4, 16), None);
    }
}
