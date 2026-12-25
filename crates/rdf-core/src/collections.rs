// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! RDF Collection (`rdf:first`/`rdf:rest`/`rdf:nil`) and Container
//! (`rdf:Seq`/`rdf:Bag`/`rdf:Alt` with `rdf:_1`, `rdf:_2`, …) traversal over a
//! [`DatasetView`](crate::DatasetView).
//!
//! This module holds the shared standard-`rdf:` IRI const set, the membership
//! property parser, and the malformed-list error taxonomy. The traversal methods
//! themselves are **provided** methods on [`DatasetView`](crate::DatasetView)
//! (`rdf_list`, `rdf_container_members`, `members`) so every backend inherits one
//! id-native, graph-scoped, cycle-guarded, validating walker — no per-backend copy.

/// `rdf:Alt` — an alternatives Container class.
pub(crate) use purrdf_iri::vocab::rdf::ALT as RDF_ALT;
/// `rdf:Bag` — an unordered Container class.
pub(crate) use purrdf_iri::vocab::rdf::BAG as RDF_BAG;
/// `rdf:first` — the head edge of a Collection cons cell.
pub(crate) use purrdf_iri::vocab::rdf::FIRST as RDF_FIRST;
/// `rdf:nil` — the empty-list / list terminator resource.
pub(crate) use purrdf_iri::vocab::rdf::NIL as RDF_NIL;
/// `rdf:rest` — the tail edge of a Collection cons cell.
pub(crate) use purrdf_iri::vocab::rdf::REST as RDF_REST;
/// `rdf:Seq` — an ordered Container class.
pub(crate) use purrdf_iri::vocab::rdf::SEQ as RDF_SEQ;
/// `rdf:type` — used to recognize a typed Container.
pub(crate) use purrdf_iri::vocab::rdf::TYPE as RDF_TYPE;

/// The `rdf:_<n>` container-membership property prefix (`rdf:_1`, `rdf:_2`, …).
use purrdf_iri::vocab::rdf::MEMBER_PREFIX as RDF_MEMBER_PREFIX;

/// Parse the numeric suffix of an `rdf:_<n>` container-membership property IRI.
///
/// Returns `Some(n)` iff `iri` is exactly `rdf:_<n>` with `<n>` a decimal for a
/// **positive** integer with **no leading zeros** (the W3C container-membership
/// contract): `rdf:_1`, `rdf:_12`, … parse; `rdf:_0`, `rdf:_01`, the bare
/// `rdf:_`, a non-numeric or overflowing suffix, or an unrelated IRI yield `None`.
pub(crate) fn container_member_index(iri: &str) -> Option<u64> {
    let suffix = iri.strip_prefix(RDF_MEMBER_PREFIX)?;
    // A leading zero (`_0`, `_01`, …) is not a well-formed membership ordinal, and
    // the empty suffix (`rdf:_`) does not start with '0' but fails to parse below.
    if suffix.starts_with('0') {
        return None;
    }
    let n = suffix.parse::<u64>().ok()?;
    (n >= 1).then_some(n)
}

/// A malformed RDF Collection encountered while walking `rdf:first`/`rdf:rest`.
///
/// The list walker ([`DatasetView::rdf_list`](crate::DatasetView::rdf_list)) is
/// also a validator: cycles terminate gracefully, but a structurally broken cons
/// cell is a hard error carrying which invariant it violated.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RdfListError {
    /// A cons cell (a term on the `rdf:rest` chain) carries no `rdf:first` object.
    MissingFirst,
    /// A cons cell carries more than one `rdf:first` object (ambiguous head).
    MultipleFirst,
    /// An `rdf:rest` edge points at a term that is neither `rdf:nil` nor a cons
    /// cell (a term with no `rdf:first`/`rdf:rest`) — a dangling tail.
    DanglingRest,
    /// A cons cell carries more than one `rdf:rest` object (ambiguous tail).
    MultipleRest,
}

impl std::fmt::Display for RdfListError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let msg = match self {
            Self::MissingFirst => "rdf:List cons cell missing an rdf:first object",
            Self::MultipleFirst => "rdf:List cons cell with multiple rdf:first objects",
            Self::DanglingRest => {
                "rdf:List rdf:rest points at a term that is neither rdf:nil nor a cons cell"
            }
            Self::MultipleRest => "rdf:List cons cell with multiple rdf:rest objects",
        };
        f.write_str(msg)
    }
}

impl std::error::Error for RdfListError {}

impl purrdf_hash::error::StructuredError for RdfListError {
    purrdf_hash::error_visit! {
        MissingFirst => "rdf-list-missing-first" {},
        MultipleFirst => "rdf-list-multiple-first" {},
        DanglingRest => "rdf-list-dangling-rest" {},
        MultipleRest => "rdf-list-multiple-rest" {},
    }
}

/// Which invariant of an RDF Collection the strict walker
/// ([`DatasetView::rdf_list_strict`](crate::DatasetView::rdf_list_strict))
/// found broken, at [`ListError::node`].
///
/// RDF 1.2 Semantics §D.3 and SHACL 1.2 Core §1.4 define a well-formed list:
/// every cell has exactly one `rdf:first` and exactly one `rdf:rest`, the
/// `rdf:rest` chain reaches `rdf:nil` without revisiting a cell, and `rdf:nil`
/// itself has neither edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ListErrorKind {
    /// The `rdf:rest` chain returns to `node`, a cell already walked.
    Cycle,
    /// `node` is on the chain (the head, or an `rdf:rest` object that is not
    /// `rdf:nil`) and has no `rdf:first`.
    MissingFirst,
    /// `node` has more than one distinct `rdf:first` object.
    MultipleFirst,
    /// `node` has an `rdf:first` and no `rdf:rest`: the chain never ends.
    MissingRest,
    /// `node` has more than one distinct `rdf:rest` object.
    MultipleRest,
    /// `node` is `rdf:nil` and carries an `rdf:first` or `rdf:rest`.
    NonEmptyNil,
}

impl purrdf_hash::error::StructuredError for ListErrorKind {
    purrdf_hash::error_visit! {
        Cycle => "rdf-list-cycle" {},
        MissingFirst => "rdf-list-missing-first" {},
        MultipleFirst => "rdf-list-multiple-first" {},
        MissingRest => "rdf-list-missing-rest" {},
        MultipleRest => "rdf-list-multiple-rest" {},
        NonEmptyNil => "rdf-list-nonempty-nil" {},
    }
}

impl ListErrorKind {
    const fn describe(self) -> &'static str {
        match self {
            Self::Cycle => "its rdf:rest chain returns to a cell already walked",
            Self::MissingFirst => "a cell on its rdf:rest chain has no rdf:first",
            Self::MultipleFirst => "a cell has more than one rdf:first",
            Self::MissingRest => "a cell has no rdf:rest",
            Self::MultipleRest => "a cell has more than one rdf:rest",
            Self::NonEmptyNil => "rdf:nil carries an rdf:first or rdf:rest",
        }
    }
}

impl std::fmt::Display for ListErrorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.describe())
    }
}

/// A malformed RDF Collection: what was broken, where, and every member read
/// before the walk stopped.
///
/// `members` holds, in list order, the `rdf:first` object of every cell that
/// had exactly one. For [`ListErrorKind::MissingRest`] and
/// [`ListErrorKind::MultipleRest`] that includes `node`'s own member; for
/// [`ListErrorKind::Cycle`] it is each distinct cell's member once, the list a
/// reader that stops at the revisited cell would see. A caller whose
/// specification recovers from a variant (truncating at a cycle, say) reads
/// the recovered list from here instead of walking again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListError<Id = crate::ir::TermId> {
    /// What was broken.
    pub kind: ListErrorKind,
    /// The members read before the walk stopped (see the type docs).
    pub members: Vec<Id>,
    /// The cell (or `rdf:nil`) where the walk stopped.
    pub node: Id,
}

impl<Id> ListError<Id> {
    /// Preserve the fault and ordered prefix while changing its identifier domain.
    pub fn map<Mapped>(self, mut map: impl FnMut(Id) -> Mapped) -> ListError<Mapped> {
        let Self {
            kind,
            members,
            node,
        } = self;
        ListError {
            kind,
            members: members.into_iter().map(&mut map).collect(),
            node: map(node),
        }
    }
}

impl<Id: purrdf_hash::error::StructuredError> purrdf_hash::error::StructuredError
    for ListError<Id>
{
    purrdf_hash::error_visit! {
        @record self { kind, members, node } => "rdf-list-error" {
            "kind" => Record(&self.kind),
            "members" => List(self.members.iter().map(|member| purrdf_hash::error::ErrorValue::Record(member))),
            "node" => Record(&self.node),
        }
    }
}

impl<Id: std::fmt::Debug> std::fmt::Display for ListError<Id> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "malformed rdf:List: {} (at {:?}, after {} member(s))",
            self.kind.describe(),
            self.node,
            self.members.len()
        )
    }
}

impl<Id: std::fmt::Debug> std::error::Error for ListError<Id> {}

/// How many distinct objects one `(cell, predicate, ?)` edge has — the one
/// question the strict walker asks of an edge source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoleObject<Id> {
    /// No object.
    None,
    /// Exactly one distinct object.
    One(Id),
    /// Two or more distinct objects.
    Many,
}

impl<Id: Copy + Eq> SoleObject<Id> {
    /// Fold `objects` (repeats allowed: a statement asserted in several graphs
    /// is one object) into how many distinct ones there are, stopping at the
    /// second distinct one.
    pub fn of(objects: impl IntoIterator<Item = Id>) -> Self {
        let mut found = Self::None;
        for object in objects {
            found = found.and(object);
            if found == Self::Many {
                break;
            }
        }
        found
    }

    /// The count after one more object: a repeat of the one already seen
    /// changes nothing. For a source that reports objects through a callback
    /// rather than an iterator.
    #[must_use]
    pub fn and(self, object: Id) -> Self {
        match self {
            Self::None => Self::One(object),
            Self::One(existing) if existing != object => Self::Many,
            same => same,
        }
    }
}

/// Where a strict walk of an RDF Collection stopped, without the members: the
/// allocation-free counterpart of [`ListError`], yielded by [`RdfListWalk`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListFault<Id> {
    /// What was broken.
    pub kind: ListErrorKind,
    /// The cell (or `rdf:nil`) where the walk stopped.
    pub node: Id,
    /// How many of the members already yielded make up the list read before
    /// the walk stopped — [`ListError::members`]' length. It is every yielded
    /// member except for [`ListErrorKind::Cycle`], where the walk yields the
    /// members of the cycle's first cells a second time before it can tell it
    /// has come round, and only the first `members` are distinct cells.
    pub members: usize,
}

impl<Id: purrdf_hash::error::StructuredError> purrdf_hash::error::StructuredError
    for ListFault<Id>
{
    purrdf_hash::error_visit! {
        @record self { kind, node, members } => "rdf-list-fault" {
            "kind" => Record(&self.kind),
            "node" => Record(&self.node),
            "members" => Unsigned(self.members as u128),
        }
    }
}

/// The strict walker of an RDF Collection over any edge source, as an iterator
/// that allocates nothing: each item is the next member, in list order, and a
/// malformed collection ends the walk with one [`ListFault`] item.
///
/// This is the one walker every reader of a collection shares, so there is one
/// definition of a well-formed list (RDF 1.2 Semantics §D.3, SHACL 1.2 Core
/// §1.4): exactly one `rdf:first` and one `rdf:rest` per cell, a chain reaching
/// `rdf:nil` without revisiting a cell, and `rdf:nil` carrying neither edge.
/// [`walk_rdf_list`] and [`DatasetView::rdf_list_strict`](crate::DatasetView::rdf_list_strict)
/// collect it; a reader that must not allocate — a constraint evaluated once per
/// value node, say — counts or consumes it in place, and may stop early.
///
/// `first(cell)` and `rest(cell)` answer how many distinct `rdf:first` and
/// `rdf:rest` objects `cell` has, and `nil` is `rdf:nil`'s identifier (`None`
/// when the source holds no such term, so no chain can end). A source that is
/// not a single [`GraphMatch`](crate::GraphMatch) — a merge of graphs, an index
/// of its own, or a buffer of statements minted during a query — answers the
/// same two questions.
///
/// The cycle check allocates nothing: Brent's algorithm keeps one saved cell
/// and compares each step against it, so a cycle is found within twice the
/// walked length and a well-formed list costs no lookup beyond its own edges.
///
/// A member is yielded as soon as its cell's `rdf:first` is read and its
/// `rdf:rest` is known; a cell whose `rdf:rest` is missing or ambiguous still
/// yields its member before the fault, as [`ListError::members`] records it.
#[derive(Clone)]
pub struct RdfListWalk<Id, F, R> {
    head: Id,
    nil: Option<Id>,
    first: F,
    rest: R,
    /// The cell to read next; `None` once the walk has ended.
    cell: Option<Id>,
    /// A fault found after the member it follows was yielded.
    pending: Option<ListFault<Id>>,
    /// Brent: `saved` is compared against every cell; it jumps forward to the
    /// current cell whenever `steps` reaches `power`, which doubles.
    saved: Id,
    power: usize,
    steps: usize,
    /// Members yielded so far.
    yielded: usize,
}

purrdf_hash::debug_non_exhaustive!([Id: std::fmt::Debug, F, R] RdfListWalk<Id, F, R> { head, cell, yielded, pending });

/// One original cons cell and its member, or the fault that stopped the walk.
pub type ListStep<Id> = Result<(Id, Id), ListFault<Id>>;

impl<Id, F, R> RdfListWalk<Id, F, R>
where
    Id: Copy + Eq,
    F: FnMut(Id) -> SoleObject<Id>,
    R: FnMut(Id) -> SoleObject<Id>,
{
    /// Walk the collection headed by `head` (`rdf:nil` for the empty list).
    pub const fn new(head: Id, nil: Option<Id>, first: F, rest: R) -> Self {
        Self {
            head,
            nil,
            first,
            rest,
            cell: Some(head),
            pending: None,
            saved: head,
            power: 1,
            steps: 0,
            yielded: 0,
        }
    }

    fn fault(&mut self, kind: ListErrorKind, node: Id, members: usize) -> ListFault<Id> {
        self.cell = None;
        ListFault {
            kind,
            node,
            members,
        }
    }
}

impl<Id, F, R> RdfListWalk<Id, F, R>
where
    Id: Copy + Eq,
    F: FnMut(Id) -> SoleObject<Id>,
    R: FnMut(Id) -> SoleObject<Id>,
{
    /// Advance the native strict walk after admitting each concrete edge lookup.
    ///
    /// The callback also runs inside cycle-entry recovery. A failed step terminates
    /// this walk; no member from that step is published.
    ///
    /// # Errors
    /// Returns the original callback error before the refused lookup or step.
    pub fn try_next<E>(
        &mut self,
        progress: &mut impl FnMut(u64) -> Result<(), E>,
    ) -> Result<Option<Result<Id, ListFault<Id>>>, E> {
        self.try_next_with_cell(progress)
            .map(|next| next.map(|row| row.map(|(_, member)| member)))
    }

    /// Advance like [`Self::try_next`], retaining each member's original cell.
    /// Neither the terminator nor a cell without a member is yielded.
    ///
    /// # Errors
    /// Returns the original callback error before the refused lookup or step.
    pub fn try_next_with_cell<E>(
        &mut self,
        progress: &mut impl FnMut(u64) -> Result<(), E>,
    ) -> Result<Option<ListStep<Id>>, E> {
        let result = self.advance(progress);
        if result.is_err() {
            self.cell = None;
            self.pending = None;
        }
        result
    }

    fn advance<E>(
        &mut self,
        progress: &mut impl FnMut(u64) -> Result<(), E>,
    ) -> Result<Option<ListStep<Id>>, E> {
        progress(1)?;
        if let Some(fault) = self.pending.take() {
            return Ok(Some(Err(fault)));
        }
        let Some(cell) = self.cell else {
            return Ok(None);
        };
        if Some(cell) == self.nil {
            self.cell = None;
            progress(1)?;
            let first = (self.first)(cell);
            let nonempty = if first == SoleObject::None {
                progress(1)?;
                (self.rest)(cell) != SoleObject::None
            } else {
                true
            };
            if nonempty {
                return Ok(Some(Err(ListFault {
                    kind: ListErrorKind::NonEmptyNil,
                    node: cell,
                    members: self.yielded,
                })));
            }
            return Ok(None);
        }
        progress(1)?;
        let member = match (self.first)(cell) {
            SoleObject::None => {
                return Ok(Some(Err(self.fault(
                    ListErrorKind::MissingFirst,
                    cell,
                    self.yielded,
                ))));
            }
            SoleObject::Many => {
                return Ok(Some(Err(self.fault(
                    ListErrorKind::MultipleFirst,
                    cell,
                    self.yielded,
                ))));
            }
            SoleObject::One(member) => member,
        };
        self.yielded += 1;
        progress(1)?;
        let next = match (self.rest)(cell) {
            SoleObject::None => {
                self.pending = Some(self.fault(ListErrorKind::MissingRest, cell, self.yielded));
                return Ok(Some(Ok((cell, member))));
            }
            SoleObject::Many => {
                self.pending = Some(self.fault(ListErrorKind::MultipleRest, cell, self.yielded));
                return Ok(Some(Ok((cell, member))));
            }
            SoleObject::One(next) => next,
        };
        self.steps += 1;
        if next == self.saved {
            // `steps` is now the cycle's length: find where it starts (two
            // cursors `steps` apart meet at the first repeated cell) and count
            // each distinct cell's member once.
            let (prefix, entry) = cycle_start(self.head, self.steps, &mut self.rest, progress)?;
            let distinct = prefix + self.steps;
            self.pending = Some(self.fault(ListErrorKind::Cycle, entry, distinct));
            return Ok(Some(Ok((cell, member))));
        }
        if self.steps == self.power {
            self.saved = next;
            self.power *= 2;
            self.steps = 0;
        }
        self.cell = Some(next);
        Ok(Some(Ok((cell, member))))
    }
}

impl<Id, F, R> Iterator for RdfListWalk<Id, F, R>
where
    Id: Copy + Eq,
    F: FnMut(Id) -> SoleObject<Id>,
    R: FnMut(Id) -> SoleObject<Id>,
{
    type Item = Result<Id, ListFault<Id>>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.try_next(&mut |_| Ok::<(), core::convert::Infallible>(())) {
            Ok(item) => item,
            Err(never) => match never {},
        }
    }
}

/// The members of the RDF Collection headed by `head`, in list order, over any
/// edge source: [`RdfListWalk`] collected, the strict walker behind
/// [`DatasetView::rdf_list_strict`](crate::DatasetView::rdf_list_strict).
///
/// # Errors
///
/// [`ListError`] when the collection is malformed; see [`ListErrorKind`].
pub fn walk_rdf_list<Id: Copy + Eq>(
    head: Id,
    nil: Option<Id>,
    first: impl FnMut(Id) -> SoleObject<Id>,
    rest: impl FnMut(Id) -> SoleObject<Id>,
) -> Result<Vec<Id>, ListError<Id>> {
    walk_rdf_list_with_memory(
        head,
        nil,
        first,
        rest,
        &mut purrdf_lex::allocation::Memory::new(&mut purrdf_lex::allocation::Resident),
    )
    .expect("resident RDF list collection")
}

/// Collect the same strict iterator with before-growth physical admission.
/// Its returned members, including a malformed prefix, remain in the original
/// memory until the caller destroys them.
///
/// # Errors
/// Returns native storage refusal separately from malformed collection input.
pub fn walk_rdf_list_with_memory<Id: Copy + Eq, S: purrdf_lex::allocation::Admission + ?Sized>(
    head: Id,
    nil: Option<Id>,
    first: impl FnMut(Id) -> SoleObject<Id>,
    rest: impl FnMut(Id) -> SoleObject<Id>,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
) -> Result<Result<Vec<Id>, ListError<Id>>, purrdf_lex::allocation::StorageError> {
    match walk_rdf_list_with_control(head, nil, first, rest, memory, &mut |_| {
        Ok::<(), core::convert::Infallible>(())
    }) {
        Ok(result) => Ok(result),
        Err(purrdf_lex::control::ControlledError::Native(cause)) => Err(cause),
        Err(purrdf_lex::control::ControlledError::Control(never)) => match never {},
    }
}

/// Collect the native strict walk under original storage and work controls.
///
/// Checks the callback with zero units before any edge access, then admits each
/// native step and edge lookup, including cycle-entry recovery, before execution.
/// Returned members and malformed prefixes retain their original memory grant;
/// the caller keeps that grant alive until those buffers are destroyed.
///
/// # Errors
/// Returns physical refusal in `Native`, or the unchanged callback error in
/// `Control`. Either destroys partial collection buffers before refunding them.
/// Malformed RDF remains the inner native `ListError`, with its ordered prefix.
///
/// ```
/// use purrdf_core::collections::{SoleObject, walk_rdf_list_with_control};
/// use purrdf_lex::{allocation::{Memory, Resident}, control::ControlledError};
/// let mut resident = Resident;
/// let mut memory = Memory::new(&mut resident);
/// let result = walk_rdf_list_with_control(0_u32, Some(1),
///     |_| SoleObject::One(7), |_| SoleObject::One(1), &mut memory,
///     &mut |_| Err("stopped"));
/// assert!(matches!(result, Err(ControlledError::Control("stopped"))));
/// ```
pub fn walk_rdf_list_with_control<
    Id: Copy + Eq,
    S: purrdf_lex::allocation::Admission + ?Sized,
    E,
>(
    head: Id,
    nil: Option<Id>,
    first: impl FnMut(Id) -> SoleObject<Id>,
    rest: impl FnMut(Id) -> SoleObject<Id>,
    memory: &mut purrdf_lex::allocation::Memory<'_, S>,
    progress: &mut impl FnMut(u64) -> Result<(), E>,
) -> Result<
    Result<Vec<Id>, ListError<Id>>,
    purrdf_lex::control::ControlledError<purrdf_lex::allocation::StorageError, E>,
> {
    use purrdf_lex::control::ControlledError;
    progress(0).map_err(ControlledError::Control)?;
    memory.try_scope(|memory| {
        let mut members = Vec::new();
        let mut walk = RdfListWalk::new(head, nil, first, rest);
        while let Some(item) = walk.try_next(progress).map_err(ControlledError::Control)? {
            match item {
                Ok(member) => memory
                    .push(&mut members, member)
                    .map_err(ControlledError::Native)?,
                Err(fault) => {
                    members.truncate(fault.members);
                    return Ok(Err(ListError {
                        kind: fault.kind,
                        members,
                        node: fault.node,
                    }));
                }
            }
        }
        Ok(Ok(members))
    })
}

/// Where a cycle of length `length` on the `rdf:rest` chain from `head`
/// begins: the number of cells before it, and its first cell. Two cursors
/// `length` cells apart meet exactly there. Every cell they visit was already
/// validated by the walk that found the cycle, so each has one `rdf:rest`.
fn cycle_start<Id: Copy + Eq, E>(
    head: Id,
    length: usize,
    rest: &mut impl FnMut(Id) -> SoleObject<Id>,
    progress: &mut impl FnMut(u64) -> Result<(), E>,
) -> Result<(usize, Id), E> {
    let mut step = |cell: Id| -> Result<Id, E> {
        progress(1)?;
        Ok(match rest(cell) {
            SoleObject::One(next) => next,
            SoleObject::None | SoleObject::Many => {
                unreachable!("the walk validated every cell on the cycle")
            }
        })
    };
    let mut ahead = head;
    for _ in 0..length {
        ahead = step(ahead)?;
    }
    let (mut behind, mut prefix) = (head, 0);
    while behind != ahead {
        behind = step(behind)?;
        ahead = step(ahead)?;
        prefix += 1;
    }
    Ok((prefix, behind))
}

/// The three terms an RDF Collection is written with, in a caller's term
/// type: `rdf:first`, `rdf:rest` and `rdf:nil`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListVocab<T> {
    /// `rdf:first`.
    pub first: T,
    /// `rdf:rest`.
    pub rest: T,
    /// `rdf:nil`.
    pub nil: T,
}

impl ListVocab<crate::ir::TermValue> {
    /// The three terms as owned [`TermValue`](crate::ir::TermValue) IRIs.
    #[must_use]
    pub fn term_values() -> Self {
        use crate::ir::TermValue;
        Self {
            first: TermValue::iri(RDF_FIRST),
            rest: TermValue::iri(RDF_REST),
            nil: TermValue::iri(RDF_NIL),
        }
    }
}

impl ListVocab<crate::model::RdfTerm> {
    /// The three terms as owned-model [`RdfTerm`](crate::model::RdfTerm) IRIs.
    #[must_use]
    pub fn rdf_terms() -> Self {
        use crate::model::RdfTerm;
        Self {
            first: RdfTerm::iri(RDF_FIRST),
            rest: RdfTerm::iri(RDF_REST),
            nil: RdfTerm::iri(RDF_NIL),
        }
    }
}

/// Write `members` as an RDF Collection and return its head: `rdf:nil` for
/// no members, else the first cell.
///
/// `cell(i)` mints the `i`-th cell (a blank node or an IRI, in the caller's
/// scheme), called once per member in order; `emit(subject, predicate,
/// object)` receives, per cell, its `rdf:first` statement and then its
/// `rdf:rest` statement, whose object is the next cell or `rdf:nil`. The
/// caller links the head from wherever the list hangs, and adds any further
/// statements about the cells (an `rdf:type rdf:List`, say) in `emit`.
///
/// Generic over the term type, so one construction serves a builder keyed by
/// ids, an owned-term quad list and a CONSTRUCT buffer alike.
///
/// ```
/// use purrdf_core::collections::{ListVocab, build_rdf_list};
///
/// let vocab = ListVocab { first: "first", rest: "rest", nil: "nil" };
/// let mut triples = Vec::new();
/// let cells = ["c0", "c1"];
/// let head = build_rdf_list(["a", "b"], &vocab, |i| cells[i], |s, p, o| triples.push((s, p, o)));
/// assert_eq!(head, "c0");
/// assert_eq!(
///     triples,
///     [("c0", "first", "a"), ("c0", "rest", "c1"), ("c1", "first", "b"), ("c1", "rest", "nil")]
/// );
/// let empty = build_rdf_list(Vec::<&str>::new(), &vocab, |i| cells[i], |_, _, _| unreachable!());
/// assert_eq!(empty, "nil");
/// ```
pub fn build_rdf_list<T, I>(
    members: I,
    vocab: &ListVocab<T>,
    mut cell: impl FnMut(usize) -> T,
    mut emit: impl FnMut(T, T, T),
) -> T
where
    T: Clone,
    I: IntoIterator<Item = T>,
{
    try_build_rdf_list(
        members,
        vocab,
        |index| Ok::<_, core::convert::Infallible>(cell(index)),
        |subject, predicate, object| {
            emit(subject, predicate, object);
            Ok(())
        },
    )
    .expect("infallible RDF list callbacks cannot fail")
}

/// Build an RDF list with fallible cell allocation and statement emission.
///
/// Allocation and emission follow [`build_rdf_list`]'s order. The first error
/// stops the construction immediately; a caller requiring atomic publication
/// stages the emitted statements until this returns successfully.
///
/// # Errors
///
/// Returns the first error from `cell` or `emit`.
pub fn try_build_rdf_list<T, I, E>(
    members: I,
    vocab: &ListVocab<T>,
    cell: impl FnMut(usize) -> Result<T, E>,
    emit: impl FnMut(T, T, T) -> Result<(), E>,
) -> Result<T, E>
where
    T: Clone,
    I: IntoIterator<Item = T>,
{
    try_build_rdf_list_with_copy(members, vocab, cell, |value| Ok(value.clone()), emit)
}

/// Build through the original cell/emission order with a fallible owned copy.
/// Native callers supply their retained payload factory for every copied cell,
/// predicate and nil term; the resident wrapper supplies Clone.
///
/// # Errors
/// Returns the first cell, copy or emission error.
pub fn try_build_rdf_list_with_copy<T, I, E>(
    members: I,
    vocab: &ListVocab<T>,
    mut cell: impl FnMut(usize) -> Result<T, E>,
    mut copy: impl FnMut(&T) -> Result<T, E>,
    mut emit: impl FnMut(T, T, T) -> Result<(), E>,
) -> Result<T, E>
where
    I: IntoIterator<Item = T>,
{
    let mut members = members.into_iter().peekable();
    if members.peek().is_none() {
        return copy(&vocab.nil);
    }
    let head = cell(0)?;
    let mut current = copy(&head)?;
    let mut index = 0;
    while let Some(member) = members.next() {
        emit(copy(&current)?, copy(&vocab.first)?, member)?;
        if members.peek().is_none() {
            // Preserve the necessary nil-before-rest copy order, moving the
            // terminator directly into its final row. No unused copied nil is
            // left as current after the expansion has finished.
            let nil = copy(&vocab.nil)?;
            emit(current, copy(&vocab.rest)?, nil)?;
            return Ok(head);
        }
        index += 1;
        let next = cell(index)?;
        emit(current, copy(&vocab.rest)?, copy(&next)?)?;
        current = next;
    }
    Ok(head)
}

/// How a well-formed list cell is referenced, as [`convertible_list_cells`]
/// asks it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListCellUse<Id> {
    /// The cell's one reference is the `rdf:rest` of the cell `Id`: the walk
    /// back towards the head continues there.
    RestOf(Id),
    /// The cell's one reference is under any other predicate: the cell is the
    /// head of the `@list` that reference's value becomes.
    Head,
}

/// The cells of the RDF lists a JSON-LD serialization writes as `@list`
/// values — JSON-LD 1.1 Processing Algorithms and API §8.4.2 (Serialize RDF as
/// JSON-LD), step 6.4 — so the cells it does not write as node objects.
///
/// For each usage of `rdf:nil` as the `rdf:rest` of a cell (`tails`, the
/// subjects of `(?, rdf:rest, rdf:nil)` in the graph being serialized), the
/// algorithm walks back towards the list's head while the cell "represents a
/// well-formed list node", and the cells it passes become the `@list` of the
/// value that referenced the last of them. `well_formed(cell)` is that test in
/// the caller's data model: `None` unless `cell` is a blank node, referenced
/// exactly once, with exactly one `rdf:first` and one `rdf:rest` and nothing
/// else; otherwise how that one reference is made. A cell referenced as the
/// `rdf:rest` of another cell continues the walk there; any other reference
/// ends it with the cell as the head. A cell already converted ends a walk too,
/// so a caller's oracle that is not a function of the graph cannot loop.
///
/// This is the one implementation of that walk: the JSON-LD serializer and
/// every other projection that writes lists as JSON-LD `@list` values share
/// the step's reading, including where it keeps a partial list (a well-formed
/// suffix whose head's predecessor is not a well-formed cell).
///
/// ```
/// use purrdf_core::collections::{ListCellUse, convertible_list_cells};
///
/// // s p c0 . c0 rest c1 . c1 rest nil — both cells well formed.
/// let cells = convertible_list_cells(["c1"], |cell| match cell {
///     "c1" => Some(ListCellUse::RestOf("c0")),
///     "c0" => Some(ListCellUse::Head),
///     _ => None,
/// });
/// assert!(cells.contains("c0") && cells.contains("c1"));
/// ```
pub fn convertible_list_cells<Id: Copy + Eq + std::hash::Hash>(
    tails: impl IntoIterator<Item = Id>,
    mut well_formed: impl FnMut(Id) -> Option<ListCellUse<Id>>,
) -> crate::FastSet<Id> {
    let mut cells = crate::FastSet::default();
    for tail in tails {
        let mut node = tail;
        while !cells.contains(&node)
            && let Some(usage) = well_formed(node)
        {
            cells.insert(node);
            match usage {
                ListCellUse::RestOf(previous) => node = previous,
                ListCellUse::Head => break,
            }
        }
    }
    cells
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::{RdfDatasetBuilder, TermId};
    use crate::model::RdfLiteral;
    use crate::{BlankScope, DatasetView, GraphMatch};

    /// The RDF namespace (`rdf:`) prefix, for building fixture IRIs.
    use purrdf_iri::vocab::rdf::NS as RDF_NS;

    fn iri(b: &mut RdfDatasetBuilder, n: &str) -> TermId {
        b.intern_iri(&format!("http://example.org/{n}")).unwrap()
    }

    fn rdf(b: &mut RdfDatasetBuilder, local: &str) -> TermId {
        b.intern_iri(&format!("{RDF_NS}{local}")).unwrap()
    }

    #[test]
    fn container_member_index_parses_suffix() {
        assert_eq!(container_member_index(RDF_FIRST), None);
        assert_eq!(container_member_index(&format!("{RDF_NS}_1")), Some(1));
        assert_eq!(container_member_index(&format!("{RDF_NS}_42")), Some(42));
        assert_eq!(container_member_index(&format!("{RDF_NS}_")), None);
        assert_eq!(container_member_index(&format!("{RDF_NS}_x")), None);
        assert_eq!(container_member_index("http://example.org/_1"), None);
        // W3C: the ordinal is a positive integer with no leading zeros.
        assert_eq!(container_member_index(&format!("{RDF_NS}_12")), Some(12));
        assert_eq!(container_member_index(&format!("{RDF_NS}_0")), None);
        assert_eq!(container_member_index(&format!("{RDF_NS}_01")), None);
        assert_eq!(container_member_index(&format!("{RDF_NS}_007")), None);
    }

    #[test]
    fn rdf_list_error_display_and_error() {
        // Display renders a distinct message per variant and the type is an Error.
        let e: &dyn std::error::Error = &RdfListError::MissingFirst;
        assert!(e.to_string().contains("rdf:first"));
        assert_ne!(
            RdfListError::MissingFirst.to_string(),
            RdfListError::MultipleFirst.to_string()
        );
        assert!(RdfListError::DanglingRest.to_string().contains("rdf:rest"));
    }

    /// Build a proper Collection `( members… )` in `graph`, returning its head cell
    /// id. Each cons cell is a fresh blank node under a caller-unique `tag` prefix so
    /// separate lists never share a cell.
    fn build_list_tagged(
        b: &mut RdfDatasetBuilder,
        tag: &str,
        members: &[TermId],
        graph: Option<TermId>,
    ) -> TermId {
        let first = rdf(b, "first");
        let rest = rdf(b, "rest");
        let nil = rdf(b, "nil");
        // Fold from the tail so each cell's rest is already built.
        let mut tail = nil;
        for (i, &m) in members.iter().enumerate().rev() {
            let cell = b
                .intern_blank(&format!("{tag}_cell{i}"), BlankScope::DEFAULT)
                .unwrap();
            b.push_quad(cell, first, m, graph).unwrap();
            b.push_quad(cell, rest, tail, graph).unwrap();
            tail = cell;
        }
        tail
    }

    /// A single-list convenience wrapper over [`build_list_tagged`].
    fn build_list(b: &mut RdfDatasetBuilder, members: &[TermId], graph: Option<TermId>) -> TermId {
        build_list_tagged(b, "l", members, graph)
    }

    #[test]
    fn ordered_collection_in_order() {
        let mut b = RdfDatasetBuilder::new();
        let a = iri(&mut b, "a");
        let bb = iri(&mut b, "b");
        let c = iri(&mut b, "c");
        let head = build_list(&mut b, &[a, bb, c], None);
        let ds = b.freeze().expect("freeze");
        assert_eq!(
            ds.rdf_list(head, GraphMatch::Any).expect("well-formed"),
            vec![a, bb, c]
        );
    }

    #[test]
    fn nested_and_blank_members_walk() {
        let mut b = RdfDatasetBuilder::new();
        let x = iri(&mut b, "x");
        let blank = b.intern_blank("member", BlankScope::DEFAULT).unwrap();
        // Inner list ( x ), then outer ( _:member ( x ) ). Distinct tags keep the
        // two lists' cons cells disjoint.
        let inner = build_list_tagged(&mut b, "inner", &[x], None);
        let outer = build_list_tagged(&mut b, "outer", &[blank, inner], None);
        let ds = b.freeze().expect("freeze");
        let outer_members = ds.rdf_list(outer, GraphMatch::Any).expect("well-formed");
        assert_eq!(outer_members, vec![blank, inner]);
        // The nested list head itself walks to its own single member.
        assert_eq!(
            ds.rdf_list(inner, GraphMatch::Any).expect("well-formed"),
            vec![x]
        );
    }

    #[test]
    fn cyclic_rest_terminates_truncated() {
        let mut b = RdfDatasetBuilder::new();
        let first = rdf(&mut b, "first");
        let rest = rdf(&mut b, "rest");
        let a = iri(&mut b, "a");
        let bb = iri(&mut b, "b");
        let c0 = b.intern_blank("c0", BlankScope::DEFAULT).unwrap();
        let c1 = b.intern_blank("c1", BlankScope::DEFAULT).unwrap();
        // c0 -> a -> c1 -> b -> back to c0 (a rest cycle).
        b.push_quad(c0, first, a, None).unwrap();
        b.push_quad(c0, rest, c1, None).unwrap();
        b.push_quad(c1, first, bb, None).unwrap();
        b.push_quad(c1, rest, c0, None).unwrap();
        let ds = b.freeze().expect("freeze");
        // Terminates (no infinite loop), truncated at the revisited cell.
        assert_eq!(
            ds.rdf_list(c0, GraphMatch::Any).expect("cycle is graceful"),
            vec![a, bb]
        );
    }

    #[test]
    fn self_cycle_at_head_terminates() {
        let mut b = RdfDatasetBuilder::new();
        let first = rdf(&mut b, "first");
        let rest = rdf(&mut b, "rest");
        let a = iri(&mut b, "a");
        let head = b.intern_blank("head", BlankScope::DEFAULT).unwrap();
        b.push_quad(head, first, a, None).unwrap();
        b.push_quad(head, rest, head, None).unwrap(); // rest points at itself
        let ds = b.freeze().expect("freeze");
        assert_eq!(
            ds.rdf_list(head, GraphMatch::Any).expect("graceful"),
            vec![a]
        );
    }

    #[test]
    fn malformed_missing_first_is_error() {
        let mut b = RdfDatasetBuilder::new();
        let first = rdf(&mut b, "first");
        let rest = rdf(&mut b, "rest");
        let nil = rdf(&mut b, "nil");
        let a = iri(&mut b, "a");
        // A well-formed cell (so the rdf:first vocabulary is present in the dataset)…
        let good = b.intern_blank("good", BlankScope::DEFAULT).unwrap();
        b.push_quad(good, first, a, None).unwrap();
        b.push_quad(good, rest, nil, None).unwrap();
        // …and the cell under test: an rdf:rest but no rdf:first.
        let head = b.intern_blank("head", BlankScope::DEFAULT).unwrap();
        b.push_quad(head, rest, nil, None).unwrap();
        let ds = b.freeze().expect("freeze");
        assert_eq!(
            ds.rdf_list(head, GraphMatch::Any),
            Err(RdfListError::MissingFirst)
        );
    }

    #[test]
    fn malformed_multiple_first_is_error() {
        let mut b = RdfDatasetBuilder::new();
        let first = rdf(&mut b, "first");
        let rest = rdf(&mut b, "rest");
        let nil = rdf(&mut b, "nil");
        let a = iri(&mut b, "a");
        let bb = iri(&mut b, "b");
        let head = b.intern_blank("head", BlankScope::DEFAULT).unwrap();
        b.push_quad(head, first, a, None).unwrap();
        b.push_quad(head, first, bb, None).unwrap(); // two rdf:first — ambiguous
        b.push_quad(head, rest, nil, None).unwrap();
        let ds = b.freeze().expect("freeze");
        assert_eq!(
            ds.rdf_list(head, GraphMatch::Any),
            Err(RdfListError::MultipleFirst)
        );
    }

    #[test]
    fn malformed_dangling_rest_is_error() {
        let mut b = RdfDatasetBuilder::new();
        let first = rdf(&mut b, "first");
        let rest = rdf(&mut b, "rest");
        let a = iri(&mut b, "a");
        let dangling = iri(&mut b, "dangling"); // a plain IRI, not nil, not a cell
        let head = b.intern_blank("head", BlankScope::DEFAULT).unwrap();
        b.push_quad(head, first, a, None).unwrap();
        b.push_quad(head, rest, dangling, None).unwrap();
        let ds = b.freeze().expect("freeze");
        assert_eq!(
            ds.rdf_list(head, GraphMatch::Any),
            Err(RdfListError::DanglingRest)
        );
    }

    #[test]
    fn terminator_taxonomy_empty() {
        let mut b = RdfDatasetBuilder::new();
        let nil = rdf(&mut b, "nil");
        let plain = iri(&mut b, "plain"); // an IRI with no list structure
        let lit = b.intern_literal(RdfLiteral::simple("hello")).unwrap();
        // Give the dataset the list vocabulary so the walker's IRIs resolve.
        let first = rdf(&mut b, "first");
        let some_cell = b.intern_blank("c", BlankScope::DEFAULT).unwrap();
        b.push_quad(some_cell, first, plain, None).unwrap();
        let ds = b.freeze().expect("freeze");
        assert_eq!(
            ds.rdf_list(nil, GraphMatch::Any).expect("nil"),
            [] as [_; 0]
        );
        assert_eq!(
            ds.rdf_list(plain, GraphMatch::Any).expect("plain"),
            [] as [_; 0]
        );
        assert_eq!(
            ds.rdf_list(lit, GraphMatch::Any).expect("literal"),
            [] as [_; 0]
        );
    }

    #[test]
    fn container_members_numeric_order_with_gap() {
        let mut b = RdfDatasetBuilder::new();
        let type_p = rdf(&mut b, "type");
        let seq = rdf(&mut b, "Seq");
        let m1 = rdf(&mut b, "_1");
        let m2 = rdf(&mut b, "_2");
        let m3 = rdf(&mut b, "_3");
        let x = iri(&mut b, "x");
        let y = iri(&mut b, "y");
        let z = iri(&mut b, "z");
        let bag = b.intern_blank("container", BlankScope::DEFAULT).unwrap();
        b.push_quad(bag, type_p, seq, None).unwrap();
        // Insert out of order and with a gap in the ordinals.
        b.push_quad(bag, m1, x, None).unwrap();
        b.push_quad(bag, m3, z, None).unwrap();
        b.push_quad(bag, m2, y, None).unwrap();
        let ds = b.freeze().expect("freeze");
        assert_eq!(
            ds.rdf_container_members(bag, GraphMatch::Any),
            vec![x, y, z]
        );
    }

    #[test]
    fn members_dispatch_collection_vs_container() {
        let mut b = RdfDatasetBuilder::new();
        let a = iri(&mut b, "a");
        let bb = iri(&mut b, "b");
        let list_head = build_list(&mut b, &[a, bb], None);

        let type_p = rdf(&mut b, "type");
        let bag_class = rdf(&mut b, "Bag");
        let m1 = rdf(&mut b, "_1");
        let x = iri(&mut b, "x");
        let container = b.intern_blank("container", BlankScope::DEFAULT).unwrap();
        b.push_quad(container, type_p, bag_class, None).unwrap();
        b.push_quad(container, m1, x, None).unwrap();

        // A term that is neither a list nor a container.
        let plain = iri(&mut b, "plain");

        let ds = b.freeze().expect("freeze");
        assert_eq!(
            ds.members(list_head, GraphMatch::Any).expect("collection"),
            vec![a, bb]
        );
        assert_eq!(
            ds.members(container, GraphMatch::Any).expect("container"),
            vec![x]
        );
        assert_eq!(
            ds.members(plain, GraphMatch::Any).expect("neither"),
            [] as [_; 0]
        );
    }

    #[test]
    fn graph_scoping_isolates_lists() {
        let mut b = RdfDatasetBuilder::new();
        let g = iri(&mut b, "g");
        let a = iri(&mut b, "a");
        // A list that lives ONLY in the named graph g.
        let head = build_list(&mut b, &[a], Some(g));
        let ds = b.freeze().expect("freeze");
        // Visible when scoped to g (or Any), invisible from the default graph.
        assert_eq!(
            ds.rdf_list(head, GraphMatch::Named(g)).expect("named"),
            vec![a]
        );
        assert_eq!(ds.rdf_list(head, GraphMatch::Any).expect("any"), vec![a]);
        assert_eq!(
            ds.rdf_list(head, GraphMatch::Default)
                .expect("default empty"),
            [] as [_; 0]
        );
    }

    fn strict(ds: &crate::ir::RdfDataset, head: TermId) -> Result<Vec<TermId>, ListError> {
        ds.rdf_list_strict(head, GraphMatch::Any)
    }

    #[test]
    fn two_rdf_rest_edges_are_refused() {
        let mut b = RdfDatasetBuilder::new();
        let (first, rest, nil) = (
            rdf(&mut b, "first"),
            rdf(&mut b, "rest"),
            rdf(&mut b, "nil"),
        );
        let a = iri(&mut b, "a");
        let head = b.intern_blank("head", BlankScope::DEFAULT).unwrap();
        let other = b.intern_blank("other", BlankScope::DEFAULT).unwrap();
        b.push_quad(head, first, a, None).unwrap();
        b.push_quad(head, rest, nil, None).unwrap();
        b.push_quad(head, rest, other, None).unwrap();
        b.push_quad(other, first, a, None).unwrap();
        b.push_quad(other, rest, nil, None).unwrap();
        let ds = b.freeze().expect("freeze");
        assert_eq!(
            strict(&ds, head),
            Err(ListError {
                kind: ListErrorKind::MultipleRest,
                members: vec![a],
                node: head,
            })
        );
        // The lenient reading refuses it too rather than picking one tail.
        assert_eq!(
            ds.rdf_list(head, GraphMatch::Any),
            Err(RdfListError::MultipleRest)
        );
    }

    #[test]
    fn a_well_formed_three_element_list_walks() {
        let mut b = RdfDatasetBuilder::new();
        let (a, bb, c) = (iri(&mut b, "a"), iri(&mut b, "b"), iri(&mut b, "c"));
        let head = build_list(&mut b, &[a, bb, c], None);
        let ds = b.freeze().expect("freeze");
        assert_eq!(strict(&ds, head), Ok(vec![a, bb, c]));
    }

    #[test]
    fn an_rdf_nil_head_is_the_empty_list() {
        let mut b = RdfDatasetBuilder::new();
        let nil = rdf(&mut b, "nil");
        let ds = b.freeze().expect("freeze");
        assert_eq!(strict(&ds, nil), Ok(Vec::new()));
    }

    #[test]
    fn cells_typed_rdf_list_and_annotated_still_walk() {
        let mut b = RdfDatasetBuilder::new();
        let (a, bb) = (iri(&mut b, "a"), iri(&mut b, "b"));
        let head = build_list(&mut b, &[a, bb], None);
        let (first, ty, list) = (
            rdf(&mut b, "first"),
            rdf(&mut b, "type"),
            rdf(&mut b, "List"),
        );
        let note = iri(&mut b, "note");
        let reifier = iri(&mut b, "reifier");
        let text = b
            .intern_literal(RdfLiteral::simple("the first member"))
            .unwrap();
        b.push_quad(head, ty, list, None).unwrap();
        b.push_quad(head, note, text, None).unwrap();
        let statement = b.intern_triple(head, first, a).unwrap();
        b.push_reifier(reifier, statement).unwrap();
        b.push_annotation(reifier, note, text).unwrap();
        let ds = b.freeze().expect("freeze");
        assert_eq!(strict(&ds, head), Ok(vec![a, bb]));
    }

    #[test]
    fn iri_named_cells_walk() {
        let mut b = RdfDatasetBuilder::new();
        let (first, rest, nil) = (
            rdf(&mut b, "first"),
            rdf(&mut b, "rest"),
            rdf(&mut b, "nil"),
        );
        let (a, bb) = (iri(&mut b, "a"), iri(&mut b, "b"));
        let (c0, c1) = (iri(&mut b, "cell0"), iri(&mut b, "cell1"));
        b.push_quad(c0, first, a, None).unwrap();
        b.push_quad(c0, rest, c1, None).unwrap();
        b.push_quad(c1, first, bb, None).unwrap();
        b.push_quad(c1, rest, nil, None).unwrap();
        let ds = b.freeze().expect("freeze");
        assert_eq!(strict(&ds, c0), Ok(vec![a, bb]));
    }

    #[test]
    fn literal_and_triple_term_members_walk() {
        let mut b = RdfDatasetBuilder::new();
        let literal = b.intern_literal(RdfLiteral::simple("x")).unwrap();
        let (s, p, o) = (iri(&mut b, "s"), iri(&mut b, "p"), iri(&mut b, "o"));
        let triple = b.intern_triple(s, p, o).unwrap();
        let head = build_list(&mut b, &[literal, triple], None);
        let ds = b.freeze().expect("freeze");
        assert_eq!(strict(&ds, head), Ok(vec![literal, triple]));
    }

    #[test]
    fn a_statement_in_several_graphs_is_one_edge() {
        let mut b = RdfDatasetBuilder::new();
        let (first, rest, nil) = (
            rdf(&mut b, "first"),
            rdf(&mut b, "rest"),
            rdf(&mut b, "nil"),
        );
        let a = iri(&mut b, "a");
        let (g1, g2) = (iri(&mut b, "g1"), iri(&mut b, "g2"));
        let head = b.intern_blank("head", BlankScope::DEFAULT).unwrap();
        for g in [g1, g2] {
            b.push_quad(head, first, a, Some(g)).unwrap();
            b.push_quad(head, rest, nil, Some(g)).unwrap();
        }
        let ds = b.freeze().expect("freeze");
        assert_eq!(strict(&ds, head), Ok(vec![a]));
        assert_eq!(ds.objects(head, first, GraphMatch::Any), vec![a]);
        assert_eq!(ds.objects(head, first, GraphMatch::Named(g1)), vec![a]);
        assert_eq!(ds.objects(head, first, GraphMatch::Default), Vec::new());
    }

    #[test]
    fn a_cycle_is_refused_with_each_cell_read_once() {
        let mut b = RdfDatasetBuilder::new();
        let (first, rest) = (rdf(&mut b, "first"), rdf(&mut b, "rest"));
        let members: Vec<TermId> = (0..7).map(|i| iri(&mut b, &format!("m{i}"))).collect();
        let cells: Vec<TermId> = (0..7)
            .map(|i| {
                b.intern_blank(&format!("c{i}"), BlankScope::DEFAULT)
                    .unwrap()
            })
            .collect();
        // c0 → … → c6 → c2: a prefix of two cells and a cycle of five.
        for i in 0..7 {
            b.push_quad(cells[i], first, members[i], None).unwrap();
            let next = if i == 6 { cells[2] } else { cells[i + 1] };
            b.push_quad(cells[i], rest, next, None).unwrap();
        }
        let ds = b.freeze().expect("freeze");
        assert_eq!(
            strict(&ds, cells[0]),
            Err(ListError {
                kind: ListErrorKind::Cycle,
                members,
                node: cells[2],
            })
        );
        // Every length of prefix and cycle is found with the right entry.
        for prefix in 0..5_usize {
            for cycle in 1..9_usize {
                let mut b = RdfDatasetBuilder::new();
                let (first, rest) = (rdf(&mut b, "first"), rdf(&mut b, "rest"));
                let total = prefix + cycle;
                let cells: Vec<TermId> = (0..total)
                    .map(|i| {
                        b.intern_blank(&format!("c{i}"), BlankScope::DEFAULT)
                            .unwrap()
                    })
                    .collect();
                let m = iri(&mut b, "m");
                for i in 0..total {
                    b.push_quad(cells[i], first, m, None).unwrap();
                    let next = if i + 1 == total {
                        cells[prefix]
                    } else {
                        cells[i + 1]
                    };
                    b.push_quad(cells[i], rest, next, None).unwrap();
                }
                let ds = b.freeze().expect("freeze");
                let error = strict(&ds, cells[0]).expect_err("a cycle");
                assert_eq!(error.kind, ListErrorKind::Cycle);
                assert_eq!(error.node, cells[prefix], "{prefix} {cycle}");
                assert_eq!(error.members.len(), total, "{prefix} {cycle}");
            }
        }
    }

    #[test]
    fn missing_edges_are_refused_and_the_error_names_the_cell() {
        let mut b = RdfDatasetBuilder::new();
        let (first, rest) = (rdf(&mut b, "first"), rdf(&mut b, "rest"));
        let a = iri(&mut b, "a");
        let no_rest = b.intern_blank("no_rest", BlankScope::DEFAULT).unwrap();
        b.push_quad(no_rest, first, a, None).unwrap();
        let plain = iri(&mut b, "plain");
        let to_plain = b.intern_blank("to_plain", BlankScope::DEFAULT).unwrap();
        b.push_quad(to_plain, first, a, None).unwrap();
        b.push_quad(to_plain, rest, plain, None).unwrap();
        let ds = b.freeze().expect("freeze");
        assert_eq!(
            strict(&ds, no_rest),
            Err(ListError {
                kind: ListErrorKind::MissingRest,
                members: vec![a],
                node: no_rest,
            })
        );
        assert_eq!(
            strict(&ds, to_plain),
            Err(ListError {
                kind: ListErrorKind::MissingFirst,
                members: vec![a],
                node: plain,
            })
        );
        // The lenient reading keeps its recoveries.
        assert_eq!(ds.rdf_list(no_rest, GraphMatch::Any), Ok(vec![a]));
        assert_eq!(
            ds.rdf_list(to_plain, GraphMatch::Any),
            Err(RdfListError::DanglingRest)
        );
        assert_eq!(
            strict(&ds, plain).map_err(|e| e.kind),
            Err(ListErrorKind::MissingFirst)
        );
        assert_eq!(ds.rdf_list(plain, GraphMatch::Any), Ok(Vec::new()));
        let _ = rest;
    }

    #[test]
    fn an_rdf_nil_with_edges_is_refused_and_a_bare_one_is_read() {
        let mut b = RdfDatasetBuilder::new();
        let (first, nil) = (rdf(&mut b, "first"), rdf(&mut b, "nil"));
        let a = iri(&mut b, "a");
        let head = build_list(&mut b, &[a], None);
        b.push_quad(nil, first, a, None).unwrap();
        let ds = b.freeze().expect("freeze");
        assert_eq!(
            strict(&ds, head),
            Err(ListError {
                kind: ListErrorKind::NonEmptyNil,
                members: vec![a],
                node: nil,
            })
        );
        let mut b = RdfDatasetBuilder::new();
        let a = iri(&mut b, "a");
        let head = build_list(&mut b, &[a], None);
        let ds = b.freeze().expect("freeze");
        assert_eq!(strict(&ds, head), Ok(vec![a]));
    }

    #[test]
    fn a_built_list_walks_back_to_its_members() {
        let mut b = RdfDatasetBuilder::new();
        let vocab = ListVocab {
            first: rdf(&mut b, "first"),
            rest: rdf(&mut b, "rest"),
            nil: rdf(&mut b, "nil"),
        };
        let members: Vec<TermId> = (0..4).map(|i| iri(&mut b, &format!("m{i}"))).collect();
        let cells: Vec<TermId> = (0..4)
            .map(|i| {
                b.intern_blank(&format!("cell{i}"), BlankScope::DEFAULT)
                    .unwrap()
            })
            .collect();
        let mut quads = Vec::new();
        let head = build_rdf_list(
            members.iter().copied(),
            &vocab,
            |i| cells[i],
            |s, p, o| {
                quads.push((s, p, o));
            },
        );
        assert_eq!(head, cells[0]);
        assert_eq!(quads.len(), 8);
        for (s, p, o) in quads {
            b.push_quad(s, p, o, None).unwrap();
        }
        let empty = build_rdf_list(
            Vec::new(),
            &vocab,
            |_| unreachable!(),
            |_, _, _| unreachable!(),
        );
        assert_eq!(empty, vocab.nil);
        let ds = b.freeze().expect("freeze");
        assert_eq!(strict(&ds, head), Ok(members));
        assert_eq!(strict(&ds, empty), Ok(Vec::new()));
    }

    #[test]
    fn a_list_of_owned_terms_is_built_with_the_rdf_vocabulary() {
        use crate::ir::TermValue;
        let vocab = ListVocab::term_values();
        let mut triples = Vec::new();
        let head = build_rdf_list(
            [TermValue::simple_literal("x")],
            &vocab,
            |i| TermValue::Blank {
                label: format!("c{i}"),
                scope: BlankScope::DEFAULT,
            },
            |s, p, o| triples.push((s, p, o)),
        );
        assert_eq!(
            triples,
            [
                (
                    head.clone(),
                    TermValue::iri(RDF_FIRST),
                    TermValue::simple_literal("x")
                ),
                (head, TermValue::iri(RDF_REST), TermValue::iri(RDF_NIL)),
            ]
        );
    }

    #[test]
    fn fallible_list_construction_stops_at_the_first_callback_error() {
        let vocab = ListVocab {
            first: 4,
            rest: 5,
            nil: 6,
        };
        let calls = core::cell::Cell::new(0);
        let mut emitted = Vec::new();
        let result = try_build_rdf_list(
            [1, 2, 3],
            &vocab,
            |_| {
                calls.set(calls.get() + 1);
                if calls.get() == 2 {
                    Err("allocation")
                } else {
                    Ok(7)
                }
            },
            |s, p, o| {
                emitted.push((s, p, o));
                Ok(())
            },
        );
        assert_eq!(result, Err("allocation"));
        assert_eq!(calls.get(), 2);
        assert_eq!(emitted, [(7, 4, 1)]);

        calls.set(0);
        let result = try_build_rdf_list(
            [1, 2],
            &vocab,
            |_| {
                calls.set(calls.get() + 1);
                Ok(7)
            },
            |_, _, _| Err("emission"),
        );
        assert_eq!(result, Err("emission"));
        assert_eq!(calls.get(), 1);

        let result = try_build_rdf_list(
            Vec::<i32>::new(),
            &vocab,
            |_| Err("empty allocation"),
            |_, _, _| Err("empty emission"),
        );
        assert_eq!(result, Ok(vocab.nil));
    }

    /// The walker over a plain statement slice: the edge source a merged graph
    /// scope or a per-query buffer supplies.
    fn walk_slice(edges: &[(u8, u8, u8)], head: u8) -> Result<Vec<u8>, ListError<u8>> {
        const FIRST: u8 = 100;
        const REST: u8 = 101;
        const NIL: u8 = 0;
        let objects = |cell: u8, predicate: u8| {
            SoleObject::of(
                edges
                    .iter()
                    .filter(|(s, p, _)| *s == cell && *p == predicate)
                    .map(|&(_, _, o)| o),
            )
        };
        walk_rdf_list(
            head,
            Some(NIL),
            |cell| objects(cell, FIRST),
            |cell| objects(cell, REST),
        )
    }

    #[test]
    fn the_walker_reads_any_edge_source_and_counts_a_repeated_edge_once() {
        let list = [
            (1, 100, 7),
            (1, 101, 2),
            (2, 100, 8),
            (2, 101, 0),
            (1, 100, 7),
        ];
        assert_eq!(walk_slice(&list, 1), Ok(vec![7, 8]));
        assert_eq!(walk_slice(&list, 0), Ok(vec![]));

        let two_rests = [(1, 100, 7), (1, 101, 0), (1, 101, 2)];
        let error = walk_slice(&two_rests, 1).expect_err("two rdf:rest objects");
        assert_eq!(error.kind, ListErrorKind::MultipleRest);
        assert_eq!((error.node, error.members), (1, vec![7]));

        let cycle = [(1, 100, 7), (1, 101, 2), (2, 100, 8), (2, 101, 1)];
        let error = walk_slice(&cycle, 1).expect_err("a cycle");
        assert_eq!(error.kind, ListErrorKind::Cycle);
        assert_eq!(error.members, vec![7, 8]);

        let busy_nil = [(1, 100, 7), (1, 101, 0), (0, 100, 9)];
        let error = walk_slice(&busy_nil, 1).expect_err("rdf:nil with an edge");
        assert_eq!(error.kind, ListErrorKind::NonEmptyNil);
    }

    #[test]
    fn sole_object_counts_distinct_objects_up_to_two() {
        assert_eq!(SoleObject::<u8>::of([]), SoleObject::None);
        assert_eq!(SoleObject::of([3, 3, 3]), SoleObject::One(3));
        assert_eq!(SoleObject::of([3, 4, 3]), SoleObject::Many);
        assert_eq!(SoleObject::None.and(1).and(1), SoleObject::One(1));
        assert_eq!(SoleObject::One(1).and(2).and(1), SoleObject::Many);
    }

    /// A walk from `rdf:nil`'s usage converts every well-formed cell back to
    /// the head.
    #[test]
    fn convertible_list_cells_walk_back_to_the_head() {
        let cells = convertible_list_cells([2_u32], |cell| match cell {
            2 => Some(ListCellUse::RestOf(1)),
            1 => Some(ListCellUse::RestOf(0)),
            0 => Some(ListCellUse::Head),
            _ => None,
        });
        let mut sorted: Vec<u32> = cells.into_iter().collect();
        sorted.sort_unstable();
        assert_eq!(sorted, [0, 1, 2]);
    }

    /// A cell that is not well formed ends the walk, and the well-formed suffix
    /// after it still converts: it becomes the `@list` of that cell's
    /// `rdf:rest`.
    #[test]
    fn convertible_list_cells_keep_a_well_formed_suffix() {
        let cells = convertible_list_cells([2_u32], |cell| match cell {
            2 => Some(ListCellUse::RestOf(1)),
            // Cell 1 carries a third statement, or is referenced twice.
            _ => None,
        });
        assert_eq!(cells.into_iter().collect::<Vec<_>>(), [2]);
    }

    /// No tail, no list; a tail that is not itself well formed converts nothing.
    #[test]
    fn convertible_list_cells_need_a_well_formed_tail() {
        assert!(
            convertible_list_cells(std::iter::empty::<u32>(), |_| Some(ListCellUse::Head))
                .is_empty()
        );
        assert!(convertible_list_cells([7_u32], |_| None).is_empty());
    }

    /// An oracle that reports a cycle cannot loop: a converted cell ends the
    /// walk.
    #[test]
    fn convertible_list_cells_stop_at_a_converted_cell() {
        let cells = convertible_list_cells([0_u32, 1], |cell| Some(ListCellUse::RestOf(1 - cell)));
        assert_eq!(cells.len(), 2);
    }

    /// The iterator yields each member before a fault on its own cell's
    /// `rdf:rest`, and counts the distinct members of a cycle.
    #[test]
    fn rdf_list_walk_yields_members_then_one_fault() {
        let edges = |cell: u32| match cell {
            0 => (SoleObject::One(10), SoleObject::One(1)),
            1 => (SoleObject::One(11), SoleObject::One(0)),
            _ => (SoleObject::None, SoleObject::None),
        };
        let (members, faults): (Vec<_>, Vec<_>) =
            RdfListWalk::new(0_u32, Some(99), |c| edges(c).0, |c| edges(c).1)
                .partition(Result::is_ok);
        assert_eq!(faults.len(), 1);
        let fault = faults[0].unwrap_err();
        assert_eq!(fault.kind, ListErrorKind::Cycle);
        let record = purrdf_testkit::error_capture::Capture::read(&fault);
        assert_eq!(record.child("kind").code, "rdf-list-cycle");
        assert!(matches!(
            record.child("node").field("value"),
            purrdf_hash::error::ErrorValue::Unsigned(0)
        ));
        assert!(matches!(
            record.field("members"),
            purrdf_hash::error::ErrorValue::Unsigned(2)
        ));
        assert_eq!(fault.node, 0);
        assert_eq!(fault.members, 2);
        let members: Vec<u32> = members.into_iter().map(Result::unwrap).collect();
        assert_eq!(&members[..2], [10, 11]);

        let no_rest = |cell: u32| {
            if cell == 0 {
                SoleObject::One(10)
            } else {
                SoleObject::None
            }
        };
        let items: Vec<_> =
            RdfListWalk::new(0_u32, Some(99), no_rest, |_| SoleObject::None).collect();
        assert_eq!(
            items,
            [
                Ok(10),
                Err(ListFault {
                    kind: ListErrorKind::MissingRest,
                    node: 0,
                    members: 1
                })
            ]
        );
    }

    /// Counting a well-formed list through the iterator allocates nothing and
    /// agrees with the collected walk; it can also stop early.
    #[test]
    fn rdf_list_walk_counts_without_collecting() {
        let first = |cell: u32| {
            if cell < 3 {
                SoleObject::One(cell + 100)
            } else {
                SoleObject::None
            }
        };
        let rest = |cell: u32| {
            if cell < 3 {
                SoleObject::One(cell + 1)
            } else {
                SoleObject::None
            }
        };
        let count = RdfListWalk::new(0_u32, Some(3), first, rest)
            .try_fold(0_usize, |n, item| item.map(|_| n + 1));
        assert_eq!(count, Ok(3));
        assert_eq!(
            walk_rdf_list(0_u32, Some(3), first, rest),
            Ok(vec![100, 101, 102])
        );
        let mut walk = RdfListWalk::new(0_u32, Some(3), first, rest);
        assert_eq!(walk.next(), Some(Ok(100)));
    }

    #[test]
    fn native_list_collection_reuses_strict_iterator_and_releases_original_buffer() {
        struct Storage {
            live: usize,
        }
        impl purrdf_lex::allocation::Admission for Storage {
            fn resize(&mut self, live: usize) -> Result<(), purrdf_lex::allocation::StorageError> {
                self.live = live;
                Ok(())
            }
        }
        let mut storage = Storage { live: 0 };
        let mut memory = purrdf_lex::allocation::Memory::new(&mut storage);
        let members = walk_rdf_list_with_memory(
            0_u32,
            Some(128),
            |cell| {
                if cell < 128 {
                    SoleObject::One(cell + 1000)
                } else {
                    SoleObject::None
                }
            },
            |cell| {
                if cell < 128 {
                    SoleObject::One(cell + 1)
                } else {
                    SoleObject::None
                }
            },
            &mut memory,
        )
        .unwrap()
        .unwrap();
        assert_eq!(members, (1000..1128).collect::<Vec<_>>());
        assert!(memory.admitted_bytes() > 0);
        memory.release_vec(members).unwrap();
        assert_eq!(memory.admitted_bytes(), 0);
        assert_eq!(storage.live, 0);
    }

    #[test]
    fn controlled_list_walk_stops_inside_cycle_entry_recovery() {
        use core::cell::Cell;
        use purrdf_lex::{
            allocation::{Memory, Resident},
            control::ControlledError,
        };
        #[derive(Debug, PartialEq, Eq)]
        struct Stop(u32);
        let first_calls = Cell::new(0_u32);
        let rest_calls = Cell::new(0_u32);
        let recovering = Cell::new(false);
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let original = memory.string("existing caller storage").unwrap();
        let baseline = memory.admitted_bytes();
        let result = walk_rdf_list_with_control(
            0_u32,
            None,
            |cell| {
                first_calls.set(first_calls.get() + 1);
                SoleObject::One(cell + 100)
            },
            |cell| {
                rest_calls.set(rest_calls.get() + 1);
                recovering.set(rest_calls.get() > first_calls.get());
                SoleObject::One(if cell == 6 { 3 } else { cell + 1 })
            },
            &mut memory,
            &mut |_| {
                if recovering.get() {
                    Err(Stop(73))
                } else {
                    Ok(())
                }
            },
        );
        assert!(matches!(result, Err(ControlledError::Control(Stop(73)))));
        assert!(
            recovering.get(),
            "refusal happened inside cycle-entry traversal"
        );
        assert_eq!(
            rest_calls.get(),
            first_calls.get() + 1,
            "the refused recovery edge must never be read"
        );
        assert_eq!(memory.admitted_bytes(), baseline);
        memory.release_string(original).unwrap();
        assert_eq!(memory.admitted_bytes(), 0);
    }

    #[test]
    fn controlled_list_collection_preserves_fault_prefixes_and_pretripped_source() {
        use core::cell::Cell;
        use purrdf_lex::{
            allocation::{Memory, Resident},
            control::ControlledError,
        };
        let first = |cell: u32| SoleObject::One(cell + 100);
        let rest = |cell| SoleObject::One(if cell == 6 { 3 } else { cell + 1 });
        let expected = walk_rdf_list(0_u32, None, first, rest);
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let actual = walk_rdf_list_with_control(0_u32, None, first, rest, &mut memory, &mut |_| {
            Ok::<(), u32>(())
        })
        .unwrap();
        assert_eq!(actual, expected);
        let fault = actual.unwrap_err();
        assert_eq!(fault.kind, ListErrorKind::Cycle);
        assert_eq!(fault.node, 3);
        assert_eq!(fault.members, (100..107).collect::<Vec<_>>());
        memory.release_vec(fault.members).unwrap();
        let reads = Cell::new(0);
        let stopped = walk_rdf_list_with_control(
            0_u32,
            None,
            |_| {
                reads.set(reads.get() + 1);
                SoleObject::One(100)
            },
            rest,
            &mut memory,
            &mut |_| Err(91_u32),
        );
        assert!(matches!(stopped, Err(ControlledError::Control(91))));
        assert_eq!(reads.get(), 0);
        assert_eq!(memory.admitted_bytes(), 0);
    }

    #[test]
    fn native_list_collection_reports_physical_refusal_separately_from_malformed_input() {
        struct Refuse;
        impl purrdf_lex::allocation::Admission for Refuse {
            fn resize(&mut self, live: usize) -> Result<(), purrdf_lex::allocation::StorageError> {
                if live == 0 {
                    Ok(())
                } else {
                    Err(purrdf_lex::allocation::StorageError::AdmissionFailed)
                }
            }
        }
        let result = walk_rdf_list_with_memory(
            0_u32,
            Some(2),
            |cell| {
                if cell < 2 {
                    SoleObject::One(cell + 100)
                } else {
                    SoleObject::None
                }
            },
            |cell| {
                if cell < 2 {
                    SoleObject::One(cell + 1)
                } else {
                    SoleObject::None
                }
            },
            &mut purrdf_lex::allocation::Memory::new(&mut Refuse),
        );
        assert!(matches!(
            result,
            Err(purrdf_lex::allocation::StorageError::AdmissionFailed)
        ));
    }
}
