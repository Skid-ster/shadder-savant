//! A list's heap buffer-view pass done on a thread of ours while the title
//! records (`draw::State::heap_buffers`).
//!
//! Design only for now: the pass still runs inline at `draw.rs:4630`. This
//! module holds the handoff (`Coming`) and the ordering seam (`Pending`) the
//! pass would use behind the reserved flag `LARP_HEAP_PASS_ASIDE` (default
//! off), and the tests of that seam. Why it is not wired into the pass, and
//! what blocks it, is in `state/proposals/impl-aside-heap.md`.
//!
//! Shape (from the fork's `host/aside.rs`): the worker finds the host copies
//! and ranges to refresh and returns them; the list only waits for them and
//! puts them among its steps at the place the pass began, so the order the
//! card runs the list in does not change.

use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};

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
        let mut found = self.found.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(found) = found.take() {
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
    coming: Arc<Coming<Vec<T>>>,
}

impl<T: Send + 'static> Pending<T> {
    /// Begins `work`; its steps belong at `at` in the list's steps, the
    /// length they had when the pass began.
    pub(crate) fn new(at: usize, work: impl FnOnce() -> Vec<T> + Send + 'static) -> Self {
        Self {
            at,
            coming: begin(work),
        }
    }

    /// Waits for what was found and only returns it.
    pub(crate) fn take(self) -> Vec<T> {
        self.coming.wait()
    }

    /// Waits for what was found and puts it at its place among `steps` (a
    /// step recorded after the pass stays after it).
    pub(crate) fn splice(self, steps: &mut Vec<T>) {
        let found = self.coming.wait();
        let at = self.at.min(steps.len());
        steps.splice(at..at, found);
    }
}
