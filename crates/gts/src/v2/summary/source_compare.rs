// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The R19 comparison of an admitted `source_index` with the clear records
//! it covers (P5-23h).
//!
//! The comparison derives the complete set of `(key, position, ordinal)`
//! postings of one family from the records the reader retained for the
//! covered positions and tests it for equality with the postings the frame
//! states. A record whose keys cannot be determined leaves the claim
//! unverified.

use core::num::NonZeroU64;
use std::collections::TryReserveError;
use std::io;

use purrdf_hash::sha2::Sha256;
use purrdf_iri::vocab::rdf;
use purrdf_lex::cbor::head;

use super::compare::ComparisonError::Unavailable;
use super::compare::{ComparisonError, Digests, Store, SummaryClaim};
use super::filter::TermKey;
use super::source_index::TYPED_VALUE;
use super::{NANOSECONDS, SECONDS, Typed};
use crate::v2::fields::Fields;
use crate::v2::rdf::dictionary::DictionaryPrefix;
use crate::v2::rdf::{
    Line, LiteralValue, RdfFold, RowDisposition, SegmentDictionary, Term, TermId,
};
use crate::v2::references::{Binding, Leaf, LocalTerms, Referent, Suppression};
use crate::v2::stored_reference::ReferenceTargets;
use crate::v2::{
    DIGEST_LENGTH, FrameType, NESTING_LIMIT, ReadFailure, ReadLimits, Row, TypedValue,
};
use crate::{FastMap, FastSet};

const BINDING: u64 = 1;
const STATEMENT: u64 = 2;
const SUPPRESSION: u64 = 3;
const ADJACENCY: u64 = 4;
const DICTIONARY: u64 = 5;

/// Whether the comparison of a `source_index` with this content reads the
/// payloads of earlier frames. Only the statement and adjacency families
/// derive their postings from the payload store; the others come from
/// records the reader keeps. Content that does not decode reads none, and
/// the ordinary checks then report it.
pub(in crate::v2) fn reads_earlier_payloads(mut content: Fields<'_>) -> bool {
    let family = content.record(5).and_then(|()| content.uint());
    matches!(family, Ok(STATEMENT | ADJACENCY))
}

/// What a leaf of a binding or suppression entry resolved to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::v2) enum Resolved {
    /// One local term by identifier, and its term when it was readable. A
    /// definition that depends on a by-reference one takes the residual key
    /// whether or not it is readable (P5-23g).
    Local(u64, Option<TermId>),
    /// A foreign blank pair, or a triple leaf holding one: the occurrence
    /// takes the residual key alone (P5-23g).
    Residual,
    /// A leaf whose key cannot be determined from what was retained.
    Unkeyable,
}

/// How a term definition depends on a by-reference definition (P5-23g).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::v2) enum Taint {
    /// A tag 5 definition: its lexical bytes lie in a value.
    Literal,
    /// A tag 7 definition: its octets lie in a value.
    Octets,
    /// A triple with a component that is itself tainted.
    Triple,
}

/// The typed and by-reference definitions of a terms frame, plus triples
/// that may use a by-reference definition, in identifier order.
#[derive(Debug)]
pub(in crate::v2) enum Mark {
    /// A tag 5 definition.
    Literal,
    /// A tag 7 definition.
    Octets,
    /// A tag 6 definition, independent of RDF term interning.
    Inline(Typed),
    /// A triple definition and its components.
    Triple([u64; 3]),
}

/// What the reader retained of a clear frame that a source index can cover.
#[derive(Debug)]
pub(in crate::v2) enum Source {
    /// A terms frame: the ids of its definitions, from `first`.
    Terms {
        first: u64,
        count: u64,
        /// The by-reference and triple definitions, by identifier.
        marks: Vec<(u64, Mark)>,
    },
    /// The bindings of a frame, each term resolved when it arrived, or `None`
    /// when the leaf is not a single local term.
    Bindings(Vec<Binding<Resolved>>),
    /// The entries of a suppression frame, resolved the same way.
    Suppressions(Vec<Suppression<Resolved>>),
    /// The blob declarations of a frame, by ordinal: the digest each names.
    Blobs(Vec<(u64, [u8; DIGEST_LENGTH])>),
}

/// Retain at most one derived record per admitted source record.
fn retain_records<T>(records: impl Iterator<Item = T>, count: usize) -> Option<Vec<T>> {
    let mut retained = Vec::new();
    retained.try_reserve_exact(count).ok()?;
    retained.extend(records);
    Some(retained)
}

/// Resolve a binding or suppression leaf against the dictionary as it stands.
fn resolve_leaf(
    (dictionary, prefix): (&SegmentDictionary, Option<DictionaryPrefix<'_>>),
    leaf: Leaf<'_>,
) -> Resolved {
    use crate::v2::references::LeafNode;
    let mut nodes = leaf.nodes();
    let (first, second) = (nodes.next(), nodes.next());
    match (first, second) {
        (Some(LeafNode::Term(id)), None) => {
            Resolved::Local(id, dictionary.readable_after(id, prefix))
        }
        _ if leaf
            .nodes()
            .any(|node| matches!(node, LeafNode::Blank { .. })) =>
        {
            Resolved::Residual
        }
        _ => Resolved::Unkeyable,
    }
}

/// The by-reference and triple definitions of a terms frame, by identifier,
/// where `first` is the identifier of `definitions[0]`.
///
/// # Errors
/// Returns a refused allocation.
pub(in crate::v2) fn term_marks(
    first: u64,
    definitions: &[crate::v2::TermDefinition<'_>],
) -> Result<Vec<(u64, Mark)>, TryReserveError> {
    let mut retained = Vec::new();
    for mark in definition_marks(first, definitions) {
        retained.try_reserve(1)?;
        retained.push(mark);
    }
    Ok(retained)
}

fn definition_marks<'a>(
    first: u64,
    definitions: &'a [crate::v2::TermDefinition<'_>],
) -> impl Iterator<Item = (u64, Mark)> + Clone + 'a {
    use crate::v2::TermDefinition;
    definitions
        .iter()
        .enumerate()
        .filter_map(move |(at, definition)| {
            let id = first.saturating_add(at as u64);
            let mark = match definition {
                TermDefinition::LiteralRef(..) => Mark::Literal,
                TermDefinition::ValueRef(_) => Mark::Octets,
                TermDefinition::Value(value) => Mark::Inline(Typed::of(*value)),
                TermDefinition::Triple(components) => Mark::Triple(*components),
                _ => return None,
            };
            Some((id, mark))
        })
}

pub(in crate::v2) fn retain_term_marks(
    first: u64,
    definitions: &[crate::v2::TermDefinition<'_>],
) -> Option<Vec<(u64, Mark)>> {
    let records = definition_marks(first, definitions);
    let count = records.clone().count();
    retain_records(records, count)
}

fn resolve_binding(
    binding: Binding<Leaf<'_>>,
    terms: (&SegmentDictionary, Option<DictionaryPrefix<'_>>),
) -> Binding<Resolved> {
    Binding {
        term: resolve_leaf(terms, binding.term),
        referent: binding.referent,
    }
}

fn resolve_suppression(
    suppression: Suppression<Leaf<'_>>,
    terms: (&SegmentDictionary, Option<DictionaryPrefix<'_>>),
) -> Suppression<Resolved> {
    let Ok(suppression) =
        suppression.try_map(|leaf| Ok::<_, core::convert::Infallible>(resolve_leaf(terms, leaf)));
    suppression
}

pub(in crate::v2) fn retain_bindings(
    entries: Vec<Binding<Leaf<'_>>>,
    terms: (&SegmentDictionary, Option<DictionaryPrefix<'_>>),
) -> Option<Source> {
    let count = entries.len();
    retain_records(
        entries
            .into_iter()
            .map(|entry| resolve_binding(entry, terms)),
        count,
    )
    .map(Source::Bindings)
}

pub(in crate::v2) fn retain_suppressions(
    entries: Vec<Suppression<Leaf<'_>>>,
    terms: (&SegmentDictionary, Option<DictionaryPrefix<'_>>),
) -> Option<Source> {
    let count = entries.len();
    retain_records(
        entries
            .into_iter()
            .map(|entry| resolve_suppression(entry, terms)),
        count,
    )
    .map(Source::Suppressions)
}

/// The source of a clear bindings or suppression payload, with the terms
/// resolved at arrival.
pub(in crate::v2) fn reference_source(
    kind: FrameType,
    payload: &[u8],
    registry: NonZeroU64,
    terms: (&SegmentDictionary, Option<DictionaryPrefix<'_>>),
) -> Result<Option<Source>, ReadFailure> {
    use crate::v2::references::{decode_bindings, decode_suppressions};
    let count = Fields::new(payload).array()?;
    Ok(match kind {
        FrameType::Bindings => {
            let entries =
                decode_bindings(payload, count, registry).map_err(ReadFailure::Content)?;
            let mut resolved = Vec::new();
            resolved.try_reserve_exact(entries.len())?;
            for entry in entries {
                resolved.push(resolve_binding(entry, terms));
            }
            Some(Source::Bindings(resolved))
        }
        FrameType::Suppress => {
            let entries =
                decode_suppressions(payload, count, registry).map_err(ReadFailure::Content)?;
            let mut resolved = Vec::new();
            resolved.try_reserve_exact(entries.len())?;
            for entry in entries {
                resolved.push(resolve_suppression(entry, terms));
            }
            Some(Source::Suppressions(resolved))
        }
        _ => None,
    })
}

/// The identifiers a row refers to.
pub(super) fn row_ids(row: Row) -> [Option<u64>; 4] {
    match row {
        Row::Quad([s, p, o], g) | Row::Annotation([s, p, o], _, g) => {
            [Some(s), Some(p), Some(o), g]
        }
        Row::ReifierBinding([r, t], g) => [Some(r), Some(t), g, None],
        Row::EmptyGraph(g) => [Some(g), None, None, None],
    }
}

/// The key of a tuple: SHA-256 of its deterministic encoding.
struct Tuple(Sha256);

impl io::Write for Tuple {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// One element of a key tuple.
#[derive(Clone, Copy)]
enum Part<'a> {
    Text(&'a str),
    Bytes(&'a [u8]),
    Uint(u64),
    BlobName(&'a [u8; DIGEST_LENGTH]),
    Referent(&'a Referent),
}

fn tuple_key(parts: &[Part<'_>]) -> [u8; 32] {
    let mut sink = Tuple(Sha256::new());
    // The sink never fails.
    let _ = head::write_head(&mut sink, head::ARRAY, parts.len() as u64);
    for part in parts {
        let _ = match *part {
            Part::Text(text) => head::write_text(&mut sink, text),
            Part::Bytes(bytes) => head::write_bytes(&mut sink, bytes),
            Part::Uint(value) => head::write_head(&mut sink, head::UNSIGNED, value),
            Part::BlobName(digest) => crate::v2::references::write_blob_name(&mut sink, digest),
            Part::Referent(referent) => crate::v2::references::write_referent(&mut sink, referent),
        };
    }
    sink.0.finalize()
}

/// The revision 1 binding posting key for a P4 blob declaration (P5 §4.7).
///
/// Supply the unit digest from the blob declaration, including a declared blob
/// member of a pack.
#[must_use]
pub fn blob_declaration_key(digest: &[u8; DIGEST_LENGTH]) -> [u8; 32] {
    tuple_key(&[Part::Text("decl"), Part::BlobName(digest)])
}

/// The revision one binding posting key for the P5 digest of a clear term.
///
/// This key requires a term whose source occurrence has no residual dependency.
#[must_use]
pub fn binding_term_key(term: &[u8; DIGEST_LENGTH]) -> [u8; DIGEST_LENGTH] {
    tuple_key(&[Part::Text("term"), Part::Bytes(term)])
}

/// The fields of a revision one statement posting.
pub(in crate::v2) enum StatementKey<'a> {
    Reifier(&'a [u8], &'a [u8; DIGEST_LENGTH]),
    Target(&'a [u8; DIGEST_LENGTH]),
    Component(u64, &'a [u8; DIGEST_LENGTH]),
    AnnotationPredicate(&'a [u8; DIGEST_LENGTH]),
    AnnotationObject(&'a [u8; DIGEST_LENGTH]),
}

impl StatementKey<'_> {
    pub(in crate::v2) fn digest(self) -> [u8; DIGEST_LENGTH] {
        match self {
            Self::Reifier(graph, reifier) => {
                tuple_key(&[Part::Text("r"), Part::Bytes(graph), Part::Bytes(reifier)])
            }
            Self::Target(term) => tuple_key(&[Part::Text("target"), Part::Bytes(term)]),
            Self::Component(index, term) => component_source_key(index, term),
            Self::AnnotationPredicate(term) => tuple_key(&[Part::Text("ap"), Part::Bytes(term)]),
            Self::AnnotationObject(term) => tuple_key(&[Part::Text("ao"), Part::Bytes(term)]),
        }
    }
}

/// The posting key for one immediate component of a triple source definition.
pub(in crate::v2) fn component_source_key(
    slot: u64,
    component: &[u8; DIGEST_LENGTH],
) -> [u8; DIGEST_LENGTH] {
    tuple_key(&[Part::Text("part"), Part::Uint(slot), Part::Bytes(component)])
}

/// The posting key for an exact dictionary definition.
pub(in crate::v2) fn definition_source_key(term: &[u8; DIGEST_LENGTH]) -> [u8; DIGEST_LENGTH] {
    tuple_key(&[Part::Text("def"), Part::Bytes(term)])
}

/// The fields of a revision one adjacency posting.
pub(in crate::v2) enum AdjacencyKey<'a> {
    Outgoing(&'a [u8], &'a [u8; DIGEST_LENGTH], &'a [u8; DIGEST_LENGTH]),
    Incoming(&'a [u8], &'a [u8; DIGEST_LENGTH], &'a [u8; DIGEST_LENGTH]),
    Predicate(&'a [u8], &'a [u8; DIGEST_LENGTH]),
    EmptyGraph(&'a [u8; DIGEST_LENGTH]),
}

impl AdjacencyKey<'_> {
    pub(in crate::v2) fn digest(self) -> [u8; DIGEST_LENGTH] {
        match self {
            Self::Outgoing(graph, predicate, subject) => tuple_key(&[
                Part::Text("out"),
                Part::Bytes(graph),
                Part::Bytes(predicate),
                Part::Bytes(subject),
            ]),
            Self::Incoming(graph, predicate, object) => tuple_key(&[
                Part::Text("in"),
                Part::Bytes(graph),
                Part::Bytes(predicate),
                Part::Bytes(object),
            ]),
            Self::Predicate(graph, predicate) => tuple_key(&[
                Part::Text("pred"),
                Part::Bytes(graph),
                Part::Bytes(predicate),
            ]),
            Self::EmptyGraph(graph) => tuple_key(&[Part::Text("empty"), Part::Bytes(graph)]),
        }
    }
}

/// Admit the reachable external term definitions before hashing them (P7-78c).
pub(in crate::v2) fn external_term_digests<const N: usize>(
    fold: &RdfFold,
    roots: [Option<TermId>; N],
    segment: u64,
    limits: ReadLimits,
    tuple_bytes: u64,
) -> Result<Option<[Option<[u8; DIGEST_LENGTH]>; N]>, TryReserveError> {
    // External definitions have no copied prefixes.
    let decoded = u128::from(limits.second_generation.payload.decoded_bytes_per_frame);
    let Some(mut remaining) = decoded.checked_sub(u128::from(tuple_bytes)) else {
        return Ok(None);
    };
    let nesting = limits.second_generation_nesting_depth.min(NESTING_LIMIT);
    enum Visit {
        Enter(TermId, usize),
        LeaveTriple(TermId, [TermId; 3]),
    }
    let mut heights = FastMap::<TermId, usize>::default();
    let mut pending = Vec::new();
    let starting_terms = roots.iter().flatten();
    pending.try_reserve(starting_terms.clone().count())?;
    pending.extend(starting_terms.map(|&root| Visit::Enter(root, 1)));
    let string = |len: usize| super::head_length_wide(len as u128) + len as u128;
    while let Some(visit) = pending.pop() {
        let (id, height) = match visit {
            Visit::LeaveTriple(id, components) => {
                let [Some(subject), Some(predicate), Some(object)] =
                    components.map(|component| heights.get(&component).copied())
                else {
                    return Ok(None);
                };
                (id, 1 + subject.max(predicate).max(object))
            }
            Visit::Enter(id, depth) => {
                // The last definition's array fields stand one level deeper.
                // A later use rechecks the cached height without charging bytes again.
                let height = heights.get(&id).copied();
                if depth + height.unwrap_or(0) >= nesting {
                    return Ok(None);
                }
                if height.is_some() {
                    continue;
                }
                let term = fold.term(id);
                let size = match term {
                    Some(Term::Iri(text)) => 2 + string(text.len()),
                    Some(Term::Blank {
                        segment: scope,
                        label,
                    }) if *scope == segment => 2 + string(label.len()),
                    Some(Term::Typed { lexical, datatype }) => {
                        // P3 §2.4 defines the datatype IRI at a separate root.
                        pending.try_reserve(1)?;
                        pending.push(Visit::Enter(*datatype, 1));
                        37 + string(lexical.len())
                    }
                    Some(Term::Language { lexical, .. }) => {
                        // [2, lexical, form, SHA-256(E(annotation))]
                        37 + string(lexical.len())
                    }
                    Some(Term::Triple(components)) => {
                        pending.try_reserve(1 + components.len())?;
                        pending.push(Visit::LeaveTriple(id, *components));
                        pending.extend(
                            components
                                .iter()
                                .map(|&component| Visit::Enter(component, depth + 1)),
                        );
                        // [3, D(s), D(p), D(o)]
                        104
                    }
                    Some(Term::Blank { .. }) | None => return Ok(None),
                };
                let Some(available) = remaining.checked_sub(size) else {
                    return Ok(None);
                };
                remaining = available;
                if matches!(term, Some(Term::Triple(_))) {
                    continue;
                }
                (id, 0)
            }
        };
        heights.try_reserve(1)?;
        heights.insert(id, height);
    }
    let mut digests = Digests::external(fold);
    let mut resolved = [None; N];
    for (term, result) in roots.into_iter().zip(&mut resolved) {
        let Some(term) = term else { continue };
        match digests.of(term) {
            Ok(digest) => *result = Some(digest),
            Err(Unavailable) => return Ok(None),
            Err(ComparisonError::Resource(error)) => return Err(error),
        }
    }
    Ok(Some(resolved))
}

/// One suppression test with potentially shared external term definitions.
pub(in crate::v2) fn probe_suppression_key(
    fold: &RdfFold,
    probe: Suppression<TermId>,
    segment: u64,
    limits: ReadLimits,
) -> Result<Option<[u8; DIGEST_LENGTH]>, TryReserveError> {
    let mut size = SuppressionTupleBytes(0);
    // Every term field in the encoded tuple holds a digest of this width.
    let _ = write_suppression_tuple(&mut size, &probe, |sink, _| {
        head::write_bytes(sink, &[0; DIGEST_LENGTH])
    });
    let Some(digests) = external_term_digests(
        fold,
        LocalTerms::suppression_leaves(probe),
        segment,
        limits,
        size.0,
    )?
    else {
        return Ok(None);
    };
    let mut terms = digests.into_iter().flatten();
    // Both walks visit the leaves in P3 field order.
    Ok(probe
        .try_map(|_| terms.next().ok_or(Unavailable))
        .ok()
        .map(|entry| suppression_key(&entry)))
}

struct SuppressionTupleBytes(u64);

impl io::Write for SuppressionTupleBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // The tuple holds fixed-width digest fields and at most four leaves.
        self.0 += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(in crate::v2) fn suppression_key(
    entry: &Suppression<[u8; DIGEST_LENGTH]>,
) -> [u8; DIGEST_LENGTH] {
    let mut sink = Tuple(Sha256::new());
    // The sink never fails.
    let _ = write_suppression_tuple(&mut sink, entry, |sink, digest| {
        head::write_bytes(sink, digest)
    });
    sink.0.finalize()
}

fn write_suppression_tuple<W: io::Write, T>(
    out: &mut W,
    entry: &Suppression<T>,
    mut term: impl FnMut(&mut W, &T) -> io::Result<()>,
) -> io::Result<()> {
    head::write_head(out, head::ARRAY, 2)?;
    head::write_text(out, "hide")?;
    head::write_head(out, head::ARRAY, 2)?;
    head::write_head(out, head::UNSIGNED, entry.kind() as u64)?;
    match entry {
        Suppression::Term(value) | Suppression::Reifier(value) | Suppression::Graph(value) => {
            term(out, value)
        }
        Suppression::Quad(leaves, graph) | Suppression::Annotation(leaves, graph) => {
            write_suppression_row(out, leaves, graph.as_ref(), term)
        }
        Suppression::ReifierBinding(leaves, graph) => {
            write_suppression_row(out, leaves, graph.as_ref(), term)
        }
        Suppression::Blob(digest) => crate::v2::references::write_blob_name(out, digest),
        Suppression::Binding(binding) => {
            head::write_head(out, head::ARRAY, 2)?;
            term(out, &binding.term)?;
            crate::v2::references::write_referent(out, &binding.referent)
        }
    }
}

fn write_suppression_row<W: io::Write, T>(
    out: &mut W,
    leaves: &[T],
    graph: Option<&T>,
    mut term: impl FnMut(&mut W, &T) -> io::Result<()>,
) -> io::Result<()> {
    head::write_head(out, head::ARRAY, leaves.len() as u64 + 1)?;
    for leaf in leaves {
        term(out, leaf)?;
    }
    crate::v2::fields::write_option(out, graph, term)
}

/// The revision one binding posting key for an exact tagged P3 referent.
///
/// Use the residual key when the binding's source term has a residual dependency.
#[must_use]
pub fn binding_referent_key(referent: &Referent) -> [u8; DIGEST_LENGTH] {
    tuple_key(&[Part::Text("ref"), Part::Referent(referent)])
}

/// A posting: the key, the ordinary position and the ordinal in the frame.
type Posting = (Vec<u8>, u64, u64);

type Comparison<T> = Result<T, ComparisonError>;

/// The resolved value of one physical, clear triple definition.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::v2) struct ParentDefinition {
    pub(in crate::v2) location: [u64; 2],
    pub(in crate::v2) term: TermId,
    pub(in crate::v2) digest: [u8; DIGEST_LENGTH],
}

impl ParentDefinition {
    // Charge the location and term handle as three fixed-width integers.
    pub(in crate::v2) const BYTES: u64 = (3 * size_of::<u64>() + DIGEST_LENGTH) as u64;
}

/// Parent evidence with a separate retention ceiling.
pub(in crate::v2) struct ParentCapture {
    remaining: u64,
    entries: Option<Vec<ParentDefinition>>,
}

impl ParentCapture {
    pub(in crate::v2) const fn new(remaining: u64) -> Self {
        Self {
            remaining,
            entries: Some(Vec::new()),
        }
    }

    fn push(&mut self, parent: ParentDefinition) -> Result<(), TryReserveError> {
        let Some(entries) = &mut self.entries else {
            return Ok(());
        };
        let Some(remaining) = self.remaining.checked_sub(ParentDefinition::BYTES) else {
            self.entries = None;
            return Ok(());
        };
        crate::v2::fields::push(entries, parent)?;
        self.remaining = remaining;
        Ok(())
    }

    pub(in crate::v2) fn into_entries(self) -> Option<Vec<ParentDefinition>> {
        self.entries
    }
}

struct Derivation<'a, 'b> {
    store: &'a Store<'b>,
    targets: &'a dyn ReferenceTargets,
    dictionary: &'a SegmentDictionary,
    fold: &'a RdfFold,
    prefix: Option<DictionaryPrefix<'a>>,
    digests: Digests<'a>,
    octets: FastMap<TermId, OctetsKey<'a>>,
    postings: Vec<Posting>,
    /// Whether the entry being encoded holds a residual leaf.
    residual: bool,
    parents: Option<&'a mut ParentCapture>,
}

enum OctetsKey<'a> {
    Bytes(&'a [u8]),
    Derived([u8; 17]),
}

impl OctetsKey<'_> {
    fn derive(&mut self) -> [u8; 17] {
        match self {
            Self::Derived(key) => *key,
            Self::Bytes(bytes) => {
                let key = octets_key(bytes);
                *self = Self::Derived(key);
                key
            }
        }
    }
}

impl Derivation<'_, '_> {
    fn digest(&mut self, term: TermId) -> Comparison<[u8; 32]> {
        self.digests.of(term)
    }

    fn push(&mut self, key: &[u8], position: u64, ordinal: u64) -> Comparison<()> {
        let key = crate::v2::fields::copy_bytes(key)?;
        crate::v2::fields::push(&mut self.postings, (key, position, ordinal))?;
        Ok(())
    }

    fn graph(&mut self, graph: Option<TermId>) -> Comparison<Vec<u8>> {
        Ok(match graph {
            None => Vec::new(),
            Some(graph) => crate::v2::fields::copy_bytes(&self.digest(graph)?)?,
        })
    }

    fn rows(&mut self, family: u64, position: u64) -> Comparison<()> {
        let (rows, scope) = self
            .store
            .rows_at(position, self.targets, true)
            .ok_or(Unavailable)?;
        for (ordinal, row) in rows.enumerate() {
            let row = row.map_err(|_| Unavailable)?;
            let ordinal = ordinal as u64;
            // A row that depends on a by-reference definition takes the
            // residual key alone, if its kind contributes to the family.
            if row_ids(row)
                .into_iter()
                .flatten()
                .any(|id| self.store.taint(id).is_some())
            {
                if matches!(
                    (family, row),
                    (STATEMENT, Row::ReifierBinding(..) | Row::Annotation(..)) | (ADJACENCY, _)
                ) {
                    self.push(&Self::residual_key(family), position, ordinal)?;
                }
                continue;
            }
            let RowDisposition::Accepted(line) =
                self.dictionary
                    .resolve_scoped_row_after(row, scope, self.prefix)
            else {
                return Err(Unavailable);
            };
            match (family, line) {
                (STATEMENT, Line::ReifierBinding([reifier, triple], graph)) => {
                    let graph = self.graph(graph)?;
                    let reifier = self.digest(reifier)?;
                    let target = self.digest(triple)?;
                    let Some(Term::Triple(components)) =
                        self.fold.term_after(triple, self.prefix.map(|p| p.fold))
                    else {
                        return Err(Unavailable);
                    };
                    let components = *components;
                    self.push(
                        &StatementKey::Reifier(&graph, &reifier).digest(),
                        position,
                        ordinal,
                    )?;
                    self.push(&StatementKey::Target(&target).digest(), position, ordinal)?;
                    for (index, component) in components.into_iter().enumerate() {
                        let component = self.digest(component)?;
                        self.push(
                            &StatementKey::Component(index as u64, &component).digest(),
                            position,
                            ordinal,
                        )?;
                    }
                }
                (STATEMENT, Line::Annotation([reifier, p, o], _, graph)) => {
                    let graph = self.graph(graph)?;
                    let (reifier, p, o) = (self.digest(reifier)?, self.digest(p)?, self.digest(o)?);
                    self.push(
                        &StatementKey::Reifier(&graph, &reifier).digest(),
                        position,
                        ordinal,
                    )?;
                    self.push(
                        &StatementKey::AnnotationPredicate(&p).digest(),
                        position,
                        ordinal,
                    )?;
                    self.push(
                        &StatementKey::AnnotationObject(&o).digest(),
                        position,
                        ordinal,
                    )?;
                }
                (ADJACENCY, Line::EmptyGraph(graph)) => {
                    let graph = self.digest(graph)?;
                    self.push(
                        &AdjacencyKey::EmptyGraph(&graph).digest(),
                        position,
                        ordinal,
                    )?;
                }
                (ADJACENCY, line) => {
                    let (subject, predicate, object, graph) = match line {
                        Line::Quad([s, p, o], graph) => {
                            (self.digest(s)?, self.digest(p)?, self.digest(o)?, graph)
                        }
                        Line::Annotation([r, p, o], _, graph) => {
                            (self.digest(r)?, self.digest(p)?, self.digest(o)?, graph)
                        }
                        Line::ReifierBinding([r, t], graph) => (
                            self.digest(r)?,
                            TermKey::Iri(rdf::REIFIES).digest(),
                            self.digest(t)?,
                            graph,
                        ),
                        Line::EmptyGraph(_) => return Err(Unavailable),
                    };
                    let graph = self.graph(graph)?;
                    for key in [
                        AdjacencyKey::Outgoing(&graph, &predicate, &subject),
                        AdjacencyKey::Incoming(&graph, &predicate, &object),
                        AdjacencyKey::Predicate(&graph, &predicate),
                    ] {
                        self.push(&key.digest(), position, ordinal)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn terms(&mut self, family: u64, position: u64, first: u64, count: u64) -> Comparison<()> {
        for ordinal in 0..count {
            let id = first.checked_add(ordinal).ok_or(Unavailable)?;
            // A definition that depends on a by-reference one takes the
            // residual key alone; the typed index lists only tag 7 and tag 6.
            if let Some(taint) = self.store.taint(id) {
                if family == DICTIONARY || taint == Taint::Octets {
                    self.push(&Self::residual_key(family), position, ordinal)?;
                }
                continue;
            }
            let term = self
                .dictionary
                .readable_after(id, self.prefix)
                .ok_or(Unavailable)?;
            match family {
                DICTIONARY => {
                    let digest = self.digest(term)?;
                    self.push(&definition_source_key(&digest), position, ordinal)?;
                    if let Some(Term::Triple(components)) =
                        self.fold.term_after(term, self.prefix.map(|p| p.fold))
                    {
                        if let Some(parents) = self.parents.as_deref_mut() {
                            parents.push(ParentDefinition {
                                location: [position, ordinal],
                                term,
                                digest,
                            })?;
                        }
                        for (index, component) in (*components).into_iter().enumerate() {
                            let component = self.digest(component)?;
                            self.push(
                                &component_source_key(index as u64, &component),
                                position,
                                ordinal,
                            )?;
                        }
                    }
                }
                _ => {
                    if let Some(value) = self.store.inline(id) {
                        let key = match value {
                            Typed::Octets => {
                                self.octets.get_mut(&term).ok_or(Unavailable)?.derive()
                            }
                            _ => ordered_key(value).ok_or(Unavailable)?,
                        };
                        self.push(&key, position, ordinal)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn blobs(&mut self, position: u64, names: &[(u64, [u8; DIGEST_LENGTH])]) -> Comparison<()> {
        for (ordinal, digest) in names {
            self.push(&blob_declaration_key(digest), position, *ordinal)?;
        }
        Ok(())
    }

    fn residual_key(family: u64) -> Vec<u8> {
        if family == TYPED_VALUE {
            vec![0; 17]
        } else {
            tuple_key(&[]).to_vec()
        }
    }

    fn binding(&mut self, position: u64, bindings: &[Binding<Resolved>]) -> Comparison<()> {
        for (ordinal, binding) in bindings.iter().enumerate() {
            let ordinal = ordinal as u64;
            match binding.term {
                Resolved::Unkeyable => return Err(Unavailable),
                Resolved::Residual => {
                    self.push(&Self::residual_key(BINDING), position, ordinal)?;
                }
                Resolved::Local(id, term) => {
                    if self.store.taint(id).is_some() {
                        self.push(&Self::residual_key(BINDING), position, ordinal)?;
                        continue;
                    }
                    let term = self.digest(term.ok_or(Unavailable)?)?;
                    self.push(&binding_term_key(&term), position, ordinal)?;
                    self.push(&binding_referent_key(&binding.referent), position, ordinal)?;
                }
            }
        }
        Ok(())
    }

    fn suppressions(&mut self, position: u64, entries: &[Suppression<Resolved>]) -> Comparison<()> {
        for (ordinal, entry) in entries.iter().enumerate() {
            self.residual = false;
            let entry = entry.try_map(|leaf| self.suppressed_term_digest(leaf))?;
            let key = if self.residual {
                tuple_key(&[])
            } else {
                suppression_key(&entry)
            };
            self.push(&key, position, ordinal as u64)?;
        }
        Ok(())
    }

    fn suppressed_term_digest(&mut self, leaf: Resolved) -> Comparison<[u8; DIGEST_LENGTH]> {
        match leaf {
            Resolved::Local(id, term) => {
                if self.store.taint(id).is_some() {
                    self.residual = true;
                    // A residual record is keyed by the empty tuple.
                    return Ok([0; DIGEST_LENGTH]);
                }
                self.digest(term.ok_or(Unavailable)?)
            }
            Resolved::Residual => {
                self.residual = true;
                Ok([0; DIGEST_LENGTH])
            }
            Resolved::Unkeyable => Err(Unavailable),
        }
    }
}

/// The ordered key of a typed value: its value kind byte and a 16-byte body.
pub(in crate::v2) fn ordered_key(value: Typed) -> Option<[u8; 17]> {
    let mut key = [0; 17];
    key[0] = value.kind() as u8;
    match value {
        Typed::Boolean(value) => {
            key[16] = u8::from(value);
        }
        Typed::Unsigned(value) => {
            key[9..].copy_from_slice(&value.to_be_bytes());
        }
        Typed::Integer(value) => {
            let shifted = value.wrapping_add(1_i128 << 64) as u128;
            key[1..].copy_from_slice(&shifted.to_be_bytes());
        }
        Typed::Time(seconds, nanoseconds) => {
            let shifted = (seconds + (1_i128 << 64)) as u128;
            key[1..13].copy_from_slice(&shifted.to_be_bytes()[4..]);
            key[13..].copy_from_slice(&u32::try_from(nanoseconds).ok()?.to_be_bytes());
        }
        Typed::Octets => return None,
    }
    Some(key)
}

fn octets_key(bytes: &[u8]) -> [u8; 17] {
    let mut key = [0; 17];
    key[0] = Typed::Octets.kind() as u8;
    key[1..].copy_from_slice(&Sha256::digest(bytes)[..16]);
    key
}

/// A verified source payload test after encoding its query terms.
#[derive(Clone, Copy)]
pub(in crate::v2) enum SourceKey {
    Digest([u8; DIGEST_LENGTH]),
    TypedRange { first: [u8; 17], last: [u8; 17] },
}

impl From<[u8; DIGEST_LENGTH]> for SourceKey {
    fn from(digest: [u8; DIGEST_LENGTH]) -> Self {
        Self::Digest(digest)
    }
}

/// Encode an admitted P5 typed range under the P7 decoded test ceiling.
pub(in crate::v2) fn typed_source_key(
    [lower, upper]: [TypedValue<'_>; 2],
    limits: ReadLimits,
) -> Option<SourceKey> {
    let [first, last] = admit_typed_range(
        [lower, upper],
        u128::from(limits.second_generation.payload.decoded_bytes_per_frame),
    )?;
    if let TypedValue::Octets(bytes) = lower {
        let key = octets_key(bytes);
        return Some(SourceKey::TypedRange {
            first: key,
            last: key,
        });
    }
    Some(SourceKey::TypedRange {
        first: ordered_key(first)?,
        last: ordered_key(last)?,
    })
}

/// P7 §3.9c endpoints within the supplied decoded test ceiling.
pub(in crate::v2) fn admit_typed_range(
    [lower, upper]: [TypedValue<'_>; 2],
    ceiling: u128,
) -> Option<[Typed; 2]> {
    // Charge the array head and both records before touching octet contents.
    if 1 + typed_value_bytes(lower)? + typed_value_bytes(upper)? > ceiling {
        return None;
    }
    let first = Typed::of(lower);
    let last = Typed::of(upper);
    if first.kind() != last.kind()
        || first > last
        || (matches!(lower, TypedValue::Octets(_)) && lower != upper)
    {
        return None;
    }
    Some([first, last])
}

fn typed_value_bytes(value: TypedValue<'_>) -> Option<u128> {
    let unsigned = |value| head::head_len(value) as u128;
    let signed = |value: i128| {
        u64::try_from(if value < 0 { !value } else { value })
            .ok()
            .map(unsigned)
    };
    // Every value record has a one-byte array head and a one-byte kind.
    let body = match value {
        TypedValue::Boolean(_) => 1,
        TypedValue::Unsigned(value) => unsigned(value),
        TypedValue::Integer(value) => signed(value)?,
        TypedValue::Time {
            seconds,
            nanoseconds,
        } => {
            let (seconds, nanoseconds) = (i128::from(seconds), u64::from(nanoseconds));
            if !((SECONDS.0..=SECONDS.1).contains(&seconds) && nanoseconds < NANOSECONDS) {
                return None;
            }
            signed(seconds)? + unsigned(nanoseconds)
        }
        TypedValue::Octets(bytes) => unsigned(bytes.len() as u64) + bytes.len() as u128,
    };
    Some(2 + body)
}

/// The postings an admitted `source_index` payload states, sorted, or `None`
/// when a group cannot be expanded.
fn stated(payload: &[u8]) -> Comparison<Vec<Posting>> {
    let mut postings = Vec::new();
    walk_postings(payload, |key, position, ordinal| {
        let key = crate::v2::fields::copy_bytes(key)?;
        crate::v2::fields::push(&mut postings, (key, position, ordinal))?;
        Ok(())
    })?;
    postings.sort_unstable();
    postings.dedup();
    Ok(postings)
}

fn walk_postings(
    payload: &[u8],
    mut emit: impl FnMut(&[u8], u64, u64) -> Comparison<()>,
) -> Comparison<()> {
    let mut fields = Fields::new(payload);
    let count = fields.array().map_err(|_| Unavailable)?;
    for _ in 0..count {
        fields.record(5).map_err(|_| Unavailable)?;
        let key = fields.bytes().map_err(|_| Unavailable)?;
        let position = fields.uint().map_err(|_| Unavailable)?;
        let base = fields.uint().map_err(|_| Unavailable)?;
        let mut push = |ordinal: u64| emit(key, position, ordinal);
        if fields.boolean().map_err(|_| Unavailable)? {
            let bits = fields.bytes().map_err(|_| Unavailable)?;
            for (index, byte) in bits.iter().enumerate() {
                for bit in 0..8_u64 {
                    if byte >> bit & 1 == 1 {
                        push(
                            base.checked_add(index as u64 * 8 + bit)
                                .ok_or(Unavailable)?,
                        )?;
                    }
                }
            }
        } else {
            let differences = fields.array().map_err(|_| Unavailable)?;
            let mut ordinal = base;
            push(ordinal)?;
            for _ in 0..differences {
                ordinal = ordinal
                    .checked_add(fields.uint().map_err(|_| Unavailable)?)
                    .ok_or(Unavailable)?;
                push(ordinal)?;
            }
        }
    }
    fields.finish().map_err(|_| Unavailable)
}

/// Select the matching and residual locations of a verified source payload.
pub(in crate::v2) fn source_locations(
    payload: &[u8],
    key: SourceKey,
    limit: u64,
) -> Result<Option<Vec<[u64; 2]>>, TryReserveError> {
    let digest_residual;
    let residual: &[u8] = match key {
        SourceKey::Digest(_) => {
            digest_residual = tuple_key(&[]);
            &digest_residual
        }
        SourceKey::TypedRange { .. } => &[0; 17],
    };
    let mut locations = FastSet::default();
    match walk_postings(payload, |posting, position, ordinal| {
        let selected = match &key {
            SourceKey::Digest(key) => posting == key,
            SourceKey::TypedRange { first, last } => {
                first.as_slice() <= posting && posting <= last.as_slice()
            }
        };
        let location = [position, ordinal];
        if (selected || posting == residual) && !locations.contains(&location) {
            if locations.len() as u64 >= limit {
                return Err(Unavailable);
            }
            locations.try_reserve(1)?;
            locations.insert(location);
        }
        Ok(())
    }) {
        Ok(()) => {
            let mut ordered = Vec::new();
            ordered.try_reserve_exact(locations.len())?;
            ordered.extend(locations);
            ordered.sort_unstable();
            Ok(Some(ordered))
        }
        Err(Unavailable) => Ok(None),
        Err(ComparisonError::Resource(error)) => Err(error),
    }
}

/// The family and covered interval of an admitted `source_index` content
/// record.
pub(in crate::v2) fn claim(mut content: Fields<'_>) -> Option<(u64, (u64, u64))> {
    content.record(5).ok()?;
    let family = content.uint().ok()?;
    content.uint().ok()?;
    content.uint().ok()?;
    let first = content.uint().ok()?;
    let count = content.uint().ok()?;
    Some((family, (first, first.checked_add(count)?)))
}

/// Compare the postings an admitted `source_index` states with those the
/// retained records derive for its family and interval (P5-23h).
pub(in crate::v2) fn compare_source_index_with_parents(
    store: &Store<'_>,
    family: u64,
    interval: (u64, u64),
    payload: &[u8],
    position: u64,
    context: (
        &SegmentDictionary,
        &RdfFold,
        Option<DictionaryPrefix<'_>>,
        NonZeroU64,
    ),
    (targets, parents): (&dyn ReferenceTargets, Option<&mut ParentCapture>),
) -> Result<SummaryClaim, TryReserveError> {
    let (dictionary, fold, prefix, _) = context;
    if store.opaque_before(position) || store.missing_terms_before(position) {
        return Ok(SummaryClaim::Unverified);
    }
    let stated = match stated(payload) {
        Ok(stated) => stated,
        Err(Unavailable) => return Ok(SummaryClaim::Unverified),
        Err(ComparisonError::Resource(error)) => return Err(error),
    };
    let mut octets = FastMap::default();
    if family == TYPED_VALUE {
        for (term, value) in prefix
            .map_or(&[][..], |prefix| prefix.fold.values())
            .iter()
            .chain(fold.values())
        {
            if let LiteralValue::Octets(bytes) = value {
                octets.try_reserve(1)?;
                octets.insert(*term, OctetsKey::Bytes(bytes.as_ref()));
            }
        }
    }
    let mut derivation = Derivation {
        store,
        targets,
        dictionary,
        fold,
        prefix,
        digests: Digests::new(fold, prefix.map(|p| p.fold)),
        octets,
        postings: Vec::new(),
        residual: false,
        parents,
    };
    for at in interval.0..interval.1 {
        let Some(fact) = store.fact(at) else {
            return Ok(SummaryClaim::Unverified);
        };
        let derived = match (fact.kind, store.source_at(at)) {
            (Some(FrameType::Terms), Some(Source::Terms { first, count, .. }))
                if matches!(family, DICTIONARY | TYPED_VALUE) =>
            {
                derivation.terms(family, at, *first, *count)
            }
            (Some(FrameType::Bindings), Some(Source::Bindings(bindings))) if family == BINDING => {
                derivation.binding(at, bindings)
            }
            (Some(FrameType::Suppress), Some(Source::Suppressions(entries)))
                if family == SUPPRESSION =>
            {
                derivation.suppressions(at, entries)
            }
            (_, Some(Source::Blobs(names))) if family == BINDING => derivation.blobs(at, names),
            (Some(FrameType::ReifierBindings | FrameType::Annotations), _)
                if matches!(family, STATEMENT | ADJACENCY) =>
            {
                derivation.rows(family, at)
            }
            (Some(FrameType::Quads | FrameType::EmptyGraphs), _) if family == ADJACENCY => {
                derivation.rows(family, at)
            }
            // A frame that no record of this family comes from.
            (Some(kind), _) if contributes(kind, family) => Err(Unavailable),
            _ => Ok(()),
        };
        match derived {
            Err(ComparisonError::Resource(error)) => return Err(error),
            Err(Unavailable) => return Ok(SummaryClaim::Unverified),
            Ok(()) if !fact.folded && contributes_any(fact.kind) => {
                return Ok(SummaryClaim::Unverified);
            }
            Ok(()) => {}
        }
    }
    let mut derived = derivation.postings;
    derived.sort_unstable();
    derived.dedup();
    Ok(if derived == stated {
        SummaryClaim::Verified
    } else {
        SummaryClaim::Contradicted
    })
}

/// Whether a frame of `kind` supplies records to `family`.
fn contributes(kind: FrameType, family: u64) -> bool {
    match kind {
        FrameType::Terms => matches!(family, DICTIONARY | TYPED_VALUE),
        FrameType::Bindings
        | FrameType::Blob
        | FrameType::Recipe
        | FrameType::External
        | FrameType::Pack => family == BINDING,
        FrameType::Suppress => family == SUPPRESSION,
        FrameType::ReifierBindings | FrameType::Annotations => {
            matches!(family, STATEMENT | ADJACENCY)
        }
        FrameType::Quads | FrameType::EmptyGraphs => family == ADJACENCY,
        _ => false,
    }
}

fn contributes_any(kind: Option<FrameType>) -> bool {
    kind.is_some_and(|kind| (1..=6).any(|family| contributes(kind, family)))
}
