// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Worker threads and the queue idle ones take plans from.

// Each queue's `pending` count changes under that queue's lock, so the guards are held to the
// end of their blocks on purpose.
#![allow(
    clippy::significant_drop_tightening,
    reason = "a queue's pending count must change under the lock that guards the queue"
)]

use core::cell::OnceCell;
use core::num::NonZeroUsize;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;

use super::job::{JobRef, StackJob};
use super::region::{Region, scoped};
use crate::busy;
use crate::claim::{Body, Claimer};
use crate::error::PoolError;
use crate::slot::{Slots, finished, lock};

/// Jobs the queue holds before it grows: the nesting of `join` the sort and the BLAKE3 split
/// reach stays well below it, so a steady-state `join` allocates nothing.
const JOB_QUEUE_CAPACITY: usize = 1024;

/// Jobs a worker's own queue holds before it grows.
const LOCAL_CAPACITY: usize = 256;

/// Plan invitations the shared queue holds before it grows. A plan posts at most one fewer
/// than the pool's threads, and idle workers drain stale ones, so a steady state stays well
/// below it.
const SHARED_CAPACITY: usize = 1024;

/// A closure every worker runs once, first, on its own thread.
type StartHandler = Arc<dyn Fn(usize) + Send + Sync>;

struct Queue {
    /// Plans any idle worker may help with.
    shared: VecDeque<Arc<Region>>,
    /// Plans one worker must take part in, by worker index. Only the broadcast that holds
    /// the gate posts here, and unless a panic cancels it, it returns only after every copy
    /// was taken, so each queue holds at most one live plan. A cancelled broadcast's copies
    /// stay until their workers take them and find the plan exhausted.
    directed: Vec<VecDeque<Arc<Region>>>,
    /// Closures an idle worker may run, each waited for by the frame that owns it.
    jobs: VecDeque<JobRef>,
    /// Whether a broadcast holds the pool's broadcast gate.
    broadcasting: bool,
    shutdown: bool,
}

/// One worker's queue of jobs and a count of them that idle workers read without locking, so
/// that looking for work does not contend with the owner.
#[repr(align(128))]
struct Local {
    jobs: Mutex<VecDeque<JobRef>>,
    len: AtomicUsize,
}

/// What the workers and the pool handle share.
pub(super) struct Shared {
    threads: usize,
    queue: Mutex<Queue>,
    wake: Condvar,
    /// Workers waiting for the broadcast gate, woken when it opens or when a broadcast hands
    /// them a directed plan. Kept apart from `wake`, so a wake meant for an idle worker is
    /// never spent on one of them.
    gate: Condvar,
    /// Workers asleep waiting for a plan, kept under `queue`'s lock and read without it.
    idle: AtomicUsize,
    /// The closures each worker's own `join` calls queued, which idle workers steal from the
    /// front; the owner pushes and takes back at the end.
    locals: Vec<Local>,
    /// Items queued, so a worker that polls before sleeping sees new work without the lock.
    pending: AtomicUsize,
    /// Idle workers polling for work instead of sleeping.
    spinners: AtomicUsize,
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
        {
            let mut queue = lock(&self.queue);
            queue.shared.extend((0..copies).map(|_| Arc::clone(region)));
            self.pending.fetch_add(copies, Ordering::Release);
        }
        // Read after the push: a worker that slept before it is counted, and one that has
        // not yet slept finds the plan queued when it looks.
        let idle = self.idle.load(Ordering::Relaxed);
        for _ in 0..copies.min(idle) {
            self.wake.notify_one();
        }
    }

    /// Queue `job` for an idle worker and wake one if any sleeps.
    fn push_job(&self, job: JobRef) {
        {
            let mut queue = lock(&self.queue);
            queue.jobs.push_back(job);
            self.pending.fetch_add(1, Ordering::Release);
        }
        self.wake_for_job();
    }

    /// Queue `job` on worker `index`'s own queue, where idle workers steal it from.
    fn push_local(&self, index: usize, job: JobRef) {
        {
            let local = &self.locals[index];
            let mut jobs = lock(&local.jobs);
            jobs.push_back(job);
            local.len.fetch_add(1, Ordering::Release);
            self.pending.fetch_add(1, Ordering::Release);
        }
        self.wake_for_job();
    }

    /// Remove `job` from worker `index`'s own queue if no worker has stolen it, so its owner
    /// may run it in place and no thread holds a pointer to it. Jobs a `join` queues are
    /// taken back in reverse order, so an unstolen job is the last one.
    fn take_local(&self, index: usize, job: &JobRef) -> bool {
        let local = &self.locals[index];
        let mut jobs = lock(&local.jobs);
        if jobs.back().is_some_and(|queued| queued.is(job)) {
            jobs.pop_back();
            local.len.fetch_sub(1, Ordering::Relaxed);
            self.pending.fetch_sub(1, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    /// Take the oldest job from another worker's queue without waiting for its lock.
    fn steal(&self, index: usize) -> Option<JobRef> {
        // Thieves that start at different victims do not all contend for the same one.
        let first = self.pending.load(Ordering::Relaxed).wrapping_mul(index | 1);
        for step in 1..self.threads {
            let victim = (index + (first + step) % (self.threads - 1) + 1) % self.threads;
            let local = &self.locals[victim];
            if local.len.load(Ordering::Acquire) > 0
                && let Ok(mut jobs) = local.jobs.try_lock()
                && let Some(job) = jobs.pop_front()
            {
                local.len.fetch_sub(1, Ordering::Relaxed);
                self.pending.fetch_sub(1, Ordering::Relaxed);
                return Some(job);
            }
        }
        None
    }

    /// Run one job stolen from another worker's queue, if any; whether one ran.
    #[allow(
        unsafe_code,
        reason = "the worker that steals a job reference is that job's one runner; the owner's \
                  frame outlives the run (see the job module)"
    )]
    fn run_stolen(&self, index: usize) -> bool {
        let Some(job) = self.steal(index) else {
            return false;
        };
        // SAFETY: this worker removed the reference from its owner's queue, so it is the
        // job's one runner, and the owner returns only after seeing the job finish.
        unsafe { job.run() };
        true
    }

    /// Wake a sleeper for a queued job unless a polling worker will take it.
    ///
    /// The `spinners` read is relaxed, so on a weakly ordered target it may miss a worker
    /// that has just stopped polling and is about to look at the queues. The cost is only a
    /// missed wake: the job stays queued, its owner takes it back and runs it in place
    /// (`take_local`), and the next push or the sleeper's final look at the queues finds it.
    /// No result changes and nothing waits on the missed wake, so a full fence on the push
    /// path, paid on every `join`, buys nothing.
    fn wake_for_job(&self) {
        if self.spinners.load(Ordering::Relaxed) == 0 && self.idle.load(Ordering::Relaxed) > 0 {
            self.wake_one();
        }
    }

    /// Wake one sleeper. Taking the queue lock first orders the wake after any sleeper's
    /// check of `pending` and before its wait, so the wake cannot be lost.
    fn wake_one(&self) {
        drop(lock(&self.queue));
        self.wake.notify_one();
    }

    /// Hand `region` to each worker but `except`, which must each take part once.
    fn post_directed(&self, region: &Arc<Region>, except: usize) {
        {
            let mut queue = lock(&self.queue);
            for (index, directed) in queue.directed.iter_mut().enumerate() {
                if index != except {
                    directed.push_back(Arc::clone(region));
                    self.pending.fetch_add(1, Ordering::Release);
                }
            }
        }
        self.wake.notify_all();
        self.gate.notify_all();
    }

    /// Take the pool's broadcast gate for worker `index`, which belongs to this pool and is
    /// inside no plan, taking part in the broadcast that holds the gate while waiting.
    ///
    /// A broadcast needs every other worker to take its directed copy, and its owner takes
    /// no other work until they have. Two broadcasts in flight at once could each wait for
    /// the other's owner, so one holds the gate at a time, and it is taken before any copy
    /// is posted. A worker waiting here takes the copy the holder posts to it, so the holder
    /// never waits on a waiter.
    fn enter_broadcast(&self, index: usize) -> BroadcastGate<'_> {
        let mut queue = lock(&self.queue);
        loop {
            if !queue.broadcasting {
                queue.broadcasting = true;
                return BroadcastGate(self);
            }
            if let Some(region) = queue.directed[index].pop_front() {
                self.pending.fetch_sub(1, Ordering::Relaxed);
                drop(queue);
                region.participate();
                queue = lock(&self.queue);
            } else {
                // The gate and the directed queue change under this lock, and both changes
                // notify `gate` after them, so the wake cannot be lost.
                queue = self
                    .gate
                    .wait(queue)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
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

/// The pool's broadcast gate, held by one broadcast and opened on drop, including an unwind.
struct BroadcastGate<'a>(&'a Shared);

impl Drop for BroadcastGate<'_> {
    fn drop(&mut self) {
        lock(&self.0.queue).broadcasting = false;
        self.0.gate.notify_all();
    }
}

/// How many times an idle worker looks for new work before it sleeps.
const SPIN_ROUNDS: u32 = 4096;

/// What an idle worker takes from the queue.
enum Work {
    Region(Arc<Region>),
    Job(JobRef),
}

/// Take the next job, directed plan or shared plan for worker `index`, if any is queued.
fn pop_work(shared: &Shared, queue: &mut Queue, index: usize) -> Option<Work> {
    let work = queue.jobs.pop_back().map(Work::Job).or_else(|| {
        queue.directed[index]
            .pop_front()
            .or_else(|| queue.shared.pop_front())
            .map(Work::Region)
    })?;
    shared.pending.fetch_sub(1, Ordering::Relaxed);
    Some(work)
}

/// Take queued work without blocking on a lock another thread holds.
fn poll_work(shared: &Shared, index: usize) -> Option<Work> {
    if let Some(job) = shared.steal(index) {
        return Some(Work::Job(job));
    }
    let mut queue = shared.queue.try_lock().ok()?;
    pop_work(shared, &mut queue, index)
}

/// The next plan or job this worker should run, waiting for one; `None` once the pool is
/// shutting down.
///
/// A worker that finishes work looks for more without the queue lock, so that workers that
/// finish together do not queue up on it. Only one about to sleep takes the lock.
fn next_work(shared: &Shared, index: usize) -> Option<Work> {
    loop {
        if shared.pending.load(Ordering::Acquire) > 0
            && let Some(work) = poll_work(shared, index)
        {
            return Some(work);
        }
        shared.idle.fetch_add(1, Ordering::Relaxed);
        // Plans arrive in bursts, and waking a sleeper costs far more than a short plan
        // takes, so an idle worker polls for queued work before sleeping. Polling reads
        // counters and takes a lock only when work is visible, so many pollers do not
        // contend with the workers that queue it.
        shared.spinners.fetch_add(1, Ordering::AcqRel);
        for _ in 0..SPIN_ROUNDS {
            if shared.pending.load(Ordering::Acquire) > 0
                && let Some(work) = poll_work(shared, index)
            {
                shared.idle.fetch_sub(1, Ordering::Relaxed);
                // Keep the chain of pollers going: the next one finds its work without
                // a wake and a sleeper is woken when none polls.
                if shared.spinners.fetch_sub(1, Ordering::AcqRel) == 1
                    && shared.pending.load(Ordering::Relaxed) > 0
                {
                    shared.wake_one();
                }
                return Some(work);
            }
            std::hint::spin_loop();
        }
        shared.spinners.fetch_sub(1, Ordering::AcqRel);
        let mut queue = lock(&shared.queue);
        let found = if queue.shutdown {
            shared.idle.fetch_sub(1, Ordering::Relaxed);
            return None;
        } else if let Some(work) = pop_work(shared, &mut queue, index) {
            Some(work)
        } else {
            shared.steal(index).map(Work::Job)
        };
        if let Some(work) = found {
            shared.idle.fetch_sub(1, Ordering::Relaxed);
            return Some(work);
        }
        drop(
            shared
                .wake
                .wait(queue)
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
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
    /// [`PoolError::ZeroThreads`] for a count of zero; [`PoolError::Allocation`] when the
    /// tables for that many workers cannot be allocated, before any thread starts;
    /// [`PoolError::Spawn`] when the operating system refuses a thread, in which case the
    /// workers already started are stopped.
    pub fn build(self) -> Result<Pool, PoolError> {
        let threads = match self.threads {
            Some(0) => return Err(PoolError::ZeroThreads),
            Some(threads) => threads,
            None => default_threads(),
        };
        // Every table sized by the thread count is reserved first, so a count no allocator can
        // hold is a typed refusal before any thread starts.
        let mut directed = Vec::new();
        directed
            .try_reserve_exact(threads)
            .map_err(PoolError::Allocation)?;
        directed.extend((0..threads).map(|_| VecDeque::with_capacity(1)));
        let mut locals = Vec::new();
        locals
            .try_reserve_exact(threads)
            .map_err(PoolError::Allocation)?;
        locals.extend((0..threads).map(|_| Local {
            jobs: Mutex::new(VecDeque::with_capacity(LOCAL_CAPACITY)),
            len: AtomicUsize::new(0),
        }));
        let mut handles = Vec::new();
        handles
            .try_reserve_exact(threads)
            .map_err(PoolError::Allocation)?;
        let shared = Arc::new(Shared {
            threads,
            queue: Mutex::new(Queue {
                shared: VecDeque::with_capacity(SHARED_CAPACITY),
                jobs: VecDeque::with_capacity(JOB_QUEUE_CAPACITY),
                directed,
                broadcasting: false,
                shutdown: false,
            }),
            wake: Condvar::new(),
            gate: Condvar::new(),
            idle: AtomicUsize::new(0),
            locals,
            pending: AtomicUsize::new(0),
            spinners: AtomicUsize::new(0),
            start: self.start,
        });
        // Built first so that a failed spawn below drops it, which stops the workers
        // already started.
        let mut pool = Pool {
            shared: Arc::clone(&shared),
            handles,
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
        // Checked under the startup lock, so a configuration that loses a race is refused
        // before it starts any thread or runs its start handler.
        let _startup = lock(&DEFAULT_STARTUP);
        if DEFAULT.get().is_some() {
            return Err(PoolError::DefaultAlreadyStarted);
        }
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
    /// [`PoolError::NestedInstall`] when the caller is a worker of a different pool, and
    /// [`PoolError::BroadcastInsidePlan`] as for the free function [`broadcast`].
    pub fn broadcast<R: Send>(&self, f: impl Fn(usize) -> R + Sync) -> Result<Vec<R>, PoolError> {
        self.install(|| broadcast(&f))?
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        lock(&self.shared.queue).shutdown = true;
        self.shared.wake.notify_all();
        let current = std::thread::current().id();
        for handle in self.handles.drain(..) {
            // The last owner of a pool can be one of its own workers; a thread cannot join
            // itself, so that worker is left to exit once it returns to its loop and sees the
            // shutdown flag.
            if handle.thread().id() == current {
                continue;
            }
            // A worker catches every panic a plan raises and aborts the process on a start
            // handler's, so a join failure has no payload worth reporting from a destructor.
            let _ = handle.join();
        }
    }
}

static DEFAULT: OnceLock<Pool> = OnceLock::new();

/// Serializes the one build of the default pool: the first parallel work and an explicit
/// configuration race to start it, and only the winner starts threads.
static DEFAULT_STARTUP: Mutex<()> = Mutex::new(());

/// The host's thread count, read once: the lookup can read cgroup files.
fn default_threads() -> usize {
    static HOST: OnceLock<usize> = OnceLock::new();
    *HOST.get_or_init(|| std::thread::available_parallelism().map_or(1, NonZeroUsize::get))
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
    let _startup = lock(&DEFAULT_STARTUP);
    if let Some(pool) = DEFAULT.get() {
        return Ok(pool);
    }
    // A failed build leaves the default unset, so a later call tries again.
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
///
/// It is also `None` inside a plan of one chunk started outside every pool: that plan runs
/// on the calling thread (unless the default pool has a start handler), not on a worker. On a
/// host with one thread no default pool starts, so every plan, `join` and `broadcast` started
/// outside every pool runs on the calling thread and this is `None` throughout.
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
    // Every route below runs the body marked busy, the owner's share included, so whether a
    // `broadcast` inside a chunk is refused does not depend on which thread ran the chunk.
    let marked = |claimer: &Claimer<'_>| busy::run_busy(|| body(claimer));
    let body: &Body<'_> = &marked;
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
/// An unwinding panic in either is resumed on the caller after both have finished, `a`'s
/// first; under `panic = "abort"` a panic ends the process at once.
///
/// # Panics
///
/// Resumes a panic raised by a closure, after the running chunks finish. Called from a
/// thread outside every pool it starts the default pool on first use, and panics if the
/// operating system refuses a worker thread; call [`init`](crate::init) at startup to get
/// that failure as an error instead.
pub fn join<A, B, RA, RB>(a: A, b: B) -> (RA, RB)
where
    A: FnOnce() -> RA + Send,
    B: FnOnce() -> RB + Send,
    RA: Send,
    RB: Send,
{
    let Some((shared, index)) = current_worker() else {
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
    // `b` runs marked busy whichever thread takes it.
    let job = StackJob::new(move || busy::run_busy(b));
    let queued = job.job_ref();
    shared.push_local(index, queued);
    let left = catch_unwind(AssertUnwindSafe(a));
    if shared.take_local(index, &queued) {
        // No idle worker took `b`: run it in place.
        job.run_here();
    } else {
        // Stolen: run other workers' queued jobs while it finishes.
        job.wait_helping(|| shared.run_stolen(index));
    }
    crate::in_place::settle_pair(left, job.into_outcome())
}

/// Run `f` once on every worker of the current pool, with the worker's index, and return
/// the results in worker order. From a thread outside any pool it runs on the default pool.
///
/// It is for per-thread setup and for starting the pool before a measurement; an `f` that
/// waits for another worker's `f` may wait forever if that worker is busy.
///
/// Broadcasts on one pool run one at a time, whether they come from threads outside it or
/// from closures [`Pool::install`] runs on it; a worker waiting its turn takes part in the
/// broadcast that runs, so concurrent callers all complete.
///
/// # Errors
///
/// [`PoolError::BroadcastInsidePlan`] when called from inside a chunk of a plan or the second
/// closure of a `join`, where the thread that started that work waits and cannot take part.
///
/// # Panics
///
/// Resumes a panic raised by `f`. Called from a thread outside every pool it starts the
/// default pool on first use, and panics if the operating system refuses a worker thread;
/// call [`init`] at startup to get that failure as an error instead.
pub fn broadcast<R: Send>(f: impl Fn(usize) -> R + Sync) -> Result<Vec<R>, PoolError> {
    broadcast_dyn(&f)
}

fn broadcast_dyn<R: Send>(f: &(dyn Fn(usize) -> R + Sync)) -> Result<Vec<R>, PoolError> {
    // Checked before anything else, so the refusal does not depend on whether this thread
    // is a worker or on how many workers there are.
    if busy::is_busy() {
        return Err(PoolError::BroadcastInsidePlan);
    }
    let Some((shared, me)) = current_worker() else {
        return match default_pool() {
            Some(pool) => pool.shared.ship(|| broadcast_dyn(f)),
            None => Ok(vec![busy::run_busy(|| f(0))]),
        };
    };
    // Liveness: the gate holder waits only for every other worker to take its directed copy
    // and finish `f`. A worker idle in `next_work` or waiting for the gate takes the copy.
    // A worker running other work returns to one of those: that work is a chunk, a joined
    // closure or a plan this worker owns, none of which may broadcast (they are busy), and
    // each completes by running its own chunks and jobs. `f` runs busy too, on any number of
    // workers, so a broadcast inside it is refused instead of waiting for the gate its own
    // thread holds. Only an `install` closure that blocks outside the pool can hold a worker
    // away, as with any closure that never returns.
    let _gate = shared.enter_broadcast(me);
    // Dropped with its values under `catch_unwind` if `f` panics, so a result whose
    // destructor panics cannot start a second unwind.
    let slots = Slots::new(shared.threads);
    let body = |claimer: &Claimer<'_>| {
        if claimer.claim().is_some()
            && let Some(index) = current_thread_index()
        {
            slots.put(index, busy::run_busy(|| f(index)));
        }
    };
    let payload = scoped(shared.threads, &body, |region| {
        shared.post_directed(region, me);
        region.run_owner();
    });
    if let Some(payload) = payload {
        resume_unwind(payload);
    }
    Ok(slots.into_vec())
}
