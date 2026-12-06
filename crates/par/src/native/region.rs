// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! One fan-out of a chunk plan over the pool's threads.
//!
//! A [`Region`] is the only place in the crate where a closure borrowed from a caller's stack
//! is run by a thread that was started before the closure existed. That needs one lifetime
//! erasure, kept here with the argument for it; everything above this module is safe code
//! that writes each result into its chunk's own slot.
//!
//! The erasure holds on every exit path. A panic in a chunk is caught on the thread that ran
//! it, recorded, and cancels the chunks not yet claimed. A panic in the owner's own share is
//! caught in [`scoped`], which cancels the plan too. In both cases [`scoped`] still waits
//! until every claimed chunk has finished and no helper is registered before it unwinds or
//! returns, so no thread touches the borrowed body after its owner's frame is gone.
//!
//! Scoped threads (`std::thread::scope`) would need no erasure but start fresh threads for
//! every plan: thread-local state (plan caches, a start handler's floating-point
//! environment, per-worker flags) would not survive from one plan to the next, and a spawn
//! per plan costs far more than the claim of a chunk. Workers that outlive the plan need the
//! erasure to run a closure the caller borrows.

#![allow(
    clippy::significant_drop_tightening,
    reason = "a guard that decides whether a payload is kept spans the check"
)]

use core::sync::atomic::{AtomicUsize, Ordering};
use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use super::busy;
use crate::claim::{Body, Claimer};
use crate::slot::lock;

/// A panic payload, as `catch_unwind` returns it.
pub(super) type Payload = Box<dyn Any + Send + 'static>;

/// A plan body with its borrow lifetime erased.
struct Erased(*const Body<'static>);

// SAFETY: the pointee is `Sync`, so a shared reference to it may be used from any thread.
// The pointer is only dereferenced under the registration protocol on `Region`, which
// keeps the pointee alive for every dereference.
unsafe impl Send for Erased {}
// SAFETY: as for `Send`: the pointee is `Sync` and is only dereferenced under the protocol.
unsafe impl Sync for Erased {}

impl Erased {
    /// Erase the borrow of `body`.
    ///
    /// The result may be dereferenced only while `body`'s borrow is live; [`scoped`] is the
    /// one caller and holds that borrow until no thread can dereference the result again.
    fn new(body: &Body<'_>) -> Self {
        let pointer: *const Body<'_> = body;
        // SAFETY: a pointer to a trait object and the same pointer with a longer object
        // lifetime bound have one layout; only the compiler's lifetime bookkeeping differs.
        // The extended lifetime is never relied on beyond the borrow: see the type's docs.
        #[allow(
            clippy::transmute_ptr_to_ptr,
            reason = "widening only the trait object's lifetime bound; a pointer cast cannot \
                      express it"
        )]
        let erased =
            unsafe { core::mem::transmute::<*const Body<'_>, *const Body<'static>>(pointer) };
        Self(erased)
    }

    /// Run the body.
    ///
    /// # Safety
    ///
    /// The borrow this was erased from must still be live: the caller is either the thread
    /// that owns the [`Region`] inside [`scoped`], or a helper registered in
    /// [`Region::participate`] and not yet deregistered.
    unsafe fn call(&self, claimer: &Claimer<'_>) {
        // SAFETY: the caller guarantees the borrow is live, so the pointer is valid.
        let body = unsafe { &*self.0 };
        body(claimer);
    }
}

struct State {
    /// Registered helpers currently inside the body.
    active: usize,
    /// The first panic a body raised.
    panic: Option<Payload>,
}

/// One chunk plan being worked by the owning thread and any helpers that join it.
pub(super) struct Region {
    next: AtomicUsize,
    total: usize,
    body: Erased,
    state: Mutex<State>,
    settled: Condvar,
}

impl Region {
    /// A helper takes part in the plan, if chunks remain.
    ///
    /// A helper registers under the lock only while chunks remain, and the owner returns
    /// from [`scoped`] only once chunks are exhausted and no helper is registered. A helper
    /// that finds the plan exhausted never touches the body, so a stale invitation left in
    /// a queue after the owner has returned is a harmless no-op.
    pub(super) fn participate(&self) {
        {
            let mut state = lock(&self.state);
            if self.next.load(Ordering::Acquire) >= self.total {
                return;
            }
            state.active += 1;
        }
        // Deregisters on every exit, including an unwind out of `run`, so the owner's wait
        // for `active == 0` ends.
        let _registered = Registered(self);
        self.run();
    }

    /// The owner takes part in the plan on its own thread.
    pub(super) fn run_owner(&self) {
        self.run();
    }

    /// Run the body once, recording a panic and cancelling the remaining chunks.
    fn run(&self) {
        let claimer = Claimer::new(&self.next, self.total);
        // A one-chunk plan is a handoff (`install`), and nothing waits on this thread for it.
        let _busy = (self.total > 1).then(busy::enter);
        // SAFETY: the owner calls this inside `scoped`, which has not returned; a helper
        // calls it between registering and deregistering in `participate`, and `scoped`
        // does not return while a helper is registered. Either way the body is live.
        let outcome = catch_unwind(AssertUnwindSafe(|| unsafe { self.body.call(&claimer) }));
        if let Err(payload) = outcome {
            let surplus = {
                let mut state = lock(&self.state);
                if state.panic.is_none() {
                    state.panic = Some(payload);
                    None
                } else {
                    Some(payload)
                }
            };
            claimer.cancel();
            // A later panic's payload is dropped outside the lock and outside the plan's
            // bookkeeping; if dropping it panics, the payload of that panic is leaked.
            if let Some(surplus) = surplus
                && let Err(again) = catch_unwind(AssertUnwindSafe(|| drop(surplus)))
            {
                core::mem::forget(again);
            }
        }
    }

    /// Wait until every chunk is claimed and no helper is inside the body.
    fn settle(&self) -> Option<Payload> {
        // A short plan is usually finished by the time the owner has done its share, and a
        // sleep and wake costs more than the plan, so poll before waiting.
        for _ in 0..SETTLE_SPIN_ROUNDS {
            if self.next.load(Ordering::Acquire) >= self.total
                && let Ok(mut state) = self.state.try_lock()
                && state.active == 0
            {
                return state.panic.take();
            }
            core::hint::spin_loop();
        }
        let mut state = lock(&self.state);
        while self.next.load(Ordering::Acquire) < self.total || state.active != 0 {
            state = self
                .settled
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        state.panic.take()
    }
}

/// How many times the owner polls for a finished plan before it sleeps.
const SETTLE_SPIN_ROUNDS: u32 = 2048;

/// A helper registered in a [`Region`], deregistered on drop.
struct Registered<'a>(&'a Region);

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        let mut state = lock(&self.0.state);
        state.active -= 1;
        if state.active == 0 {
            self.0.settled.notify_all();
        }
    }
}

/// Run `body` as a plan of `total` chunks, driven by `drive`, and return the first panic any
/// thread raised in it.
///
/// `drive` receives the region to invite helpers to (and to run the owner's share of, if it
/// takes part). It returns once the owner has done what it will do; this function then waits
/// for every claimed chunk to finish, so on return no thread holds or will use `body`.
pub(super) fn scoped(
    total: usize,
    body: &Body<'_>,
    drive: impl FnOnce(&Arc<Region>),
) -> Option<Payload> {
    let region = Arc::new(Region {
        next: AtomicUsize::new(0),
        total,
        body: Erased::new(body),
        state: Mutex::new(State {
            active: 0,
            panic: None,
        }),
        settled: Condvar::new(),
    });
    let driven = catch_unwind(AssertUnwindSafe(|| drive(&region)));
    if driven.is_err() {
        // `drive` failed before it exhausted the plan; drop the chunks nobody claimed so
        // the wait below ends.
        region.next.fetch_max(total, Ordering::AcqRel);
    }
    // Still inside `body`'s borrow: wait here, on every path, before it ends.
    let payload = region.settle();
    match driven {
        Ok(()) => payload,
        Err(own) => resume_unwind(own),
    }
}
