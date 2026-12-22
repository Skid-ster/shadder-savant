//! Sub-allocator for the CPU-visible slabs that hold [`Live`](super::Live) bottom-level
//! snapshot tables (`LARP_RT_UPLOAD_SUBALLOC`, default OFF here).
//!
//! The design is adapted from the sub-allocator in the vodka fork's `directslab.rs` (the
//! same project licence as this tree, see `LICENSE`): pack many small CPU-visible uploads
//! into shared slabs instead of paying a fresh committed allocation for each, split a
//! slab into aligned slices with a bump pointer and a coalescing free-run map, and give a
//! freed slice back only once the submission that may read it has finished.
//!
//! - [`ALIGN`] = `LCM(512, 256, 16, 12, 8, 4, 2, 1)` = 1536, so every slice base offset
//!   and rounded slice length at once satisfies CBV 256-byte alignment,
//!   `CopyTextureRegion` 512-byte placed footprint alignment, 12-byte `R32G32B32` typed
//!   views, and 16-byte/4-byte structured/raw views.
//! - A slice is taken from a free run first (first fit, reusing a hole), else from the
//!   slab's bump pointer. Nothing is packed into the unaligned tail.
//! - A retired slice goes to a fence-gated queue; it returns to its slab's free runs only
//!   when `finished >= retired_at`. A slab with no live and no retiring slices is dropped,
//!   which is the reset: the next slab starts at offset 0 again.
//!
//! This module is pure range bookkeeping: it owns no D3D12 resources, so it is tested
//! without a device. The caller keeps the slab resources beside it and drops the ones
//! [`Pool::drain_retired`] returns.

use std::collections::{BTreeMap, VecDeque};
use std::sync::OnceLock;

/// Alignment of every slice base offset and length:
/// `LCM(512, 256, 16, 12, 8, 4, 2, 1) = 1536` bytes.
pub(super) const ALIGN: u64 = 1536;

/// Size of each backing slab (`4 MiB`, a multiple of 64 KiB).
pub(super) const SLAB: u64 = 4 << 20;

/// Largest usable extent inside a slab: an exact multiple of [`ALIGN`] (the tail is never
/// packed, so every slice stays aligned).
pub(super) const USABLE: u64 = (SLAB / ALIGN) * ALIGN;

/// Whether `LARP_RT_UPLOAD_SUBALLOC` is enabled (default OFF here: `1`/`on`/`true`/`yes`
/// enables). Off, the snapshot path keeps its append-only slab exactly as before.
pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("LARP_RT_UPLOAD_SUBALLOC").ok().as_deref().is_some_and(|value| {
            matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes")
        })
    })
}

/// A slice taken from a [`Pool`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Hit {
    /// The slab the slice lies in.
    pub(super) slab_id: u64,
    /// The slice's byte offset in that slab (a multiple of [`ALIGN`]).
    pub(super) offset: u64,
    /// Whether the slice came from a freed run (its old bytes must be cleared before use).
    pub(super) reused: bool,
}

/// Rounded slice length for an allocation of `len` bytes, or `None` when it cannot fit one
/// slab (the caller then uses a dedicated slab).
pub(super) fn slice_len(len: u64) -> Option<u64> {
    let len = len.max(1).checked_next_multiple_of(ALIGN)?;
    (len <= USABLE).then_some(len)
}

/// Free spans of one slab, by offset: strictly disjoint and non-adjacent (given spans are
/// coalesced with their neighbours).
#[derive(Default)]
pub(super) struct FreeRuns {
    spans: BTreeMap<u64, u64>,
    bytes: u64,
}

impl FreeRuns {
    /// Takes `len` bytes from the first run that fits, or `None`.
    fn take(&mut self, len: u64) -> Option<u64> {
        let (&at, &span) = self.spans.iter().find(|&(_, &span)| span >= len)?;
        self.spans.remove(&at);
        if span > len {
            self.spans.insert(at + len, span - len);
        }
        self.bytes -= len;
        Some(at)
    }

    /// Gives `[at, at + len)` back, coalescing with adjacent runs.
    fn give(&mut self, mut at: u64, mut len: u64) {
        let added = len;
        if let Some((&prev_at, &prev_len)) = self.spans.range(..at).next_back()
            && prev_at + prev_len == at
        {
            self.spans.remove(&prev_at);
            at = prev_at;
            len += prev_len;
        }
        if let Some(&next_len) = self.spans.get(&(at + len)) {
            self.spans.remove(&(at + len));
            len += next_len;
        }
        self.spans.insert(at, len);
        self.bytes += added;
    }
}

/// One slab's ranges: the bump frontier, the freed runs, and the live/retiring counts.
pub(super) struct SlabRanges {
    /// Bytes a slice may use at most (the slab's tail past it is never packed).
    usable: u64,
    /// Bytes past this offset have never been used.
    bump: u64,
    free: FreeRuns,
    live: u32,
    retiring: u32,
}

impl SlabRanges {
    /// Ranges of a slab holding `usable` bytes.
    fn new(usable: u64) -> Self {
        Self { usable, bump: 0, free: FreeRuns::default(), live: 0, retiring: 0 }
    }

    /// Takes an aligned slice of `len`: (offset, from a freed run).
    fn take(&mut self, len: u64) -> Option<(u64, bool)> {
        let (offset, reused) = if let Some(at) = self.free.take(len) {
            (at, true)
        } else if self.bump + len <= self.usable {
            let at = self.bump;
            self.bump += len;
            (at, false)
        } else {
            return None;
        };
        self.live += 1;
        Some((offset, reused))
    }

    /// The slice's last user is gone: it waits for its fence.
    fn retire(&mut self) {
        self.live -= 1;
        self.retiring += 1;
    }

    /// The fence passed: the slice is free again. Returns whether the slab is now empty.
    fn reclaim(&mut self, offset: u64, len: u64) -> bool {
        self.retiring -= 1;
        self.free.give(offset, len);
        self.live == 0 && self.retiring == 0
    }
}

/// A slice retired at a submission number, waiting for that submission to finish.
struct Retired {
    slab_id: u64,
    offset: u64,
    len: u64,
    retired_at: u64,
}

impl Retired {
    fn ready(&self, finished: u64) -> bool {
        self.retired_at <= finished
    }
}

/// The slabs of one lifetime class and their pending retirements.
pub(super) struct Pool {
    next_id: u64,
    slabs: BTreeMap<u64, SlabRanges>,
    retired: VecDeque<Retired>,
}

impl Pool {
    pub(super) fn new() -> Self {
        Self { next_id: 1, slabs: BTreeMap::new(), retired: VecDeque::new() }
    }

    /// Adds an empty slab and returns its id (the caller inserts its resource beside it).
    pub(super) fn add_slab(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.slabs.insert(id, SlabRanges::new(USABLE));
        id
    }

    /// The slabs alive (for tests and the report).
    #[cfg(test)]
    pub(super) fn slab_count(&self) -> usize {
        self.slabs.len()
    }

    /// Takes an aligned slice of `len` from the oldest slab with room (so the newest slab
    /// empties and is released first).
    pub(super) fn take(&mut self, len: u64) -> Option<Hit> {
        for (&slab_id, slab) in &mut self.slabs {
            if let Some((offset, reused)) = slab.take(len) {
                return Some(Hit { slab_id, offset, reused });
            }
        }
        None
    }

    /// Queues a slice of `slab_id` freed at `retired_at`.
    pub(super) fn retire(&mut self, slab_id: u64, offset: u64, len: u64, retired_at: u64) {
        let slab = self.slabs.get_mut(&slab_id).expect("retiring upload slab");
        slab.retire();
        self.retired.push_back(Retired { slab_id, offset, len, retired_at });
    }

    /// Returns the slices whose fence `finished` passed to their slabs, and the ids of the
    /// slabs that became empty (their resources may be dropped).
    pub(super) fn drain_retired(&mut self, finished: u64) -> Vec<u64> {
        // Fence numbers are sampled under the same lock as insertion; stop at the first
        // slice still in flight instead of rescanning the queue on every allocation.
        let mut dropped = Vec::new();
        while self.retired.front().is_some_and(|item| item.ready(finished)) {
            let item = self.retired.pop_front().expect("queued upload slice");
            let slab = self.slabs.get_mut(&item.slab_id).expect("retiring upload slab");
            if slab.reclaim(item.offset, item.len) {
                self.slabs.remove(&item.slab_id);
                dropped.push(item.slab_id);
            }
        }
        dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slice_len_rounds_to_alignment_and_rejects_oversized() {
        for len in [0u64, 1, 12, 16, 512, 1535, 1536, 4096, USABLE] {
            let got = slice_len(len).expect("fits a slab");
            assert_eq!(got % ALIGN, 0, "{len} -> {got} is aligned");
            assert!(got >= len, "{len} -> {got} covers the request");
            assert!(got - len.max(1) < ALIGN, "{len} -> {got} rounds up");
        }
        assert_eq!(slice_len(USABLE + 1), None);
        assert_eq!(slice_len(u64::MAX), None);
    }

    #[test]
    fn free_runs_coalesce_neighbours() {
        let mut free = FreeRuns::default();
        // Give three adjacent spans out of order: left, right, middle.
        free.give(0, ALIGN);
        free.give(2 * ALIGN, ALIGN);
        assert_eq!(free.bytes, 2 * ALIGN);
        free.give(ALIGN, ALIGN);
        assert_eq!(free.bytes, 3 * ALIGN);
        assert_eq!(free.spans.len(), 1);

        assert_eq!(free.take(2 * ALIGN), Some(0));
        assert_eq!(free.bytes, ALIGN);
        assert_eq!(free.take(ALIGN), Some(2 * ALIGN));
        assert_eq!(free.take(ALIGN), None);
    }

    #[test]
    fn packing_stops_at_the_unaligned_tail() {
        let mut ranges = SlabRanges::new(USABLE);
        for at in (0..USABLE).step_by(ALIGN as usize) {
            assert_eq!(ranges.take(ALIGN), Some((at, false)));
        }
        assert_eq!(ranges.take(ALIGN), None);
        assert_eq!(ranges.bump, USABLE);
        ranges.retire();
        assert!(!ranges.reclaim(0, ALIGN));
        assert_eq!(ranges.take(ALIGN), Some((0, true)));
    }

    #[test]
    fn allocations_never_overlap() {
        let mut pool = Pool::new();
        pool.add_slab();
        let mut taken = Vec::new();
        for i in 0..64u64 {
            let len = slice_len((i * 37) % 900 + 1).expect("fits");
            let hit = pool.take(len).expect("slab has room");
            assert_eq!(hit.offset % ALIGN, 0);
            taken.push((hit.offset, len));
        }
        taken.sort_unstable();
        for pair in taken.windows(2) {
            let (at, len) = pair[0];
            let (next, _) = pair[1];
            assert!(at + len <= next, "{at}+{len} overlaps {next}");
        }
    }

    #[test]
    fn a_slice_is_reused_only_after_its_fence() {
        let mut pool = Pool::new();
        let id = pool.add_slab();
        assert_eq!(pool.take(ALIGN).unwrap().offset, 0);
        assert_eq!(pool.take(ALIGN).unwrap().offset, ALIGN);
        pool.retire(id, 0, ALIGN, 4);
        // Before the fence the retired slice is not handed out...
        assert!(pool.drain_retired(3).is_empty());
        assert_eq!(pool.take(ALIGN).unwrap().offset, 2 * ALIGN);
        // ...after it, it is (and the caller is told to clear it).
        assert!(pool.drain_retired(4).is_empty());
        let hit = pool.take(ALIGN).unwrap();
        assert_eq!((hit.offset, hit.reused), (0, true));
    }

    #[test]
    fn an_empty_slab_is_dropped_and_the_next_starts_at_zero() {
        let mut pool = Pool::new();
        let id = pool.add_slab();
        let a = pool.take(ALIGN).unwrap();
        let b = pool.take(ALIGN).unwrap();
        pool.retire(id, a.offset, ALIGN, 1);
        pool.retire(id, b.offset, ALIGN, 1);
        assert_eq!(pool.drain_retired(1), vec![id]);
        assert_eq!(pool.slab_count(), 0);
        let fresh = pool.add_slab();
        assert_ne!(fresh, id);
        let hit = pool.take(ALIGN).unwrap();
        assert_eq!((hit.slab_id, hit.offset), (fresh, 0));
    }
}
