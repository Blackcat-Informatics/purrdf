// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The lines of a dataset view, and the comparison of the present canonical
//! form with the labelling over them.
//!
//! Lowering is outside the definition (its section 11): this is the one rule
//! by which PurRDF supplies lines for a dataset view.
//!
//! * Each distinct quad becomes a `quad` line; a view that visits a row
//!   again repeats nothing, because a statement is a set member.
//! * Each distinct row of the reifier side table, `(reifier, rdf:reifies, triple term,
//!   graph)`, becomes a `reifier-binding` line of the reifier, the triple term
//!   and the graph.
//! * Each distinct row of the annotation side table becomes an `annotation`
//!   line whose count is the number of identical rows the view yields. A
//!   resident dataset and a composite view yield each annotation row once, so
//!   the count is one; a view that repeats a row carries the repeat in the
//!   count. Two distinct term identifiers that lower to the same terms are two
//!   lines equal but for the count, which the definition refuses (W3).
//! * Each named graph the view addresses that no statement line carries
//!   becomes an `empty-graph` line.
//! * Each caller [`Record`] becomes a `record` line. A record denotes nothing:
//!   it adds no graph and no `empty-graph` line.
//! * A composite literal (`cdt:List` or `cdt:Map`) whose lexical form names a
//!   blank node is not a constant leaf. Its leaf is the blank leaf of a
//!   composite node, one node per literal value, and the first time a line
//!   holds it, one `record` line ties the node to its text and to the blank
//!   nodes the text names: the payload is
//!   [`composite_payload`](super::document::composite_payload) of the
//!   datatype and the text around the embedded tokens, and the terms are the
//!   composite node, then the blank node of each token in order, repeats
//!   kept. An embedded label denotes the blank node of the view with the same
//!   `(label, scope)` ([`crate::cdt_blank`]), so it takes part in the
//!   labelling like a label in any other position. A composite literal that
//!   names no blank node is a constant leaf like any other literal.
//!
//! * A triple term that is a component of another triple term is a nested
//!   term. Each distinct nested term is one term node, a blank node that is no
//!   blank node of the view, with one `record` line that holds the node and the
//!   components, every component that is a triple term standing as its own term
//!   node ([`super::nested`]). A triple term in a slot of a line or directly in
//!   a record's terms keeps its place with its components lowered, so every
//!   triple term of the lines has depth one. As in RDF 1.2, only the object of
//!   a triple term may be a triple term; a nested subject or predicate is
//!   refused as an input whose slot holds a variant it does not admit.
//!
//! A blank node's source identifier is its scope ordinal, four bytes
//! big-endian, followed by its label bytes, so two blank nodes are one node
//! exactly when their `(label, scope)` are equal; a blank node of a record is
//! the view's blank node of the same `(label, scope)`. A composite node's
//! source identifier is four zero bytes, `0xFF` and its literal's encoding,
//! which no `(label, scope)` spells.
//!
//! The source form is decided per input: the statements of the view that the
//! scope selects together with the caller's records, which is what the
//! lowering reads. When that input holds a nested term, every blank node of it
//! takes the source identifier `E([ordinal, label])`, the deterministic CBOR
//! encoding the second-generation GTS format gives a blank node of a fold, and
//! a term node takes `E([d])` with the digest of its nested term. The digests
//! of term nodes read those bytes, and the source order is the format's: every
//! term node (first byte `0x81`) precedes every blank node of the input
//! (`0x82`). An input with no nested term keeps the four-byte form, so the
//! order of its twins, which the lowering does not change, does not move; the
//! format's form would order a shorter label first. A nested term only in a
//! graph the scope leaves out does not change the form, and a nested term only
//! in a record changes it even when the view holds none. Both forms name each
//! node once.
//!
//! The canonical map of a view is not the positions a GTS reader reports or
//! stores: the reader's source identifiers come from its own folds, so for twin
//! blank nodes and for copies of equal top components the two maps can differ by
//! an automorphism. The canonical line sequence, its bytes and its digest are
//! equal only when the view is given the same lines and records as the reader's
//! labelled set: the records of bindings, suppression and blob entries and
//! pairs of VALUES (one for each typed value) come from the caller, and the
//! dataset folds the case
//! of a language tag where the format keeps it as written. The order of delivery
//! a reader reports for a canonical file comes from the reader's own run.
//!
//! Terms are lowered from the identifiers of their components over heap work
//! lists: no triple term that holds another is expanded, each nested term is
//! interned once, and nothing is walked on the machine stack.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use super::budget::{Meter as CreditMeter, Spent as CreditSpent};
use super::document::{
    Composites, DocumentError, composite_payload, composite_source, is_composite_source,
    write_line_with,
};
use super::lines::Interner;
use super::lines::{
    Admission, Admitter, Direction, Facts, Kind, Leaf, TAG_ABSENT, TAG_PRESENT, TAG_TRIPLE, Tok,
    iri_encoding_into, literal_encoding_into, push_bytes,
};
use super::nested::{
    DigestRefusal, NESTED_TERM_PAYLOAD, NestedHash, NestedTerms, Part, is_term_node_source,
    leaf_source, nested_term_digest, parse_text_blank_source, term_node_source, text_blank_source,
};
use super::{GraphTerm, InputReason, Labelled, Limit, LineSet, Placement, Refusal, optimised};
use crate::cdt_blank::cdt_blank_segments;
use crate::governor::is_stopped;
use purrdf_lex::allocation::{Admission as StorageAdmission, Memory, StorageError};
use purrdf_lex::text_out::TextOut;
use purrdf_lex::walk::try_sort_unstable_by;

use crate::rdfc12::{CanonHash, try_canonical_sha256_view};
use crate::{
    BlankScope, CanonError, CanonicalizationControl, ContentDigest, DatasetView, FastMap, FastSet,
    RdfTextDirection, ShallowTermKey, StopSignal, TermGuard, TermRef, TermValue,
};

/// A caller's record beside a view: an opaque payload, compared whole and never
/// read, and an ordered list of terms whose blank nodes are the view's blank
/// nodes of the same `(label, scope)` and occur in the record like anywhere
/// else (3.2 of the definition).
///
/// Borrowed: the labelling copies what it keeps.
#[derive(Clone, Copy, Debug)]
pub struct Record<'a> {
    payload: &'a [u8],
    terms: &'a [TermValue],
}

impl<'a> Record<'a> {
    /// A record of `payload` and `terms`; either may be empty.
    #[must_use]
    pub const fn new(payload: &'a [u8], terms: &'a [TermValue]) -> Self {
        Self { payload, terms }
    }

    /// The payload.
    #[must_use]
    pub const fn payload(&self) -> &'a [u8] {
        self.payload
    }

    /// The terms, in order.
    #[must_use]
    pub const fn terms(&self) -> &'a [TermValue] {
        self.terms
    }
}

/// Why the lines of a view were not labelled. None of these is a completed
/// result: a refusal is the definition's typed outcome, a read error is the
/// view's own, and a stop is the caller's.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ViewError<E> {
    /// The view could not be read: its own error value, unchanged.
    Read(E),
    /// A row names a term identifier that is not a term of this view.
    ForeignId,
    /// The lines are not well formed, or the engine's limit tripped: the
    /// typed refusal of the definition. [`Refusal::Limit`] carries
    /// `broken_by`, the first failures of the search-free run, and the
    /// engine-specific fields `source`, `nodes` and `units`, which are not
    /// properties of the dataset.
    Refused(Refusal),
    /// The caller's stop signal was set before the labelling completed. This is
    /// not a refusal of the definition: the input was neither accepted nor
    /// refused.
    Stopped,
    /// A debit of the read's labelling credit exceeded what remained
    /// ([`LabellingCapacity::with_credit`]). This is not a refusal of the
    /// definition: the input was neither accepted nor refused, and no
    /// labelling result exists.
    Exhausted,
    /// The caller's admission refused the working state of the labelling
    /// ([`compare_view_with_memory`]); nothing was labelled.
    Storage(StorageError),
    /// The lowering refused to hand the input to the labelling: its size or
    /// its weight exceeds an input or read limit, or two different nested
    /// terms have one digest.
    Lowering(LoweringRefusal),
}

/// Why the lowering of a view refused to hand it to the labelling. Each is
/// judged before the engine runs, in the order of the variants, and the first
/// that applies is the one returned.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LoweringRefusal {
    /// The size exceeds the line limit in force for this input.
    /// Nothing is weighed or digested.
    Size {
        /// The size of the input ([`Labelling::size`]).
        size: u64,
        /// The capacity in lines.
        capacity: u64,
    },
    /// The input exceeds the local allowance set by
    /// [`LabellingCapacity::with_input_limits`]. The read retains its
    /// previous total and can still admit later inputs if it has room.
    InputWeight {
        /// The weight of the input ([`Labelling::weight`]).
        weight: u64,
        /// The local limit in bytes for a single input.
        capacity: u64,
    },
    /// Adding this input would exceed the read's cumulative byte limit,
    /// or an earlier input exhausted that limit. The read admits no more
    /// weight and retains its previous total.
    Weight {
        /// The weight of the input ([`Labelling::weight`]).
        weight: u64,
        /// The total labelled weight of the read before this input.
        total: u64,
        /// The capacity of the read in bytes.
        capacity: u64,
    },
    /// Two different nested terms have one digest, so two term nodes would
    /// have one source identifier. Their digests are those of BLAKE3, so this
    /// is a collision of BLAKE3. The weight stays in the total of the read.
    TermNode {
        /// The digest the two share.
        digest: [u8; 32],
    },
}

impl fmt::Display for LoweringRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Size { size, capacity } => write!(
                f,
                "the size {size} of the input exceeds the capacity of {capacity} lines"
            ),
            Self::InputWeight { weight, capacity } => write!(
                f,
                "the weight {weight} of the input exceeds the per-input limit of {capacity} bytes"
            ),
            Self::Weight {
                weight,
                total,
                capacity,
            } => match total.checked_add(*weight) {
                Some(sum) if sum <= *capacity => write!(
                    f,
                    "the read is spent: an earlier input of it was refused by weight, so this \
                     input of weight {weight} is refused although the total {total} of the read \
                     leaves room for it in the capacity of {capacity} bytes"
                ),
                _ => write!(
                    f,
                    "the weight {weight} of the input with the total {total} of the read exceeds \
                     the capacity of {capacity} bytes"
                ),
            },
            Self::TermNode { .. } => {
                f.write_str("two different nested terms have one term-node digest")
            }
        }
    }
}

impl std::error::Error for LoweringRefusal {}

impl purrdf_hash::error::StructuredError for LoweringRefusal {
    purrdf_hash::error_visit! {
        Size { size, capacity } => "labelling-lowering-size" {
            "size" => Unsigned(u128::from(*size)),
            "capacity" => Unsigned(u128::from(*capacity)),
        },
        InputWeight { weight, capacity } => "labelling-lowering-input-weight" {
            "weight" => Unsigned(u128::from(*weight)),
            "capacity" => Unsigned(u128::from(*capacity)),
        },
        Weight { weight, total, capacity } => "labelling-lowering-weight" {
            "weight" => Unsigned(u128::from(*weight)),
            "total" => Unsigned(u128::from(*total)),
            "capacity" => Unsigned(u128::from(*capacity)),
        },
        TermNode { digest } => "labelling-lowering-term-node" {
            "digest" => Bytes(digest),
        },
    }
}

/// The capacities of a read that labels a sequence of inputs, and the total
/// labelled weight it has admitted so far. One value is kept for the whole
/// read and handed to [`label_view_with_capacity`] for each input in turn.
#[derive(Clone, Debug)]
pub struct LabellingCapacity<'a> {
    lines: u64,
    input_bytes: u64,
    bytes: u64,
    total: u64,
    /// Whether the cumulative weight limit refused an input.
    spent: bool,
    /// The labelling credit of the read still unspent, when the read has one,
    /// and the caller's signal observed at every debit against it.
    work: Option<(u64, Option<&'a dyn StopSignal>)>,
}

impl<'a> LabellingCapacity<'a> {
    /// A read that admits an input of at most `lines` in size and inputs whose
    /// weights sum to at most `bytes`. A size or a total equal to its capacity
    /// is admitted.
    #[must_use]
    pub const fn new(lines: u64, bytes: u64) -> Self {
        Self {
            lines,
            input_bytes: u64::MAX,
            bytes,
            total: 0,
            spent: false,
            work: None,
        }
    }

    /// This read with the labelling credit `credit` and the caller's signal.
    /// Every input labelled with it debits the credit at the events of the
    /// labelling debit schedule before the operation each measures, observes
    /// the signal immediately before each debit, and ends with
    /// [`ViewError::Exhausted`] at a debit above the remaining credit or with
    /// [`ViewError::Stopped`] at an observed signal. A debit that is made stays
    /// spent whatever follows it. A read with no credit debits nothing.
    #[must_use]
    pub const fn with_credit(mut self, credit: u64, stop: Option<&'a dyn StopSignal>) -> Self {
        self.work = Some((credit, stop));
        self
    }

    /// Apply stricter per-input line and weight limits within a labelling
    /// operation. Each input refused by the local weight limit leaves the
    /// cumulative allowance unchanged. Admitted weights and work debits
    /// remain charged to the read when the operation returns.
    pub fn with_input_limits<T>(
        &mut self,
        lines: u64,
        bytes: u64,
        run: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let mut local = self.clone();
        local.lines = local.lines.min(lines);
        local.input_bytes = local.input_bytes.min(bytes);
        let result = run(&mut local);
        self.work = local.work;
        self.spent = local.spent;
        self.total = local.total;
        result
    }

    /// The labelling credit still unspent, `None` for a read with no credit.
    #[must_use]
    pub fn remaining_credit(&self) -> Option<u64> {
        self.work.map(|(credit, _)| credit)
    }

    /// Debit `units` once more against the credit: the charge of a run of the
    /// labelling over an input already labelled, whose debits are those of the
    /// first run. The signal is observed before the debit. A read with no
    /// credit debits nothing.
    ///
    /// # Errors
    /// [`ViewError::Exhausted`] for a charge above the remaining credit,
    /// [`ViewError::Stopped`] at an observed signal; nothing is spent then.
    pub fn charge_repeat<E>(&mut self, units: u64) -> Result<(), ViewError<E>> {
        self.metered(|meter, _| {
            meter.map_or(Ok(()), |meter| {
                meter.debit(u128::from(units)).map_err(|spent| match spent {
                    CreditSpent::Exhausted => ViewError::Exhausted,
                    CreditSpent::Cancelled => ViewError::Stopped,
                })
            })
        })
    }

    /// Run `labelling` with this read's meter, if it has one, and its signal,
    /// and keep what it spent. The credit spent by a run that fails stays spent.
    pub(super) fn metered<T>(
        &mut self,
        labelling: impl FnOnce(Option<&CreditMeter<'_>>, Option<&dyn StopSignal>) -> T,
    ) -> T {
        let Some((credit, stop)) = self.work else {
            return labelling(None, None);
        };
        let meter = CreditMeter::new(credit, stop);
        let result = labelling(Some(&meter), stop);
        self.work = Some((meter.remaining(), stop));
        result
    }

    /// The total labelled weight: the sum of the weights of the inputs the
    /// read has admitted.
    #[must_use]
    pub const fn total(&self) -> u64 {
        self.total
    }

    fn admit_size(&self, size: u64) -> Result<(), LoweringRefusal> {
        self.admit_exact_size(u128::from(size))
    }

    pub(super) fn admit_exact_size(&self, size: u128) -> Result<(), LoweringRefusal> {
        if size > u128::from(self.lines) {
            return Err(LoweringRefusal::Size {
                size: u64::try_from(size).unwrap_or(u64::MAX),
                capacity: self.lines,
            });
        }
        Ok(())
    }

    fn admit_weight(&mut self, weight: u64) -> Result<(), LoweringRefusal> {
        self.admit_exact_weight(u128::from(weight))
    }

    pub(super) fn admit_exact_weight(&mut self, weight: u128) -> Result<(), LoweringRefusal> {
        if self.input_bytes < u64::MAX && weight > u128::from(self.input_bytes) {
            return Err(LoweringRefusal::InputWeight {
                weight: u64::try_from(weight).unwrap_or(u64::MAX),
                capacity: self.input_bytes,
            });
        }
        match u64::try_from(weight)
            .ok()
            .and_then(|weight| self.total.checked_add(weight))
        {
            Some(total) if !self.spent && total <= self.bytes => {
                self.total = total;
                Ok(())
            }
            _ => {
                self.spent = true;
                Err(LoweringRefusal::Weight {
                    weight: u64::try_from(weight).unwrap_or(u64::MAX),
                    total: self.total,
                    capacity: self.bytes,
                })
            }
        }
    }
}

impl<E: fmt::Display> fmt::Display for ViewError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => error.fmt(f),
            Self::ForeignId => f.write_str("a row names a term identifier the view does not hold"),
            Self::Refused(refusal) => {
                write!(
                    f,
                    "the labelling refused the input (code {})",
                    refusal.code()
                )
            }
            Self::Stopped => f.write_str("the labelling was stopped by the caller"),
            Self::Exhausted => f.write_str("the labelling credit of the read is exhausted"),
            Self::Storage(error) => {
                write!(f, "the labelling's working state was not admitted: {error}")
            }
            Self::Lowering(refusal) => write!(f, "the lowering refused the input: {refusal}"),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for ViewError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(error) => Some(error),
            Self::Storage(error) => Some(error),
            Self::Lowering(refusal) => Some(refusal),
            Self::ForeignId | Self::Refused(_) | Self::Stopped | Self::Exhausted => None,
        }
    }
}

impl<E: purrdf_hash::error::StructuredError> purrdf_hash::error::StructuredError for ViewError<E> {
    purrdf_hash::error_visit! {
        Read(cause) => "labelling-view-read" { "cause" => Cause(cause) },
        ForeignId => "labelling-view-foreign-id" {},
        Refused(refusal) => "labelling-view-refused" {
            "code" => Unsigned(u128::from(refusal.code())),
            "refusal" => Cause(refusal),
        },
        Stopped => "labelling-view-stopped" {},
        Exhausted => "labelling-view-exhausted" {},
        Storage(cause) => "labelling-view-storage" { "cause" => Cause(cause) },
        Lowering(cause) => "labelling-view-lowering" { "cause" => Cause(cause) },
    }
}

/// The variant of a term value.
const fn variant_of(value: ShallowTermKey<'_>) -> GraphTerm {
    match value {
        ShallowTermKey::Iri(_) => GraphTerm::Iri,
        ShallowTermKey::Literal { .. } => GraphTerm::Literal,
        ShallowTermKey::Blank { .. } => GraphTerm::Blank,
        ShallowTermKey::Triple { .. } => GraphTerm::Triple,
    }
}

/// Replace the contents of `source` with the source identifier of the blank
/// node `(label, scope)`. The lowering keeps one buffer for every leaf.
fn blank_source_into(label: &str, scope: BlankScope, source: &mut Vec<u8>) {
    source.clear();
    source.reserve(4 + label.len());
    source.extend_from_slice(&scope.ordinal().to_be_bytes());
    source.extend_from_slice(label.as_bytes());
}

/// Which statements of a view become lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope<'a> {
    /// Every statement and every named graph of the view.
    Dataset,
    /// The statements asserted in the named graph with this IRI, each lowered
    /// with its graph slot absent. A reifier or annotation row belongs to the
    /// graph its own graph slot names. A graph the view does not use names no
    /// rows: the result is the labelling of no line. No `empty-graph` line is
    /// produced, because the graph is not a graph of the lines.
    Graph(&'a str),
}

/// A [`Scope`] resolved against a view.
#[derive(Clone, Copy)]
enum Selection<Id> {
    Dataset,
    /// The id of the selected graph, or none when the view holds no such term.
    Graph(Option<Id>),
}

/// What a selection does with a row.
#[derive(Clone, Copy)]
enum Slot<Id> {
    /// The row is lowered with this graph slot.
    Kept(Option<Id>),
    /// The row is not of the selection.
    Left,
}

struct Lowering<'a, 's, 'm, D: DatasetView> {
    view: &'a D,
    selection: Selection<D::Id>,
    stop: Option<&'s dyn StopSignal>,
    admitter: Admitter,
    /// The graphs carried by a statement line, by view identifier.
    carried: BTreeSet<D::Id>,
    /// The composite nodes whose `record` line is already lowered.
    composites: BTreeSet<usize>,
    /// The `record` lines of composite nodes a line just reached, pushed after
    /// that line.
    pending: Vec<Vec<Tok>>,
    /// The tokens of the line being lowered. One buffer serves every line,
    /// and the admitter copies each line out at its own length.
    tokens: Vec<Tok>,
    /// The encoding or the source identifier of the leaf being lowered. One
    /// buffer serves every leaf, and the interner copies only a new one out.
    /// It is not metered: the meter admits what the set keeps.
    leaf_bytes: Vec<u8>,
    /// The caller's admission of the bytes a new constant or node adds.
    meter: Option<&'m mut Meter<'m>>,
    /// The distinct nested terms reached, by their lowered components.
    nested: NestedTerms,
    /// The node index of the term node of each nested term.
    term_nodes: Vec<usize>,
    /// The nested term of each triple-term identifier lowered as one.
    nested_ids: FastMap<D::Id, usize>,
    /// The triple-term identifiers whose nested candidates are counted.
    holders: FastSet<D::Id>,
    /// The nested candidates: the components that are triple terms, of each
    /// distinct triple-term identifier reached and of each triple term of a
    /// record's values.
    candidates: u64,
}

/// Admits `bytes` of the lowered set through the caller's account.
pub(super) type Meter<'m> = dyn FnMut(usize) -> Result<(), StorageError> + 'm;

/// The bytes the lowering keeps for one nested term: its components in the
/// list and as the key of the index, its index and term-node entries, and the
/// term node's source slot in the set.
const NESTED_ENTRY_BYTES: usize =
    2 * size_of::<[Part; 3]>() + 2 * size_of::<usize>() + size_of::<Box<[u8]>>();

/// The bytes the lowering keeps for the source `K` of `len` bytes of a
/// component of a nested term: the bytes, their box and their key.
const fn kept_source_bytes(len: usize) -> usize {
    interned_bytes(len).saturating_add(size_of::<Part>())
}

/// The bytes the set holds for one interned byte string.
const fn interned_bytes(len: usize) -> usize {
    len.saturating_add(size_of::<Box<[u8]>>())
}

/// Admit `bytes` through `meter`, when the lowering is metered.
fn admit<E>(meter: &mut Option<&mut Meter<'_>>, bytes: usize) -> Result<(), ViewError<E>> {
    match meter {
        Some(meter) => meter(bytes).map_err(ViewError::Storage),
        None => Ok(()),
    }
}

/// Admit a constant of `encoding` that the set does not yet hold.
fn admit_constant<E>(
    meter: &mut Option<&mut Meter<'_>>,
    interner: &Interner,
    encoding: &[u8],
) -> Result<(), ViewError<E>> {
    if interner.has_constant(encoding) {
        return Ok(());
    }
    admit(meter, interned_bytes(encoding.len()))
}

/// Admit a blank node of `source` that the set does not yet hold.
fn admit_node<E>(
    meter: &mut Option<&mut Meter<'_>>,
    interner: &Interner,
    source: &[u8],
) -> Result<(), ViewError<E>> {
    if interner.has_node(source) {
        return Ok(());
    }
    admit(meter, interned_bytes(source.len()))
}

/// RDF 1.2 nests a triple term only in the object of another: a triple term
/// that is the subject or the predicate of a triple term is refused as a slot
/// holding a variant it does not admit, before anything of it is lowered.
fn object_only<E>(subject_and_predicate_nested: [bool; 2]) -> Result<(), ViewError<E>> {
    if subject_and_predicate_nested.contains(&true) {
        Err(ViewError::Refused(Refusal::Input {
            reason: InputReason::Slot,
        }))
    } else {
        Ok(())
    }
}

impl<D: DatasetView> Lowering<'_, '_, '_, D> {
    fn poll(&self) -> Result<(), ViewError<D::ReadError>> {
        if is_stopped(self.stop) {
            Err(ViewError::Stopped)
        } else {
            Ok(())
        }
    }

    /// The component of the IRI, literal or blank node `value`, or `None` for
    /// a triple term. A composite node reached for the first time queues its
    /// `record` line in `pending`.
    fn leaf(&mut self, value: ShallowTermKey<'_>) -> Result<Option<Part>, ViewError<D::ReadError>> {
        let interner = &mut self.admitter.interner;
        let meter = &mut self.meter;
        let encoding = &mut self.leaf_bytes;
        let part = match value {
            ShallowTermKey::Iri(iri) => {
                iri_encoding_into(iri.as_bytes(), encoding);
                admit_constant(meter, interner, encoding)?;
                Part::Const(interner.constant(encoding))
            }
            ShallowTermKey::Literal {
                lexical,
                datatype,
                language,
                direction,
            } => {
                let direction = direction.map(|d| match d {
                    RdfTextDirection::Ltr => Direction::Ltr,
                    RdfTextDirection::Rtl => Direction::Rtl,
                });
                literal_encoding_into(
                    lexical.as_bytes(),
                    datatype.as_bytes(),
                    language.map(str::as_bytes),
                    direction,
                    encoding,
                );
                // Only a composite form that names a blank node is lowered
                // as a node.
                let cut = cdt_blank_segments(lexical, datatype)
                    .map_err(ViewError::Storage)?
                    .filter(|cut| !cut.blanks.is_empty());
                if let Some(cut) = cut {
                    let source = composite_source(encoding);
                    admit_node(meter, interner, &source)?;
                    let node = interner.node(&source);
                    if self.composites.insert(node) {
                        let payload = composite_payload(datatype, &cut.segments);
                        let mut encoded = Vec::with_capacity(8 + payload.len());
                        push_bytes(&mut encoded, &payload);
                        admit_constant(meter, interner, &encoded)?;
                        // The head is three tokens, then the node and one
                        // token for each embedded blank node.
                        let mut record = Vec::with_capacity(4 + cut.blanks.len());
                        interner.record_head(&payload, cut.blanks.len() + 1, &mut record);
                        record.push(Tok::Blank(node));
                        // The literal's encoding is read for the last time
                        // above, so its buffer serves the embedded blanks.
                        let source = encoding;
                        for (label, scope) in &cut.blanks {
                            blank_source_into(label, *scope, source);
                            admit_node(meter, interner, source)?;
                            record.push(Tok::Blank(interner.node(source)));
                        }
                        self.pending.push(record);
                    }
                    Part::Blank(node)
                } else {
                    admit_constant(meter, interner, encoding)?;
                    Part::Const(interner.constant(encoding))
                }
            }
            ShallowTermKey::Blank { label, scope } => {
                let source = encoding;
                blank_source_into(label, scope, source);
                admit_node(meter, interner, source)?;
                return Ok(Some(Part::Blank(interner.node(source))));
            }
            ShallowTermKey::Triple { .. } => return Ok(None),
        };
        Ok(Some(part))
    }

    /// The leaf `value`, a component of a nested term: its part, its source
    /// `K` kept and admitted when it is a constant or composite node met for
    /// the first time in a nested term.
    fn nested_leaf(&mut self, value: ShallowTermKey<'_>) -> Result<Part, ViewError<D::ReadError>> {
        // A view that answers a leaf for an identifier once and a triple term
        // for it later does not present one dataset.
        let part = self.leaf(value)?.ok_or(ViewError::ForeignId)?;
        if self.nested.needs_source(part)
            && let Some(source) = leaf_source(value)
        {
            admit(&mut self.meter, kept_source_bytes(source.len()))?;
            self.nested.keep_source(part, source);
        }
        Ok(part)
    }

    /// The token of a component: a term node stands as its blank leaf.
    fn token(&self, part: Part) -> Tok {
        match part {
            Part::Const(c) => Tok::Const(c),
            Part::Blank(b) => Tok::Blank(b),
            Part::Nested(n) => Tok::Blank(self.term_nodes[n]),
        }
    }

    /// The nested term of the components `parts`, interned once with its term
    /// node.
    fn intern_nested(&mut self, parts: [Part; 3]) -> Result<usize, ViewError<D::ReadError>> {
        if let Some(n) = self.nested.get(&parts) {
            return Ok(n);
        }
        admit(&mut self.meter, NESTED_ENTRY_BYTES)?;
        let n = self.nested.push(parts);
        let node = self.admitter.interner.term_node();
        self.term_nodes.push(node);
        Ok(n)
    }

    /// The nested term of the triple term `root`, a component of another
    /// triple term of a record's values: its components first, over a heap
    /// work list. Each triple term of the value counts its components that
    /// are triple terms as nested candidates.
    fn nested_value(&mut self, root: &TermValue) -> Result<Part, ViewError<D::ReadError>> {
        enum Step<'v> {
            Enter(&'v TermValue),
            Exit,
        }
        let mut steps = vec![Step::Enter(root)];
        let mut done: Vec<Part> = Vec::new();
        while let Some(step) = steps.pop() {
            self.poll()?;
            match step {
                Step::Enter(TermValue::Triple { s, p, o }) => {
                    object_only([&**s, &**p].map(|c| matches!(c, TermValue::Triple { .. })))?;
                    let inner = u64::from(matches!(&**o, TermValue::Triple { .. }));
                    self.candidates = self.candidates.saturating_add(inner);
                    steps.extend([Step::Exit, Step::Enter(o), Step::Enter(p), Step::Enter(s)]);
                }
                Step::Enter(leaf) => done.push(self.nested_leaf(leaf.into())?),
                Step::Exit => {
                    // INVARIANT: an exit is pushed under the entries of its
                    // three components, and each entry leaves one part.
                    let (Some(o), Some(p), Some(s)) = (done.pop(), done.pop(), done.pop()) else {
                        unreachable!("a triple term's exit precedes its components")
                    };
                    done.push(Part::Nested(self.intern_nested([s, p, o])?));
                }
            }
        }
        // INVARIANT: the root's entry leaves exactly one part.
        let Some(part) = done.pop() else {
            unreachable!("the walk of a term leaves its part")
        };
        Ok(part)
    }

    /// The tokens of `value` in a slot of a line or in a record's list: a
    /// triple term of depth one whose components that are triple terms stand
    /// as their term nodes, or a leaf.
    fn value(
        &mut self,
        value: &TermValue,
        out: &mut Vec<Tok>,
    ) -> Result<GraphTerm, ViewError<D::ReadError>> {
        let TermValue::Triple { s, p, o } = value else {
            let Some(part) = self.leaf(value.into())? else {
                // INVARIANT: `value` is not a triple term, the only value
                // `leaf` answers `None` for.
                unreachable!("a value that is not a triple term is a leaf")
            };
            out.push(self.token(part));
            return Ok(variant_of(value.into()));
        };
        let components = [&**s, &**p, &**o];
        object_only([&**s, &**p].map(|c| matches!(c, TermValue::Triple { .. })))?;
        let inner = u64::from(matches!(&**o, TermValue::Triple { .. }));
        self.candidates = self.candidates.saturating_add(inner);
        out.push(Tok::Tag(TAG_TRIPLE));
        for component in components {
            let part = match self.leaf(component.into())? {
                Some(part) => part,
                None => self.nested_value(component)?,
            };
            out.push(self.token(part));
        }
        Ok(GraphTerm::Triple)
    }

    /// Push the `record` lines of the composite nodes the last line reached.
    fn flush_composites(&mut self) {
        for tokens in std::mem::take(&mut self.pending) {
            self.admitter.push(
                &tokens,
                Facts {
                    slots_ok: true,
                    zero_count: false,
                    carried: None,
                    held: None,
                },
            );
        }
    }

    /// The components of the term `id` when it is a triple term.
    fn triple_of(&self, id: D::Id) -> Result<Option<[D::Id; 3]>, ViewError<D::ReadError>> {
        self.view
            .with_term(id, |term| match term {
                TermRef::Triple { s, p, o } => Some([s, p, o]),
                _ => None,
            })
            .map_err(ViewError::Read)
    }

    /// Keep both guards alive only for the duration of encoding the leaf.
    fn leaf_id(
        &mut self,
        id: D::Id,
        nested: bool,
    ) -> Result<(Part, GraphTerm), ViewError<D::ReadError>> {
        let view = self.view;
        let guard = view.resolve(id).map_err(ViewError::Read)?;
        let dt;
        let key = match guard.term() {
            TermRef::Iri(iri) => ShallowTermKey::Iri(iri),
            TermRef::Blank { label, scope } => ShallowTermKey::Blank { label, scope },
            TermRef::Literal {
                lexical,
                datatype,
                language,
                direction,
            } => {
                dt = view.resolve(datatype).map_err(ViewError::Read)?;
                let TermRef::Iri(datatype) = dt.term() else {
                    return Err(ViewError::ForeignId);
                };
                ShallowTermKey::Literal {
                    lexical,
                    datatype,
                    language,
                    direction,
                }
            }
            TermRef::Triple { .. } => return Err(ViewError::ForeignId),
        };
        let part = if nested {
            self.nested_leaf(key)?
        } else {
            self.leaf(key)?.ok_or(ViewError::ForeignId)?
        };
        Ok((part, variant_of(key)))
    }

    /// Which of `components` are triple terms: the nested components of the
    /// triple term that holds them.
    fn nested_components(
        &self,
        components: [D::Id; 3],
    ) -> Result<[bool; 3], ViewError<D::ReadError>> {
        let mut nested = [false; 3];
        for (slot, component) in nested.iter_mut().zip(components) {
            *slot = self.triple_of(component)?.is_some();
        }
        object_only([nested[0], nested[1]])?;
        Ok(nested)
    }

    /// Count the nested candidates `nested` of the triple term `id`, once for
    /// each identifier. A triple term with no nested component is recorded
    /// nowhere.
    fn hold(&mut self, id: D::Id, nested: [bool; 3]) -> Result<(), ViewError<D::ReadError>> {
        let count = nested.iter().filter(|&&n| n).count() as u64;
        if count == 0 || self.holders.contains(&id) {
            return Ok(());
        }
        admit(&mut self.meter, size_of::<D::Id>())?;
        self.holders.insert(id);
        self.candidates = self.candidates.saturating_add(count);
        Ok(())
    }

    /// The nested term of the triple term `root`, a component of another
    /// triple term: its components first, over a heap work list, each triple
    /// term identifier lowered once.
    fn nested_id(&mut self, root: D::Id) -> Result<Part, ViewError<D::ReadError>> {
        let mut pending = purrdf_lex::walk::WorkList::<_, 8>::new();
        pending.push((root, false));
        while let Some((id, ready)) = pending.pop() {
            self.poll()?;
            if self.nested_ids.contains_key(&id) {
                continue;
            }
            // A view that answers a triple term for an identifier once and a
            // leaf for it later does not present one dataset.
            let components = self.triple_of(id)?.ok_or(ViewError::ForeignId)?;
            if !ready {
                let nested = self.nested_components(components)?;
                self.hold(id, nested)?;
                pending.push((id, true));
                for (component, is_nested) in components.into_iter().zip(nested) {
                    if is_nested && !self.nested_ids.contains_key(&component) {
                        pending.push((component, false));
                    }
                }
                continue;
            }
            let mut parts = [Part::Const(0); 3];
            for (slot, component) in parts.iter_mut().zip(components) {
                *slot = match self.nested_ids.get(&component) {
                    Some(&n) => Part::Nested(n),
                    None => self.leaf_id(component, true)?.0,
                };
            }
            let n = self.intern_nested(parts)?;
            admit(&mut self.meter, size_of::<(D::Id, usize)>())?;
            self.nested_ids.insert(id, n);
        }
        self.nested_ids
            .get(&root)
            .map(|&n| Part::Nested(n))
            .ok_or(ViewError::ForeignId)
    }

    /// The tokens of the term `id` in a slot of a line, and its variant: a
    /// triple term of depth one, read from the identifiers of its components,
    /// or a leaf. No triple term is expanded.
    fn term(
        &mut self,
        id: D::Id,
        out: &mut Vec<Tok>,
    ) -> Result<GraphTerm, ViewError<D::ReadError>> {
        let Some(components) = self.triple_of(id)? else {
            let (part, variant) = self.leaf_id(id, false)?;
            out.push(self.token(part));
            return Ok(variant);
        };
        let nested = self.nested_components(components)?;
        self.hold(id, nested)?;
        out.push(Tok::Tag(TAG_TRIPLE));
        for (component, is_nested) in components.into_iter().zip(nested) {
            let part = if is_nested {
                self.nested_id(component)?
            } else {
                self.leaf_id(component, false)?.0
            };
            out.push(self.token(part));
        }
        Ok(GraphTerm::Triple)
    }

    /// The graph slot of a line: its tokens, and where in `out` the tokens of
    /// the graph term it carries begin. They run to the end of `out`.
    fn graph(
        &mut self,
        g: Option<D::Id>,
        out: &mut Vec<Tok>,
    ) -> Result<Option<usize>, ViewError<D::ReadError>> {
        let Some(g) = g else {
            out.push(Tok::Tag(TAG_ABSENT));
            return Ok(None);
        };
        out.push(Tok::Tag(TAG_PRESENT));
        let start = out.len();
        self.term(g, out)?;
        self.carried.insert(g);
        Ok(Some(start))
    }

    /// One statement line: the kind, the optional count, the terms `ids`, of
    /// which the second must be of variant `expect` (W1), and the graph.
    fn row(
        &mut self,
        kind: Kind,
        count: Option<u64>,
        ids: &[D::Id],
        expect: GraphTerm,
        g: Option<D::Id>,
    ) -> Result<(), ViewError<D::ReadError>> {
        self.poll()?;
        let mut tokens = self.line_tokens();
        tokens.push(Tok::Tag(kind as u8));
        tokens.extend(count.map(Tok::Count));
        let mut slots_ok = true;
        for (i, &id) in ids.iter().enumerate() {
            let variant = self.term(id, &mut tokens)?;
            if i == 1 && variant != expect {
                slots_ok = false;
            }
        }
        let carried = self.graph(g, &mut tokens)?;
        self.admitter.push(
            &tokens,
            Facts {
                slots_ok,
                zero_count: count == Some(0),
                carried: carried.map(|start| &tokens[start..]),
                held: None,
            },
        );
        self.tokens = tokens;
        self.flush_composites();
        Ok(())
    }

    /// The token buffer of the lowering, empty, for the next line. The line's
    /// lowering puts it back once the line is stored. A lowering that fails
    /// leaves it out, and no line follows a failure.
    fn line_tokens(&mut self) -> Vec<Tok> {
        let mut tokens = std::mem::take(&mut self.tokens);
        tokens.clear();
        tokens
    }

    /// The graph slot a row of graph `g` is lowered with, or [`Slot::Left`]
    /// when the selection leaves the row out.
    fn slot(&self, g: Option<D::Id>) -> Slot<D::Id> {
        match self.selection {
            Selection::Dataset => Slot::Kept(g),
            Selection::Graph(Some(selected)) if g == Some(selected) => Slot::Kept(None),
            Selection::Graph(_) => Slot::Left,
        }
    }

    fn lower(&mut self, records: &[Record<'_>]) -> Result<(), ViewError<D::ReadError>> {
        let view = self.view;
        // A view may visit a physical row more than once; a statement and a
        // reifier binding are set members, so each is lowered once. An
        // annotation row is not a set member: its multiplicity is its count.
        // Both sets are only inserted into, so neither is ordered.
        let mut statements = FastSet::default();
        for q in view.quads() {
            if let Slot::Kept(g) = self.slot(q.g)
                && statements.insert((q.s, q.p, q.o, g))
            {
                self.row(Kind::Quad, None, &[q.s, q.p, q.o], GraphTerm::Iri, g)?;
            }
        }
        // A reifier row is `(reifier, rdf:reifies, triple term, graph)`.
        let mut bindings = FastSet::default();
        for q in view.reifier_quads() {
            if let Slot::Kept(g) = self.slot(q.g)
                && bindings.insert((q.s, q.o, g))
            {
                self.row(
                    Kind::ReifierBinding,
                    None,
                    &[q.s, q.o],
                    GraphTerm::Triple,
                    g,
                )?;
            }
        }
        // One line per distinct annotation row, its count the row's multiplicity.
        let mut annotations: BTreeMap<_, u64> = BTreeMap::new();
        for q in view.annotation_quads() {
            self.poll()?;
            if let Slot::Kept(g) = self.slot(q.g) {
                let rows = annotations.entry((q.s, q.p, q.o, g)).or_default();
                *rows = rows.saturating_add(1);
            }
        }
        for ((s, p, o, g), count) in annotations {
            self.row(Kind::Annotation, Some(count), &[s, p, o], GraphTerm::Iri, g)?;
        }
        // A graph-free session latches a refusal when asked for graphs; it has none.
        let graphs = view
            .supports_named_graphs()
            .then(|| view.named_graphs())
            .into_iter()
            .flatten();
        for g in graphs {
            if matches!(self.selection, Selection::Graph(_)) || self.carried.contains(&g) {
                continue;
            }
            self.poll()?;
            let mut tokens = self.line_tokens();
            tokens.push(Tok::Tag(Kind::EmptyGraph as u8));
            let variant = self.term(g, &mut tokens)?;
            self.admitter.push(
                &tokens,
                Facts {
                    slots_ok: true,
                    zero_count: false,
                    carried: None,
                    held: Some((&tokens[1..], variant)),
                },
            );
            self.tokens = tokens;
            self.flush_composites();
        }
        for record in records {
            self.poll()?;
            let mut tokens = self.line_tokens();
            let mut payload = Vec::with_capacity(8 + record.payload.len());
            push_bytes(&mut payload, record.payload);
            admit_constant(&mut self.meter, &self.admitter.interner, &payload)?;
            self.admitter
                .interner
                .record_head(record.payload, record.terms.len(), &mut tokens);
            for term in record.terms {
                self.value(term, &mut tokens)?;
            }
            self.admitter.push(
                &tokens,
                Facts {
                    slots_ok: true,
                    zero_count: false,
                    carried: None,
                    held: None,
                },
            );
            self.tokens = tokens;
            self.flush_composites();
        }
        Ok(())
    }
}

/// What a lowering is given beside the view: the caller's stop signal, the
/// admission of its storage, the capacity of the read and the digest of the
/// term nodes.
pub(super) struct Run<'s, 'm, 'c, 'k> {
    pub(super) stop: Option<&'s dyn StopSignal>,
    pub(super) meter: Option<&'m mut Meter<'m>>,
    pub(super) capacity: Option<&'c mut LabellingCapacity<'k>>,
    pub(super) hash: NestedHash,
}

impl<'s> Run<'s, '_, '_, '_> {
    /// A run with no meter and no capacity, its term nodes digested by the
    /// one construction.
    pub(super) const fn plain(stop: Option<&'s dyn StopSignal>) -> Self {
        Self {
            stop,
            meter: None,
            capacity: None,
            hash: nested_term_digest,
        }
    }
}

/// The lowered lines of a view before admission, with the figures the
/// lowering judged.
pub(super) struct Lowered {
    pub(super) admission: Admission,
    /// The number of term nodes.
    pub(super) term_nodes: usize,
    /// The size: the lines lowered from the view and the records, and the
    /// nested candidates.
    pub(super) size: u64,
    /// The weight: the bytes of the encodings of every line and every
    /// nested-term record, each blank leaf written `fixed`.
    pub(super) weight: u64,
}

/// The weight of one stored line: the length of its encoding with every blank
/// leaf `fixed`, which takes nine bytes.
fn line_weight(consts: &[Box<[u8]>], line: &[Tok]) -> u64 {
    line.iter()
        .map(|token| match token {
            Tok::Tag(_) => 1,
            Tok::Count(_) | Tok::Len(_) => 8,
            Tok::Const(c) => consts[*c].len() as u64,
            Tok::Blank(_) => 9,
        })
        .fold(0, u64::saturating_add)
}

/// The lowered lines of `view` and `records`, before admission.
///
/// The view is read once. Its lines are lowered with every nested term as a
/// term node and counted for the size; the size and then the weight are
/// judged against the capacity of the read before any digest is formed and
/// before any nested-term record is built; then the term nodes receive their
/// source identifiers, every blank node of the view takes the text form of
/// its source identifier, and one record per nested term is added. A refusal
/// drops what was lowered.
pub(super) fn lowered<D: DatasetView>(
    view: &D,
    scope: Scope<'_>,
    records: &[Record<'_>],
    run: Run<'_, '_, '_, '_>,
) -> Result<Lowered, ViewError<D::ReadError>> {
    let Run {
        stop,
        meter,
        mut capacity,
        hash,
    } = run;
    let selection = match scope {
        Scope::Dataset => Selection::Dataset,
        Scope::Graph(iri) => {
            // A graph-scoped request names a graph, which a graph-free session refuses.
            view.require_named_graphs().map_err(ViewError::Read)?;
            Selection::Graph(
                view.term_id_by_value(&TermValue::Iri(iri.to_owned()))
                    .map_err(ViewError::Read)?,
            )
        }
    };
    let mut lowering = Lowering {
        view,
        selection,
        stop,
        admitter: Admitter::default(),
        carried: BTreeSet::new(),
        composites: BTreeSet::new(),
        pending: Vec::new(),
        tokens: Vec::new(),
        leaf_bytes: Vec::new(),
        meter,
        nested: NestedTerms::default(),
        term_nodes: Vec::new(),
        nested_ids: FastMap::default(),
        holders: FastSet::default(),
        candidates: 0,
    };
    match view.checked_read(|_| lowering.lower(records)) {
        Err(error) => return Err(ViewError::Read(error)),
        Ok(Err(error)) => return Err(error),
        Ok(Ok(())) => {}
    }
    let Lowering {
        mut admitter,
        mut meter,
        nested,
        term_nodes,
        candidates,
        tokens,
        leaf_bytes,
        ..
    } = lowering;
    // The walk is over, so its two buffers are released before the nested
    // terms are finished.
    drop((tokens, leaf_bytes));
    // A stop observed at the end of the walk is the outcome, not a capacity
    // refusal of the input it interrupted. Without a capacity nothing is judged
    // here, and the engine polls next.
    if capacity.is_some() && is_stopped(stop) {
        return Err(ViewError::Stopped);
    }
    let set = &admitter.interner.set;
    let size = (set.lines.len() as u64).saturating_add(candidates);
    if let Some(capacity) = capacity.as_deref_mut() {
        capacity.admit_size(size).map_err(ViewError::Lowering)?;
    }
    let weight = set
        .lines
        .iter()
        .map(|line| line_weight(&set.consts, line))
        .fold(nested.record_weight(&set.consts), u64::saturating_add);
    // A stop set while the weight was computed is the outcome, not a weight
    // refusal of the input it interrupted; the size is judged first when the
    // signal is clear.
    if capacity.is_some() && is_stopped(stop) {
        return Err(ViewError::Stopped);
    }
    if let Some(capacity) = capacity {
        capacity.admit_weight(weight).map_err(ViewError::Lowering)?;
    }
    if !nested.is_empty() {
        let interner = &mut admitter.interner;
        // Every blank node of the view takes the text form of its source
        // identifier, which the term nodes' digests and source order read.
        for node in 0..interner.set.nodes.len() {
            if is_stopped(stop) {
                return Err(ViewError::Stopped);
            }
            let source = &interner.set.nodes[node];
            if source.is_empty() || is_composite_source(source) {
                continue;
            }
            let Some((ordinal, label)) = source.split_first_chunk::<4>() else {
                continue;
            };
            let text = text_blank_source(u64::from(u32::from_be_bytes(*ordinal)), label);
            admit(&mut meter, text.len().saturating_sub(source.len()))?;
            interner.set.nodes[node] = text.into_boxed_slice();
        }
        finish_nested(&mut admitter, &nested, &term_nodes, hash, stop, &mut meter)?;
    }
    Ok(Lowered {
        admission: admitter.finish(),
        term_nodes: term_nodes.len(),
        size,
        weight,
    })
}

/// Finish term nodes once admission has accepted the weight and the caller
/// has put every blank node source in its CBOR form.
pub(super) fn finish_nested<E>(
    admitter: &mut Admitter,
    nested: &NestedTerms,
    term_nodes: &[usize],
    hash: impl FnMut(&[u8]) -> [u8; 32],
    stop: Option<&dyn StopSignal>,
    meter: &mut Option<&mut Meter<'_>>,
) -> Result<(), ViewError<E>> {
    if is_stopped(stop) {
        return Err(ViewError::Stopped);
    }
    let interner = &mut admitter.interner;
    admit(meter, nested.digest_bytes())?;
    let digests =
        nested
            .digests(&interner.set.nodes, hash, stop)
            .map_err(|refusal| match refusal {
                DigestRefusal::Stopped => ViewError::Stopped,
                DigestRefusal::Collision(digest) => {
                    ViewError::Lowering(LoweringRefusal::TermNode { digest })
                }
            })?;
    let mut payload = Vec::with_capacity(8 + NESTED_TERM_PAYLOAD.len());
    push_bytes(&mut payload, &NESTED_TERM_PAYLOAD);
    admit_constant(meter, interner, &payload)?;
    for (n, digest) in digests.iter().enumerate() {
        if is_stopped(stop) {
            return Err(ViewError::Stopped);
        }
        let source = term_node_source(digest);
        admit(meter, interned_bytes(source.len()))?;
        interner.set.nodes[term_nodes[n]] = Box::new(source);
    }
    // A nested-term record is seven tokens: its head, its node and its parts.
    let mut tokens = Vec::with_capacity(7);
    for (n, &node) in term_nodes.iter().enumerate() {
        if is_stopped(stop) {
            return Err(ViewError::Stopped);
        }
        tokens.clear();
        admitter
            .interner
            .record_head(&NESTED_TERM_PAYLOAD, 4, &mut tokens);
        tokens.push(Tok::Blank(node));
        tokens.extend(nested.parts(n).map(|part| match part {
            Part::Const(c) => Tok::Const(c),
            Part::Blank(b) => Tok::Blank(b),
            Part::Nested(m) => Tok::Blank(term_nodes[m]),
        }));
        admitter.push(
            &tokens,
            Facts {
                slots_ok: true,
                zero_count: false,
                carried: None,
                held: None,
            },
        );
    }
    Ok(())
}

/// The admitted lines of `view` and `records`: well formed, or the typed
/// refusal of the definition. A view whose rows break W3 or W5 is refused,
/// never repaired.
///
/// Positions, labels and identities computed over these lines are those of the
/// view WITH its records. The same view without its records, or with other
/// records, is a different input: its positions must never be mixed with these.
///
/// # Errors
/// [`ViewError::Read`] with the view's own error when it cannot be read;
/// [`ViewError::ForeignId`] when a row names a term the view does not hold;
/// [`ViewError::Refused`] when the lines are not well formed.
pub fn lines_of_view<D: DatasetView>(
    view: &D,
    records: &[Record<'_>],
) -> Result<LineSet, ViewError<D::ReadError>> {
    lowered(view, Scope::Dataset, records, Run::plain(None))?
        .admission
        .into_result()
        .map_err(ViewError::Refused)
}

/// The present canonical form against the labelling, over one view.
#[derive(Debug)]
pub struct Comparison<E> {
    /// What the present canonical form did under the caller's control: its
    /// SHA-256 digest, or why it has none.
    pub present: Result<ContentDigest, CanonError<E>>,
    /// The admitted lines the labelling was computed over.
    pub lines: LineSet,
    /// The labelling of `lines`.
    pub labelled: Labelled,
    /// The bytes admitted through the caller's [`Memory`] for this comparison
    /// by [`compare_view_with_memory`], to be released when the comparison is
    /// dropped; zero from [`compare_view`].
    pub admitted_bytes: usize,
}

/// Run the present canonical form under `present` and the labelling over the
/// lines of `view` and `records`.
///
/// The present form takes its policy and its stop signal from `present`, as
/// [`try_canonicalize_view`](crate::try_canonicalize_view) does, and leaves its
/// receipt there; its own refusal is a value of [`Comparison::present`]. The
/// labelling honours the same stop signal, polled while the rows are lowered
/// and at every call of the engine, and has no caller budget: `limit` is the
/// engine's own limit in the limited units of 8.1 of the definition. It trips
/// only past `max(limit, A)` for an input that is not `guaranteed`, as the
/// typed refusal [`Refusal::Limit`], whose `broken_by` names the first
/// failures of the search-free run.
///
/// Positions and labels are those of the view WITH its records, and must
/// never be mixed with those of a run without them. Figures that depend on the
/// source order, such as the twin units of [`Labelled`], are engine figures:
/// they are not invariant under relabelling and are not part of the structural
/// record. Spell a position as a document label with [`write_label`](super::write_label);
/// a dataset read back from those decimal labels as names is not promised the
/// identity map of the definition's Lemma I, because `10` precedes `2` bytewise.
///
/// The labelling does not meter its storage; use [`compare_view_with_memory`]
/// where the caller admits the working state of a computation.
///
/// # Errors
/// [`ViewError::Read`] with the view's own error; [`ViewError::ForeignId`];
/// [`ViewError::Refused`] with the typed refusal; [`ViewError::Stopped`] when
/// the stop signal of `present` is set. Only `Ok` is a completed result.
pub fn compare_view<D: DatasetView>(
    view: &D,
    records: &[Record<'_>],
    present: &mut CanonicalizationControl<'_>,
    limit: Limit,
) -> Result<Comparison<D::ReadError>, ViewError<D::ReadError>> {
    let outcome = try_canonical_sha256_view(view, CanonHash::Sha256, present);
    let stop = present.stop_signal();
    let lines = lowered(view, Scope::Dataset, records, Run::plain(stop))?
        .admission
        .into_result()
        .map_err(ViewError::Refused)?;
    let (labelled, _) = label_lines(&lines, limit, stop, None)?;
    Ok(Comparison {
        present: outcome,
        lines,
        labelled,
        admitted_bytes: 0,
    })
}

/// Label admitted lines with the optimised engine, with the units the walk of
/// 8.3 charged.
fn label_lines<E>(
    lines: &LineSet,
    limit: Limit,
    stop: Option<&dyn StopSignal>,
    meter: Option<&CreditMeter<'_>>,
) -> Result<(Labelled, u64), ViewError<E>> {
    optimised::label_walked(lines, limit.get(), false, stop, meter)
        .map(|(labelled, walk)| (labelled, walk.totals().total()))
        .map_err(lift_halt)
}

pub(super) fn lift_halt<E>(halt: super::Halt) -> ViewError<E> {
    match halt {
        super::Halt::Refused(refusal) => ViewError::Refused(refusal),
        super::Halt::Stopped => ViewError::Stopped,
        super::Halt::Exhausted => ViewError::Exhausted,
    }
}

/// The admitted lines of `view` and `records`, each constant and blank node
/// admitted through `memory` before it is copied into the set, and the bytes
/// so admitted. A refusal returns what was admitted before it is reported.
fn lowered_in<D: DatasetView, S: StorageAdmission + ?Sized>(
    view: &D,
    scope: Scope<'_>,
    records: &[Record<'_>],
    stop: Option<&dyn StopSignal>,
    memory: &mut Memory<'_, S>,
) -> Result<(Admitted, usize), ViewError<D::ReadError>> {
    // The account is polled before any row is read or lowered.
    memory
        .admission_mut()
        .checkpoint(0)
        .map_err(ViewError::Storage)?;
    let charged = Cell::new(0usize);
    let result = {
        let mut meter = |bytes: usize| {
            memory.add_bytes(bytes)?;
            charged.set(charged.get().saturating_add(bytes));
            Ok(())
        };
        let run = Run {
            meter: Some(&mut meter),
            ..Run::plain(stop)
        };
        lowered(view, scope, records, run).and_then(Admitted::of)
    };
    match result {
        Ok(admitted) => Ok((admitted, charged.get())),
        Err(error) => {
            // A refusal of the refund cannot replace the error that ended the
            // run: the grant stays outstanding with the caller's account.
            let _ = memory.release_bytes(charged.get());
            Err(error)
        }
    }
}

/// Admitted lines with the figures of their lowering.
struct Admitted {
    lines: LineSet,
    term_nodes: usize,
    size: u64,
    weight: u64,
}

impl Admitted {
    /// The admitted lines of `lowered`, or the refusal of the definition.
    fn of<E>(lowered: Lowered) -> Result<Self, ViewError<E>> {
        let Lowered {
            admission,
            term_nodes,
            size,
            weight,
        } = lowered;
        Ok(Self {
            lines: admission.into_result().map_err(ViewError::Refused)?,
            term_nodes,
            size,
            weight,
        })
    }
}

/// Admit the working state of `lines` beyond the `charged` bytes already
/// admitted while lowering, and return the lines with the whole grant. A
/// refusal destroys `lines` before it returns what was admitted.
fn grant<E, S: StorageAdmission + ?Sized>(
    lines: LineSet,
    charged: usize,
    memory: &mut Memory<'_, S>,
) -> Result<(LineSet, usize), ViewError<E>> {
    let Some(bytes) = lines
        .footprint_bytes()
        .zip(optimised::working_bytes(&lines))
        .and_then(|(held, working)| held.checked_add(working))
    else {
        drop(lines);
        let _ = memory.release_bytes(charged);
        return Err(ViewError::Storage(StorageError::SizeOverflow));
    };
    let rest = bytes.saturating_sub(charged);
    match memory.add_bytes(rest) {
        Ok(()) => Ok((lines, charged.saturating_add(rest))),
        Err(error) => {
            drop(lines);
            let _ = memory.release_bytes(charged);
            Err(ViewError::Storage(error))
        }
    }
}

/// [`compare_view`] with the working state of the labelling admitted through
/// the caller's `memory`.
///
/// Each constant and blank node is admitted as lowering interns it, before it
/// is copied into the set. When the input holds a nested triple term, the
/// lowering also admits, as it keeps them: for each nested term, its
/// components in the list and as the key of its index, its index and
/// term-node entries and the term node's source slot; for each triple-term
/// identifier lowered as a nested term, its index entry; for each triple-term
/// identifier with a nested component, its entry in the set of counted
/// holders; for each constant or composite node first reached as a component
/// of a nested term, its source `K` with its box and key; before the digests,
/// an upper bound of the digests and blank-node digests they keep; the growth
/// of each blank node's source to the text form; and each term node's source.
/// An input with no nested triple term keeps none of these. After lowering, the grant covers the rest of the
/// lowered lines and an upper bound of the arrays the engine builds for the
/// components and their first calls, proportional to the incidences, the
/// constant leaf occurrences, the vertices and the structs each top component
/// holds (7.12 of the definition). A refusal of the admission is
/// [`ViewError::Storage`] and nothing is labelled. On success the grant stays
/// with the returned [`Comparison`], whose `admitted_bytes` states it: release that many bytes
/// when the comparison is dropped. On any other error the grant is returned
/// before the error is. Not metered: the present canonical form, one buffer
/// for the encoding of the leaf being lowered and one for the tokens of the
/// line being lowered (each grows to the longest it has held, with the spare
/// capacity of a growing vector, and both are released when the walk of the
/// view and the records ends), the temporary copies of the source
/// identifier, the payload and the record line of a composite literal while
/// it is lowered, the indexes of interned bytes and repeated lines, the spare
/// capacity of the
/// nested-term tables and the work lists and message buffers of the nested
/// walks and digests, and the certificates and nested instances held while a
/// search runs. The admission is the bound of the
/// up-front working state, and the engine holds nothing else of that order
/// before it starts.
///
/// # Errors
/// As [`compare_view`], and [`ViewError::Storage`] when the admission refuses
/// or the sum of the bytes passes the word.
pub fn compare_view_with_memory<D: DatasetView, S: StorageAdmission + ?Sized>(
    view: &D,
    records: &[Record<'_>],
    present: &mut CanonicalizationControl<'_>,
    limit: Limit,
    memory: &mut Memory<'_, S>,
) -> Result<Comparison<D::ReadError>, ViewError<D::ReadError>> {
    memory
        .admission_mut()
        .checkpoint(0)
        .map_err(ViewError::Storage)?;
    let outcome = try_canonical_sha256_view(view, CanonHash::Sha256, present);
    let stop = present.stop_signal();
    let (admitted, charged) = lowered_in(view, Scope::Dataset, records, stop, memory)?;
    let (lines, bytes) = grant(admitted.lines, charged, memory)?;
    match label_lines(&lines, limit, stop, None) {
        Ok((labelled, _)) => Ok(Comparison {
            present: outcome,
            lines,
            labelled,
            admitted_bytes: bytes,
        }),
        Err(error) => {
            // The lines the grant covers are destroyed before it is refunded. A
            // refusal of the refund cannot replace the error that ended the
            // run: the grant stays outstanding with the caller's account.
            drop(lines);
            let _ = memory.release_bytes(bytes);
            Err(error)
        }
    }
}

/// A labelled view: the admitted lines, their labelling, and the view's own
/// identifier of each blank node.
#[derive(Clone, Debug)]
pub struct Labelling<Id> {
    lines: LineSet,
    labelled: Labelled,
    walked: u64,
    blanks: Vec<Option<Id>>,
    /// Whether the lines hold term nodes, and so every blank node of the view
    /// has the text form of its source identifier.
    term_nodes: bool,
    size: u64,
    weight: u64,
}

impl<Id: Copy> Labelling<Id> {
    /// The admitted lines the labelling was computed over.
    #[must_use]
    pub const fn lines(&self) -> &LineSet {
        &self.lines
    }

    /// The labelling of [`Self::lines`]: positions, identities, the canonical
    /// line sequence, its digest and the structural record.
    #[must_use]
    pub const fn labelled(&self) -> &Labelled {
        &self.labelled
    }

    /// The limited units the walk of 8.3 charged, the figure a refusal of
    /// `limit` reports as its units: START, REFINE, FIX-SUM, SPLIT and TWIN.
    /// [`Labelled::explored`] is a separate engine figure that has no twin
    /// units.
    #[must_use]
    pub const fn walked_units(&self) -> u64 {
        self.walked
    }

    /// The view's identifier of the blank node with index `node` in
    /// [`Self::lines`] (index `i` of [`Labelled::placements`]). `None` for a
    /// blank node that only a [`Record`] mentions, for a composite node and
    /// for a term node: the view does not hold them.
    #[must_use]
    pub fn blank_id(&self, node: usize) -> Option<Id> {
        self.blanks.get(node).copied().flatten()
    }

    /// Every blank node of the view that occurs in a line, as
    /// `(view identifier, position)` in node order. Term nodes and composite
    /// nodes are not blank nodes of the view and are not listed, so the
    /// positions listed need not be consecutive.
    pub fn view_positions(&self) -> impl Iterator<Item = (Id, u64)> + '_ {
        self.blanks
            .iter()
            .zip(&self.labelled.placements)
            .filter_map(|(id, placement)| id.map(|id| (id, placement.position)))
    }

    /// The size of the lowered input: its lines before the nested-term
    /// records, and its nested candidates, the components of its triple terms
    /// that are triple terms. [`LabellingCapacity`] judges it.
    #[must_use]
    pub const fn size(&self) -> u64 {
        self.size
    }

    /// The weight of the lowered input: the bytes of the encoding of every line
    /// and every nested-term record, with each blank leaf written `fixed`,
    /// saturating at `2^64 - 1`. [`LabellingCapacity`] judges it.
    #[must_use]
    pub const fn weight(&self) -> u64 {
        self.weight
    }

    /// The literal each composite node and the triple term each term node of
    /// the canonical line sequence spells.
    pub(crate) fn composites(&self) -> Result<Composites, DocumentError> {
        let (composites, term_nodes) =
            spelling_positions(&self.lines, &self.labelled.placements, self.term_nodes);
        Composites::of(
            &self.labelled.lines,
            |position| composites.contains(&position),
            |position| term_nodes.contains(&position),
        )
    }
}

fn spelling_positions(
    lines: &LineSet,
    placements: &[Placement],
    has_term_nodes: bool,
) -> (BTreeSet<u64>, BTreeSet<u64>) {
    let positions = |select: fn(&[u8]) -> bool| {
        placements
            .iter()
            .enumerate()
            .filter(|(node, _)| select(lines.source(*node)))
            .map(|(_, placement)| placement.position)
            .collect()
    };
    let composites = positions(is_composite_source);
    let terms = if has_term_nodes {
        positions(is_term_node_source)
    } else {
        BTreeSet::new()
    };
    (composites, terms)
}

/// The blank node `(label, scope)` of the view that the source identifier
/// `source` names, in the form the lines hold it.
fn view_blank(source: &[u8], text_form: bool) -> Option<(&[u8], BlankScope)> {
    if text_form {
        parse_text_blank_source(source).map(|(ordinal, label)| (label, BlankScope(ordinal)))
    } else if is_composite_source(source) {
        None
    } else {
        source
            .split_first_chunk::<4>()
            .map(|(ordinal, label)| (label, BlankScope(u32::from_be_bytes(*ordinal))))
    }
}

fn visit_view_blanks<D: DatasetView>(
    view: &D,
    lines: &LineSet,
    text_form: bool,
    mut visit: impl FnMut(Option<D::Id>),
) -> Result<(), ViewError<D::ReadError>> {
    for node in 0..lines.blank_nodes() {
        let id = match view_blank(lines.source(node), text_form) {
            Some((label, scope)) => match std::str::from_utf8(label) {
                Ok(label) => view
                    .term_id_by_value(&TermValue::Blank {
                        label: label.to_owned(),
                        scope,
                    })
                    .map_err(ViewError::Read)?,
                Err(_) => None,
            },
            None => None,
        };
        visit(id);
    }
    Ok(())
}

/// The labelling of admitted lines, with the view's identifier of each blank
/// node.
fn labelling_of<D: DatasetView>(
    view: &D,
    admitted: Admitted,
    limit: Limit,
    stop: Option<&dyn StopSignal>,
    meter: Option<&CreditMeter<'_>>,
) -> Result<Labelling<D::Id>, ViewError<D::ReadError>> {
    let Admitted {
        lines,
        term_nodes,
        size,
        weight,
    } = admitted;
    let (labelled, walked) = label_lines(&lines, limit, stop, meter)?;
    let text_form = term_nodes > 0;
    let mut blanks = Vec::with_capacity(lines.blank_nodes());
    visit_view_blanks(view, &lines, text_form, |id| blanks.push(id))?;
    Ok(Labelling {
        lines,
        labelled,
        walked,
        blanks,
        term_nodes: text_form,
        size,
        weight,
    })
}

/// Label the lines of `view` and `records` within `scope`, with the engine's
/// own `limit` and the caller's `stop` signal (polled while the rows are
/// lowered and at every call of the engine).
///
/// Positions are those of the lines of this scope and records together; they
/// are never mixed with the positions of another scope or record set. The
/// labelling does not meter its storage; use [`label_view_with_memory`] where
/// the caller admits the working state of a computation.
///
/// # Errors
/// As [`lines_of_view`], and [`ViewError::Stopped`] when `stop` is set. A
/// refusal is [`ViewError::Refused`] with the typed refusal of the
/// definition, [`Refusal::Limit`] included, or [`ViewError::Lowering`] with
/// [`LoweringRefusal::TermNode`].
pub fn label_view<D: DatasetView>(
    view: &D,
    records: &[Record<'_>],
    scope: Scope<'_>,
    limit: Limit,
    stop: Option<&dyn StopSignal>,
) -> Result<Labelling<D::Id>, ViewError<D::ReadError>> {
    let admitted = Admitted::of(lowered(view, scope, records, Run::plain(stop))?)?;
    labelling_of(view, admitted, limit, stop, None)
}

/// [`label_view`] as one input of a read with the capacities of `capacity`:
/// the size of the input is judged against its lines, and then its weight
/// against the per-input limit and the bytes the read has left, before any
/// term node digest, nested-term record or engine run. An admitted
/// weight stays in the read's total whatever refusal follows it.
///
/// The refusals are judged in one order, and the first that applies is the
/// one returned: [`LoweringRefusal::Size`], [`LoweringRefusal::InputWeight`],
/// [`LoweringRefusal::Weight`], [`LoweringRefusal::TermNode`], then the refusals by
/// their code. One definition refusal is judged first: a triple term in the
/// subject or the predicate of a triple term is refused with
/// [`Refusal::Input`] while the record is read, because no lowered set exists
/// to measure for that shape.
///
/// # Errors
/// As [`label_view`], and [`ViewError::Lowering`] with the size or weight
/// refusal.
pub fn label_view_with_capacity<D: DatasetView>(
    view: &D,
    records: &[Record<'_>],
    scope: Scope<'_>,
    limit: Limit,
    stop: Option<&dyn StopSignal>,
    capacity: &mut LabellingCapacity<'_>,
) -> Result<Labelling<D::Id>, ViewError<D::ReadError>> {
    let run = Run {
        capacity: Some(&mut *capacity),
        ..Run::plain(stop)
    };
    let admitted = Admitted::of(lowered(view, scope, records, run)?)?;
    capacity.metered(|meter, signal| labelling_of(view, admitted, limit, signal.or(stop), meter))
}

/// A labelling and the bytes of working state still granted for it.
type LabellingWithBytes<Id> = (Labelling<Id>, usize);

/// [`label_view`] with the working state of the labelling admitted through the
/// caller's `memory`, each constant and node as it is interned, as
/// [`compare_view_with_memory`] does. On success the grant stays outstanding and
/// its size is returned: release that many bytes when the labelling is dropped.
/// On any error the grant is returned before the error is.
///
/// # Errors
/// As [`label_view`], and [`ViewError::Storage`] when the admission refuses or
/// the sum of the bytes passes the word.
pub fn label_view_with_memory<D: DatasetView, S: StorageAdmission + ?Sized>(
    view: &D,
    records: &[Record<'_>],
    scope: Scope<'_>,
    limit: Limit,
    stop: Option<&dyn StopSignal>,
    memory: &mut Memory<'_, S>,
) -> Result<LabellingWithBytes<D::Id>, ViewError<D::ReadError>> {
    let (admitted, charged) = lowered_in(view, scope, records, stop, memory)?;
    let (lines, bytes) = grant(admitted.lines, charged, memory)?;
    let admitted = Admitted { lines, ..admitted };
    match labelling_of(view, admitted, limit, stop, None) {
        Ok(labelling) => Ok((labelling, bytes)),
        Err(error) => {
            // A refusal of the refund cannot replace the error that ended the
            // run: the grant stays outstanding with the caller's account.
            let _ = memory.release_bytes(bytes);
            Err(error)
        }
    }
}

/// Search output sufficient to spell the canonical document. The encoding
/// order is recovered from the lowered tokens, not a second copy of the lines.
pub(crate) struct CompactLines {
    lines: LineSet,
    placements: Vec<Placement>,
    term_nodes: bool,
    pub(crate) walked: u64,
}

pub(super) fn fixed_line_order<E>(
    lines: &LineSet,
    placements: &[Placement],
    stop: Option<&dyn StopSignal>,
) -> Result<(Vec<usize>, usize), ViewError<E>> {
    let check = || {
        if is_stopped(stop) {
            Err(ViewError::Stopped)
        } else {
            Ok(())
        }
    };
    check()?;
    let mut order = Vec::new();
    order
        .try_reserve_exact(lines.len())
        .map_err(|_| ViewError::Storage(StorageError::AllocationFailed))?;
    let mut longest = 0;
    for line in 0..lines.len() {
        check()?;
        longest = longest.max(
            lines
                .fixed_len(line)
                .ok_or(ViewError::Storage(StorageError::SizeOverflow))?,
        );
        order.push(line);
    }
    let position = |node: usize| placements[node].position;
    let compare = |&a: &usize, &b: &usize| lines.cmp_fixed(a, b, position).then_with(|| a.cmp(&b));
    if stop.is_some() {
        try_sort_unstable_by(&mut order, |a, b| {
            check()?;
            Ok(compare(a, b))
        })?;
    } else {
        order.sort_unstable_by(compare);
    }
    Ok((order, longest))
}

impl CompactLines {
    fn encode(&self, line: usize, encoding: &mut Vec<u8>) {
        encoding.clear();
        self.lines.encode(
            line,
            |node| Leaf::Fixed(self.placements[node].position),
            encoding,
        );
    }

    /// Spell in the same order as the owning document, keeping one line encoding.
    pub(crate) fn write<E>(
        &self,
        out: &mut impl TextOut,
        stop: Option<&dyn StopSignal>,
    ) -> Result<(), ViewError<E>> {
        let check = || {
            if is_stopped(stop) {
                Err(ViewError::Stopped)
            } else {
                Ok(())
            }
        };
        // Reuse the working grant after search. Of its 32 words per vertex,
        // a line needs one ordinal and a node retains one placement. The
        // buffer is at most the total free encoding plus eight bytes per blank
        // occurrence (fixed is nine bytes, free is one). The bound covers
        // four times that free length and sixteen words per occurrence.
        const {
            assert!(size_of::<Placement>() <= 32 * size_of::<usize>());
        }
        let (order, longest) = fixed_line_order(&self.lines, &self.placements, stop)?;

        let mut encoding = Vec::new();
        encoding
            .try_reserve_exact(longest)
            .map_err(|_| ViewError::Storage(StorageError::AllocationFailed))?;
        let (composite_nodes, term_nodes) =
            spelling_positions(&self.lines, &self.placements, self.term_nodes);
        let unreadable = |_| {
            ViewError::Refused(Refusal::Input {
                reason: InputReason::Kind,
            })
        };
        let mut composites = Composites::default();
        // The record tag sorts after all other kinds. Only records contribute
        // composite definitions, and none emit a statement.
        let record_start = order.partition_point(|&line| {
            self.lines.lines[line].first() != Some(&Tok::Tag(Kind::Record as u8))
        });
        let (statements, records) = order.split_at(record_start);
        for &line in records {
            check()?;
            self.encode(line, &mut encoding);
            composites
                .ingest(
                    &encoding,
                    |pos| composite_nodes.contains(&pos),
                    |pos| term_nodes.contains(&pos),
                )
                .map_err(unreadable)?;
        }
        for &line in statements {
            check()?;
            self.encode(line, &mut encoding);
            write_line_with(&encoding, &composites, out).map_err(unreadable)?;
        }
        check()
    }
}

/// Label the dataset for streamed spelling under the same working grant as
/// the owning result. The caller holds the grant through output.
pub(crate) fn compact_view_with_memory<D: DatasetView, S: StorageAdmission + ?Sized>(
    view: &D,
    limit: Limit,
    stop: Option<&dyn StopSignal>,
    memory: &mut Memory<'_, S>,
) -> Result<(CompactLines, usize), ViewError<D::ReadError>> {
    let (admitted, charged) = lowered_in(view, Scope::Dataset, &[], stop, memory)?;
    let (lines, bytes) = grant(admitted.lines, charged, memory)?;
    let term_nodes = admitted.term_nodes > 0;
    let result = (|| {
        let (assembly, walk) =
            optimised::label_assembly(&lines, limit.get(), false, stop, None).map_err(lift_halt)?;
        let placements = assembly.into_placements();
        // Keep the same fallible inverse reads as the owning document, but
        // the text fold does not need the returned identifiers.
        visit_view_blanks(view, &lines, term_nodes, |_| {})?;
        Ok((
            CompactLines {
                lines,
                placements,
                term_nodes,
                walked: walk.totals().total(),
            },
            bytes,
        ))
    })();
    if result.is_err() {
        let _ = memory.release_bytes(bytes);
    }
    result
}

#[cfg(test)]
mod compact_tests {
    use super::*;
    use crate::canonical_labelling::{LINES_CONTEXT, Line, Term, admit};

    /// The SHA spelling omits graphs and records, so check the full ordered
    /// binary sequence independently of the text identity. An annotation also
    /// contributes its encoded count, not a repeated text row.
    #[test]
    fn compact_binary_order_keeps_non_emitting_lines_and_multiplicity() {
        let iri = |suffix: &str| Term::iri(format!("http://example.org/{suffix}").as_bytes());
        let blank = || Term::blank(b"source");
        let lines = admit(&[
            Line::Record {
                payload: b"z".as_slice().into(),
                terms: vec![blank()],
            },
            Line::Record {
                payload: b"m".as_slice().into(),
                terms: vec![blank(), blank()],
            },
            Line::EmptyGraph(iri("graph")),
            Line::Annotation {
                count: 3,
                reifier: blank(),
                predicate: iri("p"),
                object: iri("o"),
                graph: None,
            },
            Line::Quad {
                subject: blank(),
                predicate: iri("p"),
                object: iri("o"),
                graph: None,
            },
        ])
        .unwrap();
        let (owning, _) =
            optimised::label_walked(&lines, Limit::ENGINE.get(), false, None, None).unwrap();
        let (assembly, _) =
            optimised::label_assembly(&lines, Limit::ENGINE.get(), false, None, None).unwrap();
        let compact = CompactLines {
            lines,
            placements: assembly.into_placements(),
            term_nodes: false,
            walked: 0,
        };
        assert_eq!(compact.placements, owning.placements);
        let (order, longest) =
            fixed_line_order::<()>(&compact.lines, &compact.placements, None).unwrap();
        assert_eq!(order.len(), 5);
        let mut bytes = Vec::with_capacity(longest);
        let mut digest = purrdf_hash::blake3::Hasher::new_derive_key(LINES_CONTEXT.as_str());
        digest.update(&(order.len() as u64).to_be_bytes());
        for (line, expected) in order.into_iter().zip(&owning.lines) {
            compact.encode(line, &mut bytes);
            assert_eq!(bytes.as_slice(), expected.as_ref());
            digest.update(&bytes);
        }
        assert_eq!(digest.finalize().as_bytes(), &owning.digest);
    }
}
