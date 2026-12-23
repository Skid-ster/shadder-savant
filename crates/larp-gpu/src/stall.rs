//! What our threads are waiting for when the title stops making frames.
//!
//! Each thread that waits at one of our locks or conditions notes what it
//! waits for in a slot of its own ([`doing`]: a word, an address or number,
//! and since when), and puts back what it noted before when the wait ends.
//! The noting is a few atomic stores, made only where a thread is about to
//! block (a lock found held, a condition waited on), so it costs nothing
//! on the paths that do not wait.
//!
//! A thread of ours ([`start`]) looks at the frame count once a second.
//! When no frame has begun for `LARP_STALL_S` seconds (20 by default; 0
//! turns it off) it says, once per stall, every slot that is not idle: the
//! thread (its id and name), what it waits for, where, and for how long;
//! and the state of the locks it can look at without waiting (the guards'
//! and the journal's: held or free, and the thread that last took each).
//! One run stopped for 4 min 30 s with nothing said; this says who waits for
//! whom.
//!
//! While the submitting thread is genuinely stuck, a second thread
//! ([`keep_lease`]) leases out a feed of the title's watchdog
//! ([`feeds_title_watchdog`], taken by `crate::pipeline::make`'s feeder): the
//! title ends the run after 30 s without a heartbeat, and a stall in the
//! driver can outlast that. Feeding starts two seconds into a submission
//! (preparing it, or waiting for the card), renews a one-second lease while it
//! lasts, and stops at 120 s without a frame: a real hang still ends the run,
//! and the report above still says what was waiting. After five seconds
//! preparing a submission with the card's memory past larp's target, spare
//! card memory is trimmed once per stall (`crate::heaps`).

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

/// What a thread is doing, as noted in its slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
pub(crate) enum Doing {
    /// Nothing noted (running, or never waited).
    Nothing = 0,
    /// A kept thread with nothing to do (`crate::shadow`'s wide refresh).
    Idle,
    /// Waiting for the guards' lock (`crate::watch`).
    GuardsLock,
    /// Waiting for the write-watch journal's lock.
    JournalLock,
    /// Waiting to read title memory in place while the runtime changes its
    /// mapping (argument: the address).
    ReadingWait,
    /// The runtime waiting to change title memory's mapping until reads in
    /// place end (argument: the address).
    ChangeWait,
    /// Our handler of a write to a guarded block (argument: the address).
    Handler,
    /// Waiting for the card (a fence).
    CardWait,
    /// Waiting for the line of submissions sent ahead to move (a flight
    /// landed, joined, or the relay moved).
    LineWait,
    /// Waiting for the other threads' jobs of a wide refresh.
    WideWait,
    /// Waiting for a pipeline another thread makes.
    PipelineWait,
    /// Making a pipeline on this thread (a draw or dispatch waits for it).
    PipelineMake,
}

impl Doing {
    fn from(n: u32) -> Doing {
        const ALL: [Doing; 12] = [
            Doing::Nothing,
            Doing::Idle,
            Doing::GuardsLock,
            Doing::JournalLock,
            Doing::ReadingWait,
            Doing::ChangeWait,
            Doing::Handler,
            Doing::CardWait,
            Doing::LineWait,
            Doing::WideWait,
            Doing::PipelineWait,
            Doing::PipelineMake,
        ];
        ALL.get(n as usize).copied().unwrap_or(Doing::Nothing)
    }
}

/// Threads with a slot at most; later ones note nothing.
const SLOTS: usize = 256;

/// A cache line of its own: only its thread writes it, and a slot shared
/// a line with two others before (each store of one thread took the line
/// from the others).
#[repr(align(64))]
struct Slot {
    /// The thread's id (0: free).
    thread: AtomicU32,
    what: AtomicU32,
    arg: AtomicU64,
    /// Milliseconds since the process's clock began, as [`COARSE`] had it.
    since: AtomicU64,
    /// Notes made ([`doing`]) and locks taken ([`took`]) by the thread
    /// (diagnostics; only the thread itself counts, with a plain store).
    #[cfg(feature = "diagnostics")]
    counts: [AtomicU64; 2],
}

static SLOT: [Slot; SLOTS] = [const {
    Slot {
        thread: AtomicU32::new(0),
        what: AtomicU32::new(0),
        arg: AtomicU64::new(0),
        since: AtomicU64::new(0),
        #[cfg(feature = "diagnostics")]
        counts: [const { AtomicU64::new(0) }; 2],
    }
}; SLOTS];

/// The process's clock in milliseconds ([`now_ms`]) as the thread that
/// watches for stalls last read it (every 100 ms): what a note stores,
/// with no clock read of its own. One run: 8,346 notes and 26,239 locks
/// taken a frame, each with a read of the clock.
static COARSE: AtomicU64 = AtomicU64::new(0);

/// [`COARSE`], or the clock itself while nothing keeps it (the watching
/// thread not started, or `LARP_STALL_S=0`).
fn coarse() -> u64 {
    match COARSE.load(Relaxed) {
        0 => now_ms(),
        at => at,
    }
}
static TAKEN: AtomicU32 = AtomicU32::new(0);

thread_local! {
    /// This thread's slot (`u32::MAX`: none yet; `SLOTS`: none left).
    static MINE: std::cell::Cell<u32> = const { std::cell::Cell::new(u32::MAX) };
}

fn now_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

fn thread_id() -> u32 {
    // SAFETY: a plain query.
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
}

fn slot() -> Option<&'static Slot> {
    let i = MINE.try_with(|m| {
        if m.get() == u32::MAX {
            let i = TAKEN.fetch_add(1, Relaxed).min(SLOTS as u32);
            if (i as usize) < SLOTS {
                SLOT[i as usize].thread.store(thread_id(), Relaxed);
            }
            m.set(i);
        }
        m.get()
    });
    i.ok().and_then(|i| SLOT.get(i as usize))
}

/// What [`doing`] returns: puts the slot back as it was when dropped.
pub(crate) struct Noted {
    before: Option<(u32, u64, u64)>,
    /// The profiler's zone of it (`larp_tracy`).
    #[allow(dead_code)]
    zone: larp_tracy::Zone,
}

/// The profiler's zone of `what`.
fn zone(what: Doing) -> larp_tracy::Zone {
    use larp_tracy::location as at;
    if !larp_tracy::connected() {
        return larp_tracy::Zone::off();
    }
    larp_tracy::Zone::at(match what {
        Doing::Nothing => return larp_tracy::Zone::off(),
        Doing::Idle => at!("idle"),
        Doing::GuardsLock => at!("wait: the guards' lock"),
        Doing::JournalLock => at!("wait: the write-watch journal's lock"),
        Doing::ReadingWait => at!("wait: reading in place while the mapping changes"),
        Doing::ChangeWait => at!("wait: a mapping change until reads in place end"),
        Doing::Handler => at!("guard fault: a write to a guarded block"),
        Doing::CardWait => at!("wait: the card (a fence)"),
        Doing::LineWait => at!("wait: the line of flights"),
        Doing::WideWait => at!("wait: the other threads' refresh jobs"),
        Doing::PipelineWait => at!("pipeline: wait for another thread's"),
        Doing::PipelineMake => at!("pipeline: make here"),
    })
}

impl Drop for Noted {
    fn drop(&mut self) {
        if let (Some((what, arg, since)), Some(s)) = (self.before, slot()) {
            s.what.store(what, Relaxed);
            s.arg.store(arg, Relaxed);
            s.since.store(since, Relaxed);
        }
    }
}

/// Notes in this thread's slot that it is doing `what` (at `arg`) until
/// what this returns is dropped: plain stores into the thread's own cache
/// line, the time from [`COARSE`].
pub(crate) fn doing(what: Doing, arg: u64) -> Noted {
    let zone = zone(what);
    let Some(s) = slot() else {
        return Noted { before: None, zone };
    };
    #[cfg(feature = "diagnostics")]
    s.counts[0].store(s.counts[0].load(Relaxed) + 1, Relaxed);
    let before = (s.what.load(Relaxed), s.arg.load(Relaxed), s.since.load(Relaxed));
    s.arg.store(arg, Relaxed);
    s.since.store(noted_since(Doing::from(before.0), before.2, what, coarse()), Relaxed);
    s.what.store(what as u32, Relaxed);
    Noted { before: Some(before), zone }
}

/// Diagnostics: notes made ([`doing`]) and locks taken ([`took`]) since
/// the last call, all threads: summed from the slots.
#[cfg(feature = "diagnostics")]
pub(crate) fn notes() -> [u64; 2] {
    static LAST: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    let taken = (TAKEN.load(Relaxed) as usize).min(SLOTS);
    std::array::from_fn(|i| {
        let all: u64 = SLOT[..taken].iter().map(|s| s.counts[i].load(Relaxed)).sum();
        all.saturating_sub(LAST[i].swap(all, Relaxed))
    })
}

/// The thread that last took a lock of [`crate::watch`] (0 the guards', 1
/// the journal's), and when ([`COARSE`]).
pub(crate) static TAKER: [[AtomicU64; 2]; 2] = [const { [const { AtomicU64::new(0) }; 2] }; 2];

/// This thread took lock `which` of [`TAKER`]. Stored only where it
/// changes: a thread that takes the lock again and again within the same
/// tenth of a second reads the line and leaves it shared.
pub(crate) fn took(which: usize) {
    #[cfg(feature = "diagnostics")]
    if let Some(s) = slot() {
        s.counts[1].store(s.counts[1].load(Relaxed) + 1, Relaxed);
    }
    let (thread, at) = (u64::from(thread_id()), coarse());
    if TAKER[which][0].load(Relaxed) != thread {
        TAKER[which][0].store(thread, Relaxed);
    }
    if TAKER[which][1].load(Relaxed) != at {
        TAKER[which][1].store(at, Relaxed);
    }
}

/// The seconds without a new frame after which the stall is said
/// (`LARP_STALL_S`, 20 by default; 0: never).
fn after_s() -> u64 {
    static S: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("LARP_STALL_S").ok().and_then(|v| v.parse().ok()).unwrap_or(20))
}

/// Whether the stall's report is due at `s` seconds without a frame, having
/// said `said` reports of it already (`after` is `LARP_STALL_S`; 0: never).
fn reports(said: u64, s: u64, after: u64) -> bool {
    after != 0 && ((said == 0 && s >= after) || (said == 1 && s >= 3 * after))
}

/// Starts the threads that watch for stalls and feed the title's watchdog
/// during one, once. The lease runs even with the report off
/// (`LARP_STALL_S=0`): the two are separate.
pub(crate) fn start() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        COARSE.store(now_ms(), Relaxed);
        let _ = std::thread::Builder::new().name("larp-stall-lease".into()).spawn(keep_lease);
        let _ = std::thread::Builder::new().name("larp-card-sample".into()).spawn(sample_card);
        if after_s() == 0 {
            return;
        }
        let _ = std::thread::Builder::new().name("larp-stall".into()).spawn(|| {
            let mut frame = crate::frame::current();
            let mut since = std::time::Instant::now();
            // Said at the time, and once more at three times it (what
            // moved between the two tells a slow wait from a stuck one).
            let mut said = 0;
            loop {
                std::thread::sleep(std::time::Duration::from_millis(100));
                crate::host::tick();
                let now = crate::frame::current();
                if now != frame {
                    (frame, since, said) = (now, std::time::Instant::now(), 0);
                    continue;
                }
                let s = since.elapsed().as_secs();
                if reports(said, s, after_s()) {
                    said += 1;
                    say(&format!("no frame begun for {s} s (frame {frame})"));
                    if said == 1 {
                        // Dump stacks at the first stall report (20 s default) so we
                        // capture deadlocks before the title's 30 s watchdog kills the
                        // process (#122).
                        stacks("no frame begun");
                    }
                }
            }
        });
    });
}

/// What prints every thread's stack (`larp_loader::dump_stacks`,
/// [`stacks_with`]).
static STACKS: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// Keeps `dump` for [`stacks`].
pub(crate) fn stacks_with(dump: fn()) {
    let _ = STACKS.set(dump);
}

/// Every thread's stack, once per run: where each thread waits during a
/// stall (at a lock of ours, the title's, or in the system). At the second
/// report of a stall, three times `LARP_STALL_S` without a frame: a
/// title that has stopped for good says nothing else, and no debugger
/// attaches from outside under Proton. `LARP_STACKS` (diagnostics
/// builds) prints them at set times instead.
fn stacks(why: &str) {
    static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let Some(dump) = STACKS.get() else { return };
    if DONE.swap(true, Relaxed) {
        return;
    }
    tracing::warn!("stall: {why}; every thread's stack follows (said once)");
    dump();
}

/// The name a thread was given (`SetThreadDescription`), if any.
fn name_of(thread: u32) -> String {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{GetThreadDescription, OpenThread, THREAD_QUERY_LIMITED_INFORMATION};
    // SAFETY: a handle opened and closed here; the description is the
    // system's string, freed with `LocalFree`.
    unsafe {
        let handle = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, thread);
        if handle.is_null() {
            return String::new();
        }
        let mut text: *mut u16 = std::ptr::null_mut();
        let ok = GetThreadDescription(handle, &mut text) >= 0 && !text.is_null();
        let mut name = String::new();
        if ok {
            let mut n = 0;
            while *text.add(n) != 0 && n < 256 {
                n += 1;
            }
            name = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
            windows_sys::Win32::Foundation::LocalFree(text.cast());
        }
        CloseHandle(handle);
        name
    }
}

/// Says what every thread with a slot is waiting for, and the locks'
/// state, under `why`.
pub(crate) fn say(why: &str) {
    let now = now_ms();
    let taken = (TAKEN.load(Relaxed) as usize).min(SLOTS);
    let mut lines = Vec::new();
    let mut idle = 0;
    for s in &SLOT[..taken] {
        let what = Doing::from(s.what.load(Relaxed));
        match what {
            Doing::Nothing => continue,
            Doing::Idle => {
                idle += 1;
                continue;
            }
            _ => {}
        }
        let thread = s.thread.load(Relaxed);
        let arg = s.arg.load(Relaxed);
        let at = format!("at {arg:#x}");
        lines.push(format!(
            "thread {thread} \"{}\": {what:?} {at} for {} ms",
            name_of(thread),
            now.saturating_sub(s.since.load(Relaxed))
        ));
    }
    // What waiting queues hold: a title thread may wait for a fence whose
    // signal a queue holds behind a wait (`crate::queue::held_report`).
    let queues = crate::queue::held_report();
    let locks = crate::watch::locks_state();
    let taker = |w: usize| {
        let (t, at) = (TAKER[w][0].load(Relaxed), TAKER[w][1].load(Relaxed));
        format!("last taken by thread {t} \"{}\" {} ms ago", name_of(t as u32), now.saturating_sub(at))
    };
    let head = format!(
        "stall: {why}; {}; {} threads of ours noted a wait ({idle} more idle); guards' lock {} ({}), journal's {} ({}); {}",
        crate::host::submitting_now(),
        lines.len(),
        if locks.0 { "held" } else { "free" },
        taker(0),
        if locks.1 { "held" } else { "free" },
        taker(1),
        locks.2
    );
    // Into a file of its own first (`stalls.log` in `LARP_DATA_DIR`):
    // if what stopped the title is the log itself (a writer that no
    // longer reads the output), the lines below never come out.
    if let Some(dir) = std::env::var_os("LARP_DATA_DIR") {
        use std::io::Write;
        if let Ok(mut file) =
            std::fs::OpenOptions::new().create(true).append(true).open(std::path::Path::new(&dir).join("stalls.log"))
        {
            let _ = writeln!(file, "{head}");
            for line in lines.iter().chain(&queues) {
                let _ = writeln!(file, "  {line}");
            }
        }
    }
    tracing::warn!("{head}");
    for line in lines.iter().chain(&queues) {
        tracing::warn!("  stall: {line}");
    }
}

// ---------------------------------------------------------------------------
// The feed of the title's watchdog during a submission stall.

/// A submission stuck this long is fed.
const FEED_AFTER_MS: u64 = 2_000;
/// A submission preparing this long with the card past target trims once.
const TRIM_AFTER_MS: u64 = 5_000;
/// The most fed without a frame: the title's watchdog still ends a real hang.
const FEED_CAP_MS: u64 = 120_000;
/// How long one feed lasts; renewed every 100 ms while the stall holds.
const FEED_LEASE_MS: u64 = 1_000;
/// How often the card's memory is sampled.
const SAMPLE_EVERY_MS: u64 = 500;
/// A sample older than this says nothing.
const SAMPLE_FRESH_MS: u64 = 2_000;
/// A sample that has not returned this long is stuck (the query blocking).
const QUERY_STUCK_MS: u64 = 2_000;

/// Until when the title's watchdog is fed ([`feeds_title_watchdog`]).
static FEED_UNTIL: AtomicU64 = AtomicU64::new(0);

/// Whether the title's watchdog is fed by the stall's lease now.
pub(crate) fn feeds_title_watchdog() -> bool {
    leased(FEED_UNTIL.load(Relaxed), now_ms())
}

fn leased(until: u64, now: u64) -> bool {
    now < until
}

/// What the card-memory sample says ([`Sample::pressure`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Pressure {
    #[default]
    None,
    PastTarget,
    QueryStuck,
}

/// The card's memory as one thread samples it, so the lease thread never
/// blocks in the system's (or the driver's) query.
struct Sample {
    started: AtomicU64,
    done: AtomicU64,
    past: AtomicU64,
}

impl Sample {
    const fn new() -> Sample {
        Sample { started: AtomicU64::new(0), done: AtomicU64::new(0), past: AtomicU64::new(0) }
    }

    fn begin(&self, now: u64) {
        self.started.store(now, Relaxed);
    }

    fn end(&self, past: Option<bool>, now: u64) {
        self.past.store(past.map_or(0, |p| 1 + u64::from(p)), Relaxed);
        self.done.store(now, std::sync::atomic::Ordering::Release);
    }

    fn pressure(&self, now: u64) -> Pressure {
        let done = self.done.load(std::sync::atomic::Ordering::Acquire);
        let started = self.started.load(Relaxed);
        if started > done && now.saturating_sub(started) >= QUERY_STUCK_MS {
            return Pressure::QueryStuck;
        }
        if done != 0 && self.past.load(Relaxed) == 2 && now.saturating_sub(done) <= SAMPLE_FRESH_MS {
            Pressure::PastTarget
        } else {
            Pressure::None
        }
    }
}

static SAMPLE: Sample = Sample::new();

fn sample_card() {
    loop {
        SAMPLE.begin(now_ms());
        let past = past_target_now();
        SAMPLE.end(past, now_ms());
        std::thread::sleep(std::time::Duration::from_millis(SAMPLE_EVERY_MS));
    }
}

/// Whether the card's memory is past the layer's target now (`None`: the
/// system reports no figures).
fn past_target_now() -> Option<bool> {
    crate::cardmem::figures().map(|f| f.used > f.target())
}

/// What one tick of the lease looked at.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Seen {
    now_ms: u64,
    frame_moved: bool,
    frameless_ms: u64,
    phase: u64,
    phase_ms: u64,
    pressure: Pressure,
    card_ms: u64,
}

/// What one tick asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Steps {
    feed_until: u64,
    trim: bool,
    began: bool,
    capped: bool,
    ended: bool,
}

/// The state of one stall, from the last frame to the next.
#[derive(Default)]
struct SubmissionStall {
    fed: bool,
    trimmed: bool,
    capped: bool,
}

impl SubmissionStall {
    fn see(&mut self, seen: Seen) -> Steps {
        let mut steps = Steps::default();
        if seen.frame_moved {
            steps.ended = self.fed;
            *self = Self::default();
            return steps;
        }
        if !matches!(seen.phase, 1 | 2) || seen.phase_ms < FEED_AFTER_MS {
            return steps;
        }
        if seen.phase == 1 && seen.phase_ms >= TRIM_AFTER_MS && seen.pressure == Pressure::PastTarget && !self.trimmed {
            self.trimmed = true;
            steps.trim = true;
        }
        if seen.frameless_ms >= FEED_CAP_MS {
            steps.capped = self.fed && !self.capped;
            self.capped = true;
            return steps;
        }
        if seen.pressure != Pressure::None || seen.card_ms >= FEED_AFTER_MS {
            steps.began = !self.fed;
            self.fed = true;
            steps.feed_until = seen.now_ms + FEED_LEASE_MS.min(FEED_CAP_MS - seen.frameless_ms);
        }
        steps
    }
}

/// The lease thread's state: the stall since the last frame, and where the
/// lease is stored.
struct Lease<'a> {
    stall: SubmissionStall,
    frame: u64,
    since: u64,
    until: &'a AtomicU64,
}

impl<'a> Lease<'a> {
    fn new(frame: u64, now: u64, until: &'a AtomicU64) -> Lease<'a> {
        Lease { stall: SubmissionStall::default(), frame, since: now, until }
    }

    fn tick(&mut self, now: u64, frame: u64, submitting: (u64, u64), pressure: Pressure, card_ms: u64) -> Steps {
        let frame_moved = frame != self.frame;
        let (phase, phase_ms) = submitting;
        let seen = Seen { now_ms: now, frame_moved, frameless_ms: now.saturating_sub(self.since), phase, phase_ms, pressure, card_ms };
        if frame_moved {
            (self.frame, self.since) = (frame, now);
        }
        let steps = self.stall.see(seen);
        self.until.store(steps.feed_until, Relaxed);
        tell(seen, steps);
        steps
    }
}

fn keep_lease() {
    let mut lease = Lease::new(crate::frame::current(), now_ms(), &FEED_UNTIL);
    loop {
        std::thread::sleep(std::time::Duration::from_millis(100));
        let now = now_ms();
        COARSE.store(now, Relaxed);
        lease.tick(
            now,
            crate::frame::current(),
            crate::host::submitting_phase(),
            SAMPLE.pressure(now),
            card_ms(now, slot_notes()),
        );
    }
}

fn tell(seen: Seen, steps: Steps) {
    let known = crate::pipeline::title_watchdog_known();
    let phase = if seen.phase == 1 { "preparing a submission" } else { "waiting for the card to run a submission" };
    let why = match seen.pressure {
        Pressure::PastTarget => "the card's memory past larp's target under the system's budget".to_owned(),
        Pressure::QueryStuck => "the system's video memory query stuck for 2 s or more".to_owned(),
        Pressure::None => format!("the card's driver busy for {} ms", seen.card_ms),
    };
    if steps.began && known {
        tracing::warn!(
            "stall: the submitting thread has been {phase} for {} ms with {why}; feeding the title's watchdog for up \
             to {} s without a frame",
            seen.phase_ms,
            FEED_CAP_MS / 1000
        );
    }
    if steps.trim {
        // Once per stall, on a thread of its own: releasing a heap may block
        // in the driver for tens of milliseconds.
        let spawned = std::thread::Builder::new().name("larp-spill-trim".into()).spawn(|| {
            // It trims only under a tight budget and past target (`crate::heaps`).
            crate::heaps::trim_idle_card_spare();
            tracing::info!("stall: the stalled submission's spare-memory trim is done");
        });
        let what = match spawned {
            Ok(_) => "trimming spare card memory now".to_owned(),
            Err(e) => format!("no thread could be made to trim on ({e})"),
        };
        tracing::warn!(
            "stall: the submitting thread has been {phase} for {} ms with the card's memory past larp's target under \
             the system's budget; {what}",
            seen.phase_ms
        );
    }
    if steps.capped && known {
        tracing::warn!(
            "stall: no frame for {} s; this stall no longer feeds the title's watchdog, which ends the run unless \
             frames resume",
            seen.frameless_ms / 1000
        );
    }
    if steps.ended && known {
        tracing::info!(
            "stall: frames resumed after {} ms without one; the title's watchdog was fed through it",
            seen.frameless_ms
        );
    }
}

/// Whether `doing` is a wait for the card (the driver call or the fence).
fn waits_on_card(doing: Doing) -> bool {
    matches!(doing, Doing::CardWait)
}

/// A wait noted over another keeps the earlier start when both are the
/// card's: the driver call around a fence wait is one wait.
fn noted_since(before: Doing, before_since: u64, what: Doing, now: u64) -> u64 {
    if waits_on_card(before) && waits_on_card(what) { before_since } else { now }
}

fn slot_notes() -> impl Iterator<Item = (Doing, u64)> {
    let taken = (TAKEN.load(Relaxed) as usize).min(SLOTS);
    SLOT[..taken].iter().map(|s| (Doing::from(s.what.load(Relaxed)), s.since.load(Relaxed)))
}

/// How long the card has been busy: its oldest wait noted.
fn card_ms(now: u64, notes: impl Iterator<Item = (Doing, u64)>) -> u64 {
    notes.filter(|&(doing, _)| waits_on_card(doing)).map(|(_, since)| now.saturating_sub(since)).max().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stalled(now: u64, frameless: u64, phase: u64, phase_ms: u64, pressure: bool, card: u64) -> Seen {
        let pressure = if pressure { Pressure::PastTarget } else { Pressure::None };
        Seen { now_ms: now, frame_moved: false, frameless_ms: frameless, phase, phase_ms, pressure, card_ms: card }
    }

    #[test]
    fn a_stall_past_two_seconds_is_fed_on_a_one_second_lease() {
        let mut stall = SubmissionStall::default();
        // Before two seconds, between submissions, or with the card idle: nothing is fed.
        assert_eq!(stall.see(stalled(10_000, 10_000, 1, 1_999, true, 10_000)), Steps::default());
        assert_eq!(stall.see(stalled(10_000, 10_000, 0, 10_000, true, 10_000)), Steps::default());
        assert_eq!(stall.see(stalled(10_000, 10_000, 1, 4_000, false, 1_999)), Steps::default());
        // Two seconds preparing, or waiting for the card: fed.
        assert_eq!(
            stall.see(stalled(50_000, 3_000, 2, 2_500, false, 2_500)),
            Steps { feed_until: 51_000, began: true, ..Steps::default() }
        );
    }

    #[test]
    fn a_stall_longer_than_the_report_threshold_keeps_being_fed_until_the_cap() {
        let mut stall = SubmissionStall::default();
        // 30 s without a frame: the report path has long since said its lines, and the
        // watchdog is still fed, so it does not end the run.
        assert_eq!(stall.see(stalled(30_000, 30_000, 2, 30_000, false, 30_000)).feed_until, 31_000);
        // 119.6 s: the last lease ends exactly at the 120 s cap.
        assert_eq!(stall.see(stalled(189_600, 119_600, 2, 119_600, true, 119_600)).feed_until, 190_000);
        // 120 s: no more feeding, said once.
        assert_eq!(
            stall.see(stalled(190_000, 120_000, 2, 120_000, true, 120_000)),
            Steps { capped: true, ..Steps::default() }
        );
        assert_eq!(stall.see(stalled(250_000, 180_000, 2, 180_000, true, 180_000)), Steps::default());
    }

    #[test]
    fn the_normal_path_reports_and_is_not_fed() {
        // A lease lapses by itself, so the watchdog is not fed outside a stall.
        assert!(!leased(0, 50_000));
        assert!(leased(51_000, 50_999));
        assert!(!leased(51_000, 51_000));
        // The report is decided from the stall alone, never from the feed lease.
        assert!(!reports(0, 19, 20));
        assert!(reports(0, 20, 20));
        assert!(reports(1, 60, 20));
        assert!(!reports(2, 100, 20));
    }

    #[test]
    fn a_trim_is_asked_once_per_stall_after_five_seconds_preparing_under_pressure() {
        let mut stall = SubmissionStall::default();
        assert!(!stall.see(stalled(10_000, 10_000, 1, 4_999, true, 0)).trim);
        assert!(!stall.see(stalled(10_000, 10_000, 1, 6_000, false, 6_000)).trim);
        assert!(!stall.see(stalled(10_000, 10_000, 2, 6_000, true, 6_000)).trim);
        assert!(stall.see(stalled(10_000, 10_000, 1, 5_000, true, 0)).trim);
        assert!(!stall.see(stalled(11_000, 11_000, 1, 6_000, true, 0)).trim);
        stall.see(Seen { frame_moved: true, ..Seen::default() });
        assert!(stall.see(stalled(20_000, 6_000, 1, 6_000, true, 0)).trim);
    }

    #[test]
    fn each_lease_tick_stores_the_lease_and_a_frame_ends_it() {
        let lease_word = AtomicU64::new(0);
        let mut lease = Lease::new(7, 1_000, &lease_word);
        let steps = lease.tick(4_000, 7, (2, 2_500), Pressure::None, 2_500);
        assert_eq!(steps.feed_until, 5_000);
        assert_eq!(lease_word.load(Relaxed), 5_000);
        let moved = lease.tick(4_100, 8, (0, 0), Pressure::None, 0);
        assert!(moved.ended);
        assert_eq!(lease_word.load(Relaxed), 0);
    }

    #[test]
    fn the_card_is_busy_for_as_long_as_its_oldest_wait() {
        let notes = [(Doing::GuardsLock, 1_000), (Doing::CardWait, 7_000), (Doing::Nothing, 0)];
        assert_eq!(card_ms(10_000, notes.into_iter()), 3_000);
        assert_eq!(card_ms(10_000, std::iter::empty()), 0);
    }
}
