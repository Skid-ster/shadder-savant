//! Multi-vblank VSync hold.
//!
//! When a frame cap divides the display refresh (40 fps on 120 Hz), present
//! for exactly that many refreshes (`SyncInterval = k`) instead of always
//! one, so each frame is shown for a whole number of vblanks and the cap
//! follows the display clock instead of beating against it. Already queued
//! presents are drained a vblank at a time, bounded by the hold, so latency
//! does not pile up. A cap that does not divide the refresh stays at one.
//!
//! Off by default: `LARP_VBLANK_HOLD=1` turns it on.

use std::mem::size_of;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::time::Duration;

const NS_PER_S: u128 = 1_000_000_000;
const MOST_VBLANKS: u128 = 4;
const TOLERANCE_ONE_IN: u128 = 200;
const HOLD_LEAD_PER_MILLE: u128 = 1;
const MOST_AHEAD: u32 = 1;
const MOST_QUEUED: u32 = 16;

/// A display refresh as a ratio (60 Hz is 60/1; NTSC 59.94 is 60000/1001).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Refresh {
    pub num: u32,
    pub den: u32,
}

impl Refresh {
    pub(super) const fn hz(hz: u32) -> Self {
        Self { num: hz, den: 1 }
    }
}

/// What this present is doing; the hold engages only for a plain capped VSync
/// present (not tearing, generation, warping).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Presenting {
    pub vsync: bool,
    pub tearing: bool,
    pub generating: bool,
    pub warping: bool,
    pub cap_pacing: bool,
}

impl Presenting {
    fn engaged(self) -> bool {
        self.vsync && !self.tearing && !self.generating && !self.warping && self.cap_pacing
    }
}

/// How many refreshes one frame of `interval` spans on `refresh`, if the cap
/// divides the refresh (within one in [`TOLERANCE_ONE_IN`]); otherwise 1.
fn per_frame(refresh: Refresh, interval: Duration) -> u32 {
    if refresh.den == 0 || refresh.num <= refresh.den {
        return 1;
    }
    let frame = u128::from(refresh.num) * interval.as_nanos();
    let vblank = u128::from(refresh.den) * NS_PER_S;
    let vblanks = (frame + vblank / 2) / vblank;
    if !(2..=MOST_VBLANKS).contains(&vblanks)
        || frame.abs_diff(vblanks * vblank) * TOLERANCE_ONE_IN > vblanks * vblank
    {
        return 1;
    }
    vblanks as u32
}

/// The period of a `vblanks`-refresh hold, a thousandth short of the vblanks
/// so the next frame is queued just before the refresh it waits for.
pub(super) fn hold_period(refresh: Refresh, vblanks: u32) -> Duration {
    let ns = u128::from(vblanks) * u128::from(refresh.den) * NS_PER_S * (1000 - HOLD_LEAD_PER_MILLE)
        / (u128::from(refresh.num.max(1)) * 1000);
    Duration::from_nanos(u64::try_from(ns).unwrap_or(u64::MAX))
}

/// The hold for this present: `(vblanks, refresh)`, or `None` to present for
/// one refresh as before.
pub(super) fn held(
    presenting: Presenting,
    refresh: impl FnOnce() -> Option<Refresh>,
    interval: impl FnOnce() -> Duration,
) -> Option<(u32, Refresh)> {
    if !presenting.engaged() {
        return None;
    }
    let refresh = refresh()?;
    let vblanks = per_frame(refresh, interval());
    (vblanks > 1).then_some((vblanks, refresh))
}

/// The hold for an explicit sync interval: only when the frame spans exactly
/// that many vblanks.
pub(super) fn explicit_held(
    vblanks: u32,
    refresh: impl FnOnce() -> Option<Refresh>,
    interval: impl FnOnce() -> Duration,
) -> Option<(u32, Refresh)> {
    if vblanks < 2 {
        return None;
    }
    let refresh = refresh()?;
    (per_frame(refresh, interval()) == vblanks).then_some((vblanks, refresh))
}

/// The `SyncInterval` for a present: the base interval times the hold, never
/// past what DXGI takes (4).
pub(super) fn effective_sync(base: u32, vblanks: u32) -> u32 {
    base.saturating_mul(vblanks).min(MOST_VBLANKS as u32)
}

/// Waits up to `vblanks` vblanks while an older present is still unshown.
/// Returns how many vblanks it waited.
pub(super) fn drain_flips(
    vblanks: u32,
    mut queued: impl FnMut() -> Option<u32>,
    mut wait_vblank: impl FnMut() -> bool,
) -> u32 {
    let mut waited = 0;
    while vblanks > 1
        && waited < vblanks
        && queued().is_some_and(|flips| (MOST_AHEAD + 1..=MOST_QUEUED).contains(&flips))
        && wait_vblank()
    {
        waited += 1;
    }
    waited
}

/// Logs a change of the hold.
pub(super) fn say(vblanks: u32, refresh: Option<Refresh>, interval: Duration) {
    static SAID: AtomicU32 = AtomicU32::new(1);
    if SAID.swap(vblanks, Relaxed) != vblanks {
        tracing::info!(
            sync_interval = vblanks,
            refresh_num = refresh.map_or(0, |r| r.num),
            refresh_den = refresh.map_or(0, |r| r.den),
            frame_interval_us = interval.as_micros() as u64,
            "presents: vsync holds each frame for {vblanks} refreshes"
        );
    }
}

/// Whether `LARP_VBLANK_HOLD` asks for the multi-vblank hold (default off).
pub(super) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("LARP_VBLANK_HOLD")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true"))
    })
}

/// The refresh of the display the window is on, cached for a second.
///
/// GDI reports whole hertz (59.94 Hz reads as 60), so an odd cap on an NTSC
/// display may not be recognized as dividing the refresh; the hold then
/// stays at one.
pub(super) fn refresh_now() -> Option<Refresh> {
    static CACHED: std::sync::Mutex<Option<(std::time::Instant, Option<Refresh>)>> =
        std::sync::Mutex::new(None);
    let mut cached = CACHED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, refresh)) = *cached
        && at.elapsed() < Duration::from_secs(1)
    {
        return refresh;
    }
    let refresh = read_refresh();
    *cached = Some((std::time::Instant::now(), refresh));
    refresh
}

fn read_refresh() -> Option<Refresh> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{
        DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW,
        MONITORINFOEXW, MONITOR_DEFAULTTONEAREST, MonitorFromWindow,
    };
    use windows::core::PCWSTR;

    let shown = super::SHOWN_IN.load(std::sync::atomic::Ordering::Acquire);
    let mut device = PCWSTR::null();
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    if shown != 0 {
        // SAFETY: our window handle; a plain monitor query filling our struct.
        let known = unsafe {
            GetMonitorInfoW(
                MonitorFromWindow(HWND(shown as *mut _), MONITOR_DEFAULTTONEAREST),
                &mut info.monitorInfo,
            )
        };
        if known.as_bool() {
            device = PCWSTR(info.szDevice.as_ptr());
        }
    }
    let mut mode = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
    // SAFETY: `mode` is a DEVMODEW of the size it says, and `device` is a
    // null-terminated display name (or null for the default display).
    let read = unsafe { EnumDisplaySettingsW(device, ENUM_CURRENT_SETTINGS, &mut mode) };
    if !read.as_bool() || mode.dmDisplayFrequency == 0 {
        return None;
    }
    Some(Refresh { num: mode.dmDisplayFrequency, den: 1 })
}

/// The hold this present uses, from the live presenting state and the
/// title's frame interval.
pub(super) fn held_now() -> u32 {
    if !enabled() {
        return 1;
    }
    let presenting = Presenting {
        vsync: super::vsync_requested(),
        tearing: super::TEARING.load(Relaxed),
        generating: crate::dlssfg::generated_each() > 0
            || crate::xefg::on()
            || crate::streamline::active(),
        warping: crate::framewarp::active(),
        // The title's own frame interval is the cap this follows.
        cap_pacing: true,
    };
    let mut interval = Duration::ZERO;
    let held = held(presenting, refresh_now, || {
        interval = crate::frame::effective_interval();
        interval
    });
    let k = held.map_or(1, |(k, _)| k);
    say(k, held.map(|(_, refresh)| refresh), interval);
    k
}

/// The hold of the last present, which the present site drains on.
static HELD: AtomicU32 = AtomicU32::new(1);

/// Changes the remembered hold (the present site drains on it).
pub(super) fn remember(vblanks: u32) {
    HELD.store(vblanks, Relaxed);
}

/// Drains presents already queued behind the one just shown, a vblank at a
/// time and never past the hold, so a held frame does not pile latency up.
pub(super) fn drain(swap_chain: &windows::Win32::Graphics::Dxgi::IDXGISwapChain3) {
    use windows::Win32::Graphics::Dxgi::{DXGI_FRAME_STATISTICS, IDXGIOutput};

    let vblanks = HELD.load(Relaxed);
    if vblanks <= 1 {
        return;
    }
    let mut output = None;
    // SAFETY: live swap chain; the statistics and the containing output are
    // its own, and a failed call just ends the drain.
    unsafe {
        drain_flips(
            vblanks,
            || {
                let presents = swap_chain.GetLastPresentCount().ok()?;
                let mut stats = DXGI_FRAME_STATISTICS::default();
                swap_chain.GetFrameStatistics(&mut stats).ok()?;
                Some(presents.wrapping_sub(stats.PresentCount))
            },
            || {
                output
                    .get_or_insert_with(|| swap_chain.GetContainingOutput().ok())
                    .as_ref()
                    .is_some_and(|output: &IDXGIOutput| output.WaitForVBlank().is_ok())
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NTSC_60: Refresh = Refresh { num: 60_000, den: 1001 };

    fn fps(fps: u64) -> Duration {
        Duration::from_micros((1_000_000 + fps / 2) / fps)
    }

    fn on() -> Presenting {
        Presenting { vsync: true, tearing: false, generating: false, warping: false, cap_pacing: true }
    }

    fn vblanks(presenting: Presenting, refresh: Option<Refresh>, interval: Duration) -> u32 {
        held(presenting, || refresh, || interval).map_or(1, |(k, _)| k)
    }

    #[test]
    fn a_cap_that_divides_the_refresh_is_held_for_that_many_vblanks() {
        assert_eq!(vblanks(on(), Some(Refresh::hz(60)), fps(30)), 2);
        assert_eq!(vblanks(on(), Some(NTSC_60), fps(30)), 2);
        assert_eq!(vblanks(on(), Some(Refresh::hz(120)), fps(60)), 2);
        assert_eq!(vblanks(on(), Some(Refresh::hz(120)), fps(40)), 3);
        assert_eq!(vblanks(on(), Some(Refresh::hz(120)), fps(30)), 4);
        assert_eq!(vblanks(on(), Some(Refresh { num: 120_000, den: 1001 }), fps(40)), 3);
    }

    #[test]
    fn a_cap_that_does_not_divide_the_refresh_keeps_one_vblank() {
        assert_eq!(vblanks(on(), Some(Refresh::hz(144)), fps(30)), 1);
        assert_eq!(vblanks(on(), Some(Refresh::hz(60)), fps(45)), 1);
        assert_eq!(vblanks(on(), Some(Refresh::hz(60)), fps(60)), 1);
        assert_eq!(vblanks(on(), Some(Refresh::hz(240)), fps(30)), 1);
        assert_eq!(vblanks(on(), Some(Refresh::hz(165)), fps(40)), 1);
        assert_eq!(vblanks(on(), Some(Refresh::hz(60)), Duration::from_micros(34_000)), 1);
        assert_eq!(vblanks(on(), Some(Refresh::hz(60)), fps(1000)), 1);
        assert_eq!(vblanks(on(), None, fps(30)), 1);
        assert_eq!(vblanks(on(), Some(Refresh { num: 60, den: 0 }), fps(30)), 1);
    }

    #[test]
    fn vsync_off_tearing_generation_warp_and_dynamic_pacing_keep_one_vblank_and_never_read_the_display()
     {
        let off = [
            Presenting { vsync: false, ..on() },
            Presenting { tearing: true, ..on() },
            Presenting { generating: true, ..on() },
            Presenting { warping: true, ..on() },
            Presenting { cap_pacing: false, ..on() },
        ];
        for presenting in off {
            let read = held(
                presenting,
                || panic!("display read while {presenting:?}"),
                || panic!("clock read while {presenting:?}"),
            );
            assert_eq!(read, None, "{presenting:?}");
        }
    }

    #[test]
    fn the_hold_leads_the_vblanks_by_a_thousandth() {
        assert_eq!(hold_period(Refresh::hz(60), 2), Duration::from_nanos(33_300_000));
        assert_eq!(hold_period(Refresh::hz(120), 3), Duration::from_nanos(24_975_000));
        let ntsc = hold_period(NTSC_60, 2).as_nanos();
        assert!(ntsc < 33_366_667 && ntsc > 33_300_000, "{ntsc}");
    }

    fn drained(vblanks: u32, counts: &[Option<u32>]) -> u32 {
        let mut counts = counts.iter().copied().chain(std::iter::repeat(Some(2)));
        drain_flips(vblanks, || counts.next().flatten(), || true)
    }

    #[test]
    fn draining_waits_a_vblank_at_a_time_while_an_older_present_is_unshown_and_never_past_its_hold()
    {
        assert_eq!(drained(2, &[Some(2), Some(2), Some(1)]), 2);
        assert_eq!(drained(4, &[Some(3), Some(2), Some(1)]), 2);
        assert_eq!(drained(2, &[Some(1)]), 0);
        assert_eq!(drained(2, &[Some(0)]), 0);
        assert_eq!(drained(2, &[]), 2);
        assert_eq!(drained(3, &[]), 3);
        assert_eq!(drained(2, &[None]), 0);
        assert_eq!(drained(2, &[Some(MOST_QUEUED + 1)]), 0);
        assert_eq!(drained(2, &[Some(u32::MAX)]), 0);
        assert_eq!(drain_flips(2, || Some(2), || false), 0);
        assert_eq!(
            drain_flips(
                1,
                || panic!("statistics read for one vblank"),
                || panic!("waited for one vblank")
            ),
            0
        );
    }

    #[test]
    fn the_present_interval_is_the_policys_times_the_held_vblanks() {
        assert_eq!(effective_sync(1, 2), 2);
        assert_eq!(effective_sync(1, 4), 4);
        assert_eq!(effective_sync(1, 1), 1);
        assert_eq!(effective_sync(0, 2), 0);
    }

    struct Display {
        refresh: Refresh,
    }

    impl Display {
        fn at(&self, vblank: u128) -> u128 {
            (vblank * u128::from(self.refresh.den) * NS_PER_S)
                .div_ceil(u128::from(self.refresh.num))
        }

        fn first_at_or_after(&self, ns: u128) -> u128 {
            (ns * u128::from(self.refresh.num)).div_ceil(u128::from(self.refresh.den) * NS_PER_S)
        }
    }

    const DXGI_DEFAULT_LATENCY: usize = 3;
    const UNDRAINED: Option<u128> = None;
    const PROMPT: Option<u128> = Some(0);
    const LAGGING: Option<u128> = Some(1);
    const STATISTICS: [Option<u128>; 3] = [UNDRAINED, PROMPT, LAGGING];
    const LIGHT_NS: u128 = 9_000_000;
    const HEAVY_NS: u128 = 32_000_000;

    struct Flip {
        vblanks: u128,
        latency_ns: u128,
    }

    /// The vblank each of many frames is shown at, on a display of `refresh`,
    /// with a frame every `sync_interval` refreshes rendered in `render_ns`,
    /// draining with `statistics_lag` as the present queue reports it.
    fn flips(
        refresh: Refresh,
        clock_ns: u128,
        sync_interval: u128,
        render_ns: u128,
        statistics_lag: Option<u128>,
    ) -> Vec<Flip> {
        const FRAMES: usize = 40_000;
        let display = Display { refresh };
        let vblanks = u32::try_from(sync_interval).expect("a few vblanks");
        let mut last_tick = 0u128;
        let mut free = 0u128;
        let mut shown: Vec<u128> = Vec::with_capacity(FRAMES);
        let mut out = Vec::with_capacity(FRAMES);
        for _ in 0..FRAMES {
            let due = (free / clock_ns + 1).max(last_tick + 1);
            let start = if due > last_tick + 1 {
                last_tick = due - 1;
                free
            } else {
                last_tick = due;
                due * clock_ns
            };
            let presented = start + render_ns;
            let earliest = display.first_at_or_after(presented + 1);
            let vblank = shown.last().map_or(earliest, |&s| earliest.max(s + sync_interval));
            if let Some(&s) = shown.last() {
                out.push(Flip { vblanks: vblank - s, latency_ns: display.at(vblank) - start });
            }
            shown.push(vblank);
            let now = std::cell::Cell::new(presented);
            if let Some(lag) = statistics_lag {
                drain_flips(
                    vblanks,
                    || {
                        u32::try_from(
                            shown
                                .iter()
                                .rev()
                                .take_while(|&&v| display.at(v + lag) > now.get())
                                .count(),
                        )
                        .ok()
                    },
                    || {
                        now.set(display.at(display.first_at_or_after(now.get() + 1)));
                        true
                    },
                );
            }
            free = shown
                .len()
                .checked_sub(DXGI_DEFAULT_LATENCY + 1)
                .map_or(now.get(), |i| now.get().max(display.at(shown[i])));
        }
        out
    }

    fn shown_vblanks(
        refresh: Refresh,
        clock_ns: u128,
        sync_interval: u128,
        render_ns: u128,
        statistics_lag: Option<u128>,
    ) -> Vec<u128> {
        flips(refresh, clock_ns, sync_interval, render_ns, statistics_lag)
            .iter()
            .map(|f| f.vblanks)
            .collect()
    }

    fn clock_held(refresh: Refresh, cap: Duration) -> (u128, u128) {
        let (k, refresh) = held(on(), || Some(refresh), || cap).expect("the cap divides the refresh");
        (cap.min(hold_period(refresh, k)).as_nanos(), u128::from(k))
    }

    #[test]
    fn a_held_cap_shows_every_frame_for_exactly_its_vblanks_whichever_clock_runs_faster() {
        let ppm = |hz: u32, shift: i64| Refresh {
            num: (i64::from(hz) * 1_000_000 + i64::from(hz) * shift) as u32,
            den: 1_000_000,
        };
        for statistics in STATISTICS {
            for refresh in [
                Refresh::hz(60),
                NTSC_60,
                ppm(60, 17),
                ppm(60, -17),
                ppm(60, 300),
                ppm(60, -300),
            ] {
                for render in [LIGHT_NS, HEAVY_NS] {
                    let (clock, k) = clock_held(refresh, fps(30));
                    let shown = shown_vblanks(refresh, clock, k, render, statistics);
                    let off: Vec<_> =
                        shown.iter().enumerate().skip(8).filter(|&(_, &v)| v != k).take(4).collect();
                    assert!(
                        off.is_empty(),
                        "{refresh:?} clock={clock} k={k} render={render} statistics={statistics:?}: {off:?}"
                    );
                }
            }
            for (refresh, cap) in
                [(Refresh::hz(120), fps(40)), (Refresh::hz(120), fps(30)), (ppm(120, 50), fps(60))]
            {
                let (clock, k) = clock_held(refresh, cap);
                let shown = shown_vblanks(refresh, clock, k, LIGHT_NS, statistics);
                assert!(
                    shown.iter().skip(8).all(|&v| v == k),
                    "{refresh:?} cap={cap:?} statistics={statistics:?}"
                );
            }
        }
    }

    #[test]
    fn draining_keeps_a_held_frame_within_two_holds_of_its_start_where_the_default_queue_piles_up()
    {
        for refresh in [Refresh::hz(60), NTSC_60] {
            let (clock, k) = clock_held(refresh, fps(30));
            let held_ns = Display { refresh }.at(k);
            for render in [LIGHT_NS, HEAVY_NS] {
                let latest = |statistics| {
                    flips(refresh, clock, k, render, statistics)
                        .iter()
                        .skip(30_000)
                        .map(|f| f.latency_ns)
                        .max()
                        .expect("frames were shown")
                };
                for statistics in [PROMPT, LAGGING] {
                    let drained = latest(statistics);
                    assert!(
                        drained <= 2 * held_ns + 1,
                        "{refresh:?} render={render} {statistics:?}: drained {drained} ns"
                    );
                }
                let piled = latest(UNDRAINED);
                assert!(
                    piled >= 3 * held_ns,
                    "{refresh:?} render={render}: the default queue only reached {piled} ns"
                );
            }
        }
    }
}
