// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! `purrdf-stack` — how much stack the running thread has left.
//!
//! Exhausting the stack is not an error anywhere: natively the process aborts, and on
//! `wasm32-unknown-unknown` the shadow stack runs below its floor and traps with the
//! instance's memory in an unknown state. A bound on how deeply a request may nest does
//! not bound the stack handling it needs — a level of one construct can cost a hundred
//! times a level of another, and the thread it runs on may be small — so the SPARQL
//! evaluator (`purrdf-sparql-eval`) measures the stack actually left at every recursive
//! entry and refuses, typed, when less than [`MARGIN_BYTES`] remain. (The SPARQL parser,
//! `purrdf-sparql-algebra`, keeps a request's nesting on heap-allocated stacks and does
//! not recurse on it.) This crate is that measurement, in one place: one floor per
//! thread, one margin, the walk scopes that let a recursion with no error channel refuse
//! too ([`walk`], [`walk_is_low`]), the stack a computation keeps out of reach of its
//! own checks for walks it knows it will make ([`reserve`], [`widen`]), and the functions
//! hosts call to install the floor of a stack they switch onto ([`replace_floor`]) or to
//! switch whole contexts ([`replace_context`]). It also runs a computation on a stack of
//! a stated size ([`on_stack`]), which is how a guard that refuses on a small stack is
//! exercised on one.
//!
//! # The floor
//!
//! "Stack left" is the current stack pointer minus the lowest address the stack may
//! reach — the *floor* — for the stack the thread is running on. Every target PurRDF
//! ships on has a downward-growing stack.
//!
//! * **`wasm32`**: the stack is the shadow stack in linear memory, and its pointer is the
//!   address of any address-taken local ([`stack_pointer`]). The floor is a thread-local
//!   whose default is the low end of the module's own shadow stack. Every `wasm32` target
//!   rustc ships links with `--stack-first`, which makes the shadow stack the first region
//!   of linear memory, so that low end is address 0 — running below it wraps the pointer
//!   and traps. The linker records it as the symbol `__stack_low`; this crate has no
//!   `unsafe` code on `wasm32` and cannot name a linker symbol, so a host that can (the
//!   PurRDF wasm package, when its instance starts) installs the symbol's value with
//!   [`replace_floor`], which also covers a module linked with the stack elsewhere.
//!   Neither `__data_end` nor `__heap_base` says where the stack *ends*, and the first
//!   pointer observed is the stack's top, not its floor. A host that runs work on a
//!   stack of its own — the wasm package's asynchronous lane runs each job on a
//!   heap-allocated region — installs that stack's context with [`replace_context`]
//!   whenever it switches onto it and puts the previous context back whenever it switches
//!   away (see [Switching contexts](#switching-contexts)).
//! * **native**: the floor is the current thread's stack limit, as the operating system
//!   reports it — `platform::stack_floor` reads `pthread_getattr_np`,
//!   `pthread_attr_get_np`, `pthread_stackseg_np`, `pthread_get_stackaddr_np` /
//!   `pthread_get_stacksize_np`, or `GetCurrentThreadStackLimits`, per platform; see that
//!   module for which targets read which call, and which read nothing. A successful read is
//!   cached per thread in the same thread-local, so a check costs one thread-local load
//!   and one comparison. A pointer below a cached operating-system floor triggers a
//!   new read, as the thread may be running on a different stack. A host that switches
//!   to a stack above the cached floor installs its own context rather than relying on
//!   that detection. A floor installed with [`Context::on_floor`] is authoritative for
//!   that context: a pointer below it has no space left, even if the physical mapping
//!   is larger. This is how [`on_stack`] enforces the requested size.
//! * **A floor that cannot be read** is a failure, never a floor of `0`: on a thread whose
//!   limit the operating system will not report (a failed call, or a target with no call
//!   to make) [`try_remaining`] returns the typed [`FloorError`], and every other
//!   measurement is conservative — [`remaining`] is `0`, [`is_low`] is `true`, [`reserve`]
//!   keeps nothing and [`widen`] keeps nothing — so a guard refuses instead of going
//!   unguarded. Nothing is cached from a failed read: the next check asks again, so a
//!   thread that failed under memory pressure measures normally once a read succeeds.
//!
//! # The margin
//!
//! A check refuses when less than [`MARGIN_BYTES`] remain, so the margin must hold the
//! deepest chain of frames any guarded path can push *between two checks*, plus the
//! non-recursive work that runs after the last one. See [`MARGIN_BYTES`] for the measured
//! figures.
//!
//! # Walk scopes
//!
//! A recursion that has an error channel refuses by returning an error when [`is_low`]
//! says so. One that has none — an infallible analysis, substitution or copy over a tree
//! whose height nothing but the stack bounds — runs inside a [`walk`] scope instead: each
//! level asks [`walk_is_low`], the first that finds the margin gone latches the refusal in
//! the scope and installs [`EXHAUSTED`] so every later check refuses at once, and the
//! scope discards whatever the walk built and reports the refusal. Which scope is open,
//! and what it latched, is per-context state kept beside the floor.
//!
//! # Switching contexts
//!
//! The floor and the walk-scope state together are a [`Context`]: everything this crate
//! keeps for the computation running on the thread. A host that runs several
//! computations on one thread and switches between them *before any has returned* — the
//! PurRDF wasm package's asynchronous lane suspends a job in the middle of an evaluation
//! and runs the synchronous lane, or another job, until it resumes — swaps the whole
//! context with [`replace_context`] at every switch. Swapping the floor alone is not
//! enough: a job suspended inside a walk scope would leave that scope open for whatever
//! ran next, whose own walks would latch their refusals in it — handing a placeholder to a
//! caller with no scope to discard it, and leaving [`EXHAUSTED`] installed on a context
//! that never refused — and two jobs closing their scopes in the order they happen to be
//! resumed, rather than the reverse of the order they opened them, would leave each
//! other's scope state behind.
//!
//! Optimization guide: <https://blackcat-informatics.github.io/purrdf/guides/crates/stack.html>

#![deny(unsafe_code)]

use core::cell::Cell;
use core::marker::PhantomData;
use std::rc::Rc;

#[cfg(not(target_arch = "wasm32"))]
#[allow(
    unsafe_code,
    reason = "reading the current thread's stack bounds from the operating system; each \
              block carries its own safety argument, and none of it compiles on wasm32, \
              where the crate stays unsafe-free"
)]
mod platform;

/// The stack a check requires to be left, in bytes: 128 KiB natively.
///
/// # Derivation
///
/// The margin has to hold the deepest chain of frames any guarded path pushes between
/// two checks, together with the work that runs past the last check before a leaf
/// returns.
///
/// **The evaluator** checks at every recursive entry, so what is left between two checks
/// is one level of one recursion plus the leaf under it. It was measured by lowering the
/// margin and sweeping the size of the thread a request runs on (x86_64, the workspace's
/// opt-level-3 profile), over 26 request shapes that include every nesting and sibling
/// form the parser admits at its limits:
///
/// * with a 4 or 8 KiB margin (threads of 96 to 704 KiB in 4 KiB steps) some thread
///   sizes abort — the widest interval is a basic graph pattern's first use of a lazily
///   built index, whose sort needs between 8 and 16 KiB;
/// * with a 16 KiB margin (threads of 32 to 736 KiB in 8 KiB steps, 2 314 runs) every
///   request answers or is the refusal, except on a 32 KiB thread, too small for the
///   walks that run once before a plan's first operator. The same sweep over whole
///   requests, governed ones, updates and in-process `SERVICE` calls found no other abort
///   in the evaluator.
///
/// 128 KiB is eight times the evaluator's widest interval. The rest is room for what the sweeps cannot see: host code a leaf calls (a registered
/// function, relation or aggregate, a `SERVICE` transport), and the derived copy and
/// comparison of terms up to 128 triple-term levels deep (a computation walking deeper
/// ones keeps what they take out of reach with [`reserve`]). It
/// costs a thread little it could have used: a default 2 MiB thread keeps 94% of its
/// stack, and a request refused here needed nearly all of it anyway.
#[cfg(not(target_arch = "wasm32"))]
pub const MARGIN_BYTES: usize = 128 * 1024;

/// The stack a check requires to be left, in bytes: 64 KiB on `wasm32`.
///
/// # Derivation
///
/// As for the native margin. **The evaluator's** was measured with the margin lowered to
/// 16 KiB, on the shipped npm artifact's synchronous lane with its shadow stack painted:
/// 565 requests mixing two nesting forms at a time (`NOT EXISTS`, `EXISTS`, `OPTIONAL`,
/// `LATERAL`, `MINUS`, sub-`SELECT`) over four innermost shapes (a triple, a 200-operator
/// chain, a 121-step path, a nested `EXISTS` over a 100-term conjunction), so the refusal
/// falls at every phase of every level. None trapped; the deepest frame any of them
/// reached was 11 064 bytes above the floor — 5 320 bytes past the point the check
/// refuses at. Only address-taken locals live on the shadow stack, so its levels are
/// smaller than their native twins, and host code (a JavaScript function or resolver)
/// runs on the engine's own stack, not on this one.
///
/// 64 KiB is twelve times the measured interval. It leaves the synchronous lane 960 KiB
/// of its 1 MiB — 63 nested `FILTER EXISTS`, which reached 96% of the stack before the
/// evaluator's guard existed, is refused, where 63 nested `FILTER NOT EXISTS` used to
/// trap and corrupt the instance — and an asynchronous job, which runs on a heap region
/// exactly as large as that shadow stack with the region's base installed as its floor,
/// is refused here with the same typed error; compiler frame sizes can make the two
/// lanes reach that refusal at different depths. The host engine's own
/// call stack, which this crate cannot read, the SPARQL evaluator bounds with a budget of
/// its own.
#[cfg(target_arch = "wasm32")]
pub const MARGIN_BYTES: usize = 64 * 1024;

/// A floor that leaves no stack at all: while it is installed, [`remaining`] reports `0`
/// and [`is_low`] is `true` on this thread, whatever the stack pointer.
///
/// For a guard that must stop every further check on the thread at once — a [`walk`]
/// scope latches a refusal this way so the rest of the walk unwinds without computing
/// over the placeholder it left — installed with [`replace_floor`], and replaced by the
/// floor [`replace_floor`] returned once the refusal has been reported.
pub const EXHAUSTED: usize = usize::MAX - 1;

/// The floor's value before anything has been read or installed on this thread.
const UNKNOWN: usize = usize::MAX;

/// Highest effective floor. A saturating reserve must not imitate the unknown marker or
/// a latched walk refusal.
const SATURATED_FLOOR: usize = EXHAUSTED - 1;

/// The real floor of the running stack, before any [`reserve`] raises it. It is kept
/// apart from the effective floor because a saturated sum cannot be lowered again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Base {
    /// Nothing has been read or installed.
    Unknown,
    /// A cached physical floor, read again when a frame is found below it.
    #[cfg(not(target_arch = "wasm32"))]
    Cached(usize),
    /// A floor a host installed, or the fixed `wasm32` default: never read again.
    Installed(usize),
}

impl Base {
    /// This base moved to `floor`, keeping whether it is read again. A floor set over an
    /// unknown native base is a cached one.
    #[cfg_attr(
        target_arch = "wasm32",
        expect(clippy::unused_self, reason = "every wasm32 floor is an installed one")
    )]
    const fn at(self, floor: usize) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        if matches!(self, Self::Unknown | Self::Cached(_)) {
            return Self::Cached(floor);
        }
        Self::Installed(floor)
    }

    /// The floor itself, or `None` while there is none.
    const fn floor(self) -> Option<usize> {
        match self {
            Self::Unknown => None,
            #[cfg(not(target_arch = "wasm32"))]
            Self::Cached(floor) => Some(floor),
            Self::Installed(floor) => Some(floor),
        }
    }
}

/// `floor` with `bytes` kept above it, at most [`SATURATED_FLOOR`].
fn raised(floor: usize, bytes: u128) -> usize {
    floor
        .saturating_add(usize::try_from(bytes).unwrap_or(usize::MAX))
        .min(SATURATED_FLOOR)
}

/// What the effective floor is computed from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ground {
    /// The real floor.
    base: Base,
    /// The floor a host put over `base` while a [`reserve`] was open.
    host: Option<HostFloor>,
    /// How many host floors this context has put over a base. It never goes back, so a
    /// reserve that opened at a lower count than a host floor's own opened before it.
    installs: u64,
    /// The bytes of every closed reserve that opened before the latest host floor. It never
    /// goes back, so a saved ground can tell what closed since.
    retired: u128,
}

/// A floor a host installed while a [`reserve`] was open. It is in force instead of the
/// base, which stays as it was until the last reserve closes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HostFloor {
    floor: usize,
    /// The reserved bytes `floor` already stands above: those of the scopes open when it was
    /// installed and not closed since. Only what is reserved beyond them raises it.
    covers: u128,
    /// [`Ground::installs`] once it was installed.
    install: u64,
}

impl Ground {
    const UNKNOWN: Self = Self {
        base: Base::Unknown,
        host: None,
        installs: 0,
        retired: 0,
    };

    /// The floor every check measures against while `reserved` bytes are kept: [`UNKNOWN`]
    /// while there is no floor.
    fn effective(self, reserved: u128) -> usize {
        match (self.host, self.base.floor()) {
            (Some(host), _) => raised(host.floor, reserved.saturating_sub(host.covers)),
            (None, Some(base)) => raised(base, reserved),
            (None, None) => UNKNOWN,
        }
    }

    /// This ground once a host installs `floor` while `reserved` bytes are kept. `open` says
    /// whether a [`reserve`] scope is open: one of no bytes is, and [`widen`] can add to it.
    fn replaced(self, floor: usize, reserved: u128, open: bool) -> Self {
        let base_only = Self { host: None, ..self };
        match floor {
            EXHAUSTED => self,
            UNKNOWN if !open => Self {
                base: Base::Unknown,
                ..base_only
            },
            UNKNOWN => base_only,
            _ if !open => Self {
                base: self.base.at(floor),
                ..base_only
            },
            // The floor in force already, which a saturated reserve can share with the base.
            _ if floor == self.effective(reserved) => self,
            // A floor between the base and what the open reserves raise it to is one this
            // computation had before, put back: the base and the reserves give it again.
            _ if self
                .base
                .floor()
                .is_some_and(|base| (base..=raised(base, reserved)).contains(&floor)) =>
            {
                base_only
            }
            _ => Self {
                host: Some(HostFloor {
                    floor,
                    covers: reserved,
                    install: self.installs.wrapping_add(1),
                }),
                installs: self.installs.wrapping_add(1),
                ..self
            },
        }
    }

    /// This ground once a reserve of `bytes` that opened at `installs` closes, with a scope
    /// still `open` or none.
    fn closed(mut self, bytes: u128, installs: u64, open: bool) -> Self {
        if installs < self.installs {
            self.retired += bytes;
        }
        if let Some(host) = &mut self.host
            && installs < host.install
        {
            host.covers = host.covers.saturating_sub(bytes);
        }
        self.settled(open)
    }

    /// This ground, saved when a walk refused, put back where `live` stands. What closed
    /// since may have been covered by the saved host floor, so it is taken as covered: the
    /// floor can then be higher than it must be, and never lower.
    fn resumed(mut self, live: Self, open: bool) -> Self {
        let closed = live.retired - self.retired;
        if let Some(host) = &mut self.host {
            host.covers = host.covers.saturating_sub(closed);
        }
        self.installs = live.installs;
        self.retired = live.retired;
        self.settled(open)
    }

    /// A host floor still in force when no scope is `open` is the floor of the running
    /// stack.
    const fn settled(mut self, open: bool) -> Self {
        if let Some(host) = self.host
            && !open
        {
            self.base = self.base.at(host.floor);
            self.host = None;
        }
        self
    }
}

/// Where the running context stands with respect to [`walk`] scopes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WalkState {
    /// No scope is open: a walk that runs low has nobody to hand a refusal to, so it
    /// carries on exactly as it would with no guard at all.
    Unscoped,
    /// A scope is open and nothing has refused yet.
    Scoped(Option<FloorError>),
    /// A walk inside the open scope refused at `construct`; the floor it replaced with
    /// [`EXHAUSTED`] is `floor`.
    Refused {
        /// What refused.
        refusal: WalkRefusal,
        /// The floor the refusal replaced: [`EXHAUSTED`] when an outer one was latched.
        floor: usize,
        /// What to compute the floor from again when the scope closes with the refusal still
        /// installed, whatever a host installed and put back in the meantime.
        ground: Ground,
    },
}

impl WalkState {
    const fn floor_error(self) -> Option<FloorError> {
        match self {
            Self::Unscoped => None,
            Self::Scoped(inherited) => inherited,
            Self::Refused { refusal, .. } => refusal.cause.floor_error(),
        }
    }
}

thread_local! {
    /// The floor of the stack this thread is running on; [`UNKNOWN`] until the first
    /// measurement reads it (or a host installs one with [`replace_floor`]).
    static FLOOR: Cell<usize> = const { Cell::new(UNKNOWN) };
    /// What `FLOOR` is computed from.
    static BASE: Cell<Ground> = const { Cell::new(Ground::UNKNOWN) };
    /// The running context's [`WalkState`].
    static WALK: Cell<WalkState> = const { Cell::new(WalkState::Unscoped) };
    /// The bytes the open [`reserve`] scopes keep above the stack's real floor: [`BASE`]
    /// gives `FLOOR` once raised for them ([`Ground::effective`]). The total is exact, so
    /// closing one scope never gives back what another keeps. [`WIDENED`] is part of it.
    static RESERVED: Cell<u128> = const { Cell::new(0) };
    /// How many [`reserve`] scopes are open in the running context.
    static SCOPES: Cell<usize> = const { Cell::new(0) };
    /// The bytes [`widen`] added to the open scopes, given back when the outermost of
    /// them closes.
    static WIDENED: Cell<u128> = const { Cell::new(0) };
    /// Makes this thread's floor reads fail, as a refused operating-system call does.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    static READ_FAILS: Cell<bool> = const { Cell::new(false) };
}

/// The effective floor of the running context: its ground raised by what is reserved now,
/// whatever marker or latched refusal the cached floor holds.
fn effective_floor() -> usize {
    BASE.with(Cell::get).effective(RESERVED.with(Cell::get))
}

/// Whether a [`reserve`] scope is open in the running context.
fn scope_open() -> bool {
    SCOPES.with(Cell::get) != 0
}

/// The current stack pointer, as the address of a local of the calling frame.
///
/// On `wasm32` an address-taken local lives on the shadow stack, so this is the shadow
/// stack's depth, not the (inaccessible) value stack's; natively it is within one frame
/// of the machine stack pointer. `black_box` keeps the local a real, addressed slot.
/// Whether or not the call is inlined, the address is within this function's own small
/// frame of the caller's, which the margin absorbs.
#[inline]
#[must_use]
pub fn stack_pointer() -> usize {
    let marker = 0u8;
    core::hint::black_box(&raw const marker) as usize
}

/// Why the floor of the running thread's stack is not known.
///
/// A floor that cannot be read is not a floor of `0`: a guard that treated it as one would
/// stop refusing for the life of the thread without any signal. Every measurement of this
/// crate is conservative while the floor is unknown (see [`remaining`] and [`is_low`]), and
/// [`try_remaining`] reports this value so a caller that must tell "too deep" from "cannot
/// measure" can.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FloorError {
    /// This target exposes no call that reports a thread's stack bounds.
    Unsupported,
    /// The operating system call that reports the bounds failed.
    Read {
        /// The call that failed.
        call: &'static str,
        /// What it returned: the `errno` value the `pthread` calls return directly.
        code: i32,
    },
}

impl thin_rust_error::StructuredError for FloorError {
    thin_rust_error::error_visit! {
        Unsupported => "stack-floor-unsupported" {},
        Read { call, code } => "stack-floor-read" {
            "call" => Code(call),
            "code" => Signed(i128::from(*code))
        },
    }
}

impl core::fmt::Display for FloorError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Unsupported => f.write_str(
                "this target has no call that reports a thread's stack bounds, so the stack \
                 left cannot be measured and every stack check refuses",
            ),
            Self::Read { call, code } => write!(
                f,
                "{call} failed with code {code}, so the stack left on this thread cannot be \
                 measured and its stack checks refuse until a read succeeds"
            ),
        }
    }
}

impl std::error::Error for FloorError {}

/// Why a frame could not enter before the stack margin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MarginRefusal {
    /// The known stack has less than the required margin left.
    Exhausted,
    /// No floor was available for the check.
    UnknownFloor(FloorError),
}

impl MarginRefusal {
    /// The failed floor read, if the refusal was not ordinary exhaustion.
    #[must_use]
    pub const fn floor_error(self) -> Option<FloorError> {
        match self {
            Self::Exhausted => None,
            Self::UnknownFloor(cause) => Some(cause),
        }
    }
}

impl thin_rust_error::StructuredError for MarginRefusal {
    thin_rust_error::error_visit! {
        Exhausted => "stack-margin-exhausted" {},
        UnknownFloor(cause) => "stack-margin-unknown-floor" { "cause" => Cause(cause) },
    }
}

impl core::fmt::Display for MarginRefusal {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Exhausted => f.write_str("the stack margin is exhausted"),
            Self::UnknownFloor(cause) => cause.fmt(f),
        }
    }
}

thin_rust_error::error_sources!(MarginRefusal, UnknownFloor);

/// The first refusal latched by an infallible stack walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WalkRefusal {
    /// The construct the walk could not enter.
    pub construct: &'static str,
    /// The outcome of the original margin check.
    pub cause: MarginRefusal,
}

impl thin_rust_error::StructuredError for WalkRefusal {
    thin_rust_error::error_visit! {
        @record self{construct,cause}=>"stack-walk-refusal"{
            "construct"=>Code(self.construct),"cause"=>Cause(&self.cause),
        }
    }
}

/// The bytes of stack left below the calling frame before the floor, or `0` when the
/// frame is already below it, [`EXHAUSTED`] is installed, or the floor cannot be read
/// (see [`try_remaining`] for the cause).
#[must_use]
pub fn remaining() -> usize {
    try_remaining().unwrap_or(0)
}

/// [`remaining`], or the [`FloorError`] when the stack's floor is unknown.
///
/// # Errors
///
/// [`FloorError`] when the operating system does not report this thread's stack bounds.
/// A failed read is retried by the next call unless a walk scope has latched
/// its refusal to prevent further descent.
pub fn try_remaining() -> Result<usize, FloorError> {
    remaining_at(stack_pointer())
}

#[inline]
fn remaining_at(sp: usize) -> Result<usize, FloorError> {
    match FLOOR.with(Cell::get) {
        EXHAUSTED => WALK.with(|state| state.get().floor_error().map_or(Ok(0), Err)),
        floor => sp.checked_sub(floor).map_or_else(|| refresh(sp), Ok),
    }
}

/// Install `floor` as the floor of the stack this thread now runs on, returning the
/// floor it replaces (which the caller puts back when it switches away again).
///
/// Only a host that switches the stack pointer onto a stack of its own needs this, or a
/// guard latching a refusal with [`EXHAUSTED`]; see the [crate documentation](crate).
/// The value returned may be the "not yet read" marker, which is a valid value to put
/// back: the next measurement reads the floor again. To make a native floor
/// authoritative even when the frame is below it, install a context created
/// by [`Context::on_floor`] with [`replace_context`].
///
/// While a [`reserve`] is open, the floor installed here is in force as given, and only a
/// reserve opened after it raises it. The floor below the open reserves is kept, and is in
/// force again once the value returned here is put back. Close a reserve opened under the
/// installed floor before putting that value back, and put it back before closing a reserve
/// that was open when this was called: put back later, the value stays in force as a floor
/// that refuses earlier than it must. A floor from the real one up to what the open reserves
/// raise it to is read as such a returned value, so it installs what the reserves require
/// now. A floor still installed when the last reserve closes
/// becomes the floor of the running stack.
///
/// The value returned is a plain address. Put back over a second floor installed under the
/// same open reserves, it stands as given: closing a reserve that it already counted does not
/// lower it, and it refuses earlier than it must until the first floor is replaced in turn. A
/// host that nests floors under open reserves uses [`replace_context`], which puts back the
/// exact state.
///
/// A host that runs a computation on another stack while a [`reserve`] or a [`walk`] scope
/// is open switches with [`replace_context`]: a floor alone carries neither. A host that
/// stops every check installs [`EXHAUSTED`], which no reserve raises or lowers.
pub fn replace_floor(floor: usize) -> usize {
    let reserved = RESERVED.with(Cell::get);
    let ground = BASE.with(|cell| {
        let ground = cell.get().replaced(floor, reserved, scope_open());
        cell.set(ground);
        ground
    });
    FLOOR.with(|cell| {
        cell.replace(if floor == EXHAUSTED || floor == UNKNOWN {
            floor
        } else {
            ground.effective(reserved)
        })
    })
}

/// Everything this crate keeps for the computation running on the thread: the floor of
/// its stack and the state of its [`walk`] scopes.
///
/// A host that switches between computations before they return swaps the whole of it
/// with [`replace_context`]; see [Switching contexts](crate#switching-contexts). The
/// value is opaque: a host only ever puts back what [`replace_context`] handed it, or
/// installs a fresh one with [`Context::on_floor`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Context {
    /// The floor [`replace_floor`] would install.
    floor: usize,
    /// What `floor` is computed from.
    ground: Ground,
    /// The walk-scope state.
    walk: WalkState,
    /// The bytes the context's open [`reserve`] scopes keep above its real floor.
    reserved: u128,
    /// How many [`reserve`] scopes the context has open.
    scopes: usize,
    /// The bytes [`widen`] added to the context's open scopes.
    widened: u128,
}

impl Context {
    /// The context of a stack whose floor is `floor`, with no walk scope open — what a
    /// host installs when it switches onto a stack of its own for a computation that has
    /// not started yet.
    #[must_use]
    pub const fn on_floor(floor: usize) -> Self {
        Self {
            floor,
            ground: Ground {
                base: if floor == UNKNOWN {
                    Base::Unknown
                } else {
                    Base::Installed(floor)
                },
                host: None,
                installs: 0,
                retired: 0,
            },
            walk: WalkState::Unscoped,
            reserved: 0,
            scopes: 0,
            widened: 0,
        }
    }
}

/// Install `context` as the running computation's, returning the context it replaces
/// (which the caller puts back when it switches away again).
///
/// The floor, the walk-scope state and the open [`reserve`] scopes are swapped together,
/// so a walk scope a suspended computation left open — and a refusal it latched there,
/// with [`EXHAUSTED`] installed — stays with that computation, as does the stack it
/// reserved, and whatever runs while it waits sees only its own. See
/// [Switching contexts](crate#switching-contexts).
pub fn replace_context(context: Context) -> Context {
    Context {
        floor: FLOOR.with(|cell| cell.replace(context.floor)),
        ground: BASE.with(|cell| cell.replace(context.ground)),
        walk: WALK.with(|state| state.replace(context.walk)),
        reserved: RESERVED.with(|reserved| reserved.replace(context.reserved)),
        scopes: SCOPES.with(|scopes| scopes.replace(context.scopes)),
        widened: WIDENED.with(|widened| widened.replace(context.widened)),
    }
}

/// Keep `bytes` of stack, beyond [`MARGIN_BYTES`], out of reach of every check on this
/// thread until the returned [`Reserve`] is dropped.
///
/// For a computation whose leaves run a recursion of known depth with no check of its
/// own — the SPARQL evaluator copies, compares and matches the triple terms a request
/// writes wherever its evaluation stands, and a term nested `n` deep takes those walks
/// `n` levels down — reserving what that recursion needs up front makes every check the
/// computation passes leave room for it: [`is_low`], [`remaining`] and [`walk_is_low`]
/// all measure against the floor raised by `bytes`, so a frame that passed a check has
/// the margin *and* the reserve below it. It is the floor that moves, so a check costs
/// what it always did.
///
/// Reserves nest, and add up. A cached physical floor read again while one is open
/// is raised by what is reserved. An installed floor is not read again, and a
/// host's [`replace_context`] carries the reserve with the computation that made it. On
/// a thread whose stack bound cannot be read ([`FloorError`]) nothing is reserved: every
/// check there already refuses.
///
/// A reserve is also a *scope* — even one of zero bytes — that [`widen`] can add to while
/// the computation runs: whatever it adds is given back when the outermost open scope
/// closes, not the innermost, because what the computation built with it may reach every
/// frame up to where the computation started.
pub fn reserve(bytes: usize) -> Reserve {
    // Read the floor first, so what is raised is a real floor rather than the "not yet
    // read" marker. Where it cannot be read there is nothing to raise.
    let measured = try_remaining().is_ok();
    let floor = FLOOR.with(Cell::get);
    if floor == EXHAUSTED || !measured {
        return Reserve {
            bytes: 0,
            scoped: false,
            installs: 0,
            thread_bound: PhantomData,
        };
    }
    RESERVED.with(|reserved| reserved.set(reserved.get() + bytes as u128));
    FLOOR.with(|cell| cell.set(effective_floor()));
    SCOPES.with(|scopes| scopes.set(scopes.get() + 1));
    Reserve {
        bytes,
        scoped: true,
        installs: BASE.with(Cell::get).installs,
        thread_bound: PhantomData,
    }
}

/// Keep `bytes` more stack out of reach of every check in the running computation, for
/// as long as its outermost open [`reserve`] scope lives — when the computation finds, as
/// it runs, that it needs more than it reserved when it started (the SPARQL evaluator
/// admitting a triple term it built, deeper than any the request wrote).
///
/// Returns whether the bytes are kept. They are not, and nothing changes, when no scope
/// is open (nothing would give them back), when a refusal is latched ([`EXHAUSTED`] is
/// installed), or when the calling frame would be left with less than [`MARGIN_BYTES`]
/// above the raised floor — the caller refuses then, typed. They are not kept either,
/// and `false` is returned, when the stack bound cannot be read ([`FloorError`]): there
/// is nothing to raise, and every check there refuses.
///
/// The bytes are given back when the outermost scope closes rather than the innermost,
/// because what the computation built with them may be walked in any frame up to the
/// one that opened the outermost scope: that frame is above the one that widened, so it
/// has at least the margin and every widened byte above the real floor.
#[must_use]
pub fn widen(bytes: usize) -> bool {
    if bytes == 0 {
        return true;
    }
    let measured = try_remaining().is_ok();
    let floor = FLOOR.with(Cell::get);
    if !measured || floor == EXHAUSTED || SCOPES.with(Cell::get) == 0 {
        return false;
    }
    let raised = floor.saturating_add(bytes);
    let sp = stack_pointer();
    if sp
        .checked_sub(raised)
        .is_none_or(|left| left < MARGIN_BYTES)
    {
        return false;
    }
    FLOOR.with(|cell| cell.set(raised));
    RESERVED.with(|reserved| reserved.set(reserved.get() + bytes as u128));
    WIDENED.with(|widened| widened.set(widened.get() + bytes as u128));
    true
}

/// The bytes the running computation's open [`reserve`] scopes keep above its stack's
/// real floor, [`widen`]ed bytes included: `0` when none is open, and `usize::MAX` when
/// the total is larger than that.
#[must_use]
pub fn reserved() -> usize {
    usize::try_from(RESERVED.with(Cell::get)).unwrap_or(usize::MAX)
}

/// Whether the running computation has a [`reserve`] scope open — whether [`widen`] has
/// anywhere to keep its bytes.
#[must_use]
pub fn scoped() -> bool {
    SCOPES.with(Cell::get) > 0
}

/// Stack kept out of reach of every check while it lives; see [`reserve`]. Dropping it
/// gives the bytes back. The guard belongs to the creating thread, whose context it
/// updates when dropped; it cannot move to another thread or be shared across threads.
///
/// ```compile_fail,E0277
/// let guard = purrdf_stack::reserve(4096);
/// std::thread::spawn(move || drop(guard));
/// ```
///
/// ```compile_fail,E0277
/// fn requires_sync<T: Sync>() {}
/// requires_sync::<purrdf_stack::Reserve>();
/// ```
#[derive(Debug)]
#[must_use = "the stack is reserved only while the `Reserve` lives"]
pub struct Reserve {
    /// What this reserve raised the floor by.
    bytes: usize,
    /// Whether it opened a scope (see [`reserve`]).
    scoped: bool,
    /// [`Ground::installs`] when it opened.
    installs: u64,
    /// Dropping a reservation updates the creating thread's state.
    thread_bound: PhantomData<Rc<()>>,
}

impl Reserve {
    /// The bytes this reserve keeps: what was asked for, or `0` where nothing could be
    /// reserved (no readable stack bound, or a refusal already latched).
    #[must_use]
    pub const fn bytes(&self) -> usize {
        self.bytes
    }
}

impl Drop for Reserve {
    fn drop(&mut self) {
        if !self.scoped {
            return;
        }
        // The outermost scope gives back what `widen` added while any scope was open.
        let outermost = SCOPES.with(|scopes| {
            let open = scopes.get().saturating_sub(1);
            scopes.set(open);
            open == 0
        });
        let bytes = if outermost {
            self.bytes as u128 + WIDENED.with(|widened| widened.replace(0))
        } else {
            self.bytes as u128
        };
        if bytes == 0 && !outermost {
            return;
        }
        RESERVED.with(|reserved| reserved.set(reserved.get().saturating_sub(bytes)));
        BASE.with(|cell| cell.set(cell.get().closed(bytes, self.installs, !outermost)));
        // A latched refusal stays: the walk that owns it restores the floor from the reserve
        // total that stands when it closes. The unknown marker stays too: the next
        // measurement reads the floor again, from the base the reserve kept.
        FLOOR.with(|cell| {
            if cell.get() != EXHAUSTED && cell.get() != UNKNOWN {
                cell.set(effective_floor());
            }
        });
    }
}

/// Run `body` — an infallible recursive walk over a tree whose height nothing but the
/// stack bounds (an analysis, a substitution, a copy) — so that it can refuse when the stack
/// runs low.
///
/// Such a walk has no error channel, so a level of it that finds less than
/// [`MARGIN_BYTES`] left calls [`walk_is_low`], which latches the refusal in this scope
/// and tells the walk to stop descending and return a placeholder. The scope then
/// discards whatever `body` produced and returns `Err` with the construct that refused:
/// a placeholder never escapes, because the only way to reach `body`'s value is through
/// the `Ok` this returns only when nothing refused. Anything the walk wrote through a
/// reference must be discarded with it, which is why a caller hands its walk state it owns
/// (a fresh table, a fresh map) and drops it on the error.
///
/// Once a level has refused, the rest of the walk must not go on computing over the
/// placeholder it left — a later level could trip an internal consistency assertion on a
/// tree it half-built — so the refusal also replaces the running context's floor with
/// [`EXHAUSTED`]: every check in that context, in every walk, then refuses at once, and the walk unwinds to this scope level by level
/// without doing any more work. The real floor is put back when the scope closes, unless a
/// host installed another one over the refusal since then.
///
/// Scopes nest: the enclosing scope's state (and, after a refusal, the floor) is put back
/// when this one closes, even when `body` unwinds. They nest *per context*: a host that
/// suspends a computation inside a scope swaps its [`Context`] out with
/// [`replace_context`], so the scope is closed in the context that opened it.
///
/// # Errors
///
/// The `construct` a level of the walk named when it refused.
pub fn walk<T>(body: impl FnOnce() -> T) -> Result<T, &'static str> {
    walk_with_cause(body).map_err(|refusal| refusal.construct)
}

/// Run an infallible walk as in [`walk`], retaining the original margin check.
///
/// # Errors
///
/// The first construct and cause latched by [`walk_is_low`].
pub fn walk_with_cause<T>(body: impl FnOnce() -> T) -> Result<T, WalkRefusal> {
    /// Closes the scope when the walk returns or unwinds: puts the real floor back if a
    /// level refused, then the enclosing scope's state.
    struct Close(WalkState);
    impl Drop for Close {
        fn drop(&mut self) {
            let inner = WALK.with(|state| state.replace(self.0));
            // A floor installed over the refusal since then is the one in force.
            if let WalkState::Refused { floor, ground, .. } = inner
                && FLOOR.with(Cell::get) == EXHAUSTED
            {
                BASE.with(|cell| cell.set(ground.resumed(cell.get(), scope_open())));
                // An outer refusal was latched before this scope's own, and stays so.
                if floor == UNKNOWN {
                    FLOOR.with(|cell| cell.set(UNKNOWN));
                } else if floor != EXHAUSTED {
                    FLOOR.with(|cell| cell.set(effective_floor()));
                }
            }
        }
    }
    let close = Close(WALK.with(|state| {
        let old = state.get();
        state.set(WalkState::Scoped(old.floor_error()));
        old
    }));
    let value = body();
    let outcome = WALK.with(Cell::get);
    drop(close);
    match outcome {
        WalkState::Refused { refusal, .. } => Err(refusal),
        WalkState::Unscoped | WalkState::Scoped(_) => Ok(value),
    }
}

/// Whether a level of an infallible walk must stop descending: inside a [`walk`] scope,
/// less than [`MARGIN_BYTES`] of stack are left (the refusal is latched for the scope to
/// report), or a level of the same walk already refused. Outside any scope this is always
/// `false`. `construct` names the walk, for the scope's error.
///
/// The hot path is [`is_low`]'s; the scope is consulted only once the margin is gone.
#[inline]
#[must_use]
pub fn walk_is_low(construct: &'static str) -> bool {
    match check_margin() {
        Ok(()) => false,
        Err(cause) => walk_refuse(WalkRefusal { construct, cause }),
    }
}

/// The cold half of [`walk_is_low`]: latch the refusal in the open scope, if any.
#[cold]
#[inline(never)]
fn walk_refuse(refusal: WalkRefusal) -> bool {
    WALK.with(|state| match state.get() {
        WalkState::Unscoped => false,
        WalkState::Scoped(_) => {
            let floor = replace_floor(EXHAUSTED);
            state.set(WalkState::Refused {
                refusal,
                floor,
                ground: BASE.with(Cell::get),
            });
            true
        }
        WalkState::Refused { .. } => true,
    })
}

/// Whether less than [`MARGIN_BYTES`] of stack are left.
///
/// The hot path is one thread-local load, one subtraction and one comparison; the floor
/// is read (or re-read) only on the cold path.
#[inline]
#[must_use]
pub fn is_low() -> bool {
    check_margin().is_err()
}

/// Verify that the current frame has [`MARGIN_BYTES`] of known stack left.
///
/// # Errors
///
/// Ordinary exhaustion or the original floor read error. The latter is not
/// recovered by retrying the measurement after a refusal.
#[inline]
pub fn check_margin() -> Result<(), MarginRefusal> {
    let sp = stack_pointer();
    if sp
        .checked_sub(FLOOR.with(Cell::get))
        .is_some_and(|left| left >= MARGIN_BYTES)
    {
        return Ok(());
    }
    check_margin_cold(sp)
}

/// The cold half of [`check_margin`]: the floor was never read on this thread, the frame is
/// below it, [`EXHAUSTED`] is installed, or the margin really is gone.
#[cold]
#[inline(never)]
fn check_margin_cold(sp: usize) -> Result<(), MarginRefusal> {
    let left = remaining_at(sp).map_err(MarginRefusal::UnknownFloor)?;
    if left < MARGIN_BYTES {
        return Err(MarginRefusal::Exhausted);
    }
    Ok(())
}

/// Read the floor of the stack `sp` is on, cache it, and return the bytes left above it;
/// the [`FloorError`] when it cannot be read, caching nothing.
#[cfg(not(target_arch = "wasm32"))]
fn refresh(sp: usize) -> Result<usize, FloorError> {
    // An installed base is the host's floor, raised by the open reserves. It is
    // authoritative: a physical read could only widen it, so none is made.
    if matches!(BASE.with(Cell::get).base, Base::Installed(_)) {
        // Only the unknown marker is resolved here; an installed floor is authoritative.
        if FLOOR.with(Cell::get) != UNKNOWN {
            return Ok(0);
        }
        let floor = effective_floor();
        FLOOR.with(|cell| cell.set(floor));
        return Ok(sp.saturating_sub(floor));
    }
    // `platform::stack_floor` reads the thread's bounds directly from the operating
    // system rather than from any particular frame, so — unlike a floor derived from a
    // "bytes left" figure measured a few frames down — this is the thread's exact floor,
    // not an approximation of it.
    #[cfg(test)]
    if READ_FAILS.with(Cell::get) {
        return Err(FloorError::Read {
            call: "injected",
            code: 12,
        });
    }
    let real = platform::stack_floor()?;
    BASE.with(|cell| {
        cell.set(Ground {
            base: Base::Cached(real),
            host: None,
            ..cell.get()
        });
    });
    // What the open reserves keep is above the real floor.
    let floor = effective_floor();
    FLOOR.with(|cell| cell.set(floor));
    Ok(sp.saturating_sub(floor))
}

/// The floor of the synchronous shadow stack when no host has installed one: address 0.
///
/// Every `wasm32` target rustc ships links with `wasm-ld --stack-first`, which places the
/// shadow stack as the first region of linear memory: `[0, stack size)`, the stack
/// pointer starting at its top (1 MiB by default) and growing down toward address 0,
/// with static data and the heap above it. The linker records that low end as the symbol
/// `__stack_low`; this crate forbids `unsafe` code, so it cannot name a linker symbol
/// itself, and takes the value the layout fixes instead. A host that links otherwise
/// (`--no-stack-first` puts the stack above the static data) or that can read the
/// symbol installs the real floor with [`replace_floor`] — the PurRDF wasm package does
/// exactly that, from `__stack_low`, when its instance starts.
#[cfg(target_arch = "wasm32")]
const DEFAULT_FLOOR: usize = 0;

/// Read the floor of the stack `sp` is on, cache it, and return the bytes left above it.
///
/// Only the first measurement on an instance with no installed floor reads anything: it
/// takes [`DEFAULT_FLOOR`]. A frame below an installed floor has already run past the
/// stack that floor belongs to, so nothing is left — the one case a native thread
/// re-reads (a host that switched stacks under it) cannot arise here, where every stack
/// switch installs its floor.
#[cfg(target_arch = "wasm32")]
fn refresh(sp: usize) -> Result<usize, FloorError> {
    if FLOOR.with(Cell::get) == UNKNOWN {
        BASE.with(|cell| {
            let ground = cell.get();
            if matches!(ground.base, Base::Unknown) {
                cell.set(Ground {
                    base: Base::Installed(DEFAULT_FLOOR),
                    ..ground
                });
            }
        });
        let floor = effective_floor();
        FLOOR.with(|cell| cell.set(floor));
        return Ok(sp.saturating_sub(floor));
    }
    Ok(0)
}

/// Why [`on_stack`] did not run its computation.
#[derive(Debug)]
#[non_exhaustive]
pub enum StackError {
    /// The computation asked for more stack than is left above the running stack's floor.
    ///
    /// `wasm32` has one shadow stack per instance and no second thread to give a
    /// computation a stack of its own, so [`on_stack`] runs it inline on what is left of
    /// the running stack: a request larger than that cannot be honoured, and is refused
    /// here rather than trapping below the floor part-way through the computation.
    ExceedsFloor {
        /// The bytes asked for.
        requested: usize,
        /// The bytes left above the floor when the request was made.
        available: usize,
    },
    /// The operating system would not start a thread with the requested stack.
    Spawn(thin_rust_error::IoFailure),
}

impl thin_rust_error::StructuredError for StackError {
    thin_rust_error::error_visit! {
        ExceedsFloor { requested, available } => "stack-exceeds-floor" {
            "requested" => ByteCount(*requested as u128),
            "available" => ByteCount(*available as u128)
        },
        Spawn(cause) => "stack-spawn" { "cause" => Cause(cause) },
    }
}

impl core::fmt::Display for StackError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::ExceedsFloor {
                requested,
                available,
            } => write!(
                f,
                "a {requested}-byte stack was requested, but only {available} bytes are left \
                 above the running stack's floor"
            ),
            Self::Spawn(error) => write!(f, "could not start a thread for the stack: {error}"),
        }
    }
}

impl std::error::Error for StackError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ExceedsFloor { .. } => None,
            Self::Spawn(error) => Some(error),
        }
    }
}

/// Run `f` on a stack of `bytes` and return what it returns.
///
/// A guard that refuses before the stack runs out is only shown to work by running it on
/// a stack small enough to run out, so every such test needs "this computation, on a
/// stack this big". This is the one implementation of that, because what a stack of a
/// given size *is* differs by target and only this crate knows both:
///
/// * **native**: a fresh thread whose stack is `bytes` (the operating system may round
///   it up to its minimum or its page size, never down). A fresh thread starts with a
///   fresh [`Context`] — its own floor, no walk scope, no reserve — so `f` is measured
///   against exactly the stack it was given. A panic in `f` resumes on the calling thread
///   with its original payload, so an assertion inside `f` fails the caller with its own
///   message.
/// * **`wasm32`**: there is no second thread, so `f` runs inline, under a fresh
///   [`Context`] whose floor is `bytes` below the calling frame: every check `f` makes
///   sees a stack of `bytes`, as it would on a native thread of that size, and the
///   caller's context is put back when `f` returns. The request is checked against the
///   stack actually left above the running floor first, and one larger than that is
///   refused with [`StackError::ExceedsFloor`] instead of running `f` into a trap.
///
/// # Errors
///
/// [`StackError::ExceedsFloor`] on `wasm32` when `bytes` exceeds what is left above the
/// floor; [`StackError::Spawn`] natively when the thread cannot be started.
pub fn on_stack<R: Send + 'static>(
    bytes: usize,
    f: impl FnOnce() -> R + Send + 'static,
) -> Result<R, StackError> {
    on_stack_scoped(bytes, f)
}

/// [`on_stack`] for a computation that borrows from the caller: `f` need not be
/// `'static`, because the stack it runs on is gone before this returns.
///
/// Natively `f` runs on a scoped thread of `bytes` that is joined before the
/// scope closes, so its borrows of the caller's locals are sound; on `wasm32` it
/// runs inline under the same fresh [`Context`] as [`on_stack`], and a request
/// over the floor is refused in the same way. Every other property — the fresh
/// context, a panic resuming on the caller with its payload — is [`on_stack`]'s,
/// which is this function with a `'static` computation.
///
/// # Errors
///
/// [`StackError::ExceedsFloor`] on `wasm32` when `bytes` exceeds what is left above the
/// floor; [`StackError::Spawn`] natively when the thread cannot be started.
pub fn on_stack_scoped<'env, R: Send + 'env>(
    bytes: usize,
    f: impl FnOnce() -> R + Send + 'env,
) -> Result<R, StackError> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        on_thread(bytes, f)
    }
    #[cfg(target_arch = "wasm32")]
    {
        on_current_stack(bytes, f)
    }
}

/// [`on_stack_scoped`] natively: `f` on a scoped thread of `bytes`, joined before
/// the scope closes.
#[cfg(not(target_arch = "wasm32"))]
fn on_thread<'env, R: Send + 'env>(
    bytes: usize,
    f: impl FnOnce() -> R + Send + 'env,
) -> Result<R, StackError> {
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .stack_size(bytes)
            .spawn_scoped(scope, move || {
                // The request is the thread's stack: its floor is `bytes` below where the
                // thread starts, so nothing here asks the operating system and nothing
                // can fail. The mapping is never smaller than the request (the system
                // rounds up, never down), and the few kilobytes the C library keeps at
                // its top are far inside the margin.
                replace_context(Context::on_floor(stack_pointer().saturating_sub(bytes)));
                f()
            })
            .map_err(|cause| StackError::Spawn(cause.into()))?;
        match handle.join() {
            Ok(value) => Ok(value),
            Err(payload) => std::panic::resume_unwind(payload),
        }
    })
}

/// [`on_stack`] on `wasm32`: `f` inline, under a fresh [`Context`] whose floor is `bytes`
/// below the calling frame, after checking that much stack is left above the running
/// floor. Compiled natively too, so its refusal and its accepted neighbour are tested on
/// every target.
#[cfg_attr(
    not(any(target_arch = "wasm32", test)),
    expect(
        dead_code,
        reason = "the inline path is `on_stack_scoped` on wasm32 only"
    )
)]
fn on_current_stack<R>(bytes: usize, f: impl FnOnce() -> R) -> Result<R, StackError> {
    /// Puts the caller's context back when `f` returns or unwinds.
    struct Restore(Context);
    impl Drop for Restore {
        fn drop(&mut self) {
            replace_context(self.0);
        }
    }
    let available = remaining();
    if bytes > available {
        return Err(StackError::ExceedsFloor {
            requested: bytes,
            available,
        });
    }
    // `remaining` measured from a frame at or below this one, so the frame here has at
    // least `bytes` above the running floor and the new floor does not pass under it.
    let floor = stack_pointer().saturating_sub(bytes);
    let restore = Restore(replace_context(Context::on_floor(floor)));
    let value = f();
    drop(restore);
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `levels` frames of 4 KiB below the caller, then `at_bottom`.
    fn deeper<T>(levels: usize, at_bottom: &dyn Fn() -> T) -> T {
        if levels == 0 {
            return at_bottom();
        }
        let frame = core::hint::black_box([0u8; 4096]);
        let value = deeper(levels - 1, at_bottom);
        core::hint::black_box(&frame);
        value
    }

    /// The first measurement on a thread reads its floor, and what it reports is that
    /// thread's own stack, and tracks the stack pointer: sixteen 4 KiB frames deeper, it
    /// reports at least 64 KiB less.
    #[test]
    fn remaining_measures_the_thread_s_own_stack() {
        const BYTES: usize = 4 * 1024 * 1024;
        let (top, below) =
            on_stack(BYTES, || (remaining(), deeper(16, &remaining))).expect("spawn");
        // At most what was asked for (the request gives the floor), less the frames
        // already live.
        assert!(
            top > BYTES - 64 * 1024,
            "{top} bytes left of at least {BYTES}"
        );
        let used = top - below;
        assert!(
            (16 * 4096..16 * 4096 + 32 * 1024).contains(&used),
            "sixteen 4 KiB frames used {used} bytes"
        );
    }

    /// On a small thread, `remaining` falls as frames are pushed, `is_low` turns true
    /// once the margin is eaten into — and not before — and both recover as the frames
    /// unwind.
    #[test]
    fn a_small_thread_runs_low_as_its_stack_is_consumed() {
        let (top, low_at_top, reports) = on_stack(512 * 1024, || {
            let top = remaining();
            let low_at_top = is_low();
            let mut reports = Vec::new();
            let mut levels = 0;
            loop {
                let (left, low) = deeper(levels, &|| (remaining(), is_low()));
                reports.push((left, low));
                if low {
                    break;
                }
                levels += 4;
            }
            (top, low_at_top, reports)
        })
        .expect("spawn");
        assert!(
            !low_at_top,
            "{top} bytes left at the top of a 512 KiB thread"
        );
        assert!(
            reports.windows(2).all(|pair| pair[1].0 < pair[0].0),
            "remaining falls with every four frames: {reports:?}"
        );
        // `remaining` and `is_low` read the stack pointer in two different frames, a few
        // hundred bytes apart at most; the kilobyte of slack below is that, not the step.
        const FRAME_SLACK: usize = 1024;
        let (last_left, last_low) = *reports.last().expect("at least one report");
        assert!(
            last_low && last_left < MARGIN_BYTES + FRAME_SLACK,
            "{reports:?}"
        );
        assert!(
            reports[..reports.len() - 1]
                .iter()
                .all(|&(left, low)| !low && left + FRAME_SLACK > MARGIN_BYTES),
            "nothing is low while the margin is whole: {reports:?}"
        );
        assert!(
            reports.len() > 2,
            "the thread had room for several steps before the margin: {reports:?}"
        );
        assert!(
            on_stack(512 * 1024, || !is_low()).expect("spawn"),
            "a fresh thread is not low"
        );
    }

    /// A cached physical floor above the running frame is read again rather
    /// than reporting nothing left.
    /// Only on a target whose operating system reports the bound to read again.
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "netbsd",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd",
        target_os = "macos",
        target_os = "ios",
        windows,
    ))]
    #[test]
    fn a_floor_above_the_frame_is_read_again() {
        let (low, left) = std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(|| {
                replace_floor(stack_pointer() + 4096);
                (is_low(), remaining())
            })
            .expect("spawn")
            .join()
            .expect("read physical bounds");
        assert!(!low);
        assert!(left > MARGIN_BYTES, "{left} bytes left");
    }

    /// `replace_floor` hands back what it replaced, so a host can nest switches, and an
    /// installed floor is the one measured against.
    #[test]
    fn replace_floor_sets_and_returns_the_floor() {
        on_stack(256 * 1024, || {
            let original = replace_floor(1);
            assert_eq!(replace_floor(2), 1);
            let sp = stack_pointer();
            replace_floor(sp - 8192);
            let left = remaining();
            assert!(
                (8192 - 1024..8192 + 1024).contains(&left),
                "{left} bytes left above a floor 8 KiB down"
            );
            assert!(is_low(), "8 KiB is inside the margin");
            assert_eq!(replace_floor(original), sp - 8192);
            assert!(!is_low(), "the thread's own floor is back");
        })
        .expect("spawn");
    }

    /// Nested replacements over a saturated reserve, each hiding the saturation in place, keep
    /// the installed base: the drop restores the floor the host installed.
    #[test]
    fn a_nested_saturated_round_trip_keeps_the_installed_base() {
        on_stack(2 * 1024 * 1024, || {
            let floor = FLOOR.with(Cell::get);
            let reserved_bytes = usize::MAX - floor;
            let kept = reserve(reserved_bytes);
            let outer = replace_floor(reserved_bytes);
            let inner = replace_floor(reserved_bytes + 1);
            replace_floor(inner);
            replace_floor(outer);
            drop(kept);
            assert_eq!(FLOOR.with(Cell::get), floor);
            assert!(matches!(BASE.with(Cell::get).base, Base::Installed(base) if base == floor));
        })
        .expect("spawn");
    }

    /// Reserves opened before a saturation point is installed, and one closed under it, keep
    /// the point and then restore the floor the host installed.
    #[test]
    fn a_saturation_point_installed_over_open_reserves_survives_a_close() {
        on_stack(2 * 1024 * 1024, || {
            let floor = FLOOR.with(Cell::get);
            let outer = reserve(4096);
            let inner = reserve(1);
            let old = replace_floor(usize::MAX - 2);
            drop(inner);
            assert_eq!(
                remaining(),
                0,
                "the installed point survives a reserve closing under it"
            );
            // The value captured before the close is put back; a close never lowers the floor.
            replace_floor(old);
            drop(outer);
            assert!(
                FLOOR.with(Cell::get) >= floor,
                "a reserve closing never lowers the floor"
            );
            assert!(
                matches!(BASE.with(Cell::get).base, Base::Installed(base) if base >= floor),
                "the base never falls below the real floor"
            );
        })
        .expect("spawn");
    }

    /// Every sequence of up to five steps over an installed floor. A step is a reserve, a
    /// temporary floor or a walk around the steps after it, one that closes before them, a
    /// [`widen`], or a reserve that closes at any later step,
    /// though before the temporary floor it opened under is replaced, as [`replace_floor`]
    /// asks. A walk refuses before or after
    /// those steps, or has a floor installed over its refusal for them. The floor never falls
    /// below what the open reserves keep above the real floor, nor below a higher floor in
    /// force. Where every reserve closes in reverse order, the last step back restores the
    /// floor and base exactly.
    #[test]
    fn reserves_floors_and_refusals_in_any_sequence_never_lower_the_floor() {
        const SIZES: [usize; 4] = [0, 1, 4096, usize::MAX];
        const STEPS: usize = 20;
        /// What the documentation of [`replace_floor`] says is in force.
        #[derive(Clone, Copy)]
        struct Model {
            /// The floor of the thread's stack, which the steps install floors above.
            stack: usize,
            /// The real floor: `stack`, or one installed with no reserve open.
            base: usize,
            /// The temporary floor installed over open reserves, or 0.
            host: usize,
            /// What was reserved after `host`.
            above: u128,
            /// How many floors are installed and not yet put back.
            floors: usize,
        }
        impl Model {
            fn check(self, steps: &[usize]) {
                let host = if self.host == 0 {
                    0
                } else {
                    raised(self.host, self.above)
                };
                let least = host.max(raised(self.base, RESERVED.with(Cell::get)));
                let floor = FLOOR.with(Cell::get);
                assert!(floor >= least, "{floor} is below {least} at {steps:?}");
            }
            fn reserving(self, bytes: usize) -> Self {
                Self {
                    above: self.above + bytes as u128,
                    ..self
                }
            }
            /// Once `floor` is installed. With no reserve open it is the real floor; one that
            /// the open reserves reach already reads as a floor put back.
            fn installing(self, floor: usize) -> Self {
                let reached = floor <= raised(self.base, RESERVED.with(Cell::get));
                let (base, host) = match floor {
                    EXHAUSTED => (self.base, floor),
                    _ if !scope_open() => (floor, 0),
                    _ if reached => (self.base, 0),
                    _ => (self.base, floor),
                };
                Self {
                    base,
                    host,
                    above: 0,
                    floors: self.floors + 1,
                    ..self
                }
            }
        }
        fn refuse() {
            walk_refuse(WalkRefusal {
                construct: "a level",
                cause: MarginRefusal::Exhausted,
            });
        }
        /// A reserve that closes at a later step, and how many floors it opened under.
        type Held = Option<(Reserve, usize)>;
        /// Run `steps` under a temporary `floor`, closing what opened under it first.
        fn under(model: Model, floor: usize, held: &mut Held, steps: &[usize]) {
            let inside = model.installing(floor);
            let old = replace_floor(floor);
            run(inside, held, steps);
            if held
                .as_ref()
                .is_some_and(|&(_, opened)| opened > model.floors)
            {
                *held = None;
            }
            replace_floor(old);
        }
        fn run(model: Model, held: &mut Held, steps: &[usize]) {
            model.check(steps);
            let Some((&step, rest)) = steps.split_first() else {
                return;
            };
            let floors = [
                model.stack + 8192,
                usize::MAX - model.stack,
                SATURATED_FLOOR,
                EXHAUSTED,
            ];
            match step {
                0..4 => {
                    let open = reserve(SIZES[step]);
                    run(model.reserving(open.bytes()), held, rest);
                    drop(open);
                }
                4..8 => {
                    drop(reserve(SIZES[step - 4]));
                    run(model, held, rest);
                }
                // The steps assert that a floor is not lowered, so none installs a lower one.
                8..12 if floors[step - 8] >= FLOOR.with(Cell::get) => {
                    under(model, floors[step - 8], held, rest);
                }
                8..12 => run(model, held, rest),
                12 => {
                    let kept = if widen(65536) { 65536 } else { 0 };
                    run(model.reserving(kept), held, rest);
                }
                13 => {
                    let _ = walk(|| {
                        // The reserve closes after the refusal and before the walk.
                        let _inner = reserve(usize::MAX);
                        refuse();
                    });
                    run(model, held, rest);
                }
                14 => {
                    let _ = walk(|| {
                        run(model, held, rest);
                        refuse();
                    });
                }
                15 => {
                    let _ = walk(|| {
                        refuse();
                        run(model, held, rest);
                    });
                }
                16 | 17 => {
                    let floor = floors[(step - 16) * 2];
                    let _ = walk(|| {
                        refuse();
                        if floor >= model.base.max(model.host) {
                            under(model, floor, held, rest);
                        } else {
                            run(model, held, rest);
                        }
                    });
                }
                18 => {
                    *held = None;
                    *held = Some((reserve(4096), model.floors));
                    run(Model { above: 0, ..model }, held, rest);
                }
                _ => {
                    *held = None;
                    run(Model { above: 0, ..model }, held, rest);
                }
            }
            Model { above: 0, ..model }.check(steps);
        }
        on_stack(2 * 1024 * 1024, || {
            let real = FLOOR.with(Cell::get);
            let model = Model {
                stack: real,
                base: real,
                host: 0,
                above: 0,
                floors: 0,
            };
            for length in 1..=5_u32 {
                for mut code in 0..STEPS.pow(length) {
                    let mut steps = [0; 5];
                    let steps = &mut steps[..length as usize];
                    for step in steps.iter_mut() {
                        *step = code % STEPS;
                        code /= STEPS;
                    }
                    let old = replace_context(Context::on_floor(real));
                    let mut held = None;
                    run(model, &mut held, steps);
                    drop(held);
                    let (floor, base) = (FLOOR.with(Cell::get), BASE.with(Cell::get));
                    assert!(floor >= real, "after {steps:?}");
                    assert_eq!(base.host, None, "after {steps:?}");
                    assert_eq!(RESERVED.with(Cell::get), 0, "after {steps:?}");
                    if !steps.contains(&18) {
                        assert_eq!(floor, real, "after {steps:?}");
                        assert_eq!(base.base, Base::Installed(real), "after {steps:?}");
                    }
                    replace_context(old);
                }
            }
        })
        .expect("spawn");
    }

    /// A reserve that closes inside two refused walks is given back by both: the floor the
    /// outer walk restores keeps only what is still open.
    #[test]
    fn a_reserve_closed_inside_nested_refused_walks_is_given_back() {
        fn refuse() {
            walk_refuse(WalkRefusal {
                construct: "a level",
                cause: MarginRefusal::Exhausted,
            });
        }
        on_stack(2 * 1024 * 1024, || {
            let host = FLOOR.with(Cell::get) + 8192;
            let outer = reserve(0);
            let old = replace_floor(host);
            let mut largest = Some(reserve(usize::MAX));
            let _ = walk(|| {
                refuse();
                let _ = walk(|| {
                    refuse();
                    drop(largest.take());
                });
            });
            assert_eq!(FLOOR.with(Cell::get), host);
            replace_floor(old);
            drop(outer);
        })
        .expect("spawn");
    }

    /// A floor put back while a reserve opened under the temporary one is still open keeps
    /// what both reserves ask for, and the real floor is back when they close.
    #[test]
    fn a_floor_put_back_under_a_newer_reserve_keeps_the_base() {
        on_stack(2 * 1024 * 1024, || {
            let floor = FLOOR.with(Cell::get);
            let outer = reserve(4096);
            let old = replace_floor(floor + 8192);
            let inner = reserve(1);
            replace_floor(old);
            assert_eq!(FLOOR.with(Cell::get), floor + 4097);
            drop(inner);
            assert_eq!(FLOOR.with(Cell::get), floor + 4096);
            drop(outer);
            assert_eq!(FLOOR.with(Cell::get), floor);
        })
        .expect("spawn");
    }

    /// A host that installs the saturation point with no reserve open still sets the base, so
    /// a floor it installs next is the one a later reserve raises.
    #[test]
    fn a_saturation_point_with_no_reserve_open_sets_the_base() {
        on_stack(2 * 1024 * 1024, || {
            let floor = FLOOR.with(Cell::get);
            let previous = replace_floor(SATURATED_FLOOR);
            assert_eq!(
                remaining(),
                0,
                "the saturation point leaves nothing above it"
            );
            let raised = replace_floor(floor + 4096);
            assert!(
                matches!(BASE.with(Cell::get).base, Base::Installed(base) if base == floor + 4096)
            );
            replace_floor(raised);
            replace_floor(previous);
            assert_eq!(FLOOR.with(Cell::get), floor);
        })
        .expect("spawn");
    }

    /// Closing a reserve that a host floor already stands above leaves that floor raised by
    /// one opened after it, whichever closes first.
    #[test]
    fn a_host_floor_keeps_a_newer_reserve_when_an_older_one_closes() {
        on_stack(2 * 1024 * 1024, || {
            let floor = FLOOR.with(Cell::get);
            let host = floor + 65536;
            let older = reserve(4096);
            let old = replace_floor(host);
            let newer = reserve(4096);
            assert_eq!(FLOOR.with(Cell::get), host + 4096);
            drop(older);
            assert_eq!(
                FLOOR.with(Cell::get),
                host + 4096,
                "the newer reserve is open"
            );
            replace_floor(old);
            assert_eq!(FLOOR.with(Cell::get), floor + 4096);
            drop(newer);
            assert_eq!(FLOOR.with(Cell::get), floor);
        })
        .expect("spawn");
    }

    /// A saturated floor put back by a host keeps the installed base, so the reserve's drop
    /// restores the floor the host installed rather than a zero base.
    #[test]
    fn a_saturated_floor_round_trip_keeps_the_installed_base() {
        on_stack(2 * 1024 * 1024, || {
            let floor = FLOOR.with(Cell::get);
            let kept = reserve(usize::MAX - floor);
            let old = replace_floor(usize::MAX - floor);
            // The reserve keeps more than that floor does, so what the reserve keeps is in force.
            assert_eq!(replace_floor(old), SATURATED_FLOOR);
            drop(kept);
            assert_eq!(FLOOR.with(Cell::get), floor);
            assert!(matches!(BASE.with(Cell::get).base, Base::Installed(base) if base == floor));
        })
        .expect("spawn");
    }

    /// Putting back the unknown marker over a saturated reserve keeps the installed base, so
    /// the reserve's drop restores the floor the host installed.
    #[test]
    fn a_marker_round_trip_over_a_saturated_reserve_keeps_the_installed_base() {
        on_stack(2 * 1024 * 1024, || {
            let floor = FLOOR.with(Cell::get);
            let kept = reserve(usize::MAX);
            let previous = replace_floor(UNKNOWN);
            assert_eq!(replace_floor(previous), UNKNOWN);
            drop(kept);
            assert_eq!(FLOOR.with(Cell::get), floor);
            assert!(matches!(BASE.with(Cell::get).base, Base::Installed(_)));
        })
        .expect("spawn");
    }

    /// While a small reserve is open over the unknown marker, measurement still runs from the
    /// installed base, raised by the reserve, and does not report the stack as spent.
    #[test]
    fn a_marker_over_a_small_reserve_measures_from_the_installed_base() {
        on_stack(2 * 1024 * 1024, || {
            let floor = FLOOR.with(Cell::get);
            let kept = reserve(4096);
            let previous = replace_floor(UNKNOWN);
            assert!(
                remaining() > 1024 * 1024,
                "{} bytes left over an installed base",
                remaining()
            );
            // The measurement cached the refreshed floor, so the marker is not what comes back.
            replace_floor(previous);
            drop(kept);
            assert_eq!(FLOOR.with(Cell::get), floor);
        })
        .expect("spawn");
    }

    /// While [`EXHAUSTED`] is installed nothing is left, whatever the stack pointer, and
    /// putting the previous floor back restores the measurement.
    #[test]
    fn the_exhausted_floor_leaves_nothing() {
        on_stack(1024 * 1024, || {
            assert!(!is_low());
            let previous = replace_floor(EXHAUSTED);
            assert_eq!(remaining(), 0);
            assert!(is_low());
            assert_eq!(replace_floor(previous), EXHAUSTED);
            assert!(!is_low());
            assert!(remaining() > MARGIN_BYTES);
        })
        .expect("spawn");
    }

    /// A floor 1 KiB below the calling frame: inside the margin, so [`is_low`] is `true`.
    fn low_floor() -> usize {
        stack_pointer() - 1024
    }

    /// A walk that runs low inside a scope is refused with the construct it named, the
    /// rest of the walk sees [`EXHAUSTED`], and closing the scope puts the real floor back.
    /// Outside any scope the same low stack is not a refusal, and nothing is latched.
    #[test]
    fn a_scope_latches_a_low_walk_and_an_unscoped_walk_carries_on() {
        on_stack(1024 * 1024, || {
            assert!(!is_low(), "the thread's own floor, read");
            let real = FLOOR.with(Cell::get);
            let low = low_floor();
            replace_floor(low);
            assert!(!walk_is_low("unscoped walk"), "no scope, no refusal");
            assert_eq!(replace_floor(real), low, "nothing latched");

            let mut observed = None;
            let refused = walk(|| {
                replace_floor(low_floor());
                let first = walk_is_low("scoped walk");
                // The low floor is swapped for EXHAUSTED, so every later level stops too.
                let latched = FLOOR.with(Cell::get);
                observed = Some((first, latched, walk_is_low("a later level")));
            });
            assert_eq!(observed, Some((true, EXHAUSTED, true)));
            assert_eq!(refused, Err("scoped walk"), "the first refusal is reported");
            // The scope put back the floor it replaced — the low one this test installed.
            assert!(is_low());
            replace_floor(real);
            assert!(!is_low(), "the thread's own floor is back");
            assert_eq!(walk(|| walk_is_low("roomy walk")), Ok(false));
        })
        .expect("spawn");
    }

    /// A computation suspended inside a scope takes the scope with it: the context that
    /// runs while it waits has none, so a walk there that runs low carries on and latches
    /// nothing, and the suspended scope is still open — and still able to refuse — when
    /// the computation resumes. The neighbouring control swaps the floor alone, as a host
    /// that knew nothing of walk scopes would: the waiting context's walk then latches its
    /// refusal in the suspended scope, leaves [`EXHAUSTED`] as the waiting context's floor,
    /// and the suspended computation is refused for a walk it never ran.
    #[test]
    fn a_suspended_scope_stays_with_its_context() {
        on_stack(1024 * 1024, || {
            assert!(!is_low(), "the thread's own floor, read");
            let real = FLOOR.with(Cell::get);
            let mut observed = None;
            let suspended = walk(|| {
                // Suspend: the waiting context runs on its own, nearly exhausted, stack.
                let waiting_floor = low_floor();
                let job = replace_context(Context::on_floor(waiting_floor));
                let waiting_low = walk_is_low("waiting walk");
                let waiting = replace_context(job);
                // Resume: the job's scope is open, and refuses a walk that runs low.
                replace_floor(low_floor());
                let job_low = walk_is_low("resumed walk");
                observed = Some((
                    waiting_low,
                    waiting == Context::on_floor(waiting_floor),
                    job_low,
                ));
            });
            assert_eq!(observed, Some((false, true, true)));
            assert_eq!(
                suspended,
                Err("resumed walk"),
                "the job's own refusal, no other"
            );
            // Closing the refusing scope put back the floor the job's walk replaced.
            assert!(is_low());
            replace_floor(real);

            let waiting = walk(|| {
                let waiting_floor = low_floor();
                let job = replace_context(Context::on_floor(waiting_floor));
                let low = walk_is_low("waiting walk");
                let after = replace_context(job);
                (low, after == Context::on_floor(waiting_floor))
            });
            assert_eq!(
                waiting,
                Ok((false, true)),
                "the waiting walk had no scope and latched nothing; the job was not refused"
            );
            assert!(!is_low());

            let mut observed = None;
            let floor_only = walk(|| {
                let job_floor = replace_floor(low_floor());
                let low = walk_is_low("waiting walk");
                observed = Some((low, replace_floor(job_floor)));
            });
            assert_eq!(
                observed,
                Some((true, EXHAUSTED)),
                "swapping the floor alone latches the waiting walk in the job's scope, and \
                 leaves the waiting context exhausted"
            );
            assert_eq!(
                floor_only,
                Err("waiting walk"),
                "and refuses the job for the waiting context's walk"
            );
            replace_floor(real);
        })
        .expect("spawn");
    }

    /// A reserve takes its bytes off what every check sees, and gives them back when it
    /// is dropped; reserves add up. The neighbouring control: a reserve that leaves more
    /// than the margin is not low, one that eats into the margin is.
    #[test]
    fn a_reserve_is_kept_out_of_reach_until_dropped() {
        on_stack(4 * 1024 * 1024, || {
            let before = remaining();
            let outer = reserve(512 * 1024);
            assert_eq!(outer.bytes(), 512 * 1024);
            let within = remaining();
            assert!(
                (before - 512 * 1024 - 1024..before - 512 * 1024 + 1024).contains(&within),
                "{before} bytes before a 512 KiB reserve, {within} within it"
            );
            assert!(
                !is_low(),
                "a reserve that leaves more than the margin is not low"
            );
            let inner = reserve(within - MARGIN_BYTES / 2);
            assert!(is_low(), "a reserve that eats into the margin is low");
            drop(inner);
            assert!(!is_low());
            drop(outer);
            let after = remaining();
            assert!(
                (before - 1024..before + 1024).contains(&after),
                "{before} bytes before, {after} after the reserve is dropped"
            );
        })
        .expect("spawn");
    }

    /// Reserves whose total passes the maximum, closed in turn and inside a walk that
    /// refused, on the floor the running thread already has.
    fn reserves_at_the_maximum_restore_the_floor() {
        assert!(
            !is_low(),
            "the neighbouring thread with no reserve has room"
        );
        let floor = FLOOR.with(Cell::get);
        let restored = || {
            assert_eq!(reserved(), 0);
            assert!(!is_low(), "closing every reserve gives the stack back");
            assert_eq!(FLOOR.with(Cell::get), floor);
        };

        let outer = reserve(usize::MAX);
        drop(reserve(1));
        assert_eq!(reserved(), usize::MAX);
        assert!(is_low(), "the outer reserve still refuses every check");
        drop(outer);
        restored();

        // The refusal is latched over a saturated floor, and the reserve closes first.
        let refused = walk(|| {
            let kept = reserve(usize::MAX);
            assert!(walk_is_low("reserved walk"));
            drop(kept);
        });
        assert_eq!(refused, Err("reserved walk"));
        restored();

        // The outer reserve outlives the refusing walk.
        let outer = reserve(usize::MAX);
        let refused = walk(|| {
            let inner = reserve(1);
            assert!(walk_is_low("nested walk"));
            drop(inner);
        });
        assert_eq!(refused, Err("nested walk"));
        assert!(is_low(), "the outer reserve still refuses every check");
        drop(outer);
        restored();

        // A floor replaced and put back changes nothing, over a saturated reserve ...
        let kept = reserve(usize::MAX);
        let raised = replace_floor(1);
        assert_eq!(replace_floor(raised), 1);
        drop(kept);
        restored();

        // ... and over a latched refusal: the scope still closes on the floor it replaced.
        // Half the margin is room for every frame of the walk, so the floor is not read again.
        let low = stack_pointer() - MARGIN_BYTES / 2;
        assert_eq!(replace_floor(low), floor);
        let refused = walk(|| {
            assert!(walk_is_low("interrupted walk"));
            let latched = replace_floor(1);
            assert_eq!(latched, EXHAUSTED);
            replace_floor(latched);
        });
        assert_eq!(refused, Err("interrupted walk"));
        assert_eq!(replace_floor(floor), low);
        restored();

        // A refusal latched on another floor does not replace the one put back after it.
        let refused = walk(|| {
            let own = replace_floor(low);
            assert!(walk_is_low("walk on another floor"));
            assert_eq!(replace_floor(own), EXHAUSTED);
        });
        assert_eq!(refused, Err("walk on another floor"));
        restored();

        // A sum that lands on a marker is a floor like any other.
        for marker in [EXHAUSTED, UNKNOWN] {
            let kept = reserve(marker - floor);
            assert!(is_low());
            drop(kept);
            restored();
        }
    }

    /// A reserve total at the maximum gives back exactly the floor the operating system
    /// reported, and a nested reserve never releases the outer one.
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "netbsd",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd",
        target_os = "macos",
        target_os = "ios",
        windows,
    ))]
    #[test]
    fn a_read_floor_survives_reserves_at_the_maximum() {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                reserves_at_the_maximum_restore_the_floor();
                assert!(matches!(BASE.with(Cell::get).base, Base::Cached(_)));
            })
            .expect("spawn")
            .join()
            .expect("the read floor is restored");
    }

    /// The same on a floor a host installed, which nothing can read again.
    #[test]
    fn an_installed_floor_survives_reserves_at_the_maximum() {
        on_stack(2 * 1024 * 1024, || {
            reserves_at_the_maximum_restore_the_floor();
            assert!(matches!(BASE.with(Cell::get).base, Base::Installed(_)));
        })
        .expect("spawn");
    }

    /// A floor read again inside a reserve — a native thread whose frame is found below
    /// the cached floor — is raised by what is reserved, so the reserve survives it.
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "netbsd",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd",
        target_os = "macos",
        target_os = "ios",
        windows,
    ))]
    #[test]
    fn a_floor_read_again_keeps_the_reserve() {
        std::thread::Builder::new()
            .stack_size(4 * 1024 * 1024)
            .spawn(|| {
                // The system's own report of this thread's floor: what a floor read again lands on.
                let system_floor =
                    platform::stack_floor().expect("a supported platform reads a floor");
                let kept = reserve(1024 * 1024);
                // As if the thread had switched stacks: the cached floor is above the frame.
                replace_floor(stack_pointer() + 4096);
                let within = remaining();
                assert_eq!(
                    FLOOR.with(Cell::get),
                    system_floor + 1024 * 1024,
                    "the floor read again is raised"
                );
                assert!(
                    (stack_pointer() - system_floor - 1024 * 1024 - 1024
                        ..stack_pointer() - system_floor - 1024 * 1024 + 1024)
                        .contains(&within),
                    "{within} bytes left inside a 1 MiB reserve"
                );
                drop(kept);
                assert_eq!(FLOOR.with(Cell::get), system_floor);
            })
            .expect("spawn")
            .join()
            .expect("read physical bounds");
    }

    /// A deliberately larger physical mapping must not let a deeper frame
    /// escape the installed floor, including the bytes kept by nested reserves.
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "netbsd",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd",
        target_os = "macos",
        target_os = "ios",
        windows,
    ))]
    #[test]
    fn installed_floor_does_not_widen_inside_nested_reserves() {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let physical = platform::stack_floor().expect("native bounds");
                let installed = stack_pointer() - 512 * 1024;
                assert!(installed > physical + MARGIN_BYTES);
                let native = replace_context(Context::on_floor(installed));

                let outer = reserve(remaining() - MARGIN_BYTES - 64 * 1024);
                assert!(!deeper(2, &is_low), "the neighbouring frame has room");
                let inner = reserve(remaining() - 2048);
                let (low, left) = deeper(2, &|| (is_low(), try_remaining()));
                assert!(low, "the deeper frame must refuse with {left:?} left");
                assert_eq!(left, Ok(0));
                drop(inner);
                assert!(!deeper(2, &is_low));
                drop(outer);
                assert_eq!(FLOOR.with(Cell::get), installed);

                let adjacent = reserve(4096);
                let refused = walk(|| {
                    let overflowing = reserve(usize::MAX - adjacent.bytes());
                    assert_eq!(reserved(), usize::MAX);
                    assert_eq!(try_remaining(), Ok(0));
                    let previous = replace_floor(EXHAUSTED);
                    assert_eq!(replace_floor(previous), EXHAUSTED);
                    assert!(walk_is_low("oversized reserve"));
                    let nested = walk(|| {
                        assert!(walk_is_low("nested exhaustion"));
                        drop(overflowing);
                        assert!(is_low(), "the nested refusal remains latched");
                    });
                    assert_eq!(nested, Err("nested exhaustion"));
                    assert!(is_low(), "the outer refusal remains latched");
                });
                assert_eq!(refused, Err("oversized reserve"));
                assert!(!is_low());
                assert_eq!(FLOOR.with(Cell::get), installed + adjacent.bytes());
                drop(adjacent);
                assert_eq!(FLOOR.with(Cell::get), installed);

                replace_context(native);
                assert!(remaining() > 512 * 1024);
                assert_eq!(FLOOR.with(Cell::get), physical);
            })
            .expect("native thread")
            .join()
            .expect("guarded measurement");
    }

    /// A reserve travels with its context: the computation that runs while it waits sees
    /// its own stack whole, and the reserve is still in force when it resumes.
    #[test]
    fn a_reserve_stays_with_its_context() {
        on_stack(4 * 1024 * 1024, || {
            let before = remaining();
            let kept = reserve(1024 * 1024);
            let real = FLOOR.with(Cell::get) - 1024 * 1024;
            let job = replace_context(Context::on_floor(real));
            let waiting = remaining();
            let back = replace_context(job);
            assert_eq!(
                back,
                Context::on_floor(real),
                "the waiting context reserved nothing"
            );
            assert!(
                waiting + 1024 > before,
                "{waiting} of {before} bytes for the waiting context"
            );
            assert!(
                remaining() + 1024 * 1024 <= before + 1024,
                "the reserve is back in force"
            );
            drop(kept);
            assert!(remaining() + 1024 > before);
        })
        .expect("spawn");
    }

    /// Widening needs an open scope, keeps its bytes until the OUTERMOST scope closes
    /// (an inner scope closing gives back only its own), and refuses — changing nothing —
    /// a widening that would leave the calling frame less than the margin, while the
    /// neighbouring widening that leaves more is kept.
    #[test]
    fn a_widening_lasts_until_the_outermost_scope_closes() {
        on_stack(4 * 1024 * 1024, || {
            let before = remaining();
            assert!(!scoped());
            assert!(!widen(4096), "no scope: nothing would give the bytes back");
            assert_eq!(reserved(), 0);
            let outer = reserve(0);
            assert!(scoped());
            assert_eq!(outer.bytes(), 0);
            let inner = reserve(64 * 1024);
            assert!(
                widen(256 * 1024),
                "a widening that leaves the margin is kept"
            );
            assert_eq!(reserved(), 320 * 1024);
            let left = remaining();
            assert!(
                !widen(left - MARGIN_BYTES / 2),
                "a widening into the margin is refused"
            );
            assert_eq!(reserved(), 320 * 1024, "and changes nothing");
            assert!(widen(left - MARGIN_BYTES - 8192), "its neighbour is kept");
            let widened = 256 * 1024 + (left - MARGIN_BYTES - 8192);
            drop(inner);
            assert_eq!(
                reserved(),
                widened,
                "the inner scope gives back its own only"
            );
            assert!(scoped());
            drop(outer);
            assert_eq!(
                reserved(),
                0,
                "the outermost scope gives back every widening"
            );
            assert!(!scoped());
            let after = remaining();
            assert!(
                (before - 1024..before + 1024).contains(&after),
                "{before} bytes before, {after} after"
            );
        })
        .expect("spawn");
    }

    /// A widening travels with its context, like the scope it belongs to.
    #[test]
    fn a_widening_stays_with_its_context() {
        on_stack(4 * 1024 * 1024, || {
            let before = remaining();
            let scope = reserve(0);
            assert!(widen(1024 * 1024));
            let real = FLOOR.with(Cell::get) - 1024 * 1024;
            let job = replace_context(Context::on_floor(real));
            assert!(!scoped(), "the waiting context has no scope");
            assert!(!widen(4096));
            assert!(remaining() + 1024 > before);
            let back = replace_context(job);
            assert_eq!(back, Context::on_floor(real));
            assert!(scoped());
            assert!(remaining() + 1024 * 1024 <= before + 1024);
            drop(scope);
            assert!(remaining() + 1024 > before);
            assert_eq!(reserved(), 0);
        })
        .expect("spawn");
    }

    /// A walk scope that refuses inside a reserve and closes after the reserve is dropped
    /// puts back the real floor, not the raised one.
    #[test]
    fn a_refusal_latched_inside_a_reserve_restores_the_real_floor() {
        on_stack(4 * 1024 * 1024, || {
            let _ = remaining();
            let real = FLOOR.with(Cell::get);
            let refused = walk(|| {
                let kept = reserve(remaining() - MARGIN_BYTES / 2);
                assert!(
                    walk_is_low("reserved walk"),
                    "the reserve eats into the margin"
                );
                assert_eq!(FLOOR.with(Cell::get), EXHAUSTED);
                drop(kept);
                assert_eq!(
                    FLOOR.with(Cell::get),
                    EXHAUSTED,
                    "the refusal stays latched"
                );
            });
            assert_eq!(refused, Err("reserved walk"));
            assert_eq!(FLOOR.with(Cell::get), real, "the real floor is back");
            assert!(!is_low());
        })
        .expect("spawn");
    }

    /// `on_stack` runs its computation on a stack of its own, at least the size asked
    /// for: what the computation measures is that stack, not the caller's, and its value
    /// comes back.
    #[test]
    fn on_stack_runs_the_computation_on_a_stack_of_the_requested_size() {
        const BYTES: usize = 512 * 1024;
        let caller_sp = stack_pointer();
        let caller_floor = caller_sp - remaining();
        let (sp, left) =
            on_stack(BYTES, || (stack_pointer(), remaining())).expect("a 512 KiB thread starts");
        // The floor is the request, so what is left is the request less the frames already
        // live (64 KiB covers them), however large a stack the C library actually mapped.
        assert!(
            left >= BYTES - 64 * 1024,
            "{left} bytes left on a {BYTES}-byte stack"
        );
        assert!(
            !(caller_floor..=caller_sp).contains(&sp),
            "the computation ran on the caller's stack ({sp:#x} in {caller_floor:#x}..={caller_sp:#x})"
        );
        assert_eq!(on_stack(BYTES, || 7_u8).expect("runs"), 7);
    }

    /// A panic inside `on_stack`'s computation resumes on the caller with the original
    /// payload, so an assertion inside it fails the caller with its own message.
    #[test]
    fn on_stack_resumes_a_panic_with_its_own_payload() {
        let caught = std::panic::catch_unwind(|| {
            on_stack(256 * 1024, || -> () {
                panic!("the inner assertion's message")
            })
        })
        .expect_err("the panic reaches the caller");
        let message = caught
            .downcast_ref::<&str>()
            .copied()
            .expect("a string payload");
        assert_eq!(message, "the inner assertion's message");
    }

    /// The inline path refuses a request larger than the stack left above the running
    /// floor, typed, and runs its neighbour just inside it — the boundary drawn from a
    /// floor installed a known distance below the frame.
    #[test]
    fn an_over_floor_request_is_refused_and_an_in_floor_request_runs() {
        on_stack(2 * 1024 * 1024, || {
            let previous = replace_floor(stack_pointer() - 512 * 1024);
            let available = remaining();

            let over = on_current_stack(available + 4096, || unreachable!("not run"));
            match over {
                Err(StackError::ExceedsFloor {
                    requested,
                    available: reported,
                }) => {
                    assert_eq!(requested, available + 4096);
                    assert!(reported <= available, "{reported} of {available}");
                }
                other => panic!("an over-floor request is refused, got {other:?}"),
            }
            assert!(
                matches!(
                    on_current_stack(usize::MAX, || ()),
                    Err(StackError::ExceedsFloor { .. })
                ),
                "the largest request is refused"
            );

            let inside = on_current_stack(available - 4096, remaining)
                .expect("a request inside the floor runs");
            assert!(inside <= available - 4096, "{inside} of {available}");

            replace_floor(previous);
        })
        .expect("spawn");
    }

    /// The inline path gives its computation a fresh context of the requested size — a
    /// small request is inside the margin, a large one is not, no reserve scope of the
    /// caller's is visible — and puts the caller's context back afterwards.
    #[test]
    fn the_inline_path_runs_under_a_fresh_context_and_restores_the_caller_s() {
        on_stack(4 * 1024 * 1024, || {
            let _ = remaining();
            let kept = reserve(0);
            let floor = FLOOR.with(Cell::get);
            assert!(scoped());

            let (low, inner_scoped) =
                on_current_stack(MARGIN_BYTES / 2, || (is_low(), scoped())).expect("runs");
            assert!(low, "half the margin is inside it");
            assert!(
                !inner_scoped,
                "the caller's reserve scope stays with the caller"
            );
            assert!(
                !on_current_stack(4 * MARGIN_BYTES, is_low).expect("runs"),
                "four margins are not low"
            );

            assert!(scoped(), "the caller's scope is back");
            assert_eq!(FLOOR.with(Cell::get), floor, "the caller's floor is back");
            drop(kept);
        })
        .expect("spawn");
    }

    /// A thread whose floor the operating system will not report is never unguarded: every
    /// measurement refuses (nothing left, low, nothing reserved or widened) and
    /// [`try_remaining`] names the failed call. Nothing is cached from the failure, so the
    /// neighbouring case — the same thread once a read succeeds — measures its real stack.
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "netbsd",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "openbsd",
        target_os = "macos",
        target_os = "ios",
        windows,
    ))]
    #[test]
    fn an_unreadable_floor_refuses_every_check_and_recovers_when_a_read_succeeds() {
        let outcome = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                READ_FAILS.with(|fails| fails.set(true));
                let refused = (
                    remaining(),
                    is_low(),
                    try_remaining(),
                    check_margin(),
                    reserve(4096).bytes(),
                    widen(4096),
                    scoped(),
                );
                let walk = walk_with_cause(|| {
                    assert!(walk_is_low("outer"));
                    READ_FAILS.with(|fails| fails.set(false));
                    let inner = walk_with_cause(|| {
                        assert!(walk_is_low("inner"));
                        assert_eq!(
                            try_remaining(),
                            Err(FloorError::Read {
                                call: "injected",
                                code: 12,
                            })
                        );
                    });
                    assert_eq!(
                        inner,
                        Err(WalkRefusal {
                            construct: "inner",
                            cause: MarginRefusal::UnknownFloor(FloorError::Read {
                                call: "injected",
                                code: 12,
                            }),
                        })
                    );
                });
                let recovered = (is_low(), try_remaining());
                (refused, walk, recovered)
            })
            .expect("spawn")
            .join()
            .expect("the thread runs");
        let (refused, walk, recovered) = outcome;
        let error = FloorError::Read {
            call: "injected",
            code: 12,
        };
        assert_eq!(
            refused,
            (
                0,
                true,
                Err(error),
                Err(MarginRefusal::UnknownFloor(error)),
                0,
                false,
                false
            )
        );
        assert_eq!(
            walk,
            Err(WalkRefusal {
                construct: "outer",
                cause: MarginRefusal::UnknownFloor(error),
            })
        );
        use thin_rust_error::ErrorValue;
        let walk = walk.unwrap_err();
        let fields = purrdf_testkit::error_capture::Capture::read(&walk);
        assert!(matches!(
            fields.field("construct"),
            ErrorValue::Code("outer")
        ));
        assert!(matches!(
            fields.child("cause").child("cause").field("code"),
            ErrorValue::Signed(12)
        ));
        assert!(!recovered.0, "a thread whose floor reads is not low");
        assert!(recovered.1.is_ok_and(|left| left > MARGIN_BYTES));
    }

    /// A thread `on_stack` starts has its floor from the request, so a failing system read
    /// does not touch it: a shallow computation is measured and runs, and a deep one is
    /// refused at the margin, exactly as when reads succeed.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn an_on_stack_thread_is_measured_while_system_reads_fail() {
        let (shallow, deep) = on_stack(512 * 1024, || {
            READ_FAILS.with(|fails| fails.set(true));
            (deeper(10, &check_margin), deeper(100, &check_margin))
        })
        .expect("spawn");
        assert_eq!(shallow, Ok(()), "40 KiB of frames leaves the margin");
        assert_eq!(
            deep,
            Err(MarginRefusal::Exhausted),
            "400 KiB eats the margin"
        );
    }

    /// The typed refusal says what was asked for and what was left.
    #[test]
    fn the_refusal_names_the_request_and_what_was_left() {
        let error = StackError::ExceedsFloor {
            requested: 2048,
            available: 1024,
        };
        assert_eq!(
            error.to_string(),
            "a 2048-byte stack was requested, but only 1024 bytes are left above the \
             running stack's floor"
        );
        assert!(std::error::Error::source(&error).is_none());
    }
}
