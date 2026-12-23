//! The once-a-second part of the sweep ([`super::sweep`]) on a thread of its
//! own, at a priority below normal, in place of the submitting thread
//! (`LARP_SWEEP_OFF_THREAD=1`; off by default).
//!
//! Why: the lead fork (JustCity, `darner-gpu/src/host.rs:907-999` and
//! `host/sweeper.rs:1-86`) moves the same pass off the submit thread: while
//! walking, a sweep cost a median of 56-67 ms (130-242 ms at worst) with the
//! card idle throughout, and frames with one were busy 115-141 ms against
//! 49-57. Locally the pass is [`super::sweep`]'s work past the one-second
//! gate (`host.rs:800-814`): the pipeline list save, the driver cache trim,
//! the windows' idle look, the card spares' trim and the two upload trims.
//!
//! What moves: exactly that once-a-second work ([`super::sweep_pass`]).
//! What stays on the submitting thread, and why:
//! - The word that a sweep is due ([`ask`]): an atomic swap and an unpark,
//!   never a wait. The one-second gate in front of it stays there too, so
//!   the thread is not woken at every submission.
//! - `tick` and `crate::descriptor::stage::sweep` (`host.rs:775-777`): they
//!   run at every submission, not once a second, and the staged views' sweep
//!   is part of a submission's own bookkeeping.
//!
//! Why it holds on another thread, at another moment than "before a
//! submission starts":
//! - Each part lets go only of what nothing names: no list (a list holds
//!   what it names until it is settled and reset), no descriptor slot, and
//!   nothing used for seconds. Each look decides under the lock of what it
//!   takes, the lock every other thread hands objects out under.
//! - What goes, goes by [`crate::host::retire`], which keeps it until every
//!   submission begun, and those queued, has finished: the same rule from
//!   any thread.
//! - The spare pools it trims hold only what has finished on the card; they
//!   are taken under their own locks, held for a few pointer moves, and what
//!   goes is dropped after the lock.
//! - Passes are one at a time (one thread), and a sweep asked for while one
//!   is still going replaces any not yet begun: the newest wins, and passes
//!   never pile up ([`Line`]).
//!
//! Locks: the windows' look takes its table's lock for the one look, as it
//! does inline; the two upload trims and the card spares are tried and
//! passed by when busy. A pass that works more than [`SLICE`] yields between
//! its steps ([`slice`]): on a 6-core CPU the list threads have the cores
//! first. (`slice` is never called with a lock held.)

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Whether the whole sweep goes to its thread (`LARP_SWEEP_OFF_THREAD=1`).
pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LARP_SWEEP_OFF_THREAD").is_some_and(|v| v == "1"))
}

/// The work due, newest: a word given never waits on the thread (an atomic),
/// and one given while another waits replaces it.
pub(super) struct Line {
    whole: AtomicU64,
    worker: OnceLock<std::thread::Thread>,
    /// Words that replaced one not yet begun.
    replaced: AtomicU64,
}

impl Line {
    pub(super) const fn new() -> Self {
        Self { whole: AtomicU64::new(0), worker: OnceLock::new(), replaced: AtomicU64::new(0) }
    }

    /// The thread that takes the work: woken by every word.
    pub(super) fn serve_here(&self) {
        let _ = self.worker.set(std::thread::current());
    }

    /// A whole sweep, asked for at `now` (in ms). True if it replaced one
    /// not yet begun.
    pub(super) fn ask_whole(&self, now: u64) -> bool {
        let replaced = self.whole.swap(now.max(1), Ordering::AcqRel) != 0;
        if replaced {
            self.replaced.fetch_add(1, Ordering::Relaxed);
        }
        self.wake();
        replaced
    }


    fn wake(&self) {
        if let Some(worker) = self.worker.get() {
            worker.unpark();
        }
    }

    /// What is due, taken; `None` if nothing is.
    pub(super) fn take(&self) -> Option<u64> {
        let whole = self.whole.swap(0, Ordering::AcqRel);
        (whole != 0).then_some(whole)
    }

    /// What is due next, waited for: called by the thread of
    /// [`Self::serve_here`]. (An unpark before the park lets it through.)
    pub(super) fn next(&self) -> u64 {
        loop {
            if let Some(whole) = self.take() {
                return whole;
            }
            std::thread::park();
        }
    }
}

static LINE: Line = Line::new();

/// Whether the sweep's thread is there, made at the first call.
fn thread() -> bool {
    static MADE: OnceLock<bool> = OnceLock::new();
    *MADE.get_or_init(|| {
        let made = std::thread::Builder::new().name("larp-sweep".into()).spawn(run).is_ok();
        if made {
            tracing::info!("the sweep's thread is made: the once-a-second sweep runs there (LARP_SWEEP_OFF_THREAD)");
        } else {
            tracing::warn!("the sweep's thread was not made; the sweep stays on the submitting thread");
        }
        made
    })
}

fn run() {
    {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        // SAFETY: this thread's own priority.
        unsafe { let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL); };
    }
    HERE.set(true);
    LINE.serve_here();
    loop {
        LINE.next();
        SLICES.with_borrow_mut(|s| *s = Slices::begin("the pass's start"));
        super::sweep_pass();
        let done = SLICES.with_borrow_mut(Slices::end);
        STATS.pass(&done);
        line();
    }
}

/// Asks for a whole sweep at `now`; false if there is no thread for it (the
/// caller sweeps itself). Never waits.
pub(super) fn ask(now: u64) -> bool {
    if !thread() {
        return false;
    }
    LINE.ask_whole(now);
    true
}

thread_local! {
    static HERE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SLICES: std::cell::RefCell<Slices> = std::cell::RefCell::new(Slices::begin(""));
}

/// Whether this is the sweep's thread.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn here() -> bool {
    HERE.get()
}

/// Work between yields, at most.
pub(super) const SLICE: Duration = Duration::from_millis(5);
/// The yield.
const YIELD: Duration = Duration::from_millis(1);

/// A pass's time: work (yields left out), its steps, and its yields.
#[derive(Debug)]
pub(super) struct Slices {
    step: &'static str,
    step_work: Duration,
    /// Since the last yield or step's end.
    mark: Instant,
    since_yield: Duration,
    work: Duration,
    longest_step: (Duration, &'static str),
    yields: u64,
}

impl Slices {
    pub(super) fn begin(step: &'static str) -> Self {
        Self {
            step,
            step_work: Duration::ZERO,
            mark: Instant::now(),
            since_yield: Duration::ZERO,
            work: Duration::ZERO,
            longest_step: (Duration::ZERO, ""),
            yields: 0,
        }
    }

    fn run(&mut self) {
        let now = Instant::now();
        let ran = now - self.mark;
        self.step_work += ran;
        self.since_yield += ran;
        self.mark = now;
    }

    fn close_step(&mut self) {
        if self.step_work > self.longest_step.0 {
            self.longest_step = (self.step_work, self.step);
        }
        self.step_work = Duration::ZERO;
    }

    /// Between two pieces of work: the step is `step` from here on; past
    /// `most` of work since the last yield, `pause` is called (the yield).
    pub(super) fn between(&mut self, step: &'static str, most: Duration, pause: impl FnOnce()) {
        self.run();
        if step != self.step {
            self.close_step();
            self.step = step;
        }
        if self.since_yield >= most {
            self.work += std::mem::take(&mut self.since_yield);
            pause();
            self.yields += 1;
            self.mark = Instant::now();
        }
    }

    pub(super) fn end(&mut self) -> Self {
        self.run();
        self.close_step();
        self.work += std::mem::take(&mut self.since_yield);
        std::mem::replace(self, Self::begin(""))
    }
}

/// On the sweep's thread, between two pieces of a pass (never with a lock
/// held): the step is `step` from here on, and past [`SLICE`] of work the
/// thread yields. Elsewhere nothing.
pub(super) fn slice(step: &'static str) {
    if here() {
        SLICES.with_borrow_mut(|s| s.between(step, SLICE, || std::thread::sleep(YIELD)));
    }
}

/// Since the last `sweep aside:` line.
struct Stats {
    passes: AtomicU64,
    work_us: AtomicU64,
    longest_pass_us: AtomicU64,
    yields: AtomicU64,
    asks: AtomicU64,
    submit_us: AtomicU64,
    line_at: AtomicU64,
}

static STATS: Stats = Stats {
    passes: AtomicU64::new(0),
    work_us: AtomicU64::new(0),
    longest_pass_us: AtomicU64::new(0),
    yields: AtomicU64::new(0),
    asks: AtomicU64::new(0),
    submit_us: AtomicU64::new(0),
    line_at: AtomicU64::new(0),
};

impl Stats {
    fn pass(&self, done: &Slices) {
        let us = done.work.as_micros() as u64;
        self.passes.fetch_add(1, Ordering::Relaxed);
        self.work_us.fetch_add(us, Ordering::Relaxed);
        self.longest_pass_us.fetch_max(us, Ordering::Relaxed);
        self.yields.fetch_add(done.yields, Ordering::Relaxed);
    }
}

/// The submitting thread's time on the sweep's duties (with [`on`]: the gate
/// and the word).
pub(super) fn submit_side(took: Duration) {
    STATS.asks.fetch_add(1, Ordering::Relaxed);
    STATS.submit_us.fetch_add(took.as_micros() as u64, Ordering::Relaxed);
}

/// The `sweep aside:` line, at most once a second, from the sweep's thread.
fn line() {
    let now = super::now_ms();
    let at = STATS.line_at.load(Ordering::Relaxed);
    if now < at + 1000 {
        return;
    }
    STATS.line_at.store(now, Ordering::Relaxed);
    let take = |a: &AtomicU64| a.swap(0, Ordering::Relaxed);
    let ms = |us: u64| us as f64 / 1e3;
    tracing::info!(
        "sweep aside: {} passes, {:.1} ms of work (longest pass {:.1} ms), {} yields, {} replaced before they began; the submitting thread {:.2} ms on sweep duties in {} words",
        take(&STATS.passes),
        ms(take(&STATS.work_us)),
        ms(take(&STATS.longest_pass_us)),
        take(&STATS.yields),
        take(&LINE.replaced),
        ms(take(&STATS.submit_us)),
        take(&STATS.asks),
    );
}

#[cfg(test)]
mod tests {
    use super::{Line, Slices};
    use std::sync::mpsc;
    use std::time::Duration;

    fn leaked() -> &'static Line {
        Box::leak(Box::new(Line::new()))
    }

    /// A whole sweep asked for runs on the thread that serves the line, not
    /// on the one that asked.
    #[test]
    fn a_sweep_asked_for_is_taken_by_the_serving_thread() {
        let line = leaked();
        let me = std::thread::current().id();
        let (ready, is_ready) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            line.serve_here();
            ready.send(()).unwrap();
            (std::thread::current().id(), line.next())
        });
        is_ready.recv().unwrap();
        assert!(!line.ask_whole(1234));
        let (them, due) = worker.join().unwrap();
        assert_ne!(them, me);
        assert_eq!(due, 1234);
    }

    /// Sweeps asked for while a pass runs do not pile up: the newest
    /// replaces any not yet begun, and the asker never waits for the pass.
    #[test]
    fn sweeps_asked_while_a_pass_runs_never_wait_and_the_newest_wins() {
        let line = leaked();
        let (began, has_begun) = mpsc::channel();
        let (go, may_go) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            line.serve_here();
            let mut seen = Vec::new();
            for _ in 0..2 {
                seen.push(line.next());
                began.send(()).unwrap();
                // The pass stands here until the test lets it go.
                may_go.recv().unwrap();
            }
            seen
        });
        line.ask_whole(1);
        has_begun.recv().unwrap();
        // The first pass is running and stands; three words come meanwhile,
        // each at once (were any to wait for the pass, this would hang).
        let (said, all_said) = mpsc::channel();
        std::thread::spawn(move || {
            assert!(!line.ask_whole(2));
            assert!(line.ask_whole(3));
            assert!(line.ask_whole(4));
            said.send(()).unwrap();
        });
        all_said.recv_timeout(Duration::from_secs(5)).expect("asking waited for the pass");
        go.send(()).unwrap();
        has_begun.recv().unwrap();
        go.send(()).unwrap();
        assert_eq!(worker.join().unwrap(), vec![1, 4]);
        assert_eq!(line.replaced.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert!(line.take().is_none());
    }

    /// Nothing asked: the thread finds nothing and would park; a word given
    /// before it parks is not lost.
    #[test]
    fn a_word_given_before_the_thread_parks_is_not_lost() {
        let line = leaked();
        let (found_nothing, arrived) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            line.serve_here();
            // It arrives at the wait with nothing to do.
            assert!(line.take().is_none());
            found_nothing.send(()).unwrap();
            line.next()
        });
        arrived.recv().unwrap();
        line.ask_whole(9);
        assert_eq!(worker.join().unwrap(), 9);
    }

    /// A pass yields once its work since the last yield passes the slice,
    /// between steps; the yields' own time is not counted as work.
    #[test]
    fn a_long_pass_yields_between_slices_and_counts_only_its_work() {
        // Work is a spin (a sleep is 15.6 ms on Windows at its default
        // resolution); the slice is wide, for a loaded runner.
        let work = |ms: u64| {
            let began = std::time::Instant::now();
            while began.elapsed() < Duration::from_millis(ms) {
                std::hint::spin_loop();
            }
        };
        const MOST: Duration = Duration::from_millis(20);
        let mut s = Slices::begin("first");
        let mut paused = 0;
        work(2);
        s.between("second", MOST, || paused += 1);
        assert_eq!(paused, 0, "2 ms of work is under the slice");
        work(25);
        s.between("second", MOST, || {
            paused += 1;
            std::thread::sleep(Duration::from_millis(300));
        });
        assert_eq!(paused, 1, "27 ms of work is over it");
        work(1);
        let done = s.end();
        assert_eq!(done.yields, 1);
        assert!(done.work >= Duration::from_millis(28), "{:?}", done.work);
        assert!(done.work < Duration::from_millis(300), "the yield counted as work: {:?}", done.work);
        assert_eq!(done.longest_step.1, "second");
    }
}
