//! Threads that stay: the bands of a live frame are worked by a few threads
//! kept between one stage and the next, where every stage of every frame
//! used to start its own and wait for them to end (some ten to twenty
//! threads a frame, at 60 to 120 frames a second).
//!
//! [`run`] is what [`std::thread::scope`] was to its callers: it returns
//! when every job has ended, and a job that panicked panics the caller. The
//! caller works jobs itself from the first moment and takes whatever no
//! thread has begun, so a job never waits for a thread to wake, two callers
//! at once cannot hold each other up, and with no thread to be had at all
//! the caller does the whole of it.
//!
//! This is the one place in this crate with `unsafe`: a job borrows from its
//! caller's stack, and a thread that outlives the call cannot be given such a
//! borrow by the type system. See [`Call`] for why it is sound.

use std::any::Any;
use std::collections::VecDeque;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

/// The cores of this machine, asked once: on Linux the answer is put together
/// from the scheduler and several files of the control groups at every call,
/// and it is wanted for each stage of each frame and each step of a slider.
pub(crate) fn cores() -> usize {
    static CORES: OnceLock<usize> = OnceLock::new();
    *CORES.get_or_init(|| std::thread::available_parallelism().map_or(1, |n| n.get()))
}

/// The most threads kept. More jobs than this and the caller are shared out
/// among them all the same, a thread taking the next when it has ended one.
const MOST_WORKERS: usize = 7;
/// How long a thread with nothing to do stays: long past the gap between two
/// frames, and gone soon after the live picture is.
const IDLE: Duration = Duration::from_secs(10);
/// Calls waiting for a thread beyond this are not queued: their callers work
/// them, and the queue stays short whatever happens to the threads.
const MOST_QUEUED: usize = 64;

/// A lock that is taken whatever happened to the thread that held it last:
/// nothing here is left half done by a panic (jobs run outside the locks).
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

type Job<'a> = dyn Fn(usize) + Sync + 'a;

/// One [`run`]: its job and how far it has got.
///
/// # Why the borrow may be forgotten
///
/// `job` points into the stack of the thread inside [`run`], with its
/// lifetime taken off. It is called in one place, [`Call::work`], and only
/// for an index handed out by [`Call::claim`], which counts the job as
/// running under the lock before it is begun. [`run`] does not return, by
/// return or by panic, before it has (1) stopped further indices from being
/// handed out, by closing the call, and (2) seen the count of running jobs at
/// nought, both under the lock `claim` takes ([`Wait`]). So every use of the pointer lies within
/// the call it was made for. A thread that still holds this `Call` afterwards
/// (it is counted by reference for that reason) is refused by `claim` and
/// never touches `job`.
struct Call {
    job: *const Job<'static>,
    jobs: usize,
    progress: Mutex<Progress>,
    ended: Condvar,
}

#[derive(Default)]
struct Progress {
    /// The next job nobody has taken; `jobs` when there is none.
    next: usize,
    /// Jobs taken and not yet ended.
    running: usize,
    /// What the first job to panic panicked with.
    panic: Option<Box<dyn Any + Send>>,
}

// SAFETY: the pointer is to a `Sync` closure, so calling it from several
// threads at once is what it allows; that it is still alive when called is
// the invariant described at `Call`. Everything else is behind the mutex.
unsafe impl Send for Call {}
// SAFETY: as above.
unsafe impl Sync for Call {}

impl Call {
    fn claim(&self) -> Option<usize> {
        let mut progress = lock(&self.progress);
        (progress.next < self.jobs).then(|| {
            progress.next += 1;
            progress.running += 1;
            progress.next - 1
        })
    }

    /// Take jobs and do them until there are none left to take. A job that
    /// panics closes the call: the rest of it is not begun.
    fn work(&self) {
        while let Some(index) = self.claim() {
            // SAFETY: `index` was claimed, so the call this pointer was made
            // for is still waiting for this job to end (see `Call`).
            let job = unsafe { &*self.job };
            let outcome = catch_unwind(AssertUnwindSafe(|| job(index)));
            let mut progress = lock(&self.progress);
            if let Err(panic) = outcome {
                progress.next = self.jobs;
                progress.panic.get_or_insert(panic);
            }
            progress.running -= 1;
            if progress.running == 0 {
                self.ended.notify_all();
            }
        }
    }
}

struct Pool {
    state: Mutex<State>,
    wanted: Condvar,
}

struct State {
    queue: VecDeque<Arc<Call>>,
    workers: usize,
}

static POOL: Pool = Pool {
    state: Mutex::new(State {
        queue: VecDeque::new(),
        workers: 0,
    }),
    wanted: Condvar::new(),
};

impl Pool {
    /// Ask for `helpers` threads to join `call`, starting threads up to that
    /// number where fewer are kept.
    fn offer(&'static self, call: &Arc<Call>, helpers: usize) {
        let helpers = helpers.min(MOST_WORKERS);
        let start = {
            let mut state = lock(&self.state);
            if state.queue.len() + helpers > MOST_QUEUED {
                return;
            }
            for _ in 0..helpers {
                state.queue.push_back(call.clone());
            }
            let start = helpers.saturating_sub(state.workers);
            state.workers += start;
            start
        };
        for _ in 0..helpers {
            self.wanted.notify_one();
        }
        for _ in 0..start {
            let started = std::thread::Builder::new()
                .name("frame-bands".to_owned())
                .spawn(move || self.serve());
            if started.is_err() {
                // No thread to be had: the caller works what this one would
                // have.
                lock(&self.state).workers -= 1;
            }
        }
    }

    /// A kept thread: work the calls that ask, and end after [`IDLE`] with
    /// nothing asked. Nothing waits for these threads, so they do not keep
    /// the program from ending.
    fn serve(&self) {
        let mut state = lock(&self.state);
        loop {
            if let Some(call) = state.queue.pop_front() {
                drop(state);
                call.work();
                drop(call);
                state = lock(&self.state);
                continue;
            }
            let (next, waited) = self
                .wanted
                .wait_timeout(state, IDLE)
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
            if waited.timed_out() && state.queue.is_empty() {
                state.workers -= 1;
                return;
            }
        }
    }
}

/// Call `job(0)`, `job(1)` ... `job(jobs - 1)`, each once, on this thread and
/// on the kept ones, and return when all have ended. If a job panics, the
/// jobs not yet begun are left out and the panic is passed on to the caller
/// once the ones running have ended.
pub(crate) fn run(jobs: usize, job: &Job<'_>) {
    if jobs <= 1 {
        if jobs == 1 {
            job(0);
        }
        return;
    }
    // SAFETY: only the lifetime changes. The pointer is not used after this
    // function has returned or unwound: see `Call`, and the wait below.
    let job: *const Job<'static> =
        unsafe { std::mem::transmute::<*const Job<'_>, *const Job<'static>>(job) };
    let call = Arc::new(Call {
        job,
        jobs,
        progress: Mutex::new(Progress::default()),
        ended: Condvar::new(),
    });
    // From here on nothing leaves this function, by return or by panic,
    // before the call is closed and its running jobs have ended.
    let waited = Wait(&call);
    POOL.offer(&call, jobs - 1);
    // `work` catches what a job panics with; when it returns there is no
    // job left to take.
    call.work();
    drop(waited);
    let panic = lock(&call.progress).panic.take();
    if let Some(panic) = panic {
        resume_unwind(panic);
    }
}

/// Closes a call and waits for the jobs of it that run, when dropped.
struct Wait<'a>(&'a Call);

impl Drop for Wait<'_> {
    fn drop(&mut self) {
        let mut progress = lock(&self.0.progress);
        progress.next = self.0.jobs;
        while progress.running > 0 {
            progress = self
                .0
                .ended
                .wait(progress)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn every_job_runs_exactly_once() {
        for jobs in [0usize, 1, 2, 3, 6, 8, 40] {
            let counts: Vec<AtomicUsize> = (0..jobs).map(|_| AtomicUsize::new(0)).collect();
            run(jobs, &|index| {
                counts[index].fetch_add(1, Ordering::Relaxed);
            });
            assert!(
                counts.iter().all(|c| c.load(Ordering::Relaxed) == 1),
                "{jobs} jobs"
            );
        }
    }

    #[test]
    fn jobs_may_borrow_from_the_caller_again_and_again() {
        // The kept threads see a new borrow at every call; a use of an old
        // one would read a vector that is gone.
        for round in 0..200usize {
            let values: Vec<usize> = (0..6).map(|i| i + round).collect();
            let sum = AtomicUsize::new(0);
            run(values.len(), &|index| {
                sum.fetch_add(values[index], Ordering::Relaxed);
            });
            assert_eq!(sum.into_inner(), values.iter().sum::<usize>());
        }
    }

    #[test]
    fn a_panicking_job_panics_the_caller_after_the_others_have_ended() {
        let ended = AtomicUsize::new(0);
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            run(6, &|index| {
                if index == 3 {
                    panic!("job three");
                }
                std::thread::sleep(Duration::from_millis(5));
                ended.fetch_add(1, Ordering::Relaxed);
            });
        }));
        let panic = outcome.expect_err("the panic is passed on");
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"job three"));
        // Whatever was begun has ended by now: nothing is still running
        // with a borrow of `ended`.
        let seen = ended.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(ended.load(Ordering::Relaxed), seen);
        // And the threads are fit for the next call.
        let after = AtomicUsize::new(0);
        run(6, &|_| {
            after.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(after.into_inner(), 6);
    }

    #[test]
    fn callers_at_once_each_get_all_of_their_jobs() {
        std::thread::scope(|scope| {
            for caller in 0..8usize {
                scope.spawn(move || {
                    for round in 0..100usize {
                        let sum = AtomicUsize::new(0);
                        run(5, &|index| {
                            sum.fetch_add(index + caller + round, Ordering::Relaxed);
                        });
                        assert_eq!(sum.into_inner(), 10 + 5 * (caller + round));
                    }
                });
            }
        });
    }

    #[test]
    fn a_job_may_itself_share_work_out() {
        let sum = AtomicUsize::new(0);
        run(4, &|_| {
            run(4, &|index| {
                sum.fetch_add(index, Ordering::Relaxed);
            });
        });
        assert_eq!(sum.into_inner(), 4 * 6);
    }
}
