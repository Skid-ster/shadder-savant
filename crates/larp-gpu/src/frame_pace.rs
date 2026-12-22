//! Adaptive blocking-flip pacing, ported from VODKA's `frame/framepace.rs`
//! at v0.9.0 (adapted from @MiB119's VODKA PR #2566, a310a04f,
//! GPL-3.0-or-later; both projects are GPL-3.0-or-later).
//!
//! Until the median gap between releases outgrows the title's interval, the
//! pacer leaves the clock alone. Then it starts at the observed mean plus 3%
//! and estimates spare capacity from when frames arrive relative to the last
//! release. Repeated late arrivals raise the interval, sustained slack
//! shortens it, and a switch to much quicker frames (e.g. a menu) ends the
//! hold. A late frame gets no catch-up credit; small sleep overshoots stay on
//! the intended schedule so timer error does not accumulate.
//!
//! Behind `LARP_FRAME_PACING`, default **off**: vodka defaults it on, but our
//! existing clock path stays identical until the flag is set. [`crate::frame`]
//! consults it for the blocking flip only: [`Pacer::arrived`] before the wait
//! (its hold extends the wait, never past the caller's limit) and
//! [`Pacer::released`] after a successful one.

#![allow(dead_code)]

use std::collections::VecDeque;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Parse the `LARP_FRAME_PACING` value. Unset or empty is off here (vodka
/// treats it as on); only an explicit truthy word turns pacing on.
pub(crate) fn parse(value: Option<&str>) -> bool {
    value.is_some_and(|s| {
        let s = s.trim();
        s == "1" || s.eq_ignore_ascii_case("on") || s.eq_ignore_ascii_case("true") || s.eq_ignore_ascii_case("yes")
    })
}

/// The variable decides until the settings are loaded ([`set`]), and on
/// paths that never load them.
static ENABLED: LazyLock<AtomicBool> =
    LazyLock::new(|| AtomicBool::new(parse(std::env::var("LARP_FRAME_PACING").ok().as_deref())));

pub(crate) fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Read by the next flip. One already waiting keeps its own deadline and
/// controller, so a change never has to wait for it.
pub(crate) fn set(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
    tracing::info!(on, "frame pacer: adaptive blocking flip");
}

// Seed with 3% slack. Subsequent increases use 2% steps.
const SPREAD_PERCENT: u32 = 3;
const MARGIN_MILLI: u32 = 20;

// Retain the last 90 arrival times. Reconsider engagement every 15
// unheld frames once we have 30 intervals between actual releases.
const NATURAL: usize = 90;
const GAPS: usize = 30;
const LOOK: u32 = 15;

// Three late frames in twenty warrant a rise. At ten or more, estimate
// throughput from the last ten releases and give it 1% slack.
const RECENT: usize = 20;
const LATES: usize = 3;
const FALL_LATES: usize = 2;
const STARVED: usize = 10;
const STARVED_GAPS: usize = 10;
const OVER_MILLI: u32 = 10;

// Ignore an isolated arrival more than half an interval late.
const SPIKE_MILLI: u32 = 500;
const SPIKE_APART: u32 = 45;

// The sixth shortest arrival time in 24 estimates submit work when a
// frame is ready. The count of slower arrivals controls the rate of fall.
const WINDOW: usize = 24;
const USUAL: usize = 5;
const FAR: usize = 2;
const NEAR: usize = 5;

// Per-frame decreases in parts per million. Speed up the two slower
// rates every 15 frames without a late arrival, up to FAR_PARTS.
const FAST: u32 = 10_000;
const FAR_PARTS: u32 = 4_000;
const NEAR_PARTS: u32 = 1_200;
const SLOW: u32 = 500;
const QUICKEN: u32 = 15;

// Six slow arrivals in a row expose the producer's cadence. Raise the
// target by at most 3% if production takes 15% longer than the target
// (10% when other frames have already missed their deadlines).
const RUN: u32 = 6;
const BEHIND_MILLI: u32 = 150;
const BEHIND_LATE_MILLI: u32 = 100;
const BEHIND_MOST_MILLI: u32 = 30;

// Treat nearby rises as one burst. Reaching the same limit repeatedly
// postpones fast decreases. A 25% drop in submit work ends that delay.
const BURST: u32 = 45;
const REST: u32 = 45;
const REST_MOST: u32 = 90;
const LIGHTER_MILLI: u32 = 250;

// Detect a switch to a menu by comparing twelve consecutive arrivals
// with the lower tenth of earlier arrival times.
const QUICK_FRAMES: usize = 12;
const READY_IN: usize = 10;

const MOST_US: u32 = 50_000;
const HITCH_US: u64 = 250_000;
const LATE_US: u64 = 1_000;

/// What the flip should do now: hold for a while, or release and how late.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    /// Hold the flip for this many more microseconds.
    Hold(u64),
    /// The interval has passed: release now, this many microseconds late.
    Late(u64),
}

/// The pacing decision as a pure function of the time since the previous
/// release and the current interval. A late frame gives no catch-up credit.
pub(crate) fn decide(since_us: u64, interval_us: u32) -> Action {
    let interval = u64::from(interval_us);
    if since_us < interval {
        Action::Hold(interval - since_us)
    } else {
        Action::Late(since_us - interval)
    }
}

/// Return the remaining wait and lateness in microseconds.
fn due(since_us: u64, interval_us: u32) -> (u64, u64) {
    match decide(since_us, interval_us) {
        Action::Hold(hold) => (hold, 0),
        Action::Late(late) => (0, late),
    }
}

/// Copy the bounded window onto the stack so selection leaves its time
/// order intact. The largest window is NATURAL (90 samples).
fn ranked(samples: &[u32], index: usize) -> u32 {
    let mut scratch = [0; NATURAL];
    let window = &mut scratch[..samples.len()];
    window.copy_from_slice(samples);
    *window.select_nth_unstable(index).1
}

/// Leave the title in control until the median gap exceeds its interval
/// by 6%. Bound the mean by 120% of the median to limit the influence of
/// a few slow frames on the initial target.
fn engage(gaps: &[u32], title_us: u32) -> Option<u32> {
    if gaps.is_empty() {
        return None;
    }
    let median = f64::from(ranked(gaps, gaps.len() / 2));
    if median <= f64::from(title_us) * 1.06 {
        return None;
    }
    let mean = gaps.iter().map(|&us| f64::from(us)).sum::<f64>() / gaps.len() as f64;
    Some(((mean.min(median * 1.2) * (1.0 + f64::from(SPREAD_PERCENT) / 100.0)) as u32).min(MOST_US))
}

/// Use the larger of one step and the measured producer interval with slack.
fn rise(now: u32, starved: Option<u32>) -> u32 {
    let stepped = f64::from(now) * (1.0 + f64::from(MARGIN_MILLI) / 1000.0);
    let kept = starved.map_or(0.0, |us| f64::from(us) * (1.0 + f64::from(OVER_MILLI) / 1000.0));
    (stepped.max(kept) as u32).min(MOST_US)
}

/// Median spacing of consecutive slow arrivals estimates producer throughput.
fn chain_keeps(came: &[u32]) -> Option<u32> {
    Some(ranked(came, came.len().checked_sub(1)? / 2))
}

/// Decrease the interval by `parts` per million.
fn fall(now: u32, parts: u32) -> u32 {
    (f64::from(now) * (1.0 - f64::from(parts) / 1e6)) as u32
}

/// Increase the rate of fall after a stretch of on-time frames.
fn even_quickened(parts: u32, quiet: u32) -> u32 {
    parts.saturating_mul(1 + quiet / QUICKEN).min(FAR_PARTS)
}

/// Estimate the submit thread's own work on a frame already waiting for it.
fn usual_time(natural: &[u32]) -> Option<u32> {
    Some(ranked(&natural[natural.len().checked_sub(WINDOW)?..], USUAL))
}

/// Follow decreases immediately. Limit increases to 0.3% per frame so a
/// temporary lack of ready frames cannot distort the baseline too quickly.
fn usual_next(was: u32, usual: u32) -> u32 {
    if was == 0 {
        usual
    } else {
        usual.min(was + (was * 3 / 1000).max(1))
    }
}

/// Count arrivals exceeding the baseline by at least 25% and 3 ms.
/// Also report whether the latest arrival crossed that threshold.
fn after_usual(natural: &[u32], usual: u32) -> (usize, bool) {
    let after = usual + (usual / 4).max(3_000);
    let window = &natural[natural.len().saturating_sub(WINDOW)..];
    (
        window.iter().filter(|&&us| us > after).count(),
        window.last().is_some_and(|&us| us > after),
    )
}

/// Release when all twelve recent frames took less than half the time
/// of even the quicker frames in the previous scene.
fn let_go(natural: &[u32]) -> bool {
    if natural.len() < QUICK_FRAMES * 3 {
        return false;
    }
    let (before, last) = natural.split_at(natural.len() - QUICK_FRAMES);
    let slowest = last.iter().copied().max().unwrap_or(0);
    f64::from(slowest) < f64::from(ranked(before, before.len() / READY_IN)) * 0.5
}

/// Hand control back to the title within 2% of its interval.
fn holds(interval_us: u32, title_us: u32) -> bool {
    f64::from(interval_us) > f64::from(title_us) * 1.02
}

pub(crate) struct Pacer {
    /// Current adaptive interval in microseconds, or zero while learning.
    interval_us: u32,
    /// Scheduled release for small overshoots, actual release otherwise.
    anchor: Option<Instant>,
    target: Option<Instant>,
    /// Actual releases and gaps between them, in microseconds.
    went: Option<Instant>,
    gaps: VecDeque<u32>,
    /// Microseconds from the previous release anchor to each arrival.
    natural: VecDeque<u32>,
    /// Arrivals and gaps between them, in microseconds.
    came: Option<Instant>,
    between: VecDeque<u32>,
    /// Consecutive arrivals slower than the usual submit work.
    run: u32,
    recent: VecDeque<bool>,
    since_look: u32,
    /// Late arrivals since the last rise or clean window.
    lates: u32,
    since_rise: u32,
    quiet: u32,
    since_spike: u32,
    /// Estimated lower bound at the last rise, used to detect repeat visits.
    known_us: u32,
    /// Baseline submit work now and at the last rise.
    usual_us: u32,
    edge_usual_us: u32,
    /// Minimum frames after a rise before fast decreases resume.
    wait: u32,
    // Summarize the controller's choices separately from measured frame waits.
    logged: Option<Instant>,
    frames: u32,
    held_frames: u32,
    late_frames: u32,
}

impl Default for Pacer {
    fn default() -> Self {
        Self {
            interval_us: 0,
            anchor: None,
            target: None,
            went: None,
            gaps: VecDeque::with_capacity(GAPS),
            natural: VecDeque::with_capacity(NATURAL),
            came: None,
            between: VecDeque::with_capacity(RUN as usize),
            run: 0,
            recent: VecDeque::with_capacity(RECENT),
            since_look: 0,
            lates: 0,
            since_rise: u32::MAX,
            quiet: 0,
            since_spike: u32::MAX,
            known_us: 0,
            usual_us: 0,
            edge_usual_us: 0,
            wait: REST,
            logged: None,
            frames: 0,
            held_frames: 0,
            late_frames: 0,
        }
    }
}

impl Pacer {
    pub(crate) fn holding(&self) -> bool {
        self.interval_us != 0
    }

    /// Resume learning from unheld releases.
    fn stop(&mut self) {
        self.interval_us = 0;
        self.gaps.clear();
        self.recent.clear();
        self.run = 0;
        self.since_look = 0;
    }

    fn reset_adaptation(&mut self) {
        self.lates = 0;
        self.quiet = 0;
        self.since_rise = u32::MAX;
        self.known_us = 0;
        self.usual_us = 0;
        self.edge_usual_us = 0;
        self.wait = REST;
    }

    /// Periodically check whether the title still keeps its own cap.
    fn unheld(&mut self, title_us: u32) {
        self.since_look = self.since_look.saturating_add(1);
        if self.since_look < LOOK || self.gaps.len() < GAPS {
            return;
        }
        self.since_look = 0;
        if let Some(interval) = engage(self.gaps.make_contiguous(), title_us)
            && holds(interval, title_us)
        {
            self.interval_us = interval;
            // Estimate submit work afresh once the producer has some slack.
            self.natural.clear();
            self.recent.clear();
            self.reset_adaptation();
            tracing::debug!(interval_us = interval, "frame pacer: the title's frames are held");
        }
    }

    /// Update the target using this arrival. Return false when holding stops.
    fn held(&mut self, late_us: u64, title_us: u32) -> bool {
        if let_go(self.natural.make_contiguous()) {
            let keep = self.natural.len() - QUICK_FRAMES;
            self.natural.drain(..keep);
            tracing::debug!(
                was_us = self.interval_us,
                "frame pacer: the frames are much quicker, let go at once"
            );
            self.stop();
            return false;
        }
        self.since_spike = self.since_spike.saturating_add(1);
        let spike = late_us * 1_000 > u64::from(self.interval_us) * u64::from(SPIKE_MILLI);
        let alone = spike && self.since_spike > SPIKE_APART;
        if spike {
            self.since_spike = 0;
        }
        let late = late_us > LATE_US && !alone;
        self.quiet = if late { 0 } else { self.quiet.saturating_add(1) };
        if self.recent.len() == RECENT {
            self.recent.pop_front();
        }
        self.recent.push_back(late);
        self.since_rise = self.since_rise.saturating_add(1);
        let lates = self.recent.iter().filter(|&&l| l).count();
        let natural = self.natural.make_contiguous();
        let usual = usual_time(natural).map(|usual| usual_next(self.usual_us, usual));
        self.usual_us = usual.unwrap_or(0);
        let (afters, after) = usual.map_or((0, false), |usual| after_usual(natural, usual));
        self.run = if after { self.run.saturating_add(1) } else { 0 };
        // Estimate production time from consecutive slow arrivals. Skip
        // the first gap because the preceding frame was ready early.
        let keeps = (self.run >= RUN && self.between.len() == RUN as usize)
            .then(|| chain_keeps(&self.between.make_contiguous()[1..]))
            .flatten();
        let behind = if lates > 0 { BEHIND_LATE_MILLI } else { BEHIND_MILLI };
        if let Some(keeps) = keeps
            .filter(|&us| f64::from(us) > f64::from(self.interval_us) * (1.0 + f64::from(behind) / 1000.0))
        {
            // Limit speculative rises until missed deadlines confirm the slowdown.
            let most =
                (f64::from(self.interval_us) * (1.0 + f64::from(BEHIND_MOST_MILLI) / 1000.0)) as u32;
            self.rose(rise(keeps, None).min(most));
            return true;
        }
        if late {
            self.lates += 1;
            // Require three misses both in the recent window and since the last rise.
            if lates < LATES || self.lates < LATES as u32 {
                return true;
            }
            // The fourth shortest gap of ten discounts hitches.
            let starved = (lates >= STARVED && self.gaps.len() >= STARVED_GAPS).then(|| {
                let first = self.gaps.len() - STARVED_GAPS;
                ranked(&self.gaps.make_contiguous()[first..], 3)
            });
            self.rose(rise(self.interval_us, starved));
            return true;
        }
        if lates > FALL_LATES {
            return true;
        }
        if lates == 0 {
            self.lates = 0;
        }
        let Some(usual) = usual else { return true };
        if f64::from(usual) < f64::from(self.edge_usual_us) * (1.0 - f64::from(LIGHTER_MILLI) / 1000.0) {
            // A lighter scene invalidates the old lower bound.
            self.known_us = 0;
            self.edge_usual_us = 0;
            self.wait = REST;
            self.since_rise = u32::MAX;
        }
        // Few slow arrivals indicate spare capacity. After a recent rise,
        // ease back down to avoid oscillating around the same limit.
        let parts = if afters <= FAR && self.since_rise >= self.wait {
            FAST
        } else if afters <= FAR {
            FAR_PARTS
        } else if afters <= NEAR {
            even_quickened(NEAR_PARTS, self.quiet)
        } else {
            even_quickened(SLOW, self.quiet)
        };
        self.interval_us = fall(self.interval_us, parts);
        if !holds(self.interval_us, title_us) {
            self.stop();
            return false;
        }
        true
    }

    /// Remember the lower bound implied by the new target.
    fn rose(&mut self, to: u32) {
        let to = to.max(self.interval_us);
        let least = (f64::from(to) / (1.0 + f64::from(MARGIN_MILLI) / 1000.0)) as u32;
        // A return to the same lower bound delays the next fast decrease.
        // Group consecutive rises so only distinct visits double the delay.
        if self.since_rise > BURST {
            let near =
                self.known_us != 0 && (0.8..1.05).contains(&(f64::from(least) / f64::from(self.known_us)));
            self.wait = if near { (self.wait * 2).min(REST_MOST) } else { REST };
        }
        tracing::debug!(
            interval_us = to,
            was_us = self.interval_us,
            least_us = least,
            "frame pacer: the chain fell behind, the interval rose"
        );
        self.interval_us = to;
        self.edge_usual_us = self.usual_us;
        self.known_us = least;
        self.lates = 0;
        self.run = 0;
        self.since_rise = 0;
    }

    fn report(&mut self, now: Instant, title_us: u32) {
        let logged = self.logged.get_or_insert(now);
        if now.saturating_duration_since(*logged) >= Duration::from_secs(5) {
            tracing::info!(
                title_us,
                interval_us = self.interval_us,
                frames = self.frames,
                held = self.held_frames,
                late = self.late_frames,
                "frame pacer: blocking flips"
            );
            *logged = now;
            self.frames = 0;
            self.held_frames = 0;
            self.late_frames = 0;
        }
        self.frames += 1;
    }

    /// Sample one successful blocking flip. Return the requested time to
    /// hold it from arrival, before the clock applies the caller's limit.
    pub(crate) fn arrived(&mut self, now: Instant, title_us: u32) -> Option<Duration> {
        self.report(now, title_us);
        self.target = None;
        let anchor = self.anchor?;
        let since = now.saturating_duration_since(anchor).as_micros() as u64;
        if since > HITCH_US {
            // A loading gap ends the scene even while learning. Forget both
            // clocks so release anchors the next full window of fresh gaps.
            self.stop();
            self.anchor = None;
            self.went = None;
            self.came = None;
            self.natural.clear();
            self.between.clear();
            self.since_spike = u32::MAX;
            self.reset_adaptation();
            return None;
        }
        let between = self
            .came
            .replace(now)
            .map(|came| now.saturating_duration_since(came).as_micros() as u64);
        if self.natural.len() == NATURAL {
            self.natural.pop_front();
        }
        self.natural.push_back(since as u32);
        if self.between.len() == RUN as usize {
            self.between.pop_front();
        }
        self.between.push_back(between.unwrap_or(since).min(HITCH_US) as u32);
        if !holds(self.interval_us, title_us) {
            self.unheld(title_us);
            // A new target first applies to the next frame.
            return None;
        }
        if !self.held(due(since, self.interval_us).1, title_us) {
            return None;
        }
        let interval = self.interval_us;
        if !holds(interval, title_us) {
            return None;
        }
        let (hold, late) = due(since, interval);
        if hold > 0 {
            self.held_frames += 1;
            let target = anchor.checked_add(Duration::from_micros(u64::from(interval)))?;
            self.target = Some(target);
            return Some(target.saturating_duration_since(now));
        } else if late > LATE_US {
            self.late_frames += 1;
        }
        Some(Duration::ZERO)
    }

    /// Anchor to the actual release after a hitch or a truncated wait.
    pub(crate) fn released(&mut self, now: Instant) {
        if let Some(went) = self.went.replace(now) {
            let gap = now.saturating_duration_since(went).as_micros() as u64;
            if gap <= HITCH_US {
                if self.gaps.len() == GAPS {
                    self.gaps.pop_front();
                }
                self.gaps.push_back(gap as u32);
            }
        }
        self.anchor = Some(match self.target.take() {
            Some(target) if now >= target && now - target < Duration::from_millis(2) => target,
            _ => now,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pacing_defaults_off_unless_explicitly_enabled() {
        assert!(!parse(None));
        for text in ["", "off", "Off", "0", "false", "no", "invalid"] {
            assert!(!parse(Some(text)), "{text}");
        }
        for text in ["on", " ON ", "1", "true", "TrUe", "yes"] {
            assert!(parse(Some(text)), "{text}");
        }
    }

    /// The pacing decision is a pure function of the time since the previous
    /// release and the current interval: hold for the rest of the interval,
    /// or release now and report how late the frame is. No catch-up credit.
    #[test]
    fn the_decision_holds_to_the_interval_and_reports_lateness() {
        assert_eq!(decide(30_000, 33_000), Action::Hold(3_000));
        assert_eq!(decide(33_000, 33_000), Action::Late(0));
        assert_eq!(decide(45_000, 33_000), Action::Late(12_000));
        // The frame after a late one counts from when the late one went: one
        // that comes 21 ms later is still held 12 ms.
        assert_eq!(decide(21_000, 33_000), Action::Hold(12_000));
        // An interval of zero holds nothing.
        assert_eq!(decide(0, 0), Action::Late(0));
    }

    fn cross_loading_gap(active: bool) {
        let mut pacer = Pacer::default();
        let mut now = Instant::now();
        let us = Duration::from_micros;
        pacer.released(now);
        // Stop just before engagement, or keep going into an active 50 ms cap.
        for _ in 0..GAPS + if active { 6 } else { 0 } {
            now += us(60_000);
            pacer.arrived(now, 16_667);
            pacer.released(now);
        }
        assert_eq!(pacer.gaps.len(), GAPS);
        assert_eq!(pacer.interval_us, if active { MOST_US } else { 0 });
        assert_eq!(pacer.holding(), active);
        now += us(HITCH_US + 1);
        assert_eq!(pacer.arrived(now, 16_667), None);
        assert_eq!((pacer.interval_us, pacer.since_look, pacer.run), (0, 0, 0));
        assert!(!pacer.holding());
        assert!(pacer.natural.is_empty() && pacer.between.is_empty() && pacer.recent.is_empty());
        assert_eq!((pacer.lates, pacer.known_us, pacer.usual_us), (0, 0, 0));
        now += us(500);
        pacer.released(now);
        assert_eq!(pacer.anchor, Some(now));
        assert!(pacer.gaps.is_empty());

        for _ in 0..GAPS {
            now += us(20_000);
            assert_eq!(pacer.arrived(now, 16_667), None);
            assert_eq!(pacer.interval_us, 0);
            pacer.released(now);
        }
        now += us(20_000);
        assert_eq!(pacer.arrived(now, 16_667), None);
        assert_eq!(pacer.interval_us, 20_600);
        pacer.released(now);
        assert_eq!(pacer.arrived(now + us(20_000), 16_667), Some(us(600)));
    }

    #[test]
    fn loading_gap_releases_active_hold_and_relearns() {
        cross_loading_gap(true);
    }

    #[test]
    fn loading_gap_cannot_engage_from_stale_learning_samples() {
        cross_loading_gap(false);
    }

    #[test]
    fn small_overshoots_keep_phase_but_truncation_and_long_delays_reanchor() {
        let start = Instant::now();
        let us = Duration::from_micros;
        for (actual, anchor) in [(17_000, 17_000), (24_100, 24_000), (26_000, 26_000)] {
            let mut pacer = Pacer {
                interval_us: 24_000,
                anchor: Some(start),
                ..Pacer::default()
            };
            let now = start + us(2_000) + Duration::from_nanos(500);
            assert_eq!(now + pacer.arrived(now, 16_667).unwrap(), start + us(24_000));
            pacer.released(start + us(actual));
            assert_eq!(pacer.anchor, Some(start + us(anchor)));
            assert_eq!(pacer.went, Some(start + us(actual)));
            assert_eq!(pacer.arrived(start + us(anchor + 18_000), 16_667), Some(us(6_000)));
        }
    }

    #[test]
    fn holding_starts_only_where_the_titles_own_wait_does_not_pace() {
        // An unpaced chain at the title's 16.7 ms: late frames and the queued
        // ones behind them, mean 31 ms. Held at the mean and 3%, not at the
        // 45 ms of its slow end.
        let swing: Vec<u32> = (0..30).map(|i| [45_000, 17_000, 31_000][i % 3]).collect();
        assert_eq!(engage(&swing, 16_667), Some(31_930));
        // A menu at 60 and a cutscene at 30: the title's own wait paces them.
        assert_eq!(engage(&[16_700; 30], 16_667), None);
        assert_eq!(engage(&[33_400; 30], 33_333), None);
        // A loading screen: frames on the title's interval and a few slow ones.
        let mut load = vec![16_700; 24];
        load.extend([200_000; 6]);
        assert_eq!(engage(&load, 16_667), None);
        // Mostly slow frames with a few very slow ones: no more than a fifth
        // over the median.
        let mut uneven = vec![30_000; 24];
        uneven.extend([200_000; 6]);
        assert_eq!(engage(&uneven, 16_667), Some(37_080));
        // Never slower than 20 frames a second; nothing from no frames.
        assert_eq!(engage(&[90_000; 30], 16_667), Some(50_000));
        assert_eq!(engage(&[], 16_667), None);
    }

    #[test]
    fn the_interval_rises_a_step_or_to_what_the_chain_keeps_and_falls_every_frame() {
        // Late frames: the margin over the interval.
        assert_eq!(rise(32_000, None), 32_640);
        // Half the frames late (the scene got heavier): a little over what the
        // chain keeps, if that is more.
        assert_eq!(rise(32_000, Some(40_000)), 40_400);
        assert_eq!(rise(32_000, Some(29_000)), 32_640);
        assert_eq!(rise(49_500, Some(60_000)), 50_000);
        // A frame on time: down a hundredth where the scene is far lighter,
        // less where it is not.
        assert_eq!(fall(32_000, FAST), 31_680);
        assert_eq!(fall(32_000, NEAR_PARTS), 31_961);
        assert_eq!(fall(32_000, SLOW), 31_984);
        // The lesser rates grow while no frame is late, up to the one after a rise.
        assert_eq!(
            [0, 14, 15, 45].map(|quiet| even_quickened(SLOW, quiet)),
            [500, 500, 1_000, 2_000]
        );
        assert_eq!(
            [0, 15, 1_000].map(|quiet| even_quickened(NEAR_PARTS, quiet)),
            [1_200, 2_400, 4_000]
        );
        // 45 ms to 25 in two seconds of frames.
        assert!((0..59).fold(45_000, |us, _| fall(us, FAST)) < 25_000);
    }

    #[test]
    fn frames_after_their_usual_time_are_told_from_the_rest() {
        // Too few frames to tell.
        assert_eq!(usual_time(&[16_000; 23]), None);
        // A chain with slack: the submit thread's own time, a little uneven.
        let mut natural: Vec<u32> = (0..24).map(|i| 16_000 + [0, 900, 0, 1_800][i % 4]).collect();
        assert_eq!(usual_time(&natural), Some(16_000));
        assert_eq!(after_usual(&natural, 16_000), (0, false));
        // One frame the chain had not ready (it came when it was made), then
        // two more: a quarter over the usual.
        natural.push(27_000);
        assert_eq!(after_usual(&natural, 16_000), (1, true));
        natural.extend([20_100, 16_500]);
        assert_eq!(
            (usual_time(&natural), after_usual(&natural, 16_000)),
            (Some(16_000), (2, false))
        );
        // Short own times: 3 ms over at least.
        assert_eq!(after_usual(&[6_000, 8_900], 6_000), (0, false));
        assert_eq!(after_usual(&[6_000, 9_100], 6_000), (1, true));
        // A chain held at just what it keeps: every frame ready late, all
        // about as late. Their usual time is theirs; the one they are told by
        // comes down to a window's at once and goes up to it slowly.
        assert_eq!(usual_time(&[26_000; 24]), Some(26_000));
        assert_eq!(usual_next(0, 26_000), 26_000);
        assert_eq!(usual_next(16_000, 26_000), 16_048);
        assert_eq!(usual_next(16_000, 12_000), 12_000);
        assert_eq!(after_usual(&[26_000; 24], 16_048), (24, true));
        // 100 frames of it (three seconds): a third up. A scene with more for
        // the submit thread to do is known for one in that time.
        assert!((21_400..21_700).contains(&(0..100).fold(16_000, |us, _| usual_next(us, 26_000))));
    }

    #[test]
    fn no_credit_is_given_and_the_titles_own_wait_is_left_alone() {
        // On time: held for the rest of the interval. Late: not held, and late by the rest.
        assert_eq!(due(30_000, 33_000), (3_000, 0));
        assert_eq!(due(33_000, 33_000), (0, 0));
        assert_eq!(due(45_000, 33_000), (0, 12_000));
        // The title's own interval binds (a menu at 60, a cutscene at 30): nothing held.
        assert!(!holds(0, 16_667));
        assert!(!holds(16_900, 16_667));
        assert!(!holds(31_000, 33_333));
        assert!(holds(33_800, 16_667));
    }

    #[test]
    fn held_frames_are_let_go_when_they_come_much_quicker() {
        // The world's frames come to the wait after 16 ms; a menu's after 2.
        let mut natural = vec![16_000; 60];
        assert!(!let_go(&natural));
        natural.extend([2_000; 11]);
        assert!(!let_go(&natural));
        natural.push(2_500);
        assert!(let_go(&natural));
        // One of the world's among them, or too few frames to tell: held.
        natural.push(15_000);
        assert!(!let_go(&natural));
        assert!(!let_go(&[2_000; 20]));
        // The world's own swing (13 to 45 ms about a median of 25) is not that.
        let swing: Vec<u32> = (0..90).map(|i| [25_000, 13_000, 45_000, 26_000, 24_000][i % 5]).collect();
        assert!(!let_go(&swing));
        // Near what the chain keeps most frames come as it makes them, and a
        // lighter scene's as the submit thread works: no menu. A menu's after
        // that are.
        let mut near = vec![36_000; 66];
        near.extend([16_000; 12]);
        near.extend([13_000; 12]);
        assert!(!let_go(&near));
        near.extend([2_500; 12]);
        assert!(let_go(&near[12..]));
    }
}
