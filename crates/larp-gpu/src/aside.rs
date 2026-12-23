//! A list's heap buffer-view pass done on a thread of ours while the title
//! records (`draw::State::heap_buffers`).
//!
//! The pass still runs inline at `draw.rs:4684`; this module holds the
//! handoff (`Coming`), the ordering seam (`Pending`) and the wait accounting
//! (`WAITED`) the pass uses when it is done beside a list, behind
//! `LARP_HEAP_PASS_ASIDE` (default off: [`on`]). Why the pass is not wired
//! into it yet, and what blocks that, is in
//! `state/proposals/impl-aside-heap.md`.
//!
//! Shape (from the fork's `host/aside.rs`): the worker finds the host copies
//! and ranges to refresh and returns them; the list only waits for them and
//! puts them among its steps at the place the pass began, so the order the
//! card runs the list in does not change.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};

/// Since the last frame line: microseconds lists waited for a pass beside
/// them (the fork's `WAITED`, `host/aside.rs:23`).
pub(crate) static WAITED: AtomicU64 = AtomicU64::new(0);

/// Whether the heap buffer-view pass may be done beside a list:
/// `LARP_HEAP_PASS_ASIDE=1`. Default off: the pass is not wired to it yet, so
/// asking for the pass where it is must change nothing (the fork defaults on,
/// `host/aside.rs:46-49`; this tree has no proof for that yet).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LARP_HEAP_PASS_ASIDE").is_some_and(|v| v == "1"))
}

/// What a pass beside a list found, until the list waits for it.
pub(crate) struct Coming<T> {
    found: Mutex<Option<T>>,
    ready: Condvar,
}

impl<T> Coming<T> {
    /// What was found. The caller waits here at its list's close (or at its
    /// submission), never while the title is held on something the worker
    /// needs.
    pub(crate) fn wait(&self) -> T {
        let began = std::time::Instant::now();
        let mut found = self.found.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(found) = found.take() {
                WAITED.fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
                return found;
            }
            found = self.ready.wait(found).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn found(&self, what: T) {
        *self.found.lock().unwrap_or_else(|e| e.into_inner()) = Some(what);
        self.ready.notify_all();
    }
}

type Job = Box<dyn FnOnce() + Send>;

/// Starts `work` on the thread for it, one job after another; here and now
/// if there is no such thread. A panic of the work is caught: the list that
/// waits goes on with nothing found (as the fork's `unwrap_or_default`).
pub(crate) fn begin<T: Default + Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Arc<Coming<T>> {
    static THREAD: OnceLock<Option<Mutex<mpsc::Sender<Job>>>> = OnceLock::new();
    let coming = Arc::new(Coming {
        found: Mutex::new(None),
        ready: Condvar::new(),
    });
    let told = coming.clone();
    let job: Job = Box::new(move || {
        let found =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or_default();
        told.found(found);
    });
    let thread = THREAD.get_or_init(|| {
        let (send, jobs) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("larp-aside".into())
            .spawn(move || jobs.into_iter().for_each(|job| job()))
            .ok()
            .map(|_| Mutex::new(send))
    });
    match thread {
        Some(send) => {
            if let Err(job) = send.lock().unwrap_or_else(|e| e.into_inner()).send(job) {
                (job.0)();
            }
        }
        None => job(),
    }
    coming
}

/// A pass begun beside a list: the index in the list's steps it belongs at,
/// and what it finds.
pub(crate) struct Pending<T> {
    at: usize,
    found: Found<T>,
}

/// What a pass has to give: a wait on the worker, or (the pass not moved)
/// what it found here and now.
enum Found<T> {
    Beside(Arc<Coming<Vec<T>>>),
    Here(Vec<T>),
}

impl<T: Send + 'static> Pending<T> {
    /// Begins `work`; its steps belong at `at` in the list's steps, the
    /// length they had when the pass began.
    pub(crate) fn new(at: usize, work: impl FnOnce() -> Vec<T> + Send + 'static) -> Self {
        Self {
            at,
            found: Found::Beside(begin(work)),
        }
    }

    /// As [`new`](Self::new) when `beside`; otherwise `work` runs here and
    /// now, on the thread that records, which is the pass as it was.
    pub(crate) fn beside(beside: bool, at: usize, work: impl FnOnce() -> Vec<T> + Send + 'static) -> Self {
        if beside {
            Self::new(at, work)
        } else {
            Self {
                at,
                found: Found::Here(work()),
            }
        }
    }

    /// Waits for what was found and only returns it.
    pub(crate) fn take(self) -> Vec<T> {
        match self.found {
            Found::Beside(coming) => coming.wait(),
            Found::Here(found) => found,
        }
    }

    /// Waits for what was found and puts it at its place among `steps` (a
    /// step recorded after the pass stays after it).
    pub(crate) fn splice(self, steps: &mut Vec<T>) {
        let at = self.at;
        let found = self.take();
        let at = at.min(steps.len());
        steps.splice(at..at, found);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;

    /// The pass beside runs on our worker, not on the thread that records;
    /// without the flag it stays where it is (the default-off behaviour).
    #[test]
    fn beside_runs_the_pass_on_another_thread_and_off_runs_it_here() {
        let recording = std::thread::current().id();
        let ran = Arc::new(Mutex::new(None));
        let seen = ran.clone();
        let found = Pending::beside(true, 0, move || {
            *seen.lock().unwrap() = Some(std::thread::current().id());
            vec![1u32]
        })
        .take();
        assert_eq!(found, [1]);
        let ran = ran.lock().unwrap().expect("the pass beside never ran");
        assert_ne!(ran, recording, "the pass beside ran on the recording thread");

        let ran = Arc::new(Mutex::new(None));
        let seen = ran.clone();
        let found = Pending::beside(false, 0, move || {
            *seen.lock().unwrap() = Some(std::thread::current().id());
            vec![2u32]
        })
        .take();
        assert_eq!(found, [2]);
        assert_eq!(ran.lock().unwrap().expect("the inline pass never ran"), recording);
    }

    #[test]
    fn beside_and_inline_find_the_same() {
        assert_eq!(
            Pending::beside(true, 0, || vec![10, 11, 12]).take(),
            Pending::beside(false, 0, || vec![10, 11, 12]).take()
        );
    }

    /// Two passes begun by one list, spliced in the reverse of the order they
    /// began: each goes back to the index it began at, and a step recorded
    /// between them stays between them (the fork's `host.rs:12592-12612`).
    #[test]
    fn two_passes_spliced_out_of_order_keep_the_recorded_order() {
        let mut steps: Vec<u32> = vec![99];
        let first = Pending::new(0, || vec![10, 11]);
        let second = Pending::new(steps.len(), || vec![20, 21]);
        second.splice(&mut steps);
        first.splice(&mut steps);
        assert_eq!(steps, [10, 11, 99, 20, 21]);

        // Both begun at the same place: the one spliced first still ends
        // after the one that began first.
        let mut steps: Vec<u32> = Vec::new();
        let first = Pending::new(0, || vec![10, 11]);
        let second = Pending::new(0, || vec![20, 21]);
        second.splice(&mut steps);
        first.splice(&mut steps);
        assert_eq!(steps, [10, 11, 20, 21]);
    }

    /// Without the pass beside, the splice is the same splice.
    #[test]
    fn a_pass_not_beside_splices_at_the_same_place() {
        let mut steps: Vec<u32> = vec![1, 2];
        Pending::beside(false, 1, || vec![3]).splice(&mut steps);
        assert_eq!(steps, [1, 3, 2]);
    }

    /// The list that waits is counted, as the fork counts it (`WAITED`).
    #[test]
    fn a_list_that_waits_for_the_pass_is_counted() {
        let before = WAITED.load(Ordering::Relaxed);
        let (go, wait) = mpsc::channel::<()>();
        let pending = Pending::new(0, move || {
            let _ = wait.recv();
            vec![7u32]
        });
        let waiting = std::thread::spawn(move || pending.take());
        std::thread::sleep(std::time::Duration::from_millis(10));
        go.send(()).unwrap();
        assert_eq!(waiting.join().unwrap(), [7]);
        assert!(
            WAITED.load(Ordering::Relaxed) - before >= 1_000,
            "a wait of 10 ms was not counted"
        );
    }
}
