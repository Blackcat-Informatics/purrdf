// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! One closure run on another thread while its owner holds it on the stack.
//!
//! A [`StackJob`] lives in its owner's frame and allocates nothing. A [`JobRef`] to it sits
//! in the pool's queue until a worker pops it, which makes that worker the job's one runner.
//! The owner either removes the reference itself before anyone pops it, and runs the job in
//! place, or waits for the runner to finish, so the frame outlives every use of the pointer.

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Condvar, Mutex, PoisonError};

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
// the job is shared only through its mutexes. The owner keeps the job alive until the one
// thread that popped the reference has finished with it (see the module documentation).
unsafe impl Send for JobRef {}

impl JobRef {
    /// Whether both references name the same job.
    pub(super) fn is(&self, other: &Self) -> bool {
        core::ptr::eq(self.data, other.data)
    }

    /// Run the job.
    ///
    /// # Safety
    ///
    /// The caller must be the only thread that popped this reference from the queue, and the
    /// owner of the job must not have returned: the owner returns only after it removed the
    /// reference itself or [`StackJob::wait`] saw this call finish.
    pub(super) unsafe fn run(self) {
        // SAFETY: the caller guarantees the job is live and this is its one runner.
        unsafe { (self.run)(self.data) }
    }
}

/// A closure and its result slot, owned by the frame that waits for it.
pub(super) struct StackJob<F, R> {
    func: Mutex<Option<F>>,
    result: Mutex<Option<Outcome<R>>>,
    done: Mutex<bool>,
    finished: Condvar,
}

impl<F: FnOnce() -> R + Send, R: Send> StackJob<F, R> {
    pub(super) const fn new(func: F) -> Self {
        Self {
            func: Mutex::new(Some(func)),
            result: Mutex::new(None),
            done: Mutex::new(false),
            finished: Condvar::new(),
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

    /// The function a [`JobRef`] calls.
    ///
    /// # Safety
    ///
    /// `data` points to a live `Self`; see [`JobRef::run`].
    unsafe fn run_erased(data: *const ()) {
        // SAFETY: `job_ref` stored a pointer to a `Self`, and the caller keeps it live.
        let job = unsafe { &*data.cast::<Self>() };
        job.run_here();
    }

    /// Run the closure on this thread, store what it returned and release the waiter.
    pub(super) fn run_here(&self) {
        let func = lock(&self.func).take();
        if let Some(func) = func {
            let outcome = catch_unwind(AssertUnwindSafe(func));
            *lock(&self.result) = Some(outcome);
        }
        // The waiter may free the job as soon as it sees `done`; it can see it only after this
        // guard is released, and this is the last use of the job except the release itself.
        let mut done = lock(&self.done);
        *done = true;
        self.finished.notify_all();
        drop(done);
    }

    /// Wait until another thread ran the job.
    pub(super) fn wait(&self) {
        drop(
            self.finished
                .wait_while(lock(&self.done), |done| !*done)
                .unwrap_or_else(PoisonError::into_inner),
        );
    }

    /// What the closure returned, once it ran.
    pub(super) fn into_outcome(self) -> Outcome<R> {
        self.result
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
            .expect("INVARIANT: the job ran, either here or on the thread `wait` waited for")
    }
}
