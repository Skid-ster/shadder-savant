//! Frame pacing: the title sets a frame interval and waits for each frame
//! to begin. Ours is a clock started by the first interval set, ticking
//! once per interval; the token is the frame number. Each event kind
//! (origin, vblank, flip) happens once per tick, so two waits for the same
//! kind never end on the same tick: the title polls the origin
//! with "token on time-out" (starting its next frame at once) and is paced
//! by a blocking wait for the flip before each present.
//!
//! shortcut: event offsets are ignored (every event is at the tick); tie
//! the clock to presentation if a title paces by them.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::frame_pace;
use crate::object::{HRESULT, S_FALSE, S_OK, This};

/// What a wait returns when its time is up first.
const TIMEOUT: HRESULT = S_FALSE;
/// The frame-origin event: the one that starts frames and makes tokens.
const ORIGIN: u32 = 0;
/// The blocking flip before Present: the only event the adaptive pacer
/// (`LARP_FRAME_PACING`) feeds on (origin, vblank and flip are kinds 0, 1, 2).
const FLIP: u32 = 2;
/// Make the frame's token even if the wait times out (the title starts the
/// frame early).
const TOKEN_ON_TIMEOUT: u32 = 2;
const SIXTIETH: Duration = Duration::from_micros(16_667);
/// Final spin-wait margin before a frame-wait deadline (`1.5 ms`), absorbing
/// Windows `sleep()` timer overshoot (~0.5–1.5 ms) for smooth 30/40/60 FPS cap
/// frame pacing.
const SPIN_MARGIN: Duration = Duration::from_micros(1500);

/// Splits a wait duration into `(coarse_sleep, spin_tail)`: sleeps up to
/// [`SPIN_MARGIN`] before the deadline and spins the remaining tail.
fn sleep_spin_split(wait: Duration) -> (Duration, Duration) {
    if wait.is_zero() {
        return (Duration::ZERO, Duration::ZERO);
    }
    if wait > SPIN_MARGIN {
        (wait - SPIN_MARGIN, SPIN_MARGIN)
    } else {
        (Duration::ZERO, wait)
    }
}

/// Hybrid sleep + `SPIN_MARGIN` spin tail wait; returns immediately when
/// `wait` is zero.
fn sleep_then_spin(wait: Duration) {
    if wait.is_zero() {
        return;
    }
    let Some(deadline) = Instant::now().checked_add(wait) else {
        return;
    };
    let (coarse, _) = sleep_spin_split(wait);
    if !coarse.is_zero() {
        std::thread::sleep(coarse);
    }
    while Instant::now() < deadline {
        std::hint::spin_loop();
    }
}

struct Clock {
    start: Instant,
    interval: Duration,
    /// The tick number at `start` (ticks go on across interval changes).
    first: u64,
}

static CLOCK: Mutex<Option<Clock>> = Mutex::new(None);
static FRAME: AtomicU64 = AtomicU64::new(0);
static LAST_BEGIN: Mutex<Option<Instant>> = Mutex::new(None);
/// The adaptive flip pacer, touched only by a blocking flip's wait.
static PACER: Mutex<Option<frame_pace::Pacer>> = Mutex::new(None);

/// Target total FPS ceiling (including generated frames) when frame generation
/// is active (`LARP_FG_FPS_CAP`, e.g. `30`, `40`, `60`; `0` or unset = off).
fn fg_fps_cap() -> u32 {
    static CAP: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| {
        let cap = std::env::var("LARP_FG_FPS_CAP")
            .ok()
            .and_then(|v| {
                let s = v.trim();
                if s.is_empty() || s.eq_ignore_ascii_case("off") || s == "0" {
                    None
                } else {
                    s.parse::<u32>().ok()
                }
            })
            .unwrap_or(0);
        if cap > 0 {
            tracing::info!(
                fg_fps_cap = cap,
                "frame generation output FPS cap: {cap} fps (LARP_FG_FPS_CAP)"
            );
        }
        cap
    })
}

fn fg_native_interval(base: Duration, fg_cap: u32, generated_each: u32) -> Duration {
    if fg_cap == 0 || generated_each == 0 {
        return base;
    }
    let total_mult = u64::from(generated_each) + 1;
    let ns = (1_000_000_000u64.saturating_mul(total_mult)) / u64::from(fg_cap);
    base.max(Duration::from_nanos(ns))
}

fn active_generated_each() -> u32 {
    let dlss_fsr = crate::dlssfg::generated_each();
    if dlss_fsr > 0 {
        return dlss_fsr;
    }
    crate::xefg::status().map_or(0, |(_, shown)| shown.saturating_sub(1))
}

pub(crate) fn effective_interval() -> Duration {
    fg_native_interval(clock_interval(), fg_fps_cap(), active_generated_each())
}
/// Live `frame_rate` override from F10 (`larp_hle::settings::asking`, issue #219):
/// `(interval_us, until_frame)`. When the title commits a live `frame_rate` change,
/// its `frame_settings_apply_display_q` reads the previous value and calls
/// `SetFrameIntervalX` with the stale interval right before committing the new
/// block. Applying the new interval immediately and correcting any stale
/// `SetFrameIntervalX` during that commit window eliminates the 1-change lag.
static LIVE_OVERRIDE_US: AtomicU64 = AtomicU64::new(0);
static LIVE_OVERRIDE_UNTIL: AtomicU64 = AtomicU64::new(0);

/// Applies a live `frame_rate` cap from the layer's F10 settings menu immediately
/// and shields the clock against the title's stale `SetFrameIntervalX` calls
/// emitted during the same settings commit (#219).
pub fn apply_live_fps(fps: Option<u32>) {
    let Some(fps) = fps.filter(|&f| f > 0) else {
        LIVE_OVERRIDE_US.store(0, Ordering::Relaxed);
        LIVE_OVERRIDE_UNTIL.store(0, Ordering::Relaxed);
        return;
    };
    let us = (1_000_000u64 + u64::from(fps) / 2) / u64::from(fps);
    let until = FRAME.load(Ordering::Relaxed).saturating_add(4);
    LIVE_OVERRIDE_US.store(us, Ordering::Relaxed);
    LIVE_OVERRIDE_UNTIL.store(until, Ordering::Release);
    let interval = Duration::from_micros(us);
    tracing::info!(fps, ?interval, "frame interval: applied live frame_rate setting");
    set_clock_interval(interval);
}

fn set_clock_interval(interval: Duration) {
    // A new interval starts from now, after the last tick handed out.
    let first = LAST
        .iter()
        .map(|t| t.load(Ordering::Relaxed))
        .max()
        .unwrap_or(0);
    *clock() = Some(Clock {
        start: Instant::now(),
        interval,
        first,
    });
}

fn effective_interval_us(asked_us: u32) -> Duration {
    let override_us = LIVE_OVERRIDE_US.load(Ordering::Relaxed);
    if override_us != 0 && FRAME.load(Ordering::Relaxed) <= LIVE_OVERRIDE_UNTIL.load(Ordering::Acquire) {
        return Duration::from_micros(override_us);
    }
    if override_us != 0 {
        LIVE_OVERRIDE_US.store(0, Ordering::Relaxed);
    }
    match asked_us {
        0 => SIXTIETH,
        us => Duration::from_micros(u64::from(us)),
    }
}

fn clock() -> std::sync::MutexGuard<'static, Option<Clock>> {
    CLOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Device method: a frame every `length` microseconds. The period is how
/// many intervals a frame may take to reach the display (pipeline depth),
/// not part of the rate.
pub(crate) extern "system" fn set_interval(
    _: This,
    _output: This,
    length: u32,
    _period: u32,
    _flags: u32,
) -> HRESULT {
    let interval = effective_interval_us(length);
    tracing::info!(?interval, asked_us = length, "frame interval: asked by the title");
    set_clock_interval(interval);
    S_OK
}

/// The clock's interval now (a sixtieth before the title set one).
fn clock_interval() -> Duration {
    clock().as_ref().map_or(SIXTIETH, |c| c.interval)
}

/// Device method: events are scheduled at every tick.
pub(crate) extern "system" fn schedule(
    _: This,
    _kind: u32,
    _offset: u32,
    _list: *const u8,
    _flags: u32,
) -> HRESULT {
    S_OK
}

/// Frames begun so far (frame waits that ended).
pub fn current() -> u64 {
    FRAME.load(Ordering::Relaxed)
}

/// Per event kind (origin, vblank, flip and later kinds): the last tick a
/// wait for it ended on.
static LAST: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

fn last(kind: u32) -> &'static AtomicU64 {
    &LAST[(kind as usize).min(LAST.len() - 1)]
}

/// The next tick after now and after the last one a wait for `kind` ended
/// on (an event happens once per tick: a wait woken a little early must not
/// let the next one end on the same tick), and how long until it.
fn next_tick(kind: u32) -> (u64, Duration) {
    let mut clock = clock();
    let c = clock.get_or_insert_with(|| Clock {
        start: Instant::now(),
        interval: SIXTIETH,
        first: 0,
    });
    let elapsed = c.start.elapsed().as_nanos();
    let interval = c.interval.as_nanos().max(1);
    let tick =
        (c.first + (elapsed / interval + 1) as u64).max(last(kind).load(Ordering::Relaxed) + 1);
    let at = u128::from(tick - c.first) * interval;
    (
        tick,
        Duration::from_nanos(at.saturating_sub(elapsed) as u64),
    )
}

/// Consult the adaptive pacer for one blocking flip. Returns the wait to
/// sleep (the pacer's hold added, never past `limit`) and the pacer guard,
/// released after a successful wait. Off, or for any other event, this is
/// the wait unchanged and `now` is never called: no clock is read.
fn pace_flip(
    kind: u32,
    now: impl FnOnce() -> Instant,
    interval: Duration,
    wait: Duration,
    limit: Duration,
) -> (Duration, Option<std::sync::MutexGuard<'static, Option<frame_pace::Pacer>>>) {
    // Only the blocking flip: not a poll (a time-out shorter than a tick),
    // and not a wait that will time out.
    if kind != FLIP || !frame_pace::enabled() || limit < interval || wait > limit {
        return (wait, None);
    }
    let Ok(mut pacer) = PACER.try_lock() else {
        return (wait, None);
    };
    let title_us = interval.as_micros().min(u128::from(u32::MAX)) as u32;
    let hold = pacer
        .get_or_insert_with(frame_pace::Pacer::default)
        .arrived(now(), title_us);
    (hold.map_or(wait, |hold| wait.max(hold.min(limit))), Some(pacer))
}

/// Device method: blocks until the next tick (or the time-out); an origin
/// wait then hands out the new frame's token. Other events keep the token
/// the title passes. Ticks are absolute (start plus whole intervals), so
/// lateness never accumulates.
pub(crate) extern "system" fn wait(
    _: This,
    kind: u32,
    timeout_ms: u32,
    _list: *const u8,
    flags: u32,
    token: *mut u64,
) -> HRESULT {
    larp_tracy::title_thread_name("title: waits for frame events");
    let _zones = crate::submitzones::enter(crate::submitzones::Place::FrameWait);
    let origin = kind == ORIGIN;
    let (mut tick, mut wait) = next_tick(kind);
    let limit = Duration::from_millis(u64::from(timeout_ms));
    let base_interval = clock_interval();
    let interval = if origin { effective_interval() } else { base_interval };
    // A poll: its time is up before the clock's next tick can come.
    let _timed = crate::framewaits::call(if limit < interval {
        crate::framewaits::Call::EventPoll
    } else {
        crate::framewaits::Call::EventWait
    });
    let fg_capped = origin && interval > base_interval && limit >= interval;
    let target = if fg_capped {
        let target = LAST_BEGIN
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map_or_else(Instant::now, |begun| begun + interval);
        wait = target.saturating_duration_since(Instant::now());
        Some(target)
    } else {
        None
    };
    // A blocking wait for an event that has happened since the last wait
    // for it ended (a frame took longer than a tick) ends at once, on the
    // tick that passed: sleeping on to the next one cost 17 ms of every
    // 730 ms frame (one run: "2.0 frame waits sleeping 16.8 ms"). Polls (a
    // time-out shorter than a tick) answer as before.
    if !fg_capped
        && limit >= wait
        && tick > last(kind).load(Ordering::Relaxed) + 1
    {
        tick -= 1;
        wait = Duration::ZERO;
    }
    // The adaptive pacer (LARP_FRAME_PACING, default off) may hold a
    // blocking flip for part of the rest of its interval, never past the
    // caller's limit. Off, this changes nothing and reads no clock.
    let (held, mut pace) = pace_flip(kind, Instant::now, interval, wait, limit);
    wait = held;
    let wait_us = wait.min(limit).as_micros() as u64;
    crate::framewaits::slept(wait_us);
    crate::host::note_hitch_us(crate::host::HITCH_FRAME_WAIT, wait_us);
    let hr = if wait > limit {
        sleep_then_spin(limit);
        TIMEOUT
    } else {
        sleep_then_spin(wait);
        if let Some(mut pacer) = pace.take() {
            if let Some(pacer) = pacer.as_mut() {
                pacer.released(Instant::now());
            }
        }
        last(kind).fetch_max(tick, Ordering::Relaxed);
        if let Some(target) = target {
            let now = Instant::now();
            let chosen = if now.saturating_duration_since(target) < Duration::from_millis(2) {
                target
            } else {
                now
            };
            *LAST_BEGIN.lock().unwrap_or_else(|e| e.into_inner()) = Some(chosen);
        }
        S_OK
    };
    #[cfg(feature = "diagnostics")]
    {
        use crate::copystat::{C, add};
        add(C::PaceWaits, 1);
        add(C::PaceUs, wait.min(limit).as_micros() as u64);
    }
    // A frame begun on a time-out takes no tick: its flip still does.
    if origin && (hr == S_OK || flags & TOKEN_ON_TIMEOUT != 0) {
        // Tokens count frames (consecutive), not ticks.
        let frame = FRAME.fetch_add(1, Ordering::Relaxed) + 1;
        // The title's frame as it begins one: the origin event's new token.
        larp_tracy::frame_mark_named!("title frame (origin event)");
        crate::host::tick();
        crate::cardmem::pressure_tick(frame);
        crate::stall::start();
        crate::reflex::submit_begin();
        if !token.is_null() {
            // SAFETY: checked non-null; the title passes its token.
            unsafe { token.write(frame) };
        }
    }
    #[cfg(feature = "diagnostics")]
    tracing::trace!(
        kind,
        timeout_ms,
        flags,
        hr,
        tick,
        wait_us = wait.as_micros() as u64,
        frame = current(),
        "frame wait: returned"
    );
    hr
}

/// Device method: no statistics are kept, so none are returned.
pub(crate) extern "system" fn statistics(
    _: This,
    _token: u64,
    _kinds: u32,
    count: *mut u32,
    _out: *mut u8,
) -> HRESULT {
    if !count.is_null() {
        // SAFETY: checked non-null.
        unsafe { count.write(0) };
    }
    S_OK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_spin_split_keeps_zero_overhead_and_caps_spin_tail_at_1500us() {
        assert_eq!(sleep_spin_split(Duration::ZERO), (Duration::ZERO, Duration::ZERO));
        assert_eq!(
            sleep_spin_split(Duration::from_micros(500)),
            (Duration::ZERO, Duration::from_micros(500))
        );
        assert_eq!(
            sleep_spin_split(Duration::from_micros(1500)),
            (Duration::ZERO, Duration::from_micros(1500))
        );
        assert_eq!(
            sleep_spin_split(Duration::from_micros(1501)),
            (Duration::from_micros(1), Duration::from_micros(1500))
        );
        assert_eq!(
            sleep_spin_split(SIXTIETH),
            (Duration::from_micros(16_667 - 1500), Duration::from_micros(1500))
        );

        let t0 = Instant::now();
        sleep_then_spin(Duration::ZERO);
        assert!(t0.elapsed() < Duration::from_millis(5));

        sleep_then_spin(Duration::MAX);
    }

    /// A blocking flip is held for the pacer's requested time, never past
    /// the caller's limit, and only the flip is paced.
    #[test]
    fn the_flip_wait_is_held_by_the_pacer_within_its_limit() {
        frame_pace::set(true);
        // Teach the pacer from releases 60 ms apart at a 60 Hz title
        // interval: it engages at its 50 ms floor (frame_pace's own tests
        // drive the same sequence).
        let mut now = Instant::now();
        {
            let mut pacer = PACER.lock().unwrap_or_else(|e| e.into_inner());
            let p = pacer.get_or_insert_with(Default::default);
            p.released(now);
            for _ in 0..36 {
                now += Duration::from_micros(60_000);
                p.arrived(now, 16_667);
                p.released(now);
            }
            assert!(p.holding());
        }
        // The next flip arrives 20 ms after that release: the pacer asks for
        // the remaining 30 ms of its interval.
        let flip = now + Duration::from_micros(20_000);
        let wait = Duration::from_millis(5);
        let (capped, first) = pace_flip(FLIP, || flip, SIXTIETH, wait, Duration::from_millis(25));
        assert_eq!(capped, Duration::from_millis(25));
        drop(first);
        // A poll (a time-out shorter than a tick) is not paced.
        let (poll, _) = pace_flip(FLIP, || flip, SIXTIETH, wait, Duration::from_millis(10));
        assert_eq!(poll, wait);
        let (held, second) = pace_flip(FLIP, || flip, SIXTIETH, wait, Duration::from_millis(100));
        assert_eq!(held, Duration::from_micros(30_000));
        let (origin, third) = pace_flip(ORIGIN, || flip, SIXTIETH, wait, Duration::from_millis(100));
        assert_eq!(origin, wait);
        assert!(third.is_none());
        if let Some(mut pacer) = second {
            if let Some(p) = pacer.as_mut() {
                p.released(Instant::now());
            }
        }
        // Off, the flip is left exactly as it was: not even a clock read.
        frame_pace::set(false);
        let (off, none) = pace_flip(
            FLIP,
            || panic!("the pacer read the clock while off"),
            SIXTIETH,
            wait,
            Duration::from_millis(100),
        );
        assert_eq!(off, wait);
        assert!(none.is_none());
        PACER.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    #[test]
    fn live_fps_override_absorbs_stale_title_set_interval_during_commit() {
        let saved_frame = FRAME.load(Ordering::Relaxed);
        FRAME.store(100, Ordering::Relaxed);

        // Live 30 -> 60 change: stale 33.333ms from the title during commit is overridden to 16.667ms.
        apply_live_fps(Some(60));
        assert_eq!(effective_interval_us(33_333), Duration::from_micros(16_667));
        // Live 60 -> 30 change: stale 16.667ms is overridden to 33.333ms.
        apply_live_fps(Some(30));
        assert_eq!(effective_interval_us(16_667), Duration::from_micros(33_333));
        // Once the commit window passes, the title's own SetFrameIntervalX takes effect normally.
        FRAME.store(105, Ordering::Relaxed);
        assert_eq!(effective_interval_us(25_000), Duration::from_micros(25_000));

        apply_live_fps(None);
        FRAME.store(saved_frame, Ordering::Relaxed);
    }
}
