// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Worker threads and the queue idle ones take plans from.

use core::cell::OnceCell;
use core::num::NonZeroUsize;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;

use super::job::{JobRef, StackJob};
use super::region::{Region, scoped};
use crate::claim::{Body, Claimer};
use crate::error::PoolError;
use crate::slot::{finished, lock};

/// Jobs the queue holds before it grows: the nesting of `join` the sort and the BLAKE3 split
/// reach stays well below it, so a steady-state `join` allocates nothing.
const JOB_QUEUE_CAPACITY: usize = 1024;

/// A closure every worker runs once, first, on its own thread.
type StartHandler = Arc<dyn Fn(usize) + Send + Sync>;

struct Queue {
    /// Plans any idle worker may help with.
    shared: VecDeque<Arc<Region>>,
    /// Plans one worker must take part in, by worker index.
    directed: Vec<VecDeque<Arc<Region>>>,
    /// Closures an idle worker may run, each waited for by the frame that owns it.
    jobs: VecDeque<JobRef>,
    shutdown: bool,
}

/// What the workers and the pool handle share.
pub(super) struct Shared {
    threads: usize,
    queue: Mutex<Queue>,
    wake: Condvar,
    /// Workers asleep waiting for a plan, kept under `queue`'s lock and read without it.
    idle: AtomicUsize,
    start: Option<StartHandler>,
}

/// The pool a thread belongs to and its index in it, set once when a worker starts.
struct Worker {
    shared: Arc<Shared>,
    index: usize,
}

std::thread_local! {
    static WORKER: OnceCell<Worker> = const { OnceCell::new() };
}

fn current_worker() -> Option<(Arc<Shared>, usize)> {
    WORKER.with(|cell| {
        cell.get()
            .map(|worker| (Arc::clone(&worker.shared), worker.index))
    })
}

impl Shared {
    /// Invite `copies` idle workers to help with `region`, waking as many sleepers.
    fn post(&self, region: &Arc<Region>, copies: usize) {
        lock(&self.queue)
            .shared
            .extend((0..copies).map(|_| Arc::clone(region)));
        // Read after the push: a worker that slept before it is counted, and one that has
        // not yet slept finds the plan queued when it looks.
        let idle = self.idle.load(Ordering::Relaxed);
        for _ in 0..copies.min(idle) {
            self.wake.notify_one();
        }
    }

    /// Queue `job` for an idle worker and wake one if any sleeps.
    fn push_job(&self, job: JobRef) {
        lock(&self.queue).jobs.push_back(job);
        if self.idle.load(Ordering::Relaxed) > 0 {
            self.wake.notify_one();
        }
    }

    /// Remove `job` from the queue if no worker has popped it, so its owner may run it in
    /// place and no thread holds a pointer to it.
    fn take_job(&self, job: &JobRef) -> bool {
        let mut queue = lock(&self.queue);
        match queue.jobs.iter().rposition(|queued| queued.is(job)) {
            Some(position) => {
                queue.jobs.remove(position);
                true
            }
            None => false,
        }
    }

    /// Hand `region` to each worker but `except`, which must each take part once.
    fn post_directed(&self, region: &Arc<Region>, except: usize) {
        {
            let mut queue = lock(&self.queue);
            for (index, directed) in queue.directed.iter_mut().enumerate() {
                if index != except {
                    directed.push_back(Arc::clone(region));
                }
            }
        }
        self.wake.notify_all();
    }

    /// Run `body` on this pool from a worker of it: the calling worker takes part and idle
    /// workers are invited to. Returns once every chunk is done; resumes the first panic.
    fn run_on_worker(&self, total: usize, body: &Body<'_>) {
        if total <= 1 || self.threads == 1 {
            let next = AtomicUsize::new(0);
            body(&Claimer::new(&next, total));
            return;
        }
        let helpers = (total - 1).min(self.threads - 1);
        let payload = scoped(total, body, |region| {
            self.post(region, helpers);
            region.run_owner();
        });
        if let Some(payload) = payload {
            resume_unwind(payload);
        }
    }

    /// Run `body` on this pool's workers from a thread outside the pool: the caller waits
    /// and every chunk runs on a worker. Resumes the first panic.
    fn run_from_outside(&self, total: usize, body: &Body<'_>) {
        let helpers = total.min(self.threads);
        let payload = scoped(total, body, |region| self.post(region, helpers));
        if let Some(payload) = payload {
            resume_unwind(payload);
        }
    }

    /// Run `f` on one of this pool's workers and wait for it, from a thread outside the
    /// pool.
    fn ship<R: Send>(&self, f: impl FnOnce() -> R + Send) -> R {
        let job = Mutex::new(Some(f));
        let out = Mutex::new(None);
        let body = |claimer: &Claimer<'_>| {
            if claimer.claim().is_some() {
                let f = lock(&job).take();
                if let Some(f) = f {
                    let value = f();
                    *lock(&out) = Some(value);
                }
            }
        };
        let payload = scoped(1, &body, |region| self.post(region, 1));
        if let Some(payload) = payload {
            resume_unwind(payload);
        }
        finished(out)
    }
}

/// What an idle worker takes from the queue.
enum Work {
    Region(Arc<Region>),
    Job(JobRef),
}

/// The next plan or job this worker should run, waiting for one; `None` once the pool is
/// shutting down.
#[allow(
    clippy::significant_drop_tightening,
    reason = "the queue guard is the condition variable's guard, held across the whole wait loop"
)]
fn next_work(shared: &Shared, index: usize) -> Option<Work> {
    let mut queue = lock(&shared.queue);
    loop {
        if queue.shutdown {
            return None;
        }
        if let Some(job) = queue.jobs.pop_back() {
            return Some(Work::Job(job));
        }
        if let Some(region) = queue.directed[index]
            .pop_front()
            .or_else(|| queue.shared.pop_front())
        {
            return Some(Work::Region(region));
        }
        shared.idle.fetch_add(1, Ordering::Relaxed);
        queue = shared
            .wake
            .wait(queue)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        shared.idle.fetch_sub(1, Ordering::Relaxed);
    }
}

#[allow(
    unsafe_code,
    reason = "the worker that pops a job reference is that job's one runner; the owner's frame \
              outlives the run (see the job module)"
)]
fn worker_main(shared: &Arc<Shared>, index: usize) {
    let worker = Worker {
        shared: Arc::clone(shared),
        index,
    };
    WORKER.with(|cell| {
        // A thread is started once and sets this once, so the cell is empty.
        let _ = cell.set(worker);
    });
    if let Some(start) = &shared.start
        && catch_unwind(AssertUnwindSafe(|| start(index))).is_err()
    {
        // A worker that cannot be set up would leave plans waiting on a thread that never
        // runs them; stopping the process is the only honest outcome.
        std::process::abort();
    }
    while let Some(work) = next_work(shared, index) {
        match work {
            Work::Region(region) => region.participate(),
            // SAFETY: this worker popped the reference, so it is the job's one runner, and
            // the job's owner returns only after removing an unpopped reference or after
            // seeing the job finish.
            Work::Job(job) => unsafe { job.run() },
        }
    }
}

/// Builds a [`Pool`].
#[derive(Clone)]
pub struct PoolBuilder {
    threads: Option<usize>,
    start: Option<StartHandler>,
}

impl core::fmt::Debug for PoolBuilder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PoolBuilder")
            .field("threads", &self.threads)
            .field("start_handler", &self.start.is_some())
            .finish()
    }
}

impl PoolBuilder {
    pub(super) const fn new() -> Self {
        Self {
            threads: None,
            start: None,
        }
    }

    /// The number of worker threads. Unset, it is the host's available parallelism.
    ///
    /// A count of zero is refused when the pool is built.
    #[must_use]
    pub const fn threads(mut self, threads: usize) -> Self {
        self.threads = Some(threads);
        self
    }

    /// A closure each worker runs once on its own thread before it takes any work, with the
    /// worker's index. It sets up per-thread state, such as a floating-point environment.
    ///
    /// The handler must not panic: a worker that cannot be set up stops the process.
    #[must_use]
    pub fn start_handler(mut self, handler: impl Fn(usize) + Send + Sync + 'static) -> Self {
        self.start = Some(Arc::new(handler));
        self
    }

    /// Start the workers.
    ///
    /// # Errors
    ///
    /// [`PoolError::ZeroThreads`] for a count of zero; [`PoolError::Spawn`] when the
    /// operating system refuses a thread, in which case the workers already started are
    /// stopped.
    pub fn build(self) -> Result<Pool, PoolError> {
        let threads = match self.threads {
            Some(0) => return Err(PoolError::ZeroThreads),
            Some(threads) => threads,
            None => default_threads(),
        };
        let shared = Arc::new(Shared {
            threads,
            queue: Mutex::new(Queue {
                shared: VecDeque::new(),
                jobs: VecDeque::with_capacity(JOB_QUEUE_CAPACITY),
                directed: (0..threads).map(|_| VecDeque::new()).collect(),
                shutdown: false,
            }),
            wake: Condvar::new(),
            idle: AtomicUsize::new(0),
            start: self.start,
        });
        // Built first so that a failed spawn below drops it, which stops the workers
        // already started.
        let mut pool = Pool {
            shared: Arc::clone(&shared),
            handles: Vec::with_capacity(threads),
        };
        for index in 0..threads {
            let worker_shared = Arc::clone(&shared);
            let handle = std::thread::Builder::new()
                .name(format!("purrdf-par-{index}"))
                .spawn(move || worker_main(&worker_shared, index))
                .map_err(PoolError::Spawn)?;
            pool.handles.push(handle);
        }
        Ok(pool)
    }

    /// Start the workers and make them the default pool, the one parallel work uses on a
    /// thread that belongs to no pool.
    ///
    /// # Errors
    ///
    /// As [`build`](Self::build), and [`PoolError::DefaultAlreadyStarted`] when the default
    /// pool already exists.
    pub fn build_default(self) -> Result<(), PoolError> {
        let pool = self.build()?;
        DEFAULT
            .set(pool)
            .map_err(|_| PoolError::DefaultAlreadyStarted)
    }
}

/// A fixed set of worker threads that run parallel work.
///
/// Dropping the pool stops and joins its workers.
#[derive(Debug)]
pub struct Pool {
    shared: Arc<Shared>,
    handles: Vec<JoinHandle<()>>,
}

impl core::fmt::Debug for Shared {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Shared")
            .field("threads", &self.threads)
            .finish_non_exhaustive()
    }
}

impl Pool {
    /// A pool of `threads` workers.
    ///
    /// # Errors
    ///
    /// As [`PoolBuilder::build`].
    pub fn new(threads: usize) -> Result<Self, PoolError> {
        Self::builder().threads(threads).build()
    }

    /// A builder for a pool with a start handler or the host's thread count.
    #[must_use]
    pub const fn builder() -> PoolBuilder {
        PoolBuilder::new()
    }

    /// The number of worker threads.
    #[must_use]
    pub fn threads(&self) -> usize {
        self.shared.threads
    }

    /// Run `f` on one of this pool's workers and return what it returns.
    ///
    /// Parallel work `f` starts runs on this pool, [`current_num_threads`] inside `f` is
    /// this pool's thread count, and [`current_thread_index`] is `Some`. Called from a
    /// worker of this pool, `f` runs in place. A panic in `f` is resumed on the caller.
    ///
    /// # Errors
    ///
    /// [`PoolError::NestedInstall`] when the caller is a worker of a different pool.
    pub fn install<R: Send>(&self, f: impl FnOnce() -> R + Send) -> Result<R, PoolError> {
        match current_worker() {
            Some((shared, _)) if Arc::ptr_eq(&shared, &self.shared) => Ok(f()),
            Some(_) => Err(PoolError::NestedInstall),
            None => Ok(self.shared.ship(f)),
        }
    }

    /// Run `f` once on every worker of this pool, with the worker's index, and return the
    /// results in worker order.
    ///
    /// # Errors
    ///
    /// [`PoolError::NestedInstall`] when the caller is a worker of a different pool.
    pub fn broadcast<R: Send>(&self, f: impl Fn(usize) -> R + Sync) -> Result<Vec<R>, PoolError> {
        self.install(|| broadcast(&f))
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        lock(&self.shared.queue).shutdown = true;
        self.shared.wake.notify_all();
        for handle in self.handles.drain(..) {
            // A worker catches every panic a plan raises and aborts the process on a start
            // handler's, so a join failure has no payload worth reporting from a destructor.
            let _ = handle.join();
        }
    }
}

static DEFAULT: OnceLock<Pool> = OnceLock::new();

fn default_threads() -> usize {
    std::thread::available_parallelism().map_or(1, NonZeroUsize::get)
}

/// The default pool, started with the host's thread count if nothing configured it, or
/// `None` on a host with a single thread, where parallel work runs inline.
fn default_pool() -> Option<&'static Pool> {
    if let Some(pool) = DEFAULT.get() {
        return Some(pool);
    }
    if default_threads() == 1 {
        return None;
    }
    Some(
        start_default()
            .unwrap_or_else(|error| panic!("purrdf-par could not start its default pool: {error}")),
    )
}

fn start_default() -> Result<&'static Pool, PoolError> {
    if let Some(pool) = DEFAULT.get() {
        return Ok(pool);
    }
    let pool = Pool::builder().build()?;
    Ok(DEFAULT.get_or_init(|| pool))
}

/// Start the default pool now, with the host's thread count, so a failure to start threads
/// is an error here rather than a panic in the first parallel work.
///
/// # Errors
///
/// [`PoolError::Spawn`] when the operating system refuses a thread.
pub fn init() -> Result<(), PoolError> {
    if default_threads() == 1 {
        return Ok(());
    }
    start_default().map(|_| ())
}

/// The number of threads parallel work started here runs on: the pool of the current
/// worker, else the default pool.
#[must_use]
pub fn current_num_threads() -> usize {
    WORKER
        .with(|cell| cell.get().map(|worker| worker.shared.threads))
        .or_else(|| DEFAULT.get().map(Pool::threads))
        .unwrap_or_else(default_threads)
}

/// The index of the current thread among its pool's workers, or `None` on a thread that
/// belongs to no pool.
#[must_use]
pub fn current_thread_index() -> Option<usize> {
    WORKER.with(|cell| cell.get().map(|worker| worker.index))
}

/// Run a chunk plan: `body` runs once on each participating thread and claims chunk
/// indexes until none is left. A one-chunk plan started outside every pool runs on the
/// caller unless the default pool has a start handler.
pub(crate) fn run_region(total: usize, body: &Body<'_>) {
    if total == 0 {
        return;
    }
    if let Some((shared, _)) = current_worker() {
        shared.run_on_worker(total, body);
    } else if let Some(pool) = default_pool()
        && !(total == 1 && pool.shared.start.is_none())
    {
        // One chunk has nothing to share, so a handoff is pure cost; it stays on the caller
        // unless the pool's start handler gives its workers state the chunk may rely on.
        pool.shared.run_from_outside(total, body);
    } else {
        let next = AtomicUsize::new(0);
        body(&Claimer::new(&next, total));
    }
}

/// Run `a` and `b`, `b` on an idle worker when one exists and in place otherwise, and
/// return both results.
///
/// It cannot deadlock from a worker: the caller never waits for `b` unless `b` is already
/// running on another thread, and a thread that runs `b` waits for nothing the caller holds.
/// A panic in either is resumed on the caller after both have finished, `a`'s first.
pub fn join<A, B, RA, RB>(a: A, b: B) -> (RA, RB)
where
    A: FnOnce() -> RA + Send,
    B: FnOnce() -> RB + Send,
    RA: Send,
    RB: Send,
{
    let Some((shared, _)) = current_worker() else {
        return match default_pool() {
            Some(pool) => {
                // The caller belongs to no pool, so the whole `join` runs on a worker.
                let job = StackJob::new(move || join(a, b));
                pool.shared.push_job(job.job_ref());
                job.wait();
                match job.into_outcome() {
                    Ok(pair) => pair,
                    Err(payload) => resume_unwind(payload),
                }
            }
            None => crate::in_place::join(a, b),
        };
    };
    if shared.threads == 1 || shared.idle.load(Ordering::Relaxed) == 0 {
        return crate::in_place::join(a, b);
    }
    let job = StackJob::new(b);
    let queued = job.job_ref();
    shared.push_job(queued);
    let left = catch_unwind(AssertUnwindSafe(a));
    if shared.take_job(&queued) {
        // No idle worker took `b`: run it in place.
        job.run_here();
    } else {
        job.wait();
    }
    match (left, job.into_outcome()) {
        (Ok(left), Ok(right)) => (left, right),
        (Err(own), _) | (Ok(_), Err(own)) => resume_unwind(own),
    }
}

/// Run `f` once on every worker of the current pool, with the worker's index, and return
/// the results in worker order. From a thread outside any pool it runs on the default pool.
///
/// It is for per-thread setup and for starting the pool before a measurement; an `f` that
/// waits for another worker's `f` may wait forever if that worker is busy.
pub fn broadcast<R: Send>(f: impl Fn(usize) -> R + Sync) -> Vec<R> {
    broadcast_dyn(&f)
}

fn broadcast_dyn<R: Send>(f: &(dyn Fn(usize) -> R + Sync)) -> Vec<R> {
    let Some((shared, _)) = current_worker() else {
        return match default_pool() {
            Some(pool) => pool.shared.ship(|| broadcast_dyn(f)),
            None => vec![f(0)],
        };
    };
    let slots: Vec<Mutex<Option<R>>> = (0..shared.threads).map(|_| Mutex::new(None)).collect();
    let body = |claimer: &Claimer<'_>| {
        if claimer.claim().is_some()
            && let Some(index) = current_thread_index()
        {
            let value = f(index);
            *lock(&slots[index]) = Some(value);
        }
    };
    let me = current_thread_index().unwrap_or(0);
    let payload = scoped(shared.threads, &body, |region| {
        shared.post_directed(region, me);
        region.run_owner();
    });
    if let Some(payload) = payload {
        resume_unwind(payload);
    }
    slots.into_iter().map(finished).collect()
}
