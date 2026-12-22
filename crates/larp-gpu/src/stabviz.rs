//! Counters for the GPU-stall experiment (`LARP_STAB_COUNTERS=1`): what the
//! copy queue carries and how far behind it runs, whether kept mip textures
//! are dropped and asked for again (eviction churn), and how much the sparse
//! heaps' compaction moves. Instrumentation only: no behaviour changes, and
//! nothing is counted unless the variable asks for it.
//!
//! The stall this is for has its wait behind the copy queue while the
//! graphics queue keeps executing (the ledger's VRAM/paging entry). Three
//! explanations compete, and the counters tell them apart in one run:
//! - copy-queue serialization: the queue runs far behind (many signals
//!   uncompleted) and host submissions are put behind it, with little
//!   eviction or compaction to feed it;
//! - budget-driven eviction churn: kept mip textures are dropped and asked
//!   for again, so the same bytes are uploaded over and over;
//! - sparse-heap compaction under a shrunken budget: the heap maintenance
//!   relocates textures (copies and allocator locks) exactly when the card is
//!   over its target.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Counter slots ([`COUNTS`]).
pub(crate) const COPY_SENDS: usize = 0;
/// Sum of the copy queue's uncompleted signals over the sends.
pub(crate) const COPY_LAG_SUM: usize = 1;
/// The most signals the copy queue was behind.
pub(crate) const COPY_LAG_MAX: usize = 2;
/// Host submissions put behind the copy queue's fence.
pub(crate) const BEHIND_WAITS: usize = 3;
/// The most signals behind at such a wait.
pub(crate) const BEHIND_LAG_MAX: usize = 4;
/// Kept mip textures dropped and then asked for again.
pub(crate) const MIP_CHURN: usize = 5;
/// Slots there are.
pub(crate) const COUNT: usize = 6;

static COUNTS: [AtomicU64; COUNT] = [const { AtomicU64::new(0) }; COUNT];

/// Whether the counters are kept (`LARP_STAB_COUNTERS=1`, read once).
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_STAB_COUNTERS").as_deref() == Ok("1"))
}

fn add(which: usize, n: u64) {
    if n != 0 {
        COUNTS[which].fetch_add(n, Relaxed);
    }
}

fn most(which: usize, v: u64) {
    COUNTS[which].fetch_max(v, Relaxed);
}

/// A copy was sent, the copy queue `lag_signals` signals behind at that
/// moment.
pub(crate) fn copy_sent(lag_signals: u64) {
    add(COPY_SENDS, 1);
    add(COPY_LAG_SUM, lag_signals);
    most(COPY_LAG_MAX, lag_signals);
}

/// The host queue was put behind the copy queue's fence, `lag_signals`
/// signals behind.
pub(crate) fn behind_wait(lag_signals: u64) {
    add(BEHIND_WAITS, 1);
    most(BEHIND_LAG_MAX, lag_signals);
}

/// A kept mip texture was dropped and then asked for again.
pub(crate) fn mip_churn() {
    add(MIP_CHURN, 1);
}

/// The names dropped in the last frames, to tell a kept texture asked for
/// again from one never seen. Fixed-size, oldest overwritten.
pub(crate) struct RecentDrops {
    slots: Vec<Option<(u64, u64)>>,
    at: usize,
    window: u64,
}

impl RecentDrops {
    /// `cap` names kept, a drop counting for `window` frames.
    pub(crate) fn new(cap: usize, window: u64) -> Self {
        Self {
            slots: vec![None; cap.max(1)],
            at: 0,
            window,
        }
    }

    /// `key` was dropped in `frame`.
    pub(crate) fn note(&mut self, frame: u64, key: u64) {
        self.slots[self.at] = Some((frame, key));
        self.at = (self.at + 1) % self.slots.len();
    }

    /// `key` was dropped within the window; takes it (one count a drop).
    pub(crate) fn hit(&mut self, frame: u64, key: u64) -> bool {
        for slot in &mut self.slots {
            if let Some((at, k)) = *slot
                && k == key
                && frame.saturating_sub(at) <= self.window
            {
                *slot = None;
                return true;
            }
        }
        false
    }
}

/// One report window's figures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Sample {
    /// The most signals the copy queue was behind.
    pub copy_lag_max: u64,
    /// Host submissions put behind the copy queue.
    pub behind_waits: u64,
    /// Kept mip textures dropped and asked for again.
    pub mip_churn: u64,
    /// Textures relocated by sparse-heap compaction.
    pub compact_moved: u64,
}

/// What a stall window's figures support.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cause {
    /// The copy queue runs far behind with little eviction or compaction:
    /// its own serialization (or the driver's copy engine).
    CopySerialization,
    /// Kept textures are dropped and uploaded again: budget eviction churn.
    EvictionChurn,
    /// Sparse-heap compaction moved textures: its copies and heap locks.
    Compaction,
    /// More than one is up, or none: a paired run is needed to tell.
    Inconclusive,
}

/// What counts as up, per window.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Rule {
    /// Signals the copy queue must be behind.
    pub lag: u64,
    /// At least this many host waits behind it.
    pub behind: u64,
    /// Textures dropped and asked for again.
    pub churn: u64,
    /// Textures compaction moved.
    pub moved: u64,
}

/// The starting thresholds: a copy queue more than a handful of submissions
/// behind while the host is waiting on it, against a churn or compaction a
/// second that a calm run does not see. The magnitudes are calibrated from
/// the quiet half of the paired run; the shape is what is registered here.
pub(crate) const RULE: Rule = Rule {
    lag: 8,
    behind: 1,
    churn: 32,
    moved: 8,
};

/// Reads a window against the rule: which explanation it fits alone.
pub(crate) fn classify(s: Sample, r: Rule) -> Cause {
    let lagged = s.copy_lag_max >= r.lag && s.behind_waits >= r.behind;
    let churn = s.mip_churn >= r.churn;
    let moved = s.compact_moved >= r.moved;
    match (lagged, churn, moved) {
        (true, true, false) => Cause::EvictionChurn,
        (true, false, true) => Cause::Compaction,
        (true, false, false) => Cause::CopySerialization,
        _ => Cause::Inconclusive,
    }
}

/// The one line a second the experiment reads (`LARP_STAB_COUNTERS=1`): the
/// counters of the second, the compaction's change since the last, the card's
/// figures, and what that window reads as. Nothing when off or empty.
pub(crate) fn line(frames: f64) {
    if !on() {
        return;
    }
    let c: [u64; COUNT] = std::array::from_fn(|i| COUNTS[i].swap(0, Relaxed));
    if c.iter().all(|&v| v == 0) {
        return;
    }
    let [moved, moved_bytes, ..] = crate::mips::compacted();
    let (moved, moved_bytes) = {
        static LAST: std::sync::Mutex<[u64; 2]> = std::sync::Mutex::new([0, 0]);
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let delta = (moved - last[0], moved_bytes - last[1]);
        *last = [moved, moved_bytes];
        delta
    };
    let (used, target, budget, level) = crate::cardmem::figures().map_or((0, 0, 0, 0), |f| {
        (
            f.used,
            f.target(),
            f.budget,
            crate::cardmem::pressure_level(),
        )
    });
    let sample = Sample {
        copy_lag_max: c[COPY_LAG_MAX],
        behind_waits: c[BEHIND_WAITS],
        mip_churn: c[MIP_CHURN],
        compact_moved: moved,
    };
    let sends = c[COPY_SENDS].max(1);
    tracing::info!(
        "stab counters a second (LARP_STAB_COUNTERS): {} copy sends, the copy queue {:.1} signals behind on average, {} \
         at most; {} host submissions put behind it, {} signals at most; {} kept mip textures dropped and asked for \
         again; compaction moved {} textures, {} MB; card {} of {} MB (target {}), pressure level {}; this window reads \
         as {:?}",
        c[COPY_SENDS],
        c[COPY_LAG_SUM] as f64 / sends as f64,
        c[COPY_LAG_MAX],
        c[BEHIND_WAITS],
        c[BEHIND_LAG_MAX],
        c[MIP_CHURN],
        moved,
        moved_bytes >> 20,
        used >> 20,
        budget >> 20,
        target >> 20,
        level,
        classify(sample, RULE),
    );
    let _ = frames;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_drops_hit_within_the_window_once() {
        let mut r = RecentDrops::new(8, 120);
        r.note(10, 7);
        assert!(r.hit(10, 7));
        assert!(!r.hit(10, 7), "a drop counts once");
        assert!(!r.hit(10, 8), "a name never dropped");
        r.note(200, 9);
        assert!(!r.hit(400, 9), "a drop older than the window");
    }

    #[test]
    fn recent_drops_keep_the_newest_names() {
        let mut r = RecentDrops::new(2, 120);
        r.note(0, 1);
        r.note(0, 2);
        r.note(0, 3);
        assert!(!r.hit(0, 1), "the oldest was overwritten");
        assert!(r.hit(0, 2));
        assert!(r.hit(0, 3));
    }

    #[test]
    fn a_lagged_copy_queue_without_churn_or_moves_is_serialization() {
        let s = Sample {
            copy_lag_max: 40,
            behind_waits: 3,
            mip_churn: 2,
            compact_moved: 0,
        };
        assert_eq!(classify(s, RULE), Cause::CopySerialization);
    }

    #[test]
    fn a_lagged_copy_queue_with_churn_is_eviction() {
        let s = Sample {
            copy_lag_max: 40,
            behind_waits: 3,
            mip_churn: 100,
            compact_moved: 0,
        };
        assert_eq!(classify(s, RULE), Cause::EvictionChurn);
    }

    #[test]
    fn a_lagged_copy_queue_with_moves_is_compaction() {
        let s = Sample {
            copy_lag_max: 40,
            behind_waits: 3,
            mip_churn: 0,
            compact_moved: 20,
        };
        assert_eq!(classify(s, RULE), Cause::Compaction);
    }

    #[test]
    fn both_feeds_or_no_lag_is_inconclusive() {
        let both = Sample {
            copy_lag_max: 40,
            behind_waits: 3,
            mip_churn: 100,
            compact_moved: 20,
        };
        assert_eq!(classify(both, RULE), Cause::Inconclusive);
        let calm = Sample {
            copy_lag_max: 1,
            behind_waits: 0,
            mip_churn: 100,
            compact_moved: 20,
        };
        assert_eq!(classify(calm, RULE), Cause::Inconclusive);
    }
}
