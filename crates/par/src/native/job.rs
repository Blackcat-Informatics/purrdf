// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! One closure run on another thread while its owner holds it on the stack.
//!
//! A [`StackJob`] lives in its owner's frame and allocates nothing. A [`JobRef`] to it sits
//! in the pool's queue until a worker pops it, which makes that worker the job's one runner.
//! The owner either removes the reference itself before anyone pops it, and runs the job in
//! place, or parks until the runner reports completion.
//!
//! # Why the frame outlives every use of the pointer
//!
//! The runner touches the job's closure and result slot, then publishes completion with one
//! store to the job's `done` flag, then wakes the waiter through a [`Thread`] handle it cloned
//! before it started. The store is the runner's last access to the job: the waiter returns
//! from its frame only after it reads `done` as set, and the wake touches only the handle,
//! which the runner owns. Nothing inside the frame is released after the store, which is what
//! a mutex or condition variable in the frame could not promise: its release may wake a
//! waiter after the waiter has already seen the state it protects and returned.
//!
//! Each argument below is for one operation:
//!
//! * [`JobRef::run`] is called by the thread that popped the reference. A reference is popped
//!   once, under the queue lock, so there is one runner; the owner has not returned because
//!   it removes an unpopped reference or waits for `done`, and the runner has not set it.
//! * [`StackJob::run_here`] is called by the one thread that holds the job: the runner, or
//!   the owner after it removed the reference from the queue. The closure and the result are
//!   behind mutexes that are released before `done` is stored.
//! * [`StackJob::wait`] returns only after it read `done` as set with acquire ordering, which
//!   pairs with the runner's release store, so the result is visible. A stale wake left by an
//!   earlier job only makes the waiter check the flag again.
//! * Each job has its own flag, so a thread that waits for a job while an earlier job of its
//!   own is still running on another thread is not woken into the wrong one.

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread::Thread;

use super::busy;
use crate::slot::lock;

/// What a job's closure returned, or the panic it raised.
pub(super) type Outcome<R> = Result<R, Box<dyn Any + Send + 'static>>;

/// A type-erased pointer to a [`StackJob`] and the function that runs it.
#[derive(Clone, Copy)]
pub(super) struct JobRef {
    data: *const (),
    run: unsafe fn(*const ()),
}

// SAFETY: a `JobRef` is a pointer to a `StackJob` whose closure and result are `Send`, and
// the job is shared only through its mutexes and its flag. The owner keeps the job alive
// until the one thread that popped the reference has set the flag (see the module
// documentation).
unsafe impl Send for JobRef {}

impl JobRef {
    /// Whether both references name the same job.
    pub(super) fn is(&self, other: &Self) -> bool {
        core::ptr::eq(self.data, other.data)
    }

    /// Run the job and report completion to its owner.
    ///
    /// # Safety
    ///
    /// The caller must be the only thread that popped this reference from the queue, and must
    /// not have run it before.
    pub(super) unsafe fn run(self) {
        // SAFETY: the caller is the one runner, and the owner has not returned: it waits for
        // the flag this call sets last.
        unsafe { (self.run)(self.data) }
    }
}

/// A closure and its result slot, owned by the frame that waits for it.
pub(super) struct StackJob<F, R> {
    func: Mutex<Option<F>>,
    result: Mutex<Option<Outcome<R>>>,
    done: AtomicBool,
    /// The owner's thread, woken when `done` is set.
    waiter: Thread,
}

/// How many times `wait` polls the completion flag before it parks.
const SPIN_ROUNDS: u32 = 8192;

impl<F: FnOnce() -> R + Send, R: Send> StackJob<F, R> {
    pub(super) fn new(func: F) -> Self {
        Self {
            func: Mutex::new(Some(func)),
            result: Mutex::new(None),
            done: AtomicBool::new(false),
            waiter: std::thread::current(),
        }
    }

    /// A reference a worker can run. It must not outlive `self`, which [`Self::wait`] and the
    /// owner's removal of an unpopped reference ensure.
    pub(super) fn job_ref(&self) -> JobRef {
        JobRef {
            data: core::ptr::from_ref(self).cast(),
            run: Self::run_erased,
        }
    }

    /// The function a [`JobRef`] calls: run the closure, then report completion.
    ///
    /// # Safety
    ///
    /// `data` points to a live `Self` until the store to `done` in this function; see
    /// [`JobRef::run`].
    unsafe fn run_erased(data: *const ()) {
        // SAFETY: `job_ref` stored a pointer to a `Self`, and the owner keeps it live until
        // `done` is set below.
        let job = unsafe { &*data.cast::<Self>() };
        // Cloned before the closure runs; after the store the job may be gone.
        let waiter = job.waiter.clone();
        {
            // The owner waits for this closure, so it takes no work meanwhile.
            let _busy = busy::enter();
            job.run_here();
        }
        job.done.store(true, Ordering::Release);
        // Last access to the job was the store; the wake uses the cloned handle only.
        waiter.unpark();
    }

    /// Run the closure on this thread and store what it returned.
    pub(super) fn run_here(&self) {
        let func = lock(&self.func).take();
        if let Some(func) = func {
            let outcome = catch_unwind(AssertUnwindSafe(func));
            *lock(&self.result) = Some(outcome);
        }
    }

    /// Wait until the thread that popped the reference has run the job.
    pub(super) fn wait(&self) {
        self.wait_helping(|| false);
    }

    /// Like [`Self::wait`], but while the job is not done it calls `help`, which runs other
    /// work and returns whether it did.
    pub(super) fn wait_helping(&self, mut help: impl FnMut() -> bool) {
        // The thread that runs the job is usually about to finish, and parking costs more
        // than the wait, so poll first.
        let mut idle_rounds = 0;
        while !self.done.load(Ordering::Acquire) {
            if help() {
                idle_rounds = 0;
            } else if idle_rounds < SPIN_ROUNDS {
                idle_rounds += 1;
                std::hint::spin_loop();
            } else {
                std::thread::park();
            }
        }
    }

    /// What the closure returned, once it ran.
    pub(super) fn into_outcome(self) -> Outcome<R> {
        self.result
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .expect("INVARIANT: the job ran, either here or on the thread `wait` waited for")
    }
}

#[cfg(test)]
mod tests {
    use super::StackJob;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A wake that arrives before the waiter parks is not lost: the runner finishes the job
    /// and unparks the owner while the owner is still away from `wait`, and `wait` then
    /// returns at once because it reads `done` before it parks. A lost wake would park the
    /// owner forever, and the test would hang.
    #[test]
    fn a_wake_before_the_waiter_parks_is_not_lost() {
        let job = StackJob::new(|| 7_u32);
        let queued = job.job_ref();
        std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    // SAFETY: this thread is the job's one runner, and the owner waits below.
                    unsafe { queued.run() }
                })
                .join()
                .expect("the runner finishes");
        });
        job.wait();
        assert_eq!(job.into_outcome().expect("the closure returned"), 7);
    }

    /// A wake that arrives after the waiter parked ends the wait: the runner starts only
    /// when the owner has spun through its polling rounds and parked, so the owner is woken
    /// from `park`, not caught by the flag check.
    #[test]
    fn a_wake_after_the_waiter_parks_ends_the_wait() {
        let parked = AtomicBool::new(false);
        let job = StackJob::new(|| 9_u32);
        let queued = job.job_ref();
        std::thread::scope(|scope| {
            let parked = &parked;
            scope.spawn(move || {
                while !parked.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                // The owner publishes `parked` just before `wait`; give it time to exhaust its
                // spin rounds and park, then run the job.
                std::thread::sleep(std::time::Duration::from_millis(200));
                // SAFETY: this thread is the job's one runner, and the owner waits below.
                unsafe { queued.run() }
            });
            parked.store(true, Ordering::Release);
            job.wait();
        });
        assert_eq!(job.into_outcome().expect("the closure returned"), 9);
    }
}
