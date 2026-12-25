// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! [`TermValue`]'s whole-term operations over work lists, and [`TermBox`], the edge a
//! triple term owns its components through.
//!
//! A triple term nests triple terms to any depth, and every whole-term operation the
//! compiler would derive for it — `Clone`, `==`, `Debug`, the drop — and the ones
//! written by hand — `Ord`, `Hash`, the canonical bytes — would recurse once per
//! level. Each is written here as a loop over an explicit work list instead, so none
//! needs more machine stack for a deeper term.
//!
//! The drop lives on [`TermBox`], not on [`TermValue`]: a type that implements `Drop`
//! cannot be destructured by value, and `TermValue::Triple { s, p, o } => …` is how
//! every consumer takes a triple term apart. What that moves out is three `TermBox`es,
//! whose drop — or [`TermBox::into_inner`] — takes over from there.
//!
//! The same work lists are offered to every consumer that walks a term of its own
//! accord: [`TermValue::fold`] and [`TermValue::try_fold`] assemble an answer bottom-up,
//! [`TermValue::try_fold_owned`] does so while consuming the term,
//! [`TermValue::visit_terms`] visits every term in pre-order, and
//! [`TermValue::visit_blank_identities`] visits its direct and composite-embedded
//! blank nodes without erasing their scopes;
//! [`TermValue::visit_terms_pre_post`] brackets each triple term around its components,
//! so a writer can open and close it, and [`TermValue::try_write_nested`] writes a term
//! with each triple term spelled between an opening, separators and a closing. [`fold_term`] is the same bottom-up fold over the
//! ids a [`DatasetView`] resolves.
//!
//! Underneath all of them sit two walks over any nested structure whose only nesting
//! is a triple term's three components — a term value, an id a dictionary resolves, a
//! term of some other crate's model: [`try_fold_nested`] folds one bottom-up and
//! [`visit_nested`] visits one in pre-order. A caller says what it finds at one node,
//! and the walk supplies the order a recursive descent would take.

use core::cmp::Ordering;
use core::convert::Infallible;
use core::fmt;
use core::hash::{Hash, Hasher};
use core::ops::ControlFlow;

use super::dataset::TermRef;
use super::term::TermValue;
use crate::dataset_view::{DatasetView, TermGuard};
use purrdf_lex::walk::{Dismantle, Nested as NestedBox, Tok, WorkList, write_debug};

/// One boxed component of a triple term.
///
/// Reads like a `Box<TermValue>` — it dereferences to the term — and is built with
/// [`TermBox::new`] or `TermValue::into()`, and taken apart with
/// [`TermBox::into_inner`]. Its drop threads continuations through emptied child
/// slots, so dropping a term of any depth needs neither traversal allocation nor
/// additional machine stack.
pub type TermBox = NestedBox<TermValue>;

impl Dismantle for TermValue {
    fn dismantle(node: Box<Self>) {
        purrdf_lex::walk::dismantle_tree(node);
    }
}

impl purrdf_lex::walk::DismantleTree for TermValue {
    fn next_child(&mut self) -> Option<&mut NestedBox<Self>> {
        if let Self::Triple { s, p, o } = self {
            if !s.is_taken() {
                Some(s)
            } else if !p.is_taken() {
                Some(p)
            } else if !o.is_taken() {
                Some(o)
            } else {
                None
            }
        } else {
            None
        }
    }

    fn last_child(&mut self) -> Option<&mut NestedBox<Self>> {
        if let Self::Triple { s, p, o } = self {
            if o.is_taken() {
                Some(o)
            } else if p.is_taken() {
                Some(p)
            } else {
                Some(s)
            }
        } else {
            None
        }
    }
}

/// One event of [`TermValue::visit_terms_pre_post`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TermVisit<'a> {
    /// A term that is not a triple term.
    Leaf(&'a TermValue),
    /// A triple term, before its components.
    Open(&'a TermValue),
    /// The same triple term, after its components.
    Close(&'a TermValue),
}

/// A pending step of a bottom-up fold: enter a term, or assemble a triple term from
/// the three answers its components left.
#[derive(Clone, Copy)]
enum FoldStep<T> {
    Enter(T),
    Assemble(T),
}

enum CloneStep<'a> {
    Enter(&'a TermValue),
    Assemble,
}

fn bottom_up_workspace_bound<Step, Value>(nodes: usize) -> Option<usize> {
    if nodes <= 1 {
        return Some(0);
    }
    // At most two pending steps per input node. Geometric vector growth can
    // overlap an old buffer of at most P cells and a new one of at most 2P.
    // Answers retain at most N values, with the same old/new capacity overlap.
    let steps = nodes.checked_mul(6)?.checked_mul(size_of::<Step>())?;
    let answers = nodes.checked_mul(3)?.checked_mul(size_of::<Value>())?;
    steps.checked_add(answers)
}

/// Physical temporary storage bound for the existing bottom-up fold over
/// `nodes` input nodes. Payloads returned by callbacks are priced separately.
#[must_use]
pub fn fold_workspace_bound<N, T>(nodes: usize) -> Option<usize> {
    bottom_up_workspace_bound::<FoldStep<N>, T>(nodes)
}

/// The original visitor failure or a before-allocation native working-storage refusal.
#[derive(Debug)]
pub enum OwnedTermFoldError<E> {
    /// First leaf or triple callback failure.
    Visitor(E),
    /// Original checked layout, admission or allocator refusal.
    Storage(purrdf_lex::allocation::StorageError),
}

impl<E: thin_rust_error::StructuredError> thin_rust_error::StructuredError
    for OwnedTermFoldError<E>
{
    thin_rust_error::error_visit! {
        Visitor(cause) => "owned-term-fold-visitor" { "cause" => Cause(cause) },
        Storage(cause) => "owned-term-fold-storage" { "cause" => Cause(cause) },
    }
}
thin_rust_error::variant_from!(impl<E> OwnedTermFoldError<E> { Storage(purrdf_lex::allocation::StorageError) });
impl<E: fmt::Display> fmt::Display for OwnedTermFoldError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Visitor(error) => error.fmt(f),
            Self::Storage(error) => error.fmt(f),
        }
    }
}
impl<E: std::error::Error + 'static> std::error::Error for OwnedTermFoldError<E> {}

impl TermValue {
    /// Temporary work-list and value-vector allocation bound of this type's
    /// iterative clone. The cloned strings and boxes are additional payload.
    #[must_use]
    pub fn clone_workspace_bound(nodes: usize) -> Option<usize> {
        bottom_up_workspace_bound::<CloneStep<'_>, Self>(nodes)
    }
    /// Fold this term bottom-up over a work list: `leaf` answers for every term that is
    /// not a triple term, and `triple` combines a triple term's three answers — its
    /// subject, predicate and object, each folded fully in that order — into its own.
    /// The first error ends the fold and is returned.
    ///
    /// # Errors
    ///
    /// The first error `leaf` or `triple` returns.
    pub fn try_fold<T, E>(
        &self,
        leaf: impl FnMut(&Self) -> Result<T, E>,
        triple: impl FnMut(T, T, T) -> Result<T, E>,
    ) -> Result<T, E> {
        self.try_fold_storage(leaf, triple, |error| {
            panic!("resident nested fold allocation: {error}")
        })
    }

    // A single triple needs neither a traversal stack nor an answer buffer.
    fn leaf_components(&self) -> Option<[&Self; 3]> {
        let Self::Triple { s, p, o } = self else {
            return None;
        };
        let children = [&**s, &**p, &**o];
        children
            .iter()
            .all(|term| !matches!(term, Self::Triple { .. }))
            .then_some(children)
    }

    /// [`Self::try_fold`] whose traversal scratch is allocated fallibly: a
    /// refusal is returned through `storage` instead of panicking.
    pub(crate) fn try_fold_storage<T, E>(
        &self,
        mut leaf: impl FnMut(&Self) -> Result<T, E>,
        mut triple: impl FnMut(T, T, T) -> Result<T, E>,
        storage: impl FnMut(std::collections::TryReserveError) -> E,
    ) -> Result<T, E> {
        if let Some([s, p, o]) = self.leaf_components() {
            return triple(leaf(s)?, leaf(p)?, leaf(o)?);
        }
        try_fold_nested_with_storage(
            self,
            &mut (),
            |(), term| match term {
                Self::Triple { s, p, o } => Ok(Nested::Triple(&**s, &**p, &**o)),
                term => leaf(term).map(Nested::Leaf),
            },
            |(), _, s, p, o| triple(s, p, o),
            storage,
        )
    }

    /// [`Self::try_fold`] for a fold that cannot fail.
    pub fn fold<T>(
        &self,
        mut leaf: impl FnMut(&Self) -> T,
        mut triple: impl FnMut(T, T, T) -> T,
    ) -> T {
        match self.try_fold::<T, Infallible>(|term| Ok(leaf(term)), |s, p, o| Ok(triple(s, p, o))) {
            Ok(answer) => answer,
        }
    }

    /// [`Self::try_fold`], consuming the term: `leaf` receives each non-triple term by
    /// value, so its strings move into the answer rather than being copied.
    ///
    /// # Errors
    ///
    /// The first error `leaf` or `triple` returns. Whatever of the term is still
    /// unvisited is dropped over a work list.
    pub fn try_fold_owned<T, E>(
        self,
        mut leaf: impl FnMut(Self) -> Result<T, E>,
        mut triple: impl FnMut(T, T, T) -> Result<T, E>,
    ) -> Result<T, E> {
        match self.try_fold_owned_with_memory(
            |value, _| leaf(value),
            |s, p, o, _| triple(s, p, o),
            &mut purrdf_lex::allocation::Memory::new(&mut purrdf_lex::allocation::Resident),
        ) {
            Ok(value) => Ok(value),
            Err(OwnedTermFoldError::Visitor(error)) => Err(error),
            Err(OwnedTermFoldError::Storage(error)) => {
                panic!("resident owned term fold allocation: {error}")
            }
        }
    }
    /// Consume the same term bottom-up under the original native allocation
    /// owner. String/box construction belongs to the supplied leaf/triple doors.
    /// # Errors
    /// Preserves the first visitor failure or before-growth storage refusal.
    pub fn try_fold_owned_with_memory<T, E, S: purrdf_lex::allocation::Admission + ?Sized>(
        self,
        leaf: impl FnMut(Self, &mut purrdf_lex::allocation::Memory<'_, S>) -> Result<T, E>,
        triple: impl FnMut(T, T, T, &mut purrdf_lex::allocation::Memory<'_, S>) -> Result<T, E>,
        memory: &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> Result<T, OwnedTermFoldError<E>> {
        if memory.admission().progress_enabled() {
            // Heap pushes and relocations carry the caller's checkpoints.
            self.fold_owned_buffered::<0, 0, _, _, _>(leaf, triple, memory)
        } else if size_of::<T>() <= size_of::<Self>() && self.leaf_components().is_some() {
            self.fold_owned_buffered::<16, 3, _, _, _>(leaf, triple, memory)
        } else {
            self.fold_owned_buffered::<16, 0, _, _, _>(leaf, triple, memory)
        }
    }

    fn fold_owned_buffered<
        const STEPS: usize,
        const ANSWERS: usize,
        T,
        E,
        S: purrdf_lex::allocation::Admission + ?Sized,
    >(
        self,
        mut leaf: impl FnMut(Self, &mut purrdf_lex::allocation::Memory<'_, S>) -> Result<T, E>,
        mut triple: impl FnMut(T, T, T, &mut purrdf_lex::allocation::Memory<'_, S>) -> Result<T, E>,
        memory: &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> Result<T, OwnedTermFoldError<E>> {
        let Self::Triple { s, p, o } = self else {
            return leaf(self, memory).map_err(OwnedTermFoldError::Visitor);
        };
        // Keep pending children boxed until their turn. A marker joins the
        // three answers. Nested folds retain the three-slot growth sequence.
        let mut steps = WorkList::<Option<TermBox>, STEPS>::new();
        let mut answers = WorkList::<T, ANSWERS>::new();
        let result = (|| {
            if STEPS == 0 {
                // Enter the root before reserving answers or calling a visitor.
                steps.try_reserve_heap_admitted(4, memory)?;
                memory.admission_mut().checkpoint(1)?;
            }
            if ANSWERS == 0 {
                answers.try_reserve_heap_admitted(3, memory)?;
            }
            for step in [None, Some(o), Some(p), Some(s)] {
                steps.try_push_admitted(step, memory)?;
            }
            while let Some(step) = steps.pop() {
                let answer = match step {
                    Some(child) => match child.into_inner() {
                        Self::Triple { s, p, o } => {
                            for step in [None, Some(o), Some(p), Some(s)] {
                                steps.try_push_admitted(step, memory)?;
                            }
                            continue;
                        }
                        term => leaf(term, memory),
                    },
                    None => {
                        let o = answers.pop().expect("a triple's object is folded");
                        let p = answers.pop().expect("a triple's predicate is folded");
                        let s = answers.pop().expect("a triple's subject is folded");
                        triple(s, p, o, memory)
                    }
                };
                answers.try_push_admitted(answer.map_err(OwnedTermFoldError::Visitor)?, memory)?;
            }
            Ok::<_, OwnedTermFoldError<E>>(answers.pop().expect("the root is folded"))
        })();
        // Callbacks can retain their own grants. Refund both scratch buffers
        // on every exit without replacing the original failure.
        let steps = steps.release_admitted(memory);
        let answers = answers.release_admitted(memory);
        let answer = result?;
        steps.and(answers)?;
        Ok(answer)
    }

    /// Canonicalize language tags for native term identity, including inside
    /// triple terms. All other bytes remain unchanged. A term that already
    /// uses the native spelling is borrowed.
    ///
    /// # Errors
    /// Returns native storage refusal during traversal or construction.
    pub fn language_identity(
        &self,
    ) -> Result<std::borrow::Cow<'_, Self>, purrdf_lex::allocation::StorageError> {
        use purrdf_lex::allocation::{Memory, Resident, StorageError};
        use std::borrow::Cow;

        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let needs_fold = self
            .visit_terms_with_memory(
                |term, _| {
                    Ok(match term {
                        Self::Literal {
                            language: Some(tag),
                            ..
                        } if !purrdf_iri::langtag::is_identity_folded(tag) => {
                            ControlFlow::Break(())
                        }
                        _ => ControlFlow::Continue(()),
                    })
                },
                &mut memory,
            )?
            .is_break();
        if !needs_fold {
            return Ok(Cow::Borrowed(self));
        }
        // One borrowed pass builds each leaf and each triple's boxes once.
        try_fold_nested_with_memory(
            self,
            &mut (),
            |(), term, memory| match term {
                Self::Triple { s, p, o } => Ok(Nested::Triple(&**s, &**p, &**o)),
                leaf => {
                    let mut leaf = leaf
                        .try_clone()
                        .map_err(|_| StorageError::AllocationFailed)?;
                    if let Self::Literal {
                        language: Some(tag),
                        ..
                    } = &mut leaf
                        && let Cow::Owned(folded) =
                            super::term::interned_language_with_memory(tag, memory)?
                    {
                        *tag = folded;
                    }
                    Ok(Nested::Leaf(leaf))
                }
            },
            |(), _, s, p, o, memory| {
                Ok(Self::Triple {
                    s: memory.boxed(s)?.into(),
                    p: memory.boxed(p)?.into(),
                    o: memory.boxed(o)?.into(),
                })
            },
            |(), answer, _| drop(answer),
            |error, _| error,
            &mut memory,
        )
        .map(Cow::Owned)
    }

    /// Visit every term of this one in pre-order — a triple term first, then its
    /// subject, predicate and object, each with everything below it — over a work
    /// list. The first `Break` ends the visit and is returned.
    pub fn visit_terms<B>(&self, mut visit: impl FnMut(&Self) -> ControlFlow<B>) -> ControlFlow<B> {
        self.visit_terms_with_memory(
            |term, _| Ok(visit(term)),
            &mut purrdf_lex::allocation::Memory::new(&mut purrdf_lex::allocation::Resident),
        )
        .expect("resident term traversal storage")
    }

    /// Visit the same pre-order terms through the native storage home.
    ///
    /// # Errors
    /// Returns the first visitor or storage refusal.
    pub fn visit_terms_with_memory<'a, S: purrdf_lex::allocation::Admission + ?Sized, B>(
        &'a self,
        mut visit: impl FnMut(
            &'a Self,
            &mut purrdf_lex::allocation::Memory<'_, S>,
        ) -> Result<ControlFlow<B>, purrdf_lex::allocation::StorageError>,
        memory: &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> Result<ControlFlow<B>, purrdf_lex::allocation::StorageError> {
        let mut pending: WorkList<&Self, 16> = WorkList::new();
        let outcome = (|| {
            pending.try_push_admitted(self, memory)?;
            while let Some(term) = pending.pop() {
                if let ControlFlow::Break(value) = visit(term, memory)? {
                    return Ok(ControlFlow::Break(value));
                }
                if let Self::Triple { s, p, o } = term {
                    pending.try_push_admitted(&**o, memory)?;
                    pending.try_push_admitted(&**p, memory)?;
                    pending.try_push_admitted(&**s, memory)?;
                }
            }
            Ok(ControlFlow::Continue(()))
        })();
        // Release only this walk's spill, even after a visitor or push refuses.
        // Visitor-authored payloads may survive outside this call, so their
        // original grants must remain. Cleanup cannot replace the first error.
        let released = pending.release_admitted(memory);
        match outcome {
            Err(original) => Err(original),
            Ok(flow) => released.map(|()| flow),
        }
    }

    /// Visit every blank identity in this term, including triple components and
    /// nodes embedded in composite literals. Triple components arrive in subject,
    /// predicate, object order; embedded nodes arrive in lexical order. Repeated
    /// occurrences remain repeated and their [`crate::BlankScope`] is preserved.
    ///
    /// Direct labels are borrowed from the term. Composite labels are decoded by
    /// [`crate::cdt_blank::cdt_embedded_blanks`] and borrowed for the callback.
    /// The first `Break` ends the visit and is returned. Triple nesting is walked
    /// iteratively through [`Self::visit_terms`].
    pub fn visit_blank_identities<B>(
        &self,
        mut visit: impl FnMut(&str, crate::BlankScope) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        self.visit_blank_identities_with_memory(
            |label, scope, _| visit(label, scope),
            &mut purrdf_lex::allocation::Memory::new(&mut purrdf_lex::allocation::Resident),
        )
        .expect("resident blank identity traversal storage")
    }

    /// Visit the same identities with admitted work-list and composite buffers.
    ///
    /// # Errors
    /// Returns layout, admission or allocator refusal before growing storage.
    pub fn visit_blank_identities_with_memory<S: purrdf_lex::allocation::Admission + ?Sized, B>(
        &self,
        mut visit: impl FnMut(
            &str,
            crate::BlankScope,
            &mut purrdf_lex::allocation::Memory<'_, S>,
        ) -> ControlFlow<B>,
        memory: &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> Result<ControlFlow<B>, purrdf_lex::allocation::StorageError> {
        self.visit_terms_with_memory(
            |term, memory| match term {
                Self::Blank { label, scope } => Ok(visit(label, *scope, memory)),
                Self::Literal {
                    lexical_form,
                    datatype,
                    ..
                } => {
                    let blanks = crate::cdt_blank::cdt_embedded_blanks_with_memory(
                        lexical_form,
                        datatype,
                        memory,
                    )?;
                    let mut bytes = 0usize;
                    for (label, _) in &blanks {
                        bytes = bytes
                            .checked_add(label.capacity())
                            .ok_or(purrdf_lex::allocation::StorageError::SizeOverflow)?;
                    }
                    let mut stopped = None;
                    for (label, scope) in &blanks {
                        if let ControlFlow::Break(value) = visit(label, *scope, memory) {
                            stopped = Some(value);
                            break;
                        }
                    }
                    memory.release_vec(blanks)?;
                    memory.release_bytes(bytes)?;
                    Ok(stopped.map_or(ControlFlow::Continue(()), ControlFlow::Break))
                }
                Self::Iri(_) | Self::Triple { .. } => Ok(ControlFlow::Continue(())),
            },
            memory,
        )
    }

    /// Visit every term of this one in pre-order, with each triple term reported once
    /// before its components ([`TermVisit::Open`]) and once after them
    /// ([`TermVisit::Close`]), so a writer can bracket it. The first `Break` ends the
    /// visit and is returned.
    pub fn visit_terms_pre_post<B>(
        &self,
        mut visit: impl FnMut(TermVisit<'_>) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        let mut pending: WorkList<TermVisit<'_>, 16> = WorkList::with(TermVisit::Open(self));
        while let Some(event) = pending.pop() {
            match event {
                TermVisit::Open(term @ Self::Triple { s, p, o }) => {
                    visit(TermVisit::Open(term))?;
                    pending.extend([
                        TermVisit::Close(term),
                        TermVisit::Open(o),
                        TermVisit::Open(p),
                        TermVisit::Open(s),
                    ]);
                }
                TermVisit::Open(leaf) => visit(TermVisit::Leaf(leaf))?,
                event @ (TermVisit::Leaf(_) | TermVisit::Close(_)) => visit(event)?,
            }
        }
        ControlFlow::Continue(())
    }

    /// Write this term into `out` through `leaf` and `text`, spelling each triple term
    /// as `open`, its subject, `separator`, its predicate, `separator`, its object, and
    /// `close`. `leaf` writes every term that is not a triple term; `text` writes the
    /// brackets and separators. The walk is [`Self::visit_terms_pre_post`]'s work
    /// list, so the pieces arrive in the order a recursive writer would produce them,
    /// and the first error ends the write.
    ///
    /// # Errors
    ///
    /// The first error `leaf` or `text` returns.
    pub fn try_write_nested<W: ?Sized, E>(
        &self,
        out: &mut W,
        open: &str,
        separator: &str,
        close: &str,
        mut leaf: impl FnMut(&mut W, &Self) -> Result<(), E>,
        mut text: impl FnMut(&mut W, &str) -> Result<(), E>,
    ) -> Result<(), E> {
        match self.try_write_nested_with_memory(
            out,
            [open, separator, close],
            |out, term, _| leaf(out, term),
            |out, piece, _| text(out, piece),
            &mut purrdf_lex::allocation::Memory::new(&mut purrdf_lex::allocation::Resident),
        ) {
            Ok(()) => Ok(()),
            Err(OwnedTermFoldError::Visitor(error)) => Err(error),
            Err(OwnedTermFoldError::Storage(error)) => {
                panic!("resident nested term spelling: {error}")
            }
        }
    }

    /// Write the same nested term through its original native working admission.
    /// Leaf and text callbacks retain their own destination and payload owners.
    ///
    /// # Errors
    /// Preserves the first callback refusal or before-growth storage failure.
    pub fn try_write_nested_with_memory<
        W: ?Sized,
        E,
        S: purrdf_lex::allocation::Admission + ?Sized,
    >(
        &self,
        out: &mut W,
        delimiters: [&str; 3],
        mut leaf: impl FnMut(&mut W, &Self, &mut purrdf_lex::allocation::Memory<'_, S>) -> Result<(), E>,
        mut text: impl FnMut(&mut W, &str, &mut purrdf_lex::allocation::Memory<'_, S>) -> Result<(), E>,
        memory: &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> Result<(), OwnedTermFoldError<E>> {
        let [open, separator, close] = delimiters;
        enum Piece<'t, 's> {
            Term(&'t TermValue),
            Text(&'s str),
        }
        let mut pending: WorkList<Piece<'_, '_>, 16> = WorkList::new();
        let written = (|| {
            pending.try_push_admitted(Piece::Term(self), memory)?;
            while let Some(piece) = pending.pop() {
                match piece {
                    Piece::Text(piece) => {
                        text(out, piece, memory).map_err(OwnedTermFoldError::Visitor)?;
                    }
                    Piece::Term(Self::Triple { s, p, o }) => {
                        text(out, open, memory).map_err(OwnedTermFoldError::Visitor)?;
                        for piece in [
                            Piece::Text(close),
                            Piece::Term(o),
                            Piece::Text(separator),
                            Piece::Term(p),
                            Piece::Text(separator),
                            Piece::Term(s),
                        ] {
                            pending.try_push_admitted(piece, memory)?;
                        }
                    }
                    Piece::Term(term) => {
                        leaf(out, term, memory).map_err(OwnedTermFoldError::Visitor)?;
                    }
                }
            }
            Ok(())
        })();
        let released = pending.release_admitted(memory);
        match written {
            Err(original) => Err(original),
            Ok(()) => released.map_err(OwnedTermFoldError::Storage),
        }
    }
}

/// Fold the term `id` names in `view` bottom-up over a work list: `leaf` answers for
/// every term that is not a triple term, given its id and what it resolves to, and
/// `triple` combines a triple term's id and its three answers — its subject, predicate
/// and object, each resolved and folded fully in that order — into its own. The view is
/// consulted in exactly the order a recursive descent would consult it, and the first
/// error ends the fold.
///
/// # Errors
///
/// The first error `leaf` or `triple` returns.
pub fn fold_term<D: DatasetView<ReadError = Infallible> + ?Sized, T, E>(
    view: &D,
    id: D::Id,
    mut leaf: impl FnMut(D::Id, TermRef<'_, D::Id>) -> Result<T, E>,
    mut triple: impl FnMut(D::Id, T, T, T) -> Result<T, E>,
) -> Result<T, E> {
    try_fold_term(view, id, &mut leaf, &mut triple, |error| match error {})
}

/// Fallible bottom-up term fold. A term pin is released before visiting its
/// children, and the caller maps a typed read failure into its own error channel.
///
/// # Errors
/// Returns the first read, leaf or triple-combination error.
pub fn try_fold_term<D: DatasetView + ?Sized, T, E>(
    view: &D,
    id: D::Id,
    mut leaf: impl FnMut(D::Id, TermRef<'_, D::Id>) -> Result<T, E>,
    mut triple: impl FnMut(D::Id, T, T, T) -> Result<T, E>,
    mut read_error: impl FnMut(D::ReadError) -> E,
) -> Result<T, E> {
    try_fold_term_with_storage(view, id, &mut leaf, &mut triple, &mut read_error, |error| {
        panic!("resident term fold allocation: {error}")
    })
}

/// Bottom-up term fold with a separately typed fallible working-buffer failure.
///
/// # Errors
/// Returns the first backing read, callback or working-buffer allocation error.
pub fn try_fold_term_with_storage<D: DatasetView + ?Sized, T, E>(
    view: &D,
    id: D::Id,
    mut leaf: impl FnMut(D::Id, TermRef<'_, D::Id>) -> Result<T, E>,
    mut triple: impl FnMut(D::Id, T, T, T) -> Result<T, E>,
    mut read_error: impl FnMut(D::ReadError) -> E,
    storage_error: impl FnMut(std::collections::TryReserveError) -> E,
) -> Result<T, E> {
    try_fold_nested_with_storage(
        id,
        &mut (),
        |(), id| {
            let guard = view.resolve(id).map_err(&mut read_error)?;
            match guard.term() {
                TermRef::Triple { s, p, o } => Ok(Nested::Triple(s, p, o)),
                resolved => leaf(id, resolved).map(Nested::Leaf),
            }
        },
        |(), id, s, p, o| triple(id, s, p, o),
        storage_error,
    )
}

/// What a nested walk finds at one node: the answer for a node that is not a triple
/// term, or a triple term's subject, predicate and object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nested<N, T> {
    /// A node that is not a triple term, with its answer.
    Leaf(T),
    /// A triple term's subject, predicate and object, in that order.
    Triple(N, N, N),
}

/// Fold the nested structure at `root` bottom-up over a work list.
///
/// `enter` is called once per node, in the order a recursive descent would reach
/// them — a triple term before its subject, the subject's whole nesting before the
/// predicate, the predicate's before the object — and says what the node is: an
/// answer, or a triple term's three components. `triple` combines a triple term and
/// its three answers into its own once all three exist. Both receive `ctx`, so the
/// two may share one piece of mutable state such as an interner. The first error
/// ends the fold and is returned.
///
/// A node is anything `Copy` that names one term — a reference into a term value, an
/// id a dictionary resolves — so the walk serves every term model alike. A node that
/// is not a triple term allocates nothing.
///
/// # Errors
///
/// The first error `enter` or `triple` returns.
pub fn try_fold_nested<N: Copy, C: ?Sized, T, E>(
    root: N,
    ctx: &mut C,
    mut enter: impl FnMut(&mut C, N) -> Result<Nested<N, T>, E>,
    mut triple: impl FnMut(&mut C, N, T, T, T) -> Result<T, E>,
) -> Result<T, E> {
    try_fold_nested_with_storage(root, ctx, &mut enter, &mut triple, |error| {
        panic!("resident nested fold allocation: {error}")
    })
}

/// The original term-fold kernel's concrete scratch operations.
trait FoldBuffers<N, T> {
    type Error;

    fn push_step(
        &mut self,
        steps: &mut WorkList<FoldStep<N>, 32>,
        step: FoldStep<N>,
    ) -> Result<(), Self::Error>;
    fn reserve_answers(&mut self, answers: &mut Vec<T>, required: usize)
    -> Result<(), Self::Error>;
    fn push_answer(&mut self, answers: &mut Vec<T>, answer: T) -> Result<(), (Self::Error, T)>;
    fn answer_growth(
        &self,
        length: usize,
        capacity: usize,
    ) -> Result<Option<(usize, usize)>, Self::Error>;
    fn checkpoint(&mut self, units: u64) -> Result<(), Self::Error>;
    fn release_answer_bytes(&mut self, bytes: usize) -> Result<(), Self::Error>;
    fn finish(
        &mut self,
        steps: WorkList<FoldStep<N>, 32>,
        answers: Vec<T>,
    ) -> Result<(), Self::Error>;
}

struct ResidentFold;

impl<N, T> FoldBuffers<N, T> for ResidentFold {
    type Error = std::collections::TryReserveError;

    fn push_step(
        &mut self,
        steps: &mut WorkList<FoldStep<N>, 32>,
        step: FoldStep<N>,
    ) -> Result<(), Self::Error> {
        steps.try_push(step)
    }
    fn reserve_answers(
        &mut self,
        answers: &mut Vec<T>,
        required: usize,
    ) -> Result<(), Self::Error> {
        answers.try_reserve_exact(required)
    }
    fn push_answer(&mut self, answers: &mut Vec<T>, answer: T) -> Result<(), (Self::Error, T)> {
        if let Err(error) = answers.try_reserve(1) {
            return Err((error, answer));
        }
        answers.push(answer);
        Ok(())
    }
    fn answer_growth(
        &self,
        _length: usize,
        _capacity: usize,
    ) -> Result<Option<(usize, usize)>, Self::Error> {
        Ok(None)
    }
    fn checkpoint(&mut self, _units: u64) -> Result<(), Self::Error> {
        Ok(())
    }
    fn release_answer_bytes(&mut self, _bytes: usize) -> Result<(), Self::Error> {
        Ok(())
    }
    fn finish(
        &mut self,
        steps: WorkList<FoldStep<N>, 32>,
        answers: Vec<T>,
    ) -> Result<(), Self::Error> {
        drop(steps);
        drop(answers);
        Ok(())
    }
}

struct NativeFold<'memory, 'storage, S: purrdf_lex::allocation::Admission + ?Sized> {
    memory: &'memory mut purrdf_lex::allocation::Memory<'storage, S>,
}

impl<N: Copy, T, S: purrdf_lex::allocation::Admission + ?Sized> FoldBuffers<N, T>
    for NativeFold<'_, '_, S>
{
    type Error = purrdf_lex::allocation::StorageError;

    fn push_step(
        &mut self,
        steps: &mut WorkList<FoldStep<N>, 32>,
        step: FoldStep<N>,
    ) -> Result<(), Self::Error> {
        if !self.memory.admission().progress_enabled() {
            return steps.try_push_admitted(step, self.memory);
        }
        self.memory.admission_mut().checkpoint(0)?;
        if steps.insertion_layout()?.is_none() {
            self.memory.admission_mut().checkpoint(1)?;
            steps.push(step);
            return Ok(());
        }
        // A full spill uses the original native capacity law. Reserve only an
        // empty replacement, so allocation never hides a bulk relocation.
        let required = steps
            .heap_capacity()
            .checked_add(1)
            .ok_or(purrdf_lex::allocation::StorageError::SizeOverflow)?;
        let capacity = purrdf_lex::allocation::growth_capacity::<FoldStep<N>>(
            steps.heap_capacity(),
            required,
        )?;
        let mut replacement = WorkList::new();
        let result = (|| {
            replacement.try_reserve_heap_admitted(capacity, self.memory)?;
            for &pending in steps.iter() {
                self.memory.admission_mut().checkpoint(1)?;
                replacement.push(pending);
            }
            self.memory.admission_mut().checkpoint(1)?;
            replacement.push(step);
            Ok(())
        })();
        if let Err(cause) = result {
            let _ = replacement.release_admitted(self.memory);
            return Err(cause);
        }
        let original = core::mem::replace(steps, replacement);
        original.release_admitted(self.memory)
    }
    fn reserve_answers(
        &mut self,
        answers: &mut Vec<T>,
        required: usize,
    ) -> Result<(), Self::Error> {
        self.memory.reserve(answers, required)
    }
    fn push_answer(&mut self, answers: &mut Vec<T>, answer: T) -> Result<(), (Self::Error, T)> {
        if let Err(error) = self.memory.reserve_for_push(answers) {
            return Err((error, answer));
        }
        answers.push(answer);
        Ok(())
    }
    fn answer_growth(
        &self,
        length: usize,
        capacity: usize,
    ) -> Result<Option<(usize, usize)>, Self::Error> {
        if !self.memory.admission().progress_enabled() {
            return Ok(None);
        }
        let required = length
            .checked_add(1)
            .ok_or(purrdf_lex::allocation::StorageError::SizeOverflow)?;
        if required <= capacity {
            return Ok(None);
        }
        let next_capacity = purrdf_lex::allocation::growth_capacity::<T>(capacity, required)?;
        let previous = core::alloc::Layout::array::<T>(capacity)
            .map_err(|_| purrdf_lex::allocation::StorageError::SizeOverflow)?
            .size();
        Ok(Some((next_capacity, previous)))
    }
    fn checkpoint(&mut self, units: u64) -> Result<(), Self::Error> {
        if self.memory.admission().progress_enabled() {
            self.memory.admission_mut().checkpoint(units)?;
        }
        Ok(())
    }
    fn release_answer_bytes(&mut self, bytes: usize) -> Result<(), Self::Error> {
        self.memory.release_bytes(bytes)
    }
    fn finish(
        &mut self,
        steps: WorkList<FoldStep<N>, 32>,
        answers: Vec<T>,
    ) -> Result<(), Self::Error> {
        let steps = steps.release_admitted(self.memory);
        let answers = self.memory.release_vec(answers);
        steps.and(answers)
    }
}

enum FoldFailure<E, S> {
    Callback(E),
    Scratch(S),
}

/// Grow only this fold's private answer scratch. Aborting the fold permits
/// destruction of both partitions instead of rollback or replay. The old array
/// layout is recorded before ownership moves; callbacks retain their own grants.
fn push_buffered_answer<N, C: ?Sized, T, B: FoldBuffers<N, T>>(
    ctx: &mut C,
    answers: &mut Vec<T>,
    answer: T,
    buffers: &mut B,
    discard_answer: &mut impl FnMut(&mut C, T, &mut B),
) -> Result<(), (B::Error, T)> {
    let growth = match buffers.answer_growth(answers.len(), answers.capacity()) {
        Ok(growth) => growth,
        Err(cause) => return Err((cause, answer)),
    };
    if let Some((capacity, previous_bytes)) = growth {
        let mut replacement = Vec::new();
        if let Err(cause) = buffers.reserve_answers(&mut replacement, capacity) {
            let _ = buffers.finish(WorkList::new(), replacement);
            return Err((cause, answer));
        }
        let original = core::mem::take(answers);
        let mut remaining = original.into_iter();
        let transfer = (|| {
            while !remaining.as_slice().is_empty() {
                buffers.checkpoint(1)?;
                replacement.push(
                    remaining
                        .next()
                        .expect("a remaining original answer exists"),
                );
            }
            Ok(())
        })();
        // A refusal starts no more work. Dispose only values still owned by
        // the old iterator; moved answers remain in the replacement for the
        // original kernel's unconditional finalizer.
        for abandoned in remaining.by_ref() {
            discard_answer(ctx, abandoned, buffers);
        }
        drop(remaining);
        *answers = replacement;
        let refund = buffers.release_answer_bytes(previous_bytes);
        if let Err(cause) = transfer.and(refund) {
            return Err((cause, answer));
        }
    }
    if let Err(cause) = buffers.checkpoint(1) {
        return Err((cause, answer));
    }
    buffers.push_answer(answers, answer)
}

/// The sole bottom-up traversal. Scratch owners survive every early exit so
/// finalization can release their exact layouts without guessing callback ownership.
fn try_fold_nested_buffered<N: Copy, C: ?Sized, T, E, B: FoldBuffers<N, T>>(
    root: N,
    ctx: &mut C,
    mut enter: impl FnMut(&mut C, N, &mut B) -> Result<Nested<N, T>, E>,
    mut triple: impl FnMut(&mut C, N, T, T, T, &mut B) -> Result<T, E>,
    mut discard_answer: impl FnMut(&mut C, T, &mut B),
    buffers: &mut B,
) -> Result<T, FoldFailure<E, B::Error>> {
    let mut steps = WorkList::new();
    let mut answers = Vec::new();
    let result = (|| {
        let (s, p, o) = match enter(ctx, root, buffers).map_err(FoldFailure::Callback)? {
            Nested::Leaf(answer) => return Ok(answer),
            Nested::Triple(s, p, o) => (s, p, o),
        };
        steps = WorkList::with(FoldStep::Assemble(root));
        for step in [FoldStep::Enter(o), FoldStep::Enter(p), FoldStep::Enter(s)] {
            buffers
                .push_step(&mut steps, step)
                .map_err(FoldFailure::Scratch)?;
        }
        buffers
            .reserve_answers(&mut answers, 3)
            .map_err(FoldFailure::Scratch)?;
        while let Some(step) = steps.pop() {
            let answer = match step {
                FoldStep::Enter(node) => {
                    match enter(ctx, node, buffers).map_err(FoldFailure::Callback)? {
                        Nested::Leaf(answer) => answer,
                        Nested::Triple(s, p, o) => {
                            for step in [
                                FoldStep::Assemble(node),
                                FoldStep::Enter(o),
                                FoldStep::Enter(p),
                                FoldStep::Enter(s),
                            ] {
                                buffers
                                    .push_step(&mut steps, step)
                                    .map_err(FoldFailure::Scratch)?;
                            }
                            continue;
                        }
                    }
                }
                FoldStep::Assemble(node) => {
                    let o = answers.pop().expect("a triple's object is folded");
                    let p = answers.pop().expect("a triple's predicate is folded");
                    let s = answers.pop().expect("a triple's subject is folded");
                    triple(ctx, node, s, p, o, buffers).map_err(FoldFailure::Callback)?
                }
            };
            if let Err((error, answer)) = push_buffered_answer::<N, C, T, B>(
                ctx,
                &mut answers,
                answer,
                buffers,
                &mut discard_answer,
            ) {
                discard_answer(ctx, answer, buffers);
                return Err(FoldFailure::Scratch(error));
            }
        }
        Ok(answers
            .pop()
            .expect("the root's answer is the last one assembled"))
    })();
    // Retain the original backing allocation for exact scratch release.
    #[allow(clippy::iter_with_drain)]
    for answer in answers.drain(..) {
        discard_answer(ctx, answer, buffers);
    }
    let cleanup = buffers.finish(steps, answers);
    match (result, cleanup) {
        (Err(error), _) => Err(error),
        (Ok(answer), Err(error)) => {
            discard_answer(ctx, answer, buffers);
            Err(FoldFailure::Scratch(error))
        }
        (Ok(answer), Ok(())) => Ok(answer),
    }
}

fn try_fold_nested_with_storage<N: Copy, C: ?Sized, T, E>(
    root: N,
    ctx: &mut C,
    mut enter: impl FnMut(&mut C, N) -> Result<Nested<N, T>, E>,
    mut triple: impl FnMut(&mut C, N, T, T, T) -> Result<T, E>,
    mut storage_error: impl FnMut(std::collections::TryReserveError) -> E,
) -> Result<T, E> {
    try_fold_nested_buffered(
        root,
        ctx,
        |ctx, node, _| enter(ctx, node),
        |ctx, node, s, p, o, _| triple(ctx, node, s, p, o),
        |_, answer, _| drop(answer),
        &mut ResidentFold,
    )
    .map_err(|error| match error {
        FoldFailure::Callback(error) => error,
        FoldFailure::Scratch(error) => storage_error(error),
    })
}

/// Fold the original nested structure with exact native scratch admission.
///
/// Callbacks share this memory account with the work list and answer array.
/// Only those two scratch layouts are refunded automatically. Persistent callback
/// state and returned errors keep their grants. `discard_answer` owns each
/// completed answer abandoned on failure and must destroy it before refunding any
/// payload it owns. It must not poll work or replace the original error. A failing
/// `enter` owns its partial locals; a failing `triple` owns its three moved inputs.
/// The storage error factory runs once, after scratch cleanup, so its admitted
/// error payload survives. A successful root stays owned until cleanup succeeds.
///
/// # Errors
/// Returns the first callback or physical failure. A cleanup refusal is returned
/// only if traversal succeeded. Native progress controls check each scratch
/// relocation before moving or copying its next element. Callback payload work
/// remains the responsibility of the original factories.
pub fn try_fold_nested_with_memory<
    N: Copy,
    C: ?Sized,
    T,
    E,
    S: purrdf_lex::allocation::Admission + ?Sized,
>(
    root: N,
    ctx: &mut C,
    mut enter: impl FnMut(
        &mut C,
        N,
        &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> Result<Nested<N, T>, E>,
    mut triple: impl FnMut(
        &mut C,
        N,
        T,
        T,
        T,
        &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> Result<T, E>,
    mut discard_answer: impl FnMut(&mut C, T, &mut purrdf_lex::allocation::Memory<'_, S>),
    mut storage_error: impl FnMut(
        purrdf_lex::allocation::StorageError,
        &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> E,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> Result<T, E> {
    try_fold_nested_buffered(
        root,
        ctx,
        |ctx, node, buffers: &mut NativeFold<'_, '_, S>| enter(ctx, node, buffers.memory),
        |ctx, node, s, p, o, buffers| triple(ctx, node, s, p, o, buffers.memory),
        |ctx, answer, buffers| discard_answer(ctx, answer, buffers.memory),
        &mut NativeFold { memory },
    )
    .map_err(|error| match error {
        FoldFailure::Callback(error) => error,
        FoldFailure::Scratch(error) => storage_error(error, memory),
    })
}

/// Fold a DatasetView's original typed term under native scratch admission.
///
/// Answer disposal and callback payload ownership follow
/// [`try_fold_nested_with_memory`]. The read-error callback retains its original
/// typed result; scratch cleanup never refunds its payload.
///
/// # Errors
/// Returns the first backing read, callback or physical failure; no whole-view
/// maximum or dictionary census is needed to copy a supported term.
#[expect(
    clippy::too_many_arguments,
    reason = "Five typed callbacks keep leaf, triple, read, disposal and storage roles distinct alongside the view, term and original memory account."
)]
pub fn try_fold_term_with_memory<
    D: DatasetView + ?Sized,
    T,
    E,
    S: purrdf_lex::allocation::Admission + ?Sized,
>(
    view: &D,
    id: D::Id,
    leaf: impl FnMut(
        D::Id,
        TermRef<'_, D::Id>,
        &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> Result<T, E>,
    triple: impl FnMut(D::Id, T, T, T, &mut purrdf_lex::allocation::Memory<'_, S>) -> Result<T, E>,
    read_error: impl FnMut(D::ReadError) -> E,
    discard_answer: impl FnMut(T, &mut purrdf_lex::allocation::Memory<'_, S>),
    storage_error: impl FnMut(
        purrdf_lex::allocation::StorageError,
        &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> E,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> Result<T, E> {
    try_fold_term_with_memory_inner(
        (view, false),
        id,
        leaf,
        triple,
        read_error,
        discard_answer,
        storage_error,
        memory,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "Five typed callbacks keep leaf, triple, read, disposal and storage roles distinct alongside the view, term and original memory account."
)]
pub(crate) fn try_fold_term_with_memory_inner<
    D: DatasetView + ?Sized,
    T,
    E,
    S: purrdf_lex::allocation::Admission + ?Sized,
>(
    source: (&D, bool),
    id: D::Id,
    mut leaf: impl FnMut(
        D::Id,
        TermRef<'_, D::Id>,
        &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> Result<T, E>,
    mut triple: impl FnMut(D::Id, T, T, T, &mut purrdf_lex::allocation::Memory<'_, S>) -> Result<T, E>,
    mut read_error: impl FnMut(D::ReadError) -> E,
    discard_answer: impl FnMut(T, &mut purrdf_lex::allocation::Memory<'_, S>),
    storage_error: impl FnMut(
        purrdf_lex::allocation::StorageError,
        &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> E,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> Result<T, E> {
    let (view, check_ready) = source;
    let storage_error = core::cell::RefCell::new(storage_error);
    let discard_answer = core::cell::RefCell::new(discard_answer);
    try_fold_nested_with_memory(
        id,
        &mut (),
        |(), id, memory| {
            if check_ready && let Some(cause) = view.read_error() {
                return Err(read_error(cause));
            }
            memory
                .admission_mut()
                .checkpoint(1)
                .map_err(|cause| (storage_error.borrow_mut())(cause, memory))?;
            let guard = view.resolve(id).map_err(&mut read_error)?;
            let term = guard.term();
            if check_ready && let Some(cause) = view.read_error() {
                return Err(read_error(cause));
            }
            let result = match term {
                TermRef::Triple { s, p, o } => Ok(Nested::Triple(s, p, o)),
                resolved => leaf(id, resolved, memory).map(Nested::Leaf),
            };
            drop(guard);
            if check_ready
                && result.is_ok()
                && let Some(cause) = view.read_error()
            {
                if let Ok(Nested::Leaf(answer)) = result {
                    (discard_answer.borrow_mut())(answer, memory);
                }
                return Err(read_error(cause));
            }
            result
        },
        |(), id, s, p, o, memory| triple(id, s, p, o, memory),
        |(), answer, memory| (discard_answer.borrow_mut())(answer, memory),
        |cause, memory| (storage_error.borrow_mut())(cause, memory),
        memory,
    )
}

/// Visit the nested structure at `root` in pre-order over a work list: a triple term
/// first, then its subject with everything below it, then its predicate, then its
/// object.
///
/// `visit` is called once per node and answers `Continue(Some([s, p, o]))` for a
/// triple term whose components the walk should descend into, or `Continue(None)` for
/// a node with nothing below it. The first `Break` ends the visit and is returned.
pub fn visit_nested<N: Copy, B>(
    root: N,
    mut visit: impl FnMut(N) -> ControlFlow<B, Option<[N; 3]>>,
) -> ControlFlow<B> {
    let Some([s, p, o]) = visit(root)? else {
        return ControlFlow::Continue(());
    };
    let mut pending: WorkList<N, 16> = WorkList::with(o);
    pending.extend([p, s]);
    while let Some(node) = pending.pop() {
        if let Some([s, p, o]) = visit(node)? {
            pending.extend([o, p, s]);
        }
    }
    ControlFlow::Continue(())
}

impl Clone for TermValue {
    /// A copy, built bottom-up over a work list.
    fn clone(&self) -> Self {
        self.try_clone().expect("resident term clone allocation")
    }
}

impl TermValue {
    /// Copy this term through the native iterative clone using fallible storage.
    /// Callers admit its payload and `clone_workspace_bound` before invocation.
    ///
    /// # Errors
    /// Returns the first actual string, box or traversal allocation refusal.
    pub fn try_clone(&self) -> Result<Self, std::collections::TryReserveError> {
        fn assemble(
            s: TermValue,
            p: TermValue,
            o: TermValue,
        ) -> Result<TermValue, std::collections::TryReserveError> {
            Ok(TermValue::Triple {
                s: crate::small::try_boxed(s)?.into(),
                p: crate::small::try_boxed(p)?.into(),
                o: crate::small::try_boxed(o)?.into(),
            })
        }
        use CloneStep as Step;
        let Self::Triple { .. } = self else {
            return shallow_clone(self, try_owned_text);
        };
        if let Some([s, p, o]) = self.leaf_components() {
            return assemble(
                shallow_clone(s, try_owned_text)?,
                shallow_clone(p, try_owned_text)?,
                shallow_clone(o, try_owned_text)?,
            );
        }
        let mut stack: WorkList<Step<'_>, 32> = WorkList::with(Step::Enter(self));
        let mut copies: Vec<Self> = Vec::new();
        copies.try_reserve_exact(3)?;
        while let Some(step) = stack.pop() {
            match step {
                Step::Enter(Self::Triple { s, p, o }) => {
                    for step in [
                        Step::Assemble,
                        Step::Enter(o),
                        Step::Enter(p),
                        Step::Enter(s),
                    ] {
                        stack.try_push(step)?;
                    }
                }
                Step::Enter(leaf) => {
                    copies.try_reserve(1)?;
                    copies.push(shallow_clone(leaf, try_owned_text)?);
                }
                Step::Assemble => {
                    let o = copies.pop().expect("a triple's object is copied");
                    let p = copies.pop().expect("a triple's predicate is copied");
                    let s = copies.pop().expect("a triple's subject is copied");
                    copies.try_reserve(1)?;
                    copies.push(assemble(s, p, o)?);
                }
            }
        }
        Ok(copies
            .pop()
            .expect("the root's copy is the last one assembled"))
    }

    /// Copy original term fields through the shared admitted traversal.
    /// The result remains enclosed by this memory account until destruction
    /// or publication with its original owner. The resident clone and this
    /// adapter share one leaf copier; no spelling is rendered or reparsed.
    ///
    /// # Errors
    /// Returns the first original visitor, allocation or accounting refusal. Partial
    /// terms die before this closed copier refunds their original payload charge.
    pub fn try_clone_with_memory<E, S: purrdf_lex::allocation::Admission + ?Sized>(
        &self,
        memory: &mut purrdf_lex::allocation::Memory<'_, S>,
        mut before: impl FnMut(&Self) -> Result<(), E>,
    ) -> Result<Self, OwnedTermFoldError<E>> {
        let baseline = memory.admitted_bytes();
        let result = try_fold_nested_with_memory(
            self,
            &mut before,
            |before, term, memory| {
                before(term).map_err(OwnedTermFoldError::Visitor)?;
                memory
                    .admission_mut()
                    .checkpoint(1)
                    .map_err(OwnedTermFoldError::Storage)?;
                match term {
                    Self::Triple { s, p, o } => Ok(Nested::Triple(&**s, &**p, &**o)),
                    leaf => shallow_clone(leaf, |source| memory.string_with_progress(source))
                        .map(Nested::Leaf)
                        .map_err(OwnedTermFoldError::Storage),
                }
            },
            |_, _, s, p, o, memory| {
                Ok(Self::Triple {
                    s: memory.boxed(s).map_err(OwnedTermFoldError::Storage)?.into(),
                    p: memory.boxed(p).map_err(OwnedTermFoldError::Storage)?.into(),
                    o: memory.boxed(o).map_err(OwnedTermFoldError::Storage)?.into(),
                })
            },
            |_, answer, _| drop(answer),
            |error, _| OwnedTermFoldError::Storage(error),
            memory,
        );
        if result.is_err() {
            // Only this closed copier admits payload here. Its partial values and
            // exact scratch owners have died; visitor errors never receive Memory.
            if let Some(bytes) = memory.admitted_bytes().checked_sub(baseline) {
                let _ = memory.release_bytes(bytes);
            }
        }
        result
    }

    /// Destroy a term produced under this Memory before refunding its original
    /// string and child-box layouts. This is a destruction adapter, never an
    /// admission certificate for a resident term. Intrinsic separate owners
    /// must instead be destroyed with their own ownership-carrying carrier.
    ///
    /// # Errors
    /// Preserves checked layout, traversal or original refund refusal. Failed
    /// census returns `(Some(self), cause)`, retaining the original payload and its
    /// grant. A refund refusal after destruction returns `(None, cause)`.
    pub fn release_with_memory<S: purrdf_lex::allocation::Admission + ?Sized>(
        self,
        memory: &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> Result<(), (Option<Self>, purrdf_lex::allocation::StorageError)> {
        use purrdf_lex::allocation::StorageError;
        let bytes = try_fold_nested_with_memory(
            &self,
            &mut (),
            |(), value, _| {
                let bytes = match value {
                    Self::Triple { s, p, o } => return Ok(Nested::Triple(&**s, &**p, &**o)),
                    Self::Iri(text) => text.capacity(),
                    Self::Blank { label, .. } => label.capacity(),
                    Self::Literal {
                        lexical_form,
                        datatype,
                        language,
                        ..
                    } => lexical_form
                        .capacity()
                        .checked_add(datatype.capacity())
                        .and_then(|bytes| {
                            bytes.checked_add(language.as_ref().map_or(0, String::capacity))
                        })
                        .ok_or(StorageError::SizeOverflow)?,
                };
                Ok(Nested::Leaf(bytes))
            },
            |(), _, s: usize, p, o, _| {
                s.checked_add(p)
                    .and_then(|bytes| bytes.checked_add(o))
                    .and_then(|bytes| bytes.checked_add(size_of::<Self>().checked_mul(3)?))
                    .ok_or(StorageError::SizeOverflow)
            },
            |(), _, _| {},
            |error, _| error,
            memory,
        );
        let bytes = match bytes {
            Ok(bytes) => bytes,
            Err(error) => return Err((Some(self), error)),
        };
        drop(self);
        memory.release_bytes(bytes).map_err(|error| (None, error))
    }
}

/// A copy of a term that is not a triple term.
pub(crate) fn try_owned_text(source: &str) -> Result<String, std::collections::TryReserveError> {
    let mut copy = String::new();
    copy.try_reserve_exact(source.len())?;
    copy.push_str(source);
    Ok(copy)
}

fn shallow_clone<E>(
    term: &TermValue,
    mut text: impl FnMut(&str) -> Result<String, E>,
) -> Result<TermValue, E> {
    Ok(match term {
        TermValue::Iri(iri) => TermValue::Iri(text(iri)?),
        TermValue::Blank { label, scope } => TermValue::Blank {
            label: text(label)?,
            scope: *scope,
        },
        TermValue::Literal {
            lexical_form,
            datatype,
            language,
            direction,
        } => TermValue::Literal {
            lexical_form: text(lexical_form)?,
            datatype: text(datatype)?,
            language: language.as_deref().map(&mut text).transpose()?,
            direction: *direction,
        },
        TermValue::Triple { .. } => unreachable!("a triple term is copied over the work list"),
    })
}

/// Compare `a` and `b` in pre-order, component by component: the first pair of nodes
/// `shallow` does not call equal decides; a triple's components are compared after
/// the triple itself, subject first.
fn try_compare_pairs(
    a: &TermValue,
    b: &TermValue,
    shallow: impl Fn(&TermValue, &TermValue) -> Ordering,
) -> Result<Ordering, std::collections::TryReserveError> {
    compare_pairs_with(a, b, |a, b| Ok(shallow(a, b)), WorkList::try_push)
}

fn compare_pairs_with<'a, E>(
    a: &'a TermValue,
    b: &'a TermValue,
    mut shallow: impl FnMut(&TermValue, &TermValue) -> Result<Ordering, E>,
    mut push: impl FnMut(
        &mut WorkList<(&'a TermValue, &'a TermValue), 16>,
        (&'a TermValue, &'a TermValue),
    ) -> Result<(), E>,
) -> Result<Ordering, E> {
    if !matches!(a, TermValue::Triple { .. }) || !matches!(b, TermValue::Triple { .. }) {
        return shallow(a, b);
    }
    let mut pending: WorkList<(&TermValue, &TermValue), 16> = WorkList::with((a, b));
    while let Some((a, b)) = pending.pop() {
        match shallow(a, b)? {
            Ordering::Equal => {}
            decided => return Ok(decided),
        }
        if let (
            TermValue::Triple {
                s: sa,
                p: pa,
                o: oa,
            },
            TermValue::Triple {
                s: sb,
                p: pb,
                o: ob,
            },
        ) = (a, b)
        {
            for pair in [(&**oa, &**ob), (&**pa, &**pb), (&**sa, &**sb)] {
                push(&mut pending, pair)?;
            }
        }
    }
    Ok(Ordering::Equal)
}

impl TermValue {
    /// Checked native comparison work-list peak for at most `nodes` paired nodes.
    #[must_use]
    pub fn comparison_workspace_bound(nodes: usize) -> Option<usize> {
        if nodes <= 1 {
            return Some(0);
        }
        nodes
            .checked_mul(6)?
            .checked_mul(size_of::<(&Self, &Self)>())
    }

    /// RDF term identity through the fallible native comparison home.
    ///
    /// # Errors
    /// Returns an actual traversal allocation refusal.
    pub fn try_eq(&self, other: &Self) -> Result<bool, std::collections::TryReserveError> {
        try_compare_pairs(self, other, |a, b| {
            if shallow_eq(a, b) {
                Ordering::Equal
            } else {
                Ordering::Less
            }
        })
        .map(|order| order == Ordering::Equal)
    }
}

/// The variant and the leaf fields of two terms, not their components: equal when
/// they are the same variant with the same leaves.
fn shallow_eq(a: &TermValue, b: &TermValue) -> bool {
    match (a, b) {
        (TermValue::Iri(a), TermValue::Iri(b)) => a == b,
        (
            TermValue::Blank {
                label: la,
                scope: sa,
            },
            TermValue::Blank {
                label: lb,
                scope: sb,
            },
        ) => la == lb && sa == sb,
        (
            TermValue::Literal {
                lexical_form: la,
                datatype: da,
                language: ga,
                direction: ra,
            },
            TermValue::Literal {
                lexical_form: lb,
                datatype: db,
                language: gb,
                direction: rb,
            },
        ) => la == lb && da == db && ga == gb && ra == rb,
        (TermValue::Triple { .. }, TermValue::Triple { .. }) => true,
        _ => false,
    }
}

impl PartialEq for TermValue {
    /// The same variant, then the same fields — components included — as
    /// `#[derive(PartialEq)]` compares, over a work list.
    fn eq(&self, other: &Self) -> bool {
        self.try_eq(other)
            .expect("resident term equality allocation")
    }
}

impl Eq for TermValue {}

// A TOTAL, dataset-independent order over `TermValue` — the canonical order in which
// `PagedDataset::compact` re-interns the live terms, so the renumbered
// `GlobalTermId` assignment is a pure function of the live term-VALUE set (never of
// ingest order, page order, or the old numbering). Cross-kind order follows
// [`ShallowTermKey`](crate::ShallowTermKey) (the serializer's IRI < Literal < Blank
// < Triple); within a kind the components compare in the same (datatype, language,
// lexical) precedence the renderer's `ObjKey` uses, with `direction` as a final
// tiebreak so two literals differing ONLY in base direction (distinct values) still
// order deterministically. A triple term compares subject, then predicate, then
// object, each by this same order — walked over a work list.
impl Ord for TermValue {
    fn cmp(&self, other: &Self) -> Ordering {
        self.try_cmp(other)
            .expect("resident term comparison allocation")
    }
}

impl TermValue {
    /// Total RDF term order through the fallible native comparison home.
    ///
    /// # Errors
    /// Returns an actual traversal allocation refusal.
    pub fn try_cmp(&self, other: &Self) -> Result<Ordering, std::collections::TryReserveError> {
        try_compare_pairs(self, other, compare_shallow)
    }

    /// Compare total RDF order through the same native walk, admitting each
    /// actual work-list replacement before it is allocated.
    ///
    /// # Errors
    /// Preserves the first layout, admission or allocator refusal. Temporary
    /// traversal storage is destroyed before its original account is released.
    pub fn try_cmp_with_memory<S: purrdf_lex::allocation::Admission + ?Sized>(
        &self,
        other: &Self,
        memory: &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> Result<Ordering, purrdf_lex::allocation::StorageError> {
        let baseline = memory.admitted_bytes();
        let result = memory.scope(|memory| {
            compare_pairs_with(
                self,
                other,
                |a, b| Ok(compare_shallow(a, b)),
                |pending, pair| pending.try_push_admitted(pair, memory),
            )
        })?;
        memory.release_bytes(memory.admitted_bytes() - baseline)?;
        Ok(result)
    }

    /// Compare the same native RDF order with original storage and progress control.
    ///
    /// Each paired node admits its kind/field step, then only bounded text extents
    /// actually compared before a decision. Nested pairs use the same traversal as
    /// [`Self::try_cmp_with_memory`]; no resident comparison workspace is created.
    ///
    /// # Errors
    /// Preserves physical refusal in `Native` and the unchanged callback failure
    /// in `Control`. Temporary traversal buffers die before their grant is refunded.
    ///
    /// ```
    /// use purrdf_core::TermValue;
    /// use purrdf_lex::{allocation::{Memory, Resident}, control::ControlledError};
    /// let mut resident = Resident;
    /// let mut memory = Memory::new(&mut resident);
    /// let result = TermValue::iri("urn:a").try_cmp_with_control(
    ///     &TermValue::iri("urn:b"), &mut memory, &mut |_| Err(7_u32));
    /// assert!(matches!(result, Err(ControlledError::Control(7))));
    /// ```
    pub fn try_cmp_with_control<S: purrdf_lex::allocation::Admission + ?Sized, E>(
        &self,
        other: &Self,
        memory: &mut purrdf_lex::allocation::Memory<'_, S>,
        progress: &mut impl FnMut(u64) -> Result<(), E>,
    ) -> Result<
        Ordering,
        purrdf_lex::control::ControlledError<purrdf_lex::allocation::StorageError, E>,
    > {
        use purrdf_lex::control::ControlledError;
        progress(0).map_err(ControlledError::Control)?;
        let baseline = memory.admitted_bytes();
        let result = memory.try_scope(|memory| {
            compare_pairs_with(
                self,
                other,
                |a, b| {
                    progress(1).map_err(ControlledError::Control)?;
                    compare_shallow_with(a, b, |a, b| {
                        purrdf_lex::control::compare_bytes(a.as_bytes(), b.as_bytes(), progress)
                            .map_err(ControlledError::Control)
                    })
                },
                |pending, pair| {
                    pending
                        .try_push_admitted(pair, memory)
                        .map_err(ControlledError::Native)
                },
            )
        })?;
        memory
            .release_bytes(memory.admitted_bytes() - baseline)
            .map_err(ControlledError::Native)?;
        Ok(result)
    }
}

fn compare_shallow(a: &TermValue, b: &TermValue) -> Ordering {
    match compare_shallow_with(a, b, |a, b| Ok::<_, Infallible>(a.cmp(b))) {
        Ok(order) => order,
        Err(never) => match never {},
    }
}

/// One native field-order authority. Controlled consumers replace only the
/// text comparator; kind tags and fields keep their original short circuit.
fn compare_shallow_with<E>(
    a: &TermValue,
    b: &TermValue,
    text: impl FnMut(&str, &str) -> Result<Ordering, E>,
) -> Result<Ordering, E> {
    crate::ShallowTermKey::from(a).try_cmp_with(&crate::ShallowTermKey::from(b), text)
}

impl PartialOrd for TermValue {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

// `Hash` is hand-written (not derived) with **explicit** discriminant tags so it is
// robust against compiler-dependent enum-discriminant hashing AND matches the
// allocation-free `RdfDataset::hash_term` (which hashes the interned representation
// directly) byte-for-byte. The two MUST stay in sync — the
// `term_id_by_value` round-trip tests fail if they diverge. `String`/`Box<str>`/
// `&str` all hash via `str`, so the by-value datatype here matches the resolved IRI
// string there.
//
// `Hash` is the second of THREE hand-written encodings of this type — [`Ord`] above,
// this `Hash`, and [`TermValue::canonical_bytes`]. All three enumerate the variants
// and their fields by hand, and all three MUST stay in sync with the enum definition:
// adding a variant or a field means visiting every one of them. `Hash` and
// `canonical_bytes` additionally share ONE discriminant numbering (`Iri` = 0, `Blank` =
// 1, `Literal` = 2, `Triple` = 3) so there is never a second, conflicting tag space to
// reconcile. (Note this numbering is deliberately NOT
// [`ShallowTermKey`](crate::ShallowTermKey), which encodes the serializer's
// cross-kind SORT order and is a different question.)
//
// A triple term feeds its tag and then its subject, predicate and object in turn —
// the pre-order sequence, fed from a work list.
impl Hash for TermValue {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.try_hash(state).expect("resident term hash allocation");
    }
}

impl TermValue {
    /// Checked work-list peak of hashing an owned term with `nodes` nodes.
    #[must_use]
    pub fn hash_workspace_bound(nodes: usize) -> Option<usize> {
        if nodes <= 1 {
            return Some(0);
        }
        std::alloc::Layout::array::<&Self>(nodes.checked_mul(6)?)
            .ok()
            .map(|layout| layout.size())
    }

    /// Hash through the native RDF identity encoding with fallible traversal storage.
    ///
    /// # Errors
    /// Returns an actual work-list allocation refusal.
    pub fn try_hash<H: Hasher>(
        &self,
        state: &mut H,
    ) -> Result<(), std::collections::TryReserveError> {
        self.hash_with(state, WorkList::try_push)
    }

    /// Hash through the same RDF identity encoding with admitted traversal scratch.
    ///
    /// # Errors
    /// Refuses before work-list growth and releases scratch after the walk ends.
    pub fn try_hash_with_memory<H: Hasher, S: purrdf_lex::allocation::Admission + ?Sized>(
        &self,
        state: &mut H,
        memory: &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> Result<(), purrdf_lex::allocation::StorageError> {
        let baseline = memory.admitted_bytes();
        memory.scope(|memory| {
            self.hash_with(state, |pending, term| {
                pending.try_push_admitted(term, memory)
            })
        })?;
        memory.release_bytes(memory.admitted_bytes() - baseline)
    }

    fn hash_with<'a, H: Hasher, E>(
        &'a self,
        state: &mut H,
        mut push: impl FnMut(&mut WorkList<&'a Self, 16>, &'a Self) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut pending: WorkList<&Self, 16> = WorkList::with(self);
        while let Some(term) = pending.pop() {
            match term {
                Self::Iri(iri) => {
                    0u8.hash(state);
                    iri.hash(state);
                }
                Self::Blank { label, scope } => {
                    1u8.hash(state);
                    label.hash(state);
                    scope.hash(state);
                }
                Self::Literal {
                    lexical_form,
                    datatype,
                    language,
                    direction,
                } => {
                    2u8.hash(state);
                    lexical_form.hash(state);
                    datatype.hash(state);
                    language.hash(state);
                    direction.hash(state);
                }
                Self::Triple { s, p, o } => {
                    3u8.hash(state);
                    push(&mut pending, o)?;
                    push(&mut pending, p)?;
                    push(&mut pending, s)?;
                }
            }
        }
        Ok(())
    }
}

/// One token of a term value's `Debug` script.
type ValueTok<'a> = Tok<&'a TermValue, &'a dyn fmt::Debug>;

/// Append the script `#[derive(Debug)]` prints for `value` to `out`, a triple
/// term's components as [`Tok::Node`]s.
fn debug_script<'a>(value: &'a TermValue, out: &mut WorkList<ValueTok<'a>, 32>) {
    let result: Result<(), Infallible> = debug_script_tokens(value, &mut |token| {
        out.push(token);
        Ok(())
    });
    match result {
        Ok(()) => {}
        Err(error) => match error {},
    }
}
fn debug_script_with_memory<'a, S: purrdf_lex::allocation::Admission + ?Sized>(
    value: &'a TermValue,
    out: &mut WorkList<ValueTok<'a>, 32>,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> Result<(), purrdf_lex::allocation::StorageError> {
    debug_script_tokens(value, &mut |token| out.try_push_admitted(token, memory))
}
fn debug_script_tokens<'a, E>(
    value: &'a TermValue,
    append: &mut impl FnMut(ValueTok<'a>) -> Result<(), E>,
) -> Result<(), E> {
    match value {
        TermValue::Iri(iri) => {
            for token in [
                Tok::Tuple("Iri"),
                Tok::Leaf(iri as &dyn fmt::Debug),
                Tok::EndTuple,
            ] {
                append(token)?;
            }
        }
        TermValue::Blank { label, scope } => {
            for token in [
                Tok::Struct("Blank"),
                Tok::Field("label"),
                Tok::Leaf(label as &dyn fmt::Debug),
                Tok::Field("scope"),
                Tok::Leaf(scope),
                Tok::EndStruct,
            ] {
                append(token)?;
            }
        }
        TermValue::Literal {
            lexical_form,
            datatype,
            language,
            direction,
        } => {
            for token in [
                Tok::Struct("Literal"),
                Tok::Field("lexical_form"),
                Tok::Leaf(lexical_form as &dyn fmt::Debug),
                Tok::Field("datatype"),
                Tok::Leaf(datatype),
                Tok::Field("language"),
                Tok::Leaf(language),
                Tok::Field("direction"),
                Tok::Leaf(direction),
                Tok::EndStruct,
            ] {
                append(token)?;
            }
        }
        TermValue::Triple { s, p, o } => {
            for token in [
                Tok::Struct("Triple"),
                Tok::Field("s"),
                Tok::Node(&**s),
                Tok::Field("p"),
                Tok::Node(&**p),
                Tok::Field("o"),
                Tok::Node(&**o),
                Tok::EndStruct,
            ] {
                append(token)?;
            }
        }
    }
    Ok(())
}

impl TermValue {
    /// The same Debug script with original native work-list admission.
    ///
    /// # Errors
    /// Returns output formatting or physical storage refusal.
    pub fn write_debug_with_memory<S: purrdf_lex::allocation::Admission + ?Sized>(
        &self,
        f: &mut fmt::Formatter<'_>,
        memory: &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> Result<(), purrdf_lex::walk::DebugWriteError> {
        purrdf_lex::walk::write_debug_with_memory(f, self, debug_script_with_memory, memory)
    }
}

impl fmt::Debug for TermValue {
    /// `{:?}` / `{:#?}` exactly as `#[derive(Debug)]` writes them, over a work list.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_debug(f, self, debug_script)
    }
}

#[cfg(test)]
mod tests {
    use core::cmp::Ordering;
    use core::convert::Infallible;
    use core::fmt::Write as _;
    use core::hash::{Hash, Hasher};
    use core::ops::ControlFlow;

    use purrdf_testkit::prop::prelude::*;

    use super::{TermBox, TermValue, TermVisit};
    use crate::RdfTextDirection;
    use crate::ir::term::BlankScope;

    #[test]
    fn admitted_clone_preserves_nested_terms_and_releases_only_its_original_layouts() {
        use purrdf_lex::allocation::{Admission, Memory, StorageError};
        use std::cell::Cell;

        struct Grant<'a> {
            live: usize,
            refuse_growth: &'a Cell<bool>,
        }
        impl Admission for Grant<'_> {
            fn resize(&mut self, next: usize) -> Result<(), StorageError> {
                if next > self.live && self.refuse_growth.replace(false) {
                    return Err(StorageError::AdmissionFailed);
                }
                self.live = next;
                Ok(())
            }
        }

        let mut term = TermValue::Triple {
            s: TermBox::new(TermValue::Blank {
                label: "original-blank".to_owned(),
                scope: BlankScope(u32::MAX),
            }),
            p: TermBox::new(TermValue::iri("https://example.org/predicate")),
            o: TermBox::new(TermValue::Literal {
                lexical_form: "original 原文".to_owned(),
                datatype: "https://example.org/datatype".to_owned(),
                language: Some("zh-Hant".to_owned()),
                direction: Some(RdfTextDirection::Rtl),
            }),
        };
        for _ in 0..256 {
            term = TermValue::Triple {
                s: TermBox::new(term),
                p: TermBox::new(TermValue::iri("predicate")),
                o: TermBox::new(TermValue::iri("object")),
            };
        }
        let resident_copy = term.try_clone().unwrap();
        let refuse_growth = Cell::new(false);
        let mut admission = Grant {
            live: 0,
            refuse_growth: &refuse_growth,
        };
        let mut memory = Memory::new(&mut admission);
        let parent = memory.string("original parent").unwrap();
        let baseline = memory.admitted_bytes();
        let mut visited = 0;
        let copied = term
            .try_clone_with_memory(&mut memory, |_| {
                visited += 1;
                Ok::<_, &'static str>(())
            })
            .unwrap();
        assert_eq!(visited, 772);
        assert_eq!(copied, term);
        assert_eq!(copied, resident_copy);
        drop((term, resident_copy));
        let owned_baseline = memory.admitted_bytes();
        refuse_growth.set(true);
        let (copied, cause) = copied.release_with_memory(&mut memory).unwrap_err();
        assert_eq!(cause, StorageError::AdmissionFailed);
        let copied = copied.expect("failed census returns the original admitted owner");
        assert_eq!(memory.admitted_bytes(), owned_baseline);
        copied.release_with_memory(&mut memory).unwrap();
        assert_eq!(memory.admitted_bytes(), baseline);
        memory.release_string(parent).unwrap();
        assert_eq!(memory.admitted_bytes(), 0);
    }

    #[test]
    fn controlled_term_order_retains_native_precedence_and_stops_inside_nested_pairs() {
        use purrdf_lex::{
            allocation::{Memory, Resident},
            control::ControlledError,
        };
        #[derive(Debug, PartialEq, Eq)]
        struct Stop(u8);
        let mut nested = TermValue::typed_literal("original", "urn:datatype");
        for _ in 0..64 {
            nested = TermValue::Triple {
                s: TermBox::new(nested),
                p: TermBox::new(TermValue::iri("urn:predicate")),
                o: TermBox::new(TermValue::iri("urn:object")),
            };
        }
        let neighbor = nested.clone();
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let parent = memory.string("prior caller allocation").unwrap();
        let baseline = memory.admitted_bytes();
        let mut total = 0_u64;
        let compared = nested
            .try_cmp_with_control(&neighbor, &mut memory, &mut |units| {
                total += units;
                Ok::<(), Stop>(())
            })
            .unwrap();
        assert_eq!(compared, nested.cmp(&neighbor));
        assert!(
            total > 64 * 3,
            "actual leaf text extents contribute to comparison work"
        );
        assert_eq!(memory.admitted_bytes(), baseline);
        let mut calls = 0;
        let stopped = nested.try_cmp_with_control(&neighbor, &mut memory, &mut |_| {
            calls += 1;
            if calls == 21 { Err(Stop(53)) } else { Ok(()) }
        });
        assert!(matches!(stopped, Err(ControlledError::Control(Stop(53)))));
        assert_eq!(memory.admitted_bytes(), baseline);
        let iri = TermValue::iri("urn:z");
        let literal = TermValue::typed_literal("z", "urn:a");
        let blank = TermValue::Blank {
            label: "a".to_owned(),
            scope: BlankScope(3),
        };
        for (a, b) in [
            (&iri, &literal),
            (&literal, &blank),
            (&blank, &nested),
            (&literal, &iri),
        ] {
            assert_eq!(
                a.try_cmp_with_control(b, &mut memory, &mut |_| Ok::<(), Stop>(()))
                    .unwrap(),
                a.cmp(b)
            );
        }
        let tail = "x".repeat(32_768);
        let early_a = TermValue::iri(format!("a{tail}"));
        let early_b = TermValue::iri(format!("b{tail}"));
        for (a, b) in [(&early_a, &early_b), (&early_a, &literal)] {
            let mut remaining = 1024_u64;
            let mut progress = |units: u64| -> Result<(), Stop> {
                remaining = remaining.checked_sub(units).ok_or(Stop(91))?;
                Ok(())
            };
            let order = a
                .try_cmp_with_control(b, &mut memory, &mut progress)
                .expect("an early decision must not charge unused text tails");
            assert_eq!(order, a.cmp(b));
        }
        let mut remaining = 1024_u64;
        let mut progress = |units: u64| -> Result<(), Stop> {
            remaining = remaining.checked_sub(units).ok_or(Stop(92))?;
            Ok(())
        };
        let exhausted = early_a.try_cmp_with_control(&early_a, &mut memory, &mut progress);
        assert!(matches!(exhausted, Err(ControlledError::Control(Stop(92)))));
        assert_eq!(memory.admitted_bytes(), baseline);
        memory.release_string(parent).unwrap();
        assert_eq!(memory.admitted_bytes(), 0);
    }

    #[test]
    fn admitted_clone_preserves_first_visitor_failure_and_refunds_partial_fields() {
        use purrdf_lex::allocation::{Memory, Resident, StorageError};

        let input = TermValue::typed_literal("original lexical", "https://example.org/datatype");
        let mut admission = Resident;
        let mut memory = Memory::new(&mut admission);
        let baseline = usize::MAX - "original lexical".len();
        memory.add_bytes(baseline).unwrap();
        let result = input.try_clone_with_memory(&mut memory, |_| Ok::<_, &'static str>(()));
        assert!(matches!(
            result,
            Err(super::OwnedTermFoldError::Storage(
                StorageError::SizeOverflow
            ))
        ));
        assert_eq!(memory.admitted_bytes(), baseline);
        memory.release_bytes(baseline).unwrap();

        let parent = memory.string("original parent").unwrap();
        let baseline = memory.admitted_bytes();
        let mut term = input;
        for _ in 0..64 {
            term = TermValue::Triple {
                s: TermBox::new(term),
                p: TermBox::new(TermValue::iri("predicate")),
                o: TermBox::new(TermValue::iri("object")),
            };
        }
        let mut visited = 0;
        let result = term.try_clone_with_memory(&mut memory, |_| {
            visited += 1;
            if visited == 80 {
                Err("original cancellation")
            } else {
                Ok(())
            }
        });
        assert!(matches!(
            result,
            Err(super::OwnedTermFoldError::Visitor("original cancellation"))
        ));
        assert_eq!(visited, 80);
        assert_eq!(memory.admitted_bytes(), baseline);
        memory.release_string(parent).unwrap();
        assert_eq!(memory.admitted_bytes(), 0);

        // Refuse after a copied child box and at the answer array's first spill.
        // Both cuts must destroy all unpublished strings/children before refund.
        struct RefuseLayout {
            live: usize,
            layout: usize,
            occurrence: usize,
            seen: usize,
        }
        impl purrdf_lex::allocation::Admission for RefuseLayout {
            fn resize(&mut self, next: usize) -> Result<(), StorageError> {
                if next > self.live && next - self.live == self.layout {
                    self.seen += 1;
                    if self.seen == self.occurrence {
                        return Err(StorageError::AdmissionFailed);
                    }
                }
                self.live = next;
                Ok(())
            }
        }
        let mut right_nested = TermValue::typed_literal("lexical", "datatype");
        for _ in 0..16 {
            right_nested = TermValue::Triple {
                s: TermBox::new(TermValue::iri("subject")),
                p: TermBox::new(TermValue::iri("predicate")),
                o: TermBox::new(right_nested),
            };
        }
        for (layout, occurrence) in [(size_of::<TermValue>(), 2), (6 * size_of::<TermValue>(), 1)] {
            let mut admission = RefuseLayout {
                live: 0,
                layout,
                occurrence,
                seen: 0,
            };
            let mut memory = Memory::new(&mut admission);
            let parent = memory.string("parent").unwrap();
            let baseline = memory.admitted_bytes();
            assert!(matches!(
                right_nested.try_clone_with_memory(&mut memory, |_| Ok::<_, Infallible>(())),
                Err(super::OwnedTermFoldError::Storage(
                    StorageError::AdmissionFailed
                ))
            ));
            assert_eq!(memory.admitted_bytes(), baseline);
            memory.release_string(parent).unwrap();
        }
    }

    /// A failed owned fold must leave the account usable by its caller,
    /// including after both pending children and answers have spilled.
    #[test]
    fn owned_fold_releases_spills_on_visitor_and_storage_failure() {
        use super::OwnedTermFoldError;
        use purrdf_lex::allocation::{Ceiling, Memory, StorageError};
        let mut ceiling = Ceiling(usize::MAX);
        let mut memory = Memory::new(&mut ceiling);
        let parent = memory.string("parent").unwrap();
        let baseline = memory.admitted_bytes();
        let fold = |depth, fail, memory: &mut Memory<'_, Ceiling>| {
            crate::term_fixture::triple_chain(depth).try_fold_owned_with_memory(
                |_, _| Ok(1_usize),
                |s, p, o, _| if fail { Err("visitor") } else { Ok(s + p + o) },
                memory,
            )
        };
        assert!(matches!(
            fold(64, true, &mut memory),
            Err(OwnedTermFoldError::Visitor("visitor"))
        ));
        assert_eq!(memory.admitted_bytes(), baseline);
        memory.admission_mut().0 = baseline;
        assert!(matches!(
            fold(64, false, &mut memory),
            Err(OwnedTermFoldError::Storage(StorageError::AdmissionFailed))
        ));
        assert_eq!(memory.admitted_bytes(), baseline);
        assert_eq!(fold(1, false, &mut memory).unwrap(), 3);
        memory.admission_mut().0 = usize::MAX;
        assert_eq!(fold(64, false, &mut memory).unwrap(), 129);
        assert_eq!(memory.admitted_bytes(), baseline);
        memory.release_string(parent).unwrap();
    }

    #[test]
    fn large_owned_answers_admit_one_triple_before_visiting() {
        use purrdf_lex::allocation::{Ceiling, Memory, StorageError};
        let fold = |limit, visited: &mut usize| {
            let mut ceiling = Ceiling(limit);
            let mut memory = Memory::new(&mut ceiling);
            let result = crate::term_fixture::triple_chain(1).try_fold_owned_with_memory(
                |_, _| {
                    *visited += 1;
                    Ok::<_, Infallible>([0_u8; 1024])
                },
                |s, _, _, _| Ok(s),
                &mut memory,
            );
            assert_eq!(memory.admitted_bytes(), 0);
            result
        };
        let mut visited = 0;
        assert!(matches!(
            fold(3 * 1024 - 1, &mut visited),
            Err(super::OwnedTermFoldError::Storage(
                StorageError::AdmissionFailed
            ))
        ));
        assert_eq!(visited, 0);
        fold(3 * 1024, &mut visited).unwrap();
        assert_eq!(visited, 3);
    }

    /// Persistent callback state and error payloads survive scratch refusal,
    /// including a rejected answer and a completed root refused during cleanup.
    #[test]
    fn native_fold_refunds_only_scratch_and_preserves_owned_callback_errors() {
        use purrdf_lex::allocation::{Admission, Memory, StorageError};
        use std::cell::Cell;
        use std::rc::Rc;

        #[derive(Default)]
        struct Grants {
            live: Cell<usize>,
            refuse_growth: Cell<bool>,
            refuse_shrink: Cell<bool>,
            refused_refund: Cell<usize>,
            shrink_attempts: Cell<usize>,
        }
        struct Grant(Rc<Grants>);
        impl Admission for Grant {
            fn resize(&mut self, next: usize) -> Result<(), StorageError> {
                let old = self.0.live.get();
                if next > old && self.0.refuse_growth.replace(false) {
                    return Err(StorageError::AdmissionFailed);
                }
                if next < old {
                    self.0.shrink_attempts.set(self.0.shrink_attempts.get() + 1);
                    if self.0.refuse_shrink.replace(false) {
                        self.0.refused_refund.set(old - next);
                        return Err(StorageError::AdmissionFailed);
                    }
                }
                self.0.live.set(next);
                Ok(())
            }
        }
        struct Answer(Rc<Cell<usize>>);
        impl Drop for Answer {
            fn drop(&mut self) {
                self.0.set(self.0.get() + 1);
            }
        }
        #[derive(Debug)]
        struct Failure {
            original: &'static str,
            text: String,
        }
        #[derive(Default)]
        struct Context {
            retained: Option<String>,
            visited: usize,
            assembled: usize,
            discarded: usize,
        }
        for mode in ["visitor", "push", "cleanup"] {
            let grants = Rc::new(Grants::default());
            let mut grant = Grant(Rc::clone(&grants));
            let mut memory = Memory::new(&mut grant);
            let parent = memory.string("parent-owned").unwrap();
            let baseline = memory.admitted_bytes();
            let mut ctx = Context::default();
            let drops = Rc::new(Cell::new(0));
            let factories = Cell::new(0);
            let cleanup_start = Cell::new(0);
            let result = super::try_fold_nested_with_memory(
                14_u8,
                &mut ctx,
                |ctx, depth, memory| {
                    ctx.visited += 1;
                    if ctx.retained.is_none() {
                        ctx.retained = Some(memory.string("callback-owned").unwrap());
                    }
                    if mode == "visitor" && ctx.visited == 20 {
                        grants.refuse_shrink.set(true);
                        cleanup_start.set(grants.shrink_attempts.get());
                        return Err(Failure {
                            original: "visitor",
                            text: memory.string("visitor-error-owned").unwrap(),
                        });
                    }
                    if depth == 0 {
                        if mode == "push" && ctx.visited == 6 {
                            grants.refuse_growth.set(true);
                        }
                        Ok(super::Nested::Leaf(Answer(Rc::clone(&drops))))
                    } else if mode == "push" {
                        Ok(super::Nested::Triple(0, 0, depth - 1))
                    } else {
                        Ok(super::Nested::Triple(depth - 1, 0, 0))
                    }
                },
                |ctx, depth, s, p, o, _| {
                    ctx.assembled += 1;
                    drop((s, p, o));
                    if mode == "cleanup" && depth == 14 {
                        cleanup_start.set(grants.shrink_attempts.get());
                        grants.refuse_shrink.set(true);
                    }
                    Ok(Answer(Rc::clone(&drops)))
                },
                |ctx, answer, _| {
                    ctx.discarded += 1;
                    drop(answer);
                },
                |error, memory| {
                    assert_eq!(error, StorageError::AdmissionFailed);
                    factories.set(factories.get() + 1);
                    assert!(drops.get() > 0, "answers die before error construction");
                    Failure {
                        original: "storage",
                        text: memory.string("storage-error-owned").unwrap(),
                    }
                },
                &mut memory,
            );
            let error = result.err().expect("the selected original refusal");
            assert_eq!(
                error.original,
                if mode == "visitor" {
                    "visitor"
                } else {
                    "storage"
                }
            );
            assert_eq!(factories.get(), usize::from(mode != "visitor"));
            assert_eq!(
                ctx.visited,
                match mode {
                    "visitor" => 20,
                    "push" => 6,
                    _ => 43,
                }
            );
            if mode == "push" {
                assert_eq!(ctx.assembled, 0);
                assert_eq!(
                    ctx.discarded, 4,
                    "rejected and pending answers are disposed"
                );
            } else {
                assert_eq!(
                    grants.shrink_attempts.get() - cleanup_start.get(),
                    2,
                    "both scratch releases are attempted"
                );
                if mode == "cleanup" {
                    assert_eq!(ctx.assembled, 14);
                    assert_eq!(ctx.discarded, 1, "the unpublished root is disposed");
                }
            }
            let retained = ctx.retained.take().unwrap();
            assert_eq!(
                memory.admitted_bytes(),
                baseline
                    + retained.capacity()
                    + error.text.capacity()
                    + grants.refused_refund.get()
            );
            memory.release_string(retained).unwrap();
            memory.release_string(error.text).unwrap();
            // The original failed shrink deliberately retained this dead scratch grant.
            memory.release_bytes(grants.refused_refund.get()).unwrap();
            assert_eq!(memory.admitted_bytes(), baseline);
            memory.release_string(parent).unwrap();
            assert_eq!(memory.admitted_bytes(), 0);
        }

        struct TransferGrant {
            live: usize,
            peak: usize,
            target: Option<usize>,
            cut: Option<usize>,
            remaining: Option<usize>,
            failed: bool,
            late_checks: usize,
            grew: bool,
            retained: usize,
        }
        impl Admission for TransferGrant {
            fn progress_enabled(&self) -> bool {
                true
            }
            fn checkpoint(&mut self, units: u64) -> Result<(), StorageError> {
                if self.failed {
                    self.late_checks += 1;
                    return Err(StorageError::AdmissionFailed);
                }
                if units != 0
                    && let Some(remaining) = &mut self.remaining
                {
                    *remaining -= 1;
                    if *remaining == 0 {
                        self.failed = true;
                        return Err(StorageError::AdmissionFailed);
                    }
                }
                Ok(())
            }
            fn resize(&mut self, next: usize) -> Result<(), StorageError> {
                if next > self.live && self.target == Some(next - self.live) {
                    self.target = None;
                    self.remaining = self.cut;
                    self.grew = true;
                }
                self.live = next;
                self.peak = self.peak.max(next);
                Ok(())
            }
        }
        impl TransferGrant {
            fn new(target: Option<usize>, cut: Option<usize>) -> Self {
                Self {
                    live: 0,
                    peak: 0,
                    target,
                    cut,
                    remaining: None,
                    failed: false,
                    late_checks: 0,
                    grew: false,
                    retained: 0,
                }
            }
        }
        // Refusing the root checkpoint stops the consuming walk before
        // even the first leaf. Releasing the pending children needs no fuel.
        let mut cancelled = TransferGrant::new(None, None);
        cancelled.remaining = Some(1);
        let result = crate::term_fixture::triple_chain(1).try_fold_owned_with_memory(
            |_, _| Err::<(), _>("unexpected visit"),
            |(), (), (), _| Ok(()),
            &mut Memory::new(&mut cancelled),
        );
        assert!(matches!(
            result,
            Err(super::OwnedTermFoldError::Storage(
                StorageError::AdmissionFailed
            ))
        ));
        assert_eq!((cancelled.live, cancelled.late_checks), (0, 0));

        // This answer deliberately owns a native string and has no Copy/Clone.
        struct MovingAnswer {
            bytes: String,
            order: [u8; 5],
            len: usize,
            id: usize,
            drops: Rc<Cell<usize>>,
        }
        impl Drop for MovingAnswer {
            fn drop(&mut self) {
                self.drops.set(self.drops.get() + 1);
            }
        }
        #[derive(Default)]
        struct MovingContext {
            retained: Option<String>,
            created: usize,
            leaves: u8,
            entered: usize,
            assembled: usize,
            disposed: Vec<usize>,
        }
        fn discard_moving(
            ctx: &mut MovingContext,
            mut answer: MovingAnswer,
            memory: &mut Memory<'_, TransferGrant>,
        ) {
            ctx.disposed.push(answer.id);
            let bytes = core::mem::take(&mut answer.bytes);
            drop(answer);
            memory.release_string(bytes).unwrap();
        }
        // Refuse before the first move, after one move, and after all old
        // answers moved but before publishing the pending answer. An accepting
        // neighbor also checks native subject/predicate/object assembly order.
        for cut in [Some(1), Some(2), Some(4), None] {
            let mut grant = TransferGrant::new(Some(6 * size_of::<MovingAnswer>()), cut);
            let mut memory = Memory::new(&mut grant);
            let parent = memory.string("parent-owned").unwrap();
            let baseline = memory.admitted_bytes();
            let drops = Rc::new(Cell::new(0));
            let factories = Cell::new(0);
            let mut ctx = MovingContext::default();
            let result = super::try_fold_nested_with_memory(
                2_u8,
                &mut ctx,
                |ctx, depth, memory| {
                    ctx.entered += 1;
                    if ctx.retained.is_none() {
                        ctx.retained = Some(memory.string("callback-owned").unwrap());
                        memory.admission_mut().retained =
                            baseline + ctx.retained.as_ref().unwrap().capacity();
                    }
                    if depth != 0 {
                        return Ok(super::Nested::Triple(0, 0, depth - 1));
                    }
                    let mut order = [0; 5];
                    order[0] = ctx.leaves;
                    ctx.leaves += 1;
                    let answer = MovingAnswer {
                        bytes: memory.string("owned-answer")?,
                        order,
                        len: 1,
                        id: ctx.created,
                        drops: Rc::clone(&drops),
                    };
                    ctx.created += 1;
                    Ok(super::Nested::Leaf(answer))
                },
                |ctx, _, s, p, o, memory| {
                    let mut order = [0; 5];
                    let mut len = 0;
                    for answer in [&s, &p, &o] {
                        order[len..len + answer.len].copy_from_slice(&answer.order[..answer.len]);
                        len += answer.len;
                    }
                    for answer in [s, p, o] {
                        discard_moving(ctx, answer, memory);
                    }
                    ctx.assembled += 1;
                    let answer = MovingAnswer {
                        bytes: memory.string("owned-answer")?,
                        order,
                        len,
                        id: ctx.created,
                        drops: Rc::clone(&drops),
                    };
                    ctx.created += 1;
                    Ok(answer)
                },
                discard_moving,
                |cause, memory| {
                    factories.set(factories.get() + 1);
                    assert_eq!(
                        drops.get(),
                        4,
                        "all abandoned opaque answers died before error construction"
                    );
                    assert_eq!(memory.admitted_bytes(), memory.admission().retained);
                    cause
                },
                &mut memory,
            );
            match (cut, result) {
                (None, Ok(answer)) => {
                    assert_eq!(&answer.order[..answer.len], &[0, 1, 2, 3, 4]);
                    assert_eq!(ctx.entered, 7);
                    assert_eq!(ctx.assembled, 2);
                    discard_moving(&mut ctx, answer, &mut memory);
                }
                (Some(_), Err(cause)) => {
                    assert_eq!(cause, StorageError::AdmissionFailed);
                    assert_eq!(ctx.entered, 6);
                    assert_eq!(ctx.assembled, 0);
                }
                _ => panic!("the selected transfer boundary determines the result"),
            }
            let expected = if cut.is_some() { 4 } else { 7 };
            ctx.disposed.sort_unstable();
            assert_eq!(ctx.disposed, (0..expected).collect::<Vec<_>>());
            assert_eq!(drops.get(), expected);
            assert_eq!(factories.get(), usize::from(cut.is_some()));
            assert!(memory.admission().grew);
            assert_eq!(memory.admission().late_checks, 0);
            let retained = ctx.retained.take().unwrap();
            assert!(
                memory.admission().peak
                    >= baseline
                        + retained.capacity()
                        + 9 * size_of::<MovingAnswer>()
                        + 4 * "owned-answer".len(),
                "complete old and replacement arrays overlap with every original payload"
            );
            assert_eq!(memory.admitted_bytes(), baseline + retained.capacity());
            memory.release_string(retained).unwrap();
            memory.release_string(parent).unwrap();
            assert_eq!(memory.admitted_bytes(), 0);
        }

        // Interrupted step copying leaves the original spill and its order intact.
        let mut grant = TransferGrant::new(None, Some(2));
        let mut memory = Memory::new(&mut grant);
        let parent = memory.string("parent-owned").unwrap();
        let mut steps = purrdf_lex::walk::WorkList::<super::FoldStep<usize>, 32>::new();
        let mut count = 0;
        loop {
            steps
                .try_push_admitted(super::FoldStep::Enter(count), &mut memory)
                .unwrap();
            count += 1;
            if steps.heap_capacity() != 0 && steps.len() == 32 + steps.heap_capacity() {
                break;
            }
        }
        let next = steps.insertion_layout().unwrap().unwrap().0;
        let baseline = memory.admitted_bytes();
        memory.admission_mut().target = Some(next);
        let result = super::FoldBuffers::<usize, ()>::push_step(
            &mut super::NativeFold {
                memory: &mut memory,
            },
            &mut steps,
            super::FoldStep::Enter(count),
        );
        assert_eq!(result, Err(StorageError::AdmissionFailed));
        let original = steps
            .iter()
            .map(|step| match step {
                super::FoldStep::Enter(value) => *value,
                super::FoldStep::Assemble(_) => panic!("only original enter steps were supplied"),
            })
            .collect::<Vec<_>>();
        assert_eq!(original, (0..count).collect::<Vec<_>>());
        assert_eq!(memory.admitted_bytes(), baseline);
        assert!(memory.admission().peak >= baseline + next);
        assert_eq!(memory.admission().late_checks, 0);
        steps.release_admitted(&mut memory).unwrap();
        memory.release_string(parent).unwrap();
        assert_eq!(memory.admitted_bytes(), 0);
    }

    #[test]
    fn native_visit_failure_releases_only_its_pending_spill() {
        use purrdf_lex::allocation::{Memory, Resident, StorageError};

        let mut term = TermValue::iri("leaf");
        for _ in 0..24 {
            term = TermValue::Triple {
                s: TermBox::new(term),
                p: TermBox::new(TermValue::iri("predicate")),
                o: TermBox::new(TermValue::iri("object")),
            };
        }
        let mut admission = Resident;
        let mut memory = Memory::new(&mut admission);
        let parent = memory.string("parent-owned").expect("parent destination");
        let baseline = memory.admitted_bytes();
        let mut retained = None;
        let mut visited = 0;
        let result: Result<ControlFlow<Infallible>, StorageError> = term.visit_terms_with_memory(
            |_, memory| {
                visited += 1;
                if visited == 20 {
                    assert!(
                        memory.admitted_bytes() > baseline,
                        "the pending walk spilled"
                    );
                    retained = Some(memory.string("visitor-owned")?);
                    return Err(StorageError::AllocationFailed);
                }
                Ok(ControlFlow::Continue(()))
            },
            &mut memory,
        );
        assert_eq!(result, Err(StorageError::AllocationFailed));
        let retained = retained.expect("visitor payload survives its failure");
        assert_eq!(memory.admitted_bytes(), baseline + retained.capacity());
        memory.release_string(retained).expect("visitor release");
        assert_eq!(memory.admitted_bytes(), baseline);
        memory.release_string(parent).expect("parent release");
        assert_eq!(memory.admitted_bytes(), 0);
    }

    /// The recursive reference: the same variants with `Box` components and every
    /// trait derived, plus the hand-written order, hash and encoding as recursive
    /// functions over it.
    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Reference {
        Iri(String),
        Blank {
            label: String,
            scope: BlankScope,
        },
        Literal {
            lexical_form: String,
            datatype: String,
            language: Option<String>,
            direction: Option<RdfTextDirection>,
        },
        Triple {
            s: Box<Self>,
            p: Box<Self>,
            o: Box<Self>,
        },
    }

    impl Reference {
        fn of(term: &TermValue) -> Self {
            match term {
                TermValue::Iri(iri) => Self::Iri(iri.clone()),
                TermValue::Blank { label, scope } => Self::Blank {
                    label: label.clone(),
                    scope: *scope,
                },
                TermValue::Literal {
                    lexical_form,
                    datatype,
                    language,
                    direction,
                } => Self::Literal {
                    lexical_form: lexical_form.clone(),
                    datatype: datatype.clone(),
                    language: language.clone(),
                    direction: *direction,
                },
                TermValue::Triple { s, p, o } => Self::Triple {
                    s: Box::new(Self::of(s)),
                    p: Box::new(Self::of(p)),
                    o: Box::new(Self::of(o)),
                },
            }
        }

        const fn tag(&self) -> u8 {
            match self {
                Self::Iri(_) => 0,
                Self::Literal { .. } => 1,
                Self::Blank { .. } => 2,
                Self::Triple { .. } => 3,
            }
        }

        fn cmp(&self, other: &Self) -> Ordering {
            self.tag()
                .cmp(&other.tag())
                .then_with(|| match (self, other) {
                    (Self::Iri(a), Self::Iri(b)) => a.cmp(b),
                    (
                        Self::Literal {
                            lexical_form: la,
                            datatype: da,
                            language: ga,
                            direction: ra,
                        },
                        Self::Literal {
                            lexical_form: lb,
                            datatype: db,
                            language: gb,
                            direction: rb,
                        },
                    ) => da
                        .cmp(db)
                        .then_with(|| ga.cmp(gb))
                        .then_with(|| la.cmp(lb))
                        .then_with(|| ra.cmp(rb)),
                    (
                        Self::Blank {
                            label: la,
                            scope: sa,
                        },
                        Self::Blank {
                            label: lb,
                            scope: sb,
                        },
                    ) => la.cmp(lb).then_with(|| sa.cmp(sb)),
                    (
                        Self::Triple {
                            s: sa,
                            p: pa,
                            o: oa,
                        },
                        Self::Triple {
                            s: sb,
                            p: pb,
                            o: ob,
                        },
                    ) => sa.cmp(sb).then_with(|| pa.cmp(pb)).then_with(|| oa.cmp(ob)),
                    _ => Ordering::Equal,
                })
        }

        fn feed<H: Hasher>(&self, state: &mut H) {
            match self {
                Self::Iri(iri) => {
                    0u8.hash(state);
                    iri.hash(state);
                }
                Self::Blank { label, scope } => {
                    1u8.hash(state);
                    label.hash(state);
                    scope.hash(state);
                }
                Self::Literal {
                    lexical_form,
                    datatype,
                    language,
                    direction,
                } => {
                    2u8.hash(state);
                    lexical_form.hash(state);
                    datatype.hash(state);
                    language.hash(state);
                    direction.hash(state);
                }
                Self::Triple { s, p, o } => {
                    3u8.hash(state);
                    s.feed(state);
                    p.feed(state);
                    o.feed(state);
                }
            }
        }
    }

    /// A hasher that keeps every byte it is fed, so two feeds compare exactly.
    #[derive(Default)]
    struct Recorded(Vec<u8>);

    impl Hasher for Recorded {
        fn finish(&self) -> u64 {
            0
        }

        fn write(&mut self, bytes: &[u8]) {
            self.0.extend_from_slice(bytes);
        }
    }

    fn fed(term: &TermValue) -> Vec<u8> {
        let mut state = Recorded::default();
        term.hash(&mut state);
        state.0
    }

    fn reference_fed(term: &Reference) -> Vec<u8> {
        let mut state = Recorded::default();
        term.feed(&mut state);
        state.0
    }

    fn small() -> impl Strategy<Value = String> {
        prop::sample::select(&["", "a", "ab", "b\n", "\u{e9}"][..]).prop_map(str::to_owned)
    }

    fn term() -> impl Strategy<Value = TermValue> {
        let leaf = prop_oneof![
            small().prop_map(TermValue::Iri),
            (small(), 0u32..3).prop_map(|(label, scope)| TermValue::Blank {
                label,
                scope: BlankScope(scope),
            }),
            (
                small(),
                small(),
                prop::option::of(small()),
                prop_oneof![
                    Just(None),
                    Just(Some(RdfTextDirection::Ltr)),
                    Just(Some(RdfTextDirection::Rtl)),
                ],
            )
                .prop_map(|(lexical_form, datatype, language, direction)| {
                    TermValue::Literal {
                        lexical_form,
                        datatype,
                        language,
                        direction,
                    }
                }),
        ];
        leaf.prop_recursive(4, 32, 3, |inner| {
            (inner.clone(), inner.clone(), inner).prop_map(|(s, p, o)| TermValue::Triple {
                s: TermBox::new(s),
                p: TermBox::new(p),
                o: TermBox::new(o),
            })
        })
    }

    prop_test! {
        /// `Debug`, a copy, `==`, the order, the hash feed and the canonical bytes of
        /// every generated pair agree with the recursive reference.
        #[test]
        fn every_walk_agrees_with_the_recursive_reference(a in term(), b in term()) {
            let (ra, rb) = (Reference::of(&a), Reference::of(&b));
            prop_assert_eq!(format!("{a:?}"), format!("{ra:?}"));
            prop_assert_eq!(format!("{a:#?}"), format!("{ra:#?}"));
            let copy = a.clone();
            prop_assert_eq!(&Reference::of(&copy), &ra);
            prop_assert_eq!(a == b, ra == rb);
            prop_assert_eq!(a.cmp(&b), ra.cmp(&rb));
            prop_assert_eq!(a.cmp(&a), Ordering::Equal);
            prop_assert_eq!(fed(&a), reference_fed(&ra));
            let (ba, bb) = (a.to_canonical_bytes(), b.to_canonical_bytes());
            prop_assert_eq!(ba == bb, a == b);
        }
    }

    // ── The folds and visits ───────────────────────────────────────────────────────

    #[test]
    fn blank_identity_visit_preserves_nested_order_scopes_and_occurrences() {
        let scoped = BlankScope(9).qualify_label("scoped").into_owned();
        for (datatype, lexical) in [
            (
                purrdf_cdt::CDT_LIST,
                format!("[_:shared, [_:{scoped}], {{'again': _:shared}}, '_:opaque']"),
            ),
            (
                purrdf_cdt::CDT_MAP,
                format!(
                    "{{'first': _:shared, 'nested': [_:{scoped}], 'again': _:shared, \
                     'opaque': '_:opaque'}}"
                ),
            ),
        ] {
            let term = TermValue::Triple {
                s: TermBox::new(TermValue::blank("shared")),
                p: TermBox::new(TermValue::iri("http://example.org/p")),
                o: TermBox::new(TermValue::Triple {
                    s: TermBox::new(TermValue::Blank {
                        label: "shared".to_owned(),
                        scope: BlankScope(7),
                    }),
                    p: TermBox::new(TermValue::iri("http://example.org/p")),
                    o: TermBox::new(TermValue::typed_literal(lexical, datatype)),
                }),
            };
            let mut identities = Vec::new();
            let complete = term.visit_blank_identities(|label, scope| {
                identities.push((label.to_owned(), scope));
                ControlFlow::<Infallible>::Continue(())
            });
            assert_eq!(complete, ControlFlow::Continue(()));
            assert_eq!(
                identities,
                [
                    ("shared".to_owned(), BlankScope::DEFAULT),
                    ("shared".to_owned(), BlankScope(7)),
                    ("shared".to_owned(), BlankScope::DEFAULT),
                    ("scoped".to_owned(), BlankScope(9)),
                    ("shared".to_owned(), BlankScope::DEFAULT),
                ]
            );
        }
    }

    #[test]
    fn blank_identity_visit_sees_embedded_triples_and_typed_composites() {
        let lexical = format!(
            "[ <<( _:subject <http://example.org/p> _:object )>>, \
             '[_:embedded]'^^<{}>, '_:opaque' ]",
            purrdf_cdt::CDT_LIST
        );
        let term = TermValue::typed_literal(lexical, purrdf_cdt::CDT_LIST);
        let mut labels = Vec::new();
        let complete = term.visit_blank_identities(|label, scope| {
            assert_eq!(scope, BlankScope::DEFAULT);
            labels.push(label.to_owned());
            ControlFlow::<Infallible>::Continue(())
        });
        assert_eq!(complete, ControlFlow::Continue(()));
        assert_eq!(labels, ["subject", "object", "embedded"]);
        assert_eq!(
            TermValue::simple_literal("_:opaque").visit_blank_identities(|_, _| {
                ControlFlow::Break("a plain literal must remain opaque")
            }),
            ControlFlow::Continue(())
        );
    }

    #[test]
    fn blank_identity_visit_stops_at_first_embedded_match() {
        let term = TermValue::Triple {
            s: TermBox::new(TermValue::iri("http://example.org/s")),
            p: TermBox::new(TermValue::iri("http://example.org/p")),
            o: TermBox::new(TermValue::typed_literal(
                "[_:first, _:second]",
                purrdf_cdt::CDT_LIST,
            )),
        };
        let mut calls = 0;
        let stopped = term.visit_blank_identities(|label, scope| {
            calls += 1;
            assert_eq!(label, "first");
            assert_eq!(scope, BlankScope::DEFAULT);
            ControlFlow::Break(37)
        });
        assert_eq!(stopped, ControlFlow::Break(37));
        assert_eq!(calls, 1);
    }

    /// The recursive reference of [`TermValue::try_fold`].
    fn reference_try_fold<T, E>(
        term: &TermValue,
        leaf: &mut impl FnMut(&TermValue) -> Result<T, E>,
        triple: &mut impl FnMut(T, T, T) -> Result<T, E>,
    ) -> Result<T, E> {
        match term {
            TermValue::Triple { s, p, o } => {
                let s = reference_try_fold(s, leaf, triple)?;
                let p = reference_try_fold(p, leaf, triple)?;
                let o = reference_try_fold(o, leaf, triple)?;
                triple(s, p, o)
            }
            leaf_term => leaf(leaf_term),
        }
    }

    /// The recursive reference of [`TermValue::visit_terms_pre_post`], recorded as the
    /// events' spelling.
    fn reference_visit(term: &TermValue, out: &mut Vec<String>) {
        match term {
            TermValue::Triple { s, p, o } => {
                out.push("open".to_owned());
                reference_visit(s, out);
                reference_visit(p, out);
                reference_visit(o, out);
                out.push("close".to_owned());
            }
            leaf => out.push(format!("{leaf:?}")),
        }
    }

    /// A leaf that errs on the empty IRI, so a generated term errs at a place the
    /// reference and the fold must agree on.
    fn leaf_spelling(term: &TermValue) -> Result<String, usize> {
        match term {
            TermValue::Iri(iri) if iri.is_empty() => Err(0),
            other => Ok(format!("{other:?}")),
        }
    }

    fn assemble(s: &str, p: &str, o: &str) -> Result<String, usize> {
        if s.len() + p.len() + o.len() > 4_000 {
            return Err(s.len());
        }
        Ok(format!("({s} {p} {o})"))
    }

    prop_test! {
        /// The fold, the consuming fold and both visits answer what their recursive
        /// references answer, on every generated term.
        #[test]
        fn the_folds_and_visits_agree_with_their_recursive_references(a in term()) {
            let folded = a.try_fold(leaf_spelling, |s, p, o| assemble(&s, &p, &o));
            let expected =
                reference_try_fold(&a, &mut leaf_spelling, &mut |s, p, o| assemble(&s, &p, &o));
            prop_assert_eq!(&folded, &expected);
            let owned = a
                .clone()
                .try_fold_owned(|leaf| leaf_spelling(&leaf), |s, p, o| assemble(&s, &p, &o));
            prop_assert_eq!(&owned, &expected);
            let infallible = a.fold(|leaf| format!("{leaf:?}"), |s, p, o| format!("({s} {p} {o})"));
            let reference_infallible: Result<String, Infallible> = reference_try_fold(
                &a,
                &mut |leaf| Ok(format!("{leaf:?}")),
                &mut |s, p, o| Ok(format!("({s} {p} {o})")),
            );
            prop_assert_eq!(Ok(infallible), reference_infallible);

            let mut events = Vec::new();
            let ControlFlow::Continue(()) = a.visit_terms_pre_post(|event| -> ControlFlow<Infallible> {
                events.push(match event {
                    TermVisit::Open(_) => "open".to_owned(),
                    TermVisit::Close(_) => "close".to_owned(),
                    TermVisit::Leaf(leaf) => format!("{leaf:?}"),
                });
                ControlFlow::Continue(())
            });
            let mut expected_events = Vec::new();
            reference_visit(&a, &mut expected_events);
            prop_assert_eq!(&events, &expected_events);

            let mut visited = Vec::new();
            let ControlFlow::Continue(()) = a.visit_terms(|term| -> ControlFlow<Infallible> {
                visited.push(if matches!(term, TermValue::Triple { .. }) {
                    "open".to_owned()
                } else {
                    format!("{term:?}")
                });
                ControlFlow::Continue(())
            });
            let pre_order: Vec<String> = expected_events
                .iter()
                .filter(|event| event.as_str() != "close")
                .cloned()
                .collect();
            prop_assert_eq!(visited, pre_order);

            // A visit that breaks at the first leaf stops there and hands the leaf back.
            let first_leaf = a.visit_terms(|term| match term {
                TermValue::Triple { .. } => ControlFlow::Continue(()),
                leaf => ControlFlow::Break(format!("{leaf:?}")),
            });
            let expected_first = expected_events
                .iter()
                .find(|event| event.as_str() != "open")
                .cloned()
                .expect("every term has a leaf");
            prop_assert_eq!(first_leaf, ControlFlow::Break(expected_first));
        }
    }

    /// The fold and the visits over the ids of a dataset's triple term agree with a
    /// recursive resolution, at the deepest nesting the store admits.
    #[test]
    fn fold_term_resolves_a_stored_triple_term_bottom_up() {
        use crate::RdfDatasetBuilder;
        use crate::ir::dataset::TermRef;

        fn reference(dataset: &crate::RdfDataset, id: crate::TermId) -> String {
            match dataset.resolve(id) {
                TermRef::Triple { s, p, o } => format!(
                    "({} {} {})",
                    reference(dataset, s),
                    reference(dataset, p),
                    reference(dataset, o)
                ),
                TermRef::Iri(iri) => iri.to_owned(),
                other => format!("{other:?}"),
            }
        }

        let mut builder = RdfDatasetBuilder::new();
        let s = builder.intern_iri("http://example.org/s").unwrap();
        let p = builder.intern_iri("http://example.org/p").unwrap();
        let mut o = builder.intern_iri("http://example.org/o").unwrap();
        for _ in 0..16 {
            o = builder.intern_triple(s, p, o).unwrap();
        }
        builder.push_quad(s, p, o, None).unwrap();
        let dataset = builder
            .freeze()
            .expect("sixteen levels are within the IR's cap");
        let folded: Result<String, Infallible> = super::fold_term(
            &*dataset,
            o,
            |_, resolved| {
                Ok(match resolved {
                    TermRef::Iri(iri) => iri.to_owned(),
                    other => format!("{other:?}"),
                })
            },
            |_, s, p, o| Ok(format!("({s} {p} {o})")),
        );
        let Ok(folded) = folded;
        assert_eq!(folded, reference(&dataset, o));
        assert_eq!(folded.matches('(').count(), 16);

        let missing = super::fold_term(
            &*dataset,
            o,
            |id, _| if id == s { Err("subject") } else { Ok(()) },
            |_, (), (), ()| Ok(()),
        );
        assert_eq!(
            missing,
            Err("subject"),
            "the first leaf error ends the fold"
        );
    }

    /// A triple term a hundred thousand levels deep is folded, folded by value and
    /// visited both ways on a thread whose whole stack is 128 KiB.
    #[test]
    fn a_hundred_thousand_level_triple_term_is_folded_and_visited_without_recursion() {
        const LEVELS: usize = 100_000;
        purrdf_stack::on_stack(128 * 1024, || {
            let mut term = TermValue::typed_literal("[_:deep]", purrdf_cdt::CDT_LIST);
            for _ in 0..LEVELS {
                term = TermValue::Triple {
                    s: TermBox::new(TermValue::iri("s")),
                    p: TermBox::new(TermValue::iri("p")),
                    o: TermBox::new(term),
                };
            }
            let depth = term.fold(|_| 0_usize, |s, p, o| 1 + s.max(p).max(o));
            assert_eq!(depth, LEVELS);
            let mut opened = 0_usize;
            let mut closed = 0_usize;
            let mut leaves = 0_usize;
            let ControlFlow::Continue(()) =
                term.visit_terms_pre_post(|event| -> ControlFlow<Infallible> {
                    match event {
                        TermVisit::Open(_) => opened += 1,
                        TermVisit::Close(_) => closed += 1,
                        TermVisit::Leaf(_) => leaves += 1,
                    }
                    ControlFlow::Continue(())
                });
            assert_eq!((opened, closed, leaves), (LEVELS, LEVELS, 2 * LEVELS + 1));
            let mut visited = 0_usize;
            let ControlFlow::Continue(()) = term.visit_terms(|_| -> ControlFlow<Infallible> {
                visited += 1;
                ControlFlow::Continue(())
            });
            assert_eq!(visited, 3 * LEVELS + 1);
            let stopped = term.visit_terms(|t| match t {
                TermValue::Iri(iri) => ControlFlow::Break(iri.clone()),
                TermValue::Triple { .. } => ControlFlow::Continue(()),
                _ => unreachable!("the chain holds IRIs and triple terms"),
            });
            assert_eq!(stopped, ControlFlow::Break("s".to_owned()));
            let mut blanks = 0;
            let complete = term.visit_blank_identities(|label, scope| {
                assert_eq!(label, "deep");
                assert_eq!(scope, BlankScope::DEFAULT);
                blanks += 1;
                ControlFlow::<Infallible>::Continue(())
            });
            assert_eq!(complete, ControlFlow::Continue(()));
            assert_eq!(blanks, 1, "the deepest composite identity is visited");
            let owned_depth = term.try_fold_owned(
                |_| Ok::<usize, Infallible>(0),
                |s, p, o| Ok(1 + s.max(p).max(o)),
            );
            assert_eq!(owned_depth, Ok(LEVELS));
        })
        .expect("the thread starts");
    }

    /// A triple term a million levels deep is copied, compared, ordered, hashed,
    /// formatted, encoded and dropped on a thread whose whole stack is 128 KiB: a
    /// recursive walk would overflow it many times over.
    #[test]
    fn a_million_level_triple_term_is_walked_without_recursion() {
        const LEVELS: usize = 1_000_000;
        purrdf_stack::on_stack(128 * 1024, || {
            let mut term = TermValue::iri("o");
            for _ in 0..LEVELS {
                term = TermValue::Triple {
                    s: TermBox::new(TermValue::iri("s")),
                    p: TermBox::new(TermValue::iri("p")),
                    o: TermBox::new(term),
                };
            }
            let copy = term.clone();
            assert!(term == copy, "a copy equals its original");
            assert_eq!(term.cmp(&copy), Ordering::Equal);
            assert_eq!(fed(&term), fed(&copy));
            assert!(format!("{term:?}").len() > LEVELS);
            assert_eq!(term.to_canonical_bytes(), copy.to_canonical_bytes());
            drop(copy);
            drop(term);
        })
        .expect("the thread starts");
    }

    // ── The generic walks ──────────────────────────────────────────────────────────

    /// The recursive reference of [`super::try_fold_nested`] over a term value: every
    /// node's spelling in the order a recursive descent enters it, and the folded
    /// answer.
    fn reference_enter_order(term: &TermValue, entered: &mut Vec<String>) -> String {
        match term {
            TermValue::Triple { s, p, o } => {
                entered.push("triple".to_owned());
                let s = reference_enter_order(s, entered);
                let p = reference_enter_order(p, entered);
                let o = reference_enter_order(o, entered);
                format!("({s} {p} {o})")
            }
            leaf => {
                entered.push(format!("{leaf:?}"));
                format!("{leaf:?}")
            }
        }
    }

    /// The recursive reference of [`TermValue::try_write_nested`]: `[` s `,` p `,` o `]`.
    fn reference_write(term: &TermValue, out: &mut String) {
        match term {
            TermValue::Triple { s, p, o } => {
                out.push('[');
                reference_write(s, out);
                out.push(',');
                reference_write(p, out);
                out.push(',');
                reference_write(o, out);
                out.push(']');
            }
            leaf => {
                let _ = write!(out, "{leaf:?}");
            }
        }
    }

    /// A test-only owned-model twin of a term value: a triple term's predicate is
    /// spelled as the IRI of its value's `Debug` form.
    fn owned(term: &TermValue) -> crate::RdfTerm {
        match term {
            TermValue::Triple { s, p, o } => crate::RdfTerm::triple(crate::RdfTriple::new(
                owned(s),
                format!("{:?}", **p),
                owned(o),
            )),
            TermValue::Iri(iri) => crate::RdfTerm::iri(iri.clone()),
            leaf => crate::RdfTerm::blank_node(format!("{leaf:?}")),
        }
    }

    /// The recursive reference of [`crate::RdfTerm::try_fold`].
    fn reference_owned_fold(term: &crate::RdfTerm) -> String {
        match term {
            crate::RdfTerm::Triple(t) => format!(
                "({} <{}> {})",
                reference_owned_fold(&t.subject),
                t.predicate,
                reference_owned_fold(&t.object)
            ),
            leaf => format!("{leaf:?}"),
        }
    }

    prop_test! {
        /// `try_fold_nested` enters every node in the order a recursive descent does
        /// and assembles the same answer; `visit_nested` visits in the same pre-order;
        /// `try_write_nested` writes what a recursive writer writes, and its first
        /// refused leaf is the reference's first leaf of that kind.
        #[test]
        fn the_generic_walks_agree_with_their_recursive_references(a in term()) {
            let mut expected_entered = Vec::new();
            let expected = reference_enter_order(&a, &mut expected_entered);

            let mut entered = Vec::new();
            let folded = super::try_fold_nested(
                &a,
                &mut entered,
                |entered, node| {
                    Ok::<_, Infallible>(match node {
                        TermValue::Triple { s, p, o } => {
                            entered.push("triple".to_owned());
                            super::Nested::Triple(&**s, &**p, &**o)
                        }
                        leaf => {
                            entered.push(format!("{leaf:?}"));
                            super::Nested::Leaf(format!("{leaf:?}"))
                        }
                    })
                },
                |_, _, s, p, o| Ok(format!("({s} {p} {o})")),
            );
            prop_assert_eq!(folded, Ok(expected));
            prop_assert_eq!(&entered, &expected_entered);

            let mut visited = Vec::new();
            let ControlFlow::Continue(()) =
                super::visit_nested(&a, |node| -> ControlFlow<Infallible, _> {
                    ControlFlow::Continue(match node {
                        TermValue::Triple { s, p, o } => {
                            visited.push("triple".to_owned());
                            Some([&**s, &**p, &**o])
                        }
                        leaf => {
                            visited.push(format!("{leaf:?}"));
                            None
                        }
                    })
                });
            prop_assert_eq!(&visited, &expected_entered);

            let mut written = String::new();
            let ok = a.try_write_nested(
                &mut written,
                "[",
                ",",
                "]",
                |out, leaf| {
                    let _ = write!(out, "{leaf:?}");
                    Ok::<(), Infallible>(())
                },
                |out, text| {
                    out.push_str(text);
                    Ok(())
                },
            );
            prop_assert_eq!(ok, Ok(()));
            let mut expected_written = String::new();
            reference_write(&a, &mut expected_written);
            prop_assert_eq!(&written, &expected_written);

            // A writer refusing every blank node stops at the first one, having written
            // exactly the reference's text before it.
            let mut partial = String::new();
            let refused = a.try_write_nested(
                &mut partial,
                "[",
                ",",
                "]",
                |out, leaf| match leaf {
                    TermValue::Blank { label, .. } => Err(label.clone()),
                    other => {
                        let _ = write!(out, "{other:?}");
                        Ok(())
                    }
                },
                |out, text| {
                    out.push_str(text);
                    Ok(())
                },
            );
            match refused {
                Ok(()) => prop_assert_eq!(&partial, &expected_written),
                Err(label) => {
                    let first_blank = expected_entered
                        .iter()
                        .position(|node| node.starts_with("Blank"))
                        .expect("a refusal names a blank the term holds");
                    let spelled = format!("{label:?}");
                    prop_assert!(expected_entered[first_blank].contains(&spelled));
                    prop_assert!(expected_written.starts_with(&partial));
                }
            }

            let owned_term = owned(&a);
            let owned_fold = owned_term.try_fold(
                |leaf| Ok::<_, Infallible>(format!("{leaf:?}")),
                |predicate| Ok(format!("<{predicate}>")),
                |s, p, o| Ok(format!("({s} {p} {o})")),
            );
            prop_assert_eq!(owned_fold, Ok(reference_owned_fold(&owned_term)));
        }
    }

    /// The generic walks over a hundred thousand levels on a thread whose whole stack is
    /// 128 KiB: a fold and a visit over integer ids naming a chain, a nested write, and a
    /// fold of the owned model.
    #[test]
    fn a_hundred_thousand_level_chain_is_walked_generically_without_recursion() {
        const LEVELS: u32 = 100_000;
        purrdf_stack::on_stack(128 * 1024, || {
            // Id `n > 0` names a triple term whose object is `n - 1`; ids `u32::MAX`
            // and `0` are leaves.
            let enter = |id: u32| match id {
                0 | u32::MAX => super::Nested::Leaf(1_u32),
                id => super::Nested::Triple(u32::MAX, u32::MAX, id - 1),
            };
            let depth = super::try_fold_nested(
                LEVELS,
                &mut (),
                |(), id| {
                    Ok::<_, Infallible>(match enter(id) {
                        super::Nested::Leaf(_) => super::Nested::Leaf(0_u32),
                        triple @ super::Nested::Triple(..) => triple,
                    })
                },
                |(), _, s, p, o| Ok(1 + s.max(p).max(o)),
            );
            assert_eq!(depth, Ok(LEVELS));
            let mut visited = 0_u64;
            let ControlFlow::Continue(()) =
                super::visit_nested(LEVELS, |id| -> ControlFlow<Infallible, _> {
                    visited += 1;
                    ControlFlow::Continue(match enter(id) {
                        super::Nested::Triple(s, p, o) => Some([s, p, o]),
                        super::Nested::Leaf(_) => None,
                    })
                });
            assert_eq!(visited, 3 * u64::from(LEVELS) + 1);

            let mut term = TermValue::iri("o");
            for _ in 0..LEVELS {
                term = TermValue::Triple {
                    s: TermBox::new(TermValue::iri("s")),
                    p: TermBox::new(TermValue::iri("p")),
                    o: TermBox::new(term),
                };
            }
            let mut written = String::new();
            let ok = term.try_write_nested(
                &mut written,
                "(",
                " ",
                ")",
                |out, leaf| {
                    if let TermValue::Iri(iri) = leaf {
                        out.push_str(iri);
                    }
                    Ok::<(), Infallible>(())
                },
                |out, text| {
                    out.push_str(text);
                    Ok(())
                },
            );
            assert_eq!(ok, Ok(()));
            assert_eq!(written.len(), LEVELS as usize * "(s p )".len() + 1);
            assert!(written.starts_with("(s p (s p "));

            let mut owned_chain = crate::RdfTerm::iri("o");
            for _ in 0..LEVELS {
                owned_chain = crate::RdfTerm::triple(crate::RdfTriple::new(
                    crate::RdfTerm::iri("s"),
                    "p",
                    owned_chain,
                ));
            }
            let owned_depth = owned_chain.try_fold(
                |_| Ok::<_, Infallible>(0_u32),
                |_| Ok(0),
                |s, p, o| Ok(1 + s.max(p).max(o)),
            );
            assert_eq!(owned_depth, Ok(LEVELS));
            drop(owned_chain);
        })
        .expect("the thread starts");
    }
}
