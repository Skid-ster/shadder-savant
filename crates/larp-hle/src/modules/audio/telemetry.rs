//! Audio-only counters. Updates never log, allocate, or wait for the reporter.
//!
//! The reporter thread starts only with `LARP_AUDIO_TIMING=1`, so the default
//! path keeps today's behaviour (no extra thread, no periodic log).

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

#[derive(Default)]
pub(in crate::modules) struct Counter(AtomicU64);

impl Counter {
    const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    pub(in crate::modules) fn hit(&self) {
        self.0.fetch_add(1, Relaxed);
    }

    fn take(&self) -> u64 {
        self.0.swap(0, Relaxed)
    }
}

pub(in crate::modules) struct Timing {
    count: Counter,
    max_us: AtomicU64,
}

impl Timing {
    const fn new() -> Self {
        Self {
            count: Counter::new(),
            max_us: AtomicU64::new(0),
        }
    }

    pub(in crate::modules) fn record(&self, us: u64) {
        self.max_us.fetch_max(us, Relaxed);
        self.count.hit();
    }

    fn take(&self) -> (u64, u64) {
        (self.count.take(), self.max_us.swap(0, Relaxed))
    }
}

pub(in crate::modules) static PACER_OVERSHOOT: Timing = Timing::new();
pub(in crate::modules) static PACER_HIGH_RES: Counter = Counter::new();
pub(in crate::modules) static PACER_HOST_SLEEP: Counter = Counter::new();
/// Spatial render streams whose 5.1 static mask was relabeled Side->Back.
pub(in crate::modules) static SPATIAL_RELABELED: Counter = Counter::new();
/// Spatial objects whose Side kind was relabeled to Back.
pub(in crate::modules) static SPATIAL_OBJECT_REMAP: Counter = Counter::new();

pub(super) fn install() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let enabled = std::env::var("LARP_AUDIO_TIMING").is_ok_and(|value| value.trim() == "1");
        if !enabled {
            return;
        }
        if let Err(error) = std::thread::Builder::new()
            .name("larp audio diagnostics".into())
            .spawn(|| {
                loop {
                    std::thread::sleep(Duration::from_secs(10));
                    report();
                }
            })
        {
            tracing::warn!(%error, "audio diagnostics reporter unavailable");
        }
    });
}

fn report() {
    let pacer_hr = PACER_HIGH_RES.take();
    let pacer_sleep = PACER_HOST_SLEEP.take();
    let (pacer_late, pacer_max_us) = PACER_OVERSHOOT.take();
    let spatial_relabeled = SPATIAL_RELABELED.take();
    let spatial_object_remaps = SPATIAL_OBJECT_REMAP.take();
    if pacer_hr > 0
        || pacer_sleep > 0
        || pacer_late > 0
        || spatial_relabeled > 0
        || spatial_object_remaps > 0
    {
        tracing::info!(
            window_s = 10,
            pacer_hr,
            pacer_sleep,
            pacer_late,
            pacer_max_us,
            spatial_relabeled,
            spatial_object_remaps,
            "audio diagnostics"
        );
    }
}
