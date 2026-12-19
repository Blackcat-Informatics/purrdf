// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Typed, memoized transfer from one read view into a native dataset builder.

use core::convert::Infallible;
use purrdf_lex::allocation::{CapacityError, StorageError};

use super::term_walk::{Nested, try_fold_nested};
use crate::hash::FastMap;
use crate::{DatasetView, RdfDatasetBuilder, TermGuard, TermId, TermRef};

/// Resolve a source term in another native dictionary without an owned term
/// tree. The memo belongs to this exact source/target/scope translation.
///
/// The walk runs over [`try_fold_nested`]'s work list. A term is entered by first
/// consulting `memo`; a triple term's subject, predicate and object are each looked
/// up fully, in that order — every one of them, whether or not an earlier one was
/// found — and the triple is looked up by their answers once all three exist. Every
/// term's answer is recorded in `memo` as soon as it is known.
pub(crate) fn lookup_native_term(
    source: &crate::RdfDataset,
    target: &crate::RdfDataset,
    id: TermId,
    scope: impl Fn(crate::BlankScope) -> Option<crate::BlankScope> + Copy,
    memo: &mut FastMap<TermId, Option<TermId>>,
) -> Option<TermId> {
    let found = try_fold_nested(
        id,
        memo,
        |memo, id| {
            if let Some(found) = memo.get(&id) {
                return Ok::<_, Infallible>(Nested::Leaf(*found));
            }
            let found = match source.resolve(id) {
                TermRef::Iri(iri) => target.term_id_by_iri(iri),
                TermRef::Blank {
                    label,
                    scope: original,
                } => scope(original).and_then(|scope| target.term_id_by_blank(label, scope)),
                TermRef::Literal {
                    lexical,
                    datatype,
                    language,
                    direction,
                } => {
                    let TermRef::Iri(datatype) = source.resolve(datatype) else {
                        unreachable!("native datatype is an IRI")
                    };
                    target.term_id_by_literal(lexical, datatype, language, direction)
                }
                TermRef::Triple { s, p, o } => return Ok(Nested::Triple(s, p, o)),
            };
            memo.insert(id, found);
            Ok(Nested::Leaf(found))
        },
        |memo, id, s, p, o| {
            let found = match (s, p, o) {
                (Some(s), Some(p), Some(o)) => target.term_id_by_triple(s, p, o),
                _ => None,
            };
            memo.insert(id, found);
            Ok(found)
        },
    );
    match found {
        Ok(found) => found,
    }
}

/// Operational counts for a typed import. These describe work performed, never
/// a content identity, correctness certificate, or cache key.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DatasetImportStats {
    /// Distinct source terms resolved and interned, including triple components.
    pub terms: usize,
    /// Term requests answered by the import's source-local memo.
    pub reused_terms: usize,
    /// Base quad rows replayed (the builder may deduplicate them).
    pub quads: usize,
    /// Reifier bindings replayed.
    pub reifiers: usize,
    /// Annotation rows replayed.
    pub annotations: usize,
    /// Named graphs declared, including graphs without any rows.
    pub named_graphs: usize,
}

/// The three physical streams, in their stable table order.
pub(crate) fn record_ids<D: DatasetView>(
    view: &D,
) -> impl Iterator<Item = (super::mutable::RecordKind, crate::QuadIds<D::Id>)> + '_ {
    use super::mutable::RecordKind;
    view.quads()
        .map(|q| (RecordKind::Ordinary, q))
        .chain(view.reifier_quads().map(|q| (RecordKind::Reifier, q)))
        .chain(view.annotation_quads().map(|q| (RecordKind::Annotation, q)))
}

/// Export exact physical records from an admitted native view.
///
/// # Errors
/// Refuses an invalid term handle rather than returning an incomplete snapshot.
pub fn record_values<D: DatasetView<ReadError = Infallible>>(
    view: &D,
) -> Result<Vec<super::mutable::RecordValues>, crate::RdfDiagnostic> {
    record_values_from(view, record_ids(view))
}

/// Resolve only the selected physical rows, after indexed pattern admission.
pub(crate) fn record_values_from<D: DatasetView<ReadError = Infallible>>(
    view: &D,
    rows: impl Iterator<Item = (super::mutable::RecordKind, crate::QuadIds<D::Id>)>,
) -> Result<Vec<super::mutable::RecordValues>, crate::RdfDiagnostic> {
    rows.map(|(kind, q)| {
        let value = |id| {
            view.term_value(id).map_err(|error| {
                crate::RdfDiagnostic::from_native_cause("rdf-ir-record-term", error)
            })
        };
        Ok(super::mutable::RecordValues {
            kind,
            quad: super::mutable::QuadValues {
                s: value(q.s)?,
                p: value(q.p)?,
                o: value(q.o)?,
                g: q.g.map(value).transpose()?,
            },
        })
    })
    .collect()
}

/// A read or bounded resident-materialization failure.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DatasetImportError<E> {
    /// The source could not be read completely.
    Read(E),
    /// The requested materialization cannot be addressed by the resident builder.
    Capacity(CapacityError),
    /// A physical allocation refused before successful materialization.
    Storage(StorageError),
}

impl<E: purrdf_hash::error::StructuredError> purrdf_hash::error::StructuredError
    for DatasetImportError<E>
{
    purrdf_hash::error_visit! {
        Read(cause) => "dataset-import-read" { "cause" => Cause(cause) },
        Capacity(cause) => "dataset-import-capacity" { "cause" => Cause(cause) },
        Storage(cause) => "dataset-import-storage" { "cause" => Cause(cause) },
    }
}
impl<E: core::fmt::Display> core::fmt::Display for DatasetImportError<E> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Read(error) => write!(f, "dataset import read failed: {error}"),
            Self::Capacity(error) => error.fmt(f),
            Self::Storage(error) => error.fmt(f),
        }
    }
}
impl<E: std::error::Error + 'static> std::error::Error for DatasetImportError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(error) => Some(error),
            Self::Capacity(error) => Some(error),
            Self::Storage(error) => Some(error),
        }
    }
}

impl<E> From<StorageError> for DatasetImportError<E> {
    fn from(error: StorageError) -> Self {
        match error {
            StorageError::Capacity(error) => Self::Capacity(error),
            error => Self::Storage(error),
        }
    }
}

impl From<DatasetImportError<Infallible>> for StorageError {
    fn from(error: DatasetImportError<Infallible>) -> Self {
        match error {
            DatasetImportError::Read(error) => match error {},
            DatasetImportError::Capacity(error) => Self::Capacity(error),
            DatasetImportError::Storage(error) => error,
        }
    }
}

impl From<DatasetImportError<Infallible>> for crate::RdfDiagnostic {
    fn from(error: DatasetImportError<Infallible>) -> Self {
        StorageError::from(error).into()
    }
}

/// An import bound to exactly one immutable source and one destination builder.
///
/// Repeated source IDs reuse the destination ID without constructing an owned
/// term tree. Triple components are transferred once each; blank labels
/// retain their explicit scopes. A fresh importer is required for each source,
/// so equal numeric IDs in unrelated datasets never alias. The destination
/// builder still deduplicates equal RDF values across imports.
///
/// The memo is bounded by the source's referenced term count and released with
/// this importer. This is a materialization boundary; callers that can consume
/// the source view directly should keep doing so. Nothing is published until
/// the destination builder's ordinary validated freeze succeeds.
pub struct DatasetImporter<'builder, 'view, D: DatasetView> {
    pub(super) builder: &'builder mut RdfDatasetBuilder,
    view: &'view D,
    terms: FastMap<D::Id, TermId>,
    datatypes: FastMap<D::Id, String>,
    datatype_bytes: usize,
    stats: DatasetImportStats,
}

impl<D: DatasetView> core::fmt::Debug for DatasetImporter<'_, '_, D> {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("DatasetImporter")
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl<'builder, 'view, D: DatasetView> DatasetImporter<'builder, 'view, D> {
    /// Import only referenced terms, without reserving for unrelated base rows.
    pub(super) fn sparse(builder: &'builder mut RdfDatasetBuilder, view: &'view D) -> Self {
        Self {
            builder,
            view,
            terms: FastMap::default(),
            datatypes: FastMap::default(),
            datatype_bytes: 0,
            stats: DatasetImportStats::default(),
        }
    }

    /// Bind a new import. No source rows or terms are copied at construction — the
    /// only work done here is RESERVING the destination tables and this import's own
    /// memo against the source's self-reported size.
    ///
    /// Every figure comes from the view seam itself ([`DatasetView::term_count`],
    /// [`DatasetView::term_bytes_hint`] and [`DatasetView::len_hint`]), so they are
    /// the source's own counts rather than a guess, and a view that declines to
    /// answer simply reserves nothing for that table. A replay that overruns any
    /// figure still grows normally; the reserve removes the doubling walk, it does
    /// not bound the import.
    pub fn new(
        builder: &'builder mut RdfDatasetBuilder,
        view: &'view D,
    ) -> Result<Self, DatasetImportError<Infallible>>
    where
        D: DatasetView<ReadError = Infallible>,
    {
        Self::try_new(builder, view)
    }

    /// Bind a materialization using representable source counts as reservation hints.
    ///
    /// # Errors
    /// Returns the original source read or physical reservation failure. Logical
    /// capacity is checked on actual new destination entries during replay, after
    /// duplicate lookup; an unusable source upper bound is not an import refusal.
    pub fn try_new(
        builder: &'builder mut RdfDatasetBuilder,
        view: &'view D,
    ) -> Result<Self, DatasetImportError<D::ReadError>> {
        if let Some(error) = view.read_error() {
            return Err(DatasetImportError::Read(error));
        }
        let hint = |count| {
            u32::try_from(count)
                .ok()
                .and_then(|count| usize::try_from(count).ok())
                .unwrap_or(0)
        };
        let terms = hint(view.term_count());
        let bytes = hint(view.term_bytes_hint().unwrap_or(0));
        let rows = hint(view.len_hint().unwrap_or(0));
        builder.reserve_for_replay(terms, bytes, rows)?;
        let mut importer = Self::sparse(builder, view);
        importer
            .terms
            .try_reserve(terms)
            .map_err(|_| StorageError::AllocationFailed)?;
        Ok(importer)
    }

    /// Transfer one source-local term, preserving its complete RDF 1.2 value.
    /// The ID must belong to the source passed to [`Self::new`].
    ///
    /// The walk runs over [`try_fold_nested`]'s work list. A term is entered by first
    /// consulting the memo; a triple term's subject, predicate and object are each
    /// transferred fully, in that order, before the triple. Every term is recorded in
    /// the memo as soon as its own id exists.
    pub fn term(&mut self, id: D::Id) -> Result<TermId, DatasetImportError<Infallible>>
    where
        D: DatasetView<ReadError = Infallible>,
    {
        self.try_term(id)
    }

    /// Transfer one term while retaining the backing source's typed failure.
    ///
    /// # Errors
    /// Returns [`DatasetImportError::Read`] when any component cannot be read.
    pub fn try_term(&mut self, id: D::Id) -> Result<TermId, DatasetImportError<D::ReadError>> {
        // The source outlives this importer, so its resolved strings can be handed to
        // the destination interner BORROWED: the interner keys on `&str` and owns the
        // bytes in its own arena, so an owned `RdfLiteral` here would allocate a
        // lexical form, a datatype IRI and a language tag per literal for the interner
        // to immediately copy and drop.
        let view = self.view;
        try_fold_nested(
            id,
            self,
            |this, id| {
                if let Some(mapped) = this.terms.get(&id) {
                    this.stats.reused_terms += 1;
                    return Ok::<_, DatasetImportError<D::ReadError>>(Nested::Leaf(*mapped));
                }
                let guard = view.resolve(id).map_err(DatasetImportError::Read)?;
                let mapped = match guard.term() {
                    TermRef::Iri(iri) => this.builder.intern_iri(iri),
                    TermRef::Blank { label, scope } => this.builder.intern_blank(label, scope),
                    TermRef::Literal {
                        lexical,
                        datatype,
                        language,
                        direction,
                    } => {
                        if !this.datatypes.contains_key(&datatype) {
                            let datatype_guard =
                                view.resolve(datatype).map_err(DatasetImportError::Read)?;
                            let TermRef::Iri(iri) = datatype_guard.term() else {
                                unreachable!("a literal datatype must resolve to an IRI");
                            };
                            let mut owned = String::new();
                            owned
                                .try_reserve_exact(iri.len())
                                .map_err(|_| StorageError::AllocationFailed)?;
                            owned.push_str(iri);
                            this.datatypes
                                .try_reserve(1)
                                .map_err(|_| StorageError::AllocationFailed)?;
                            this.datatype_bytes =
                                this.datatype_bytes.saturating_add(owned.capacity());
                            this.datatypes.insert(datatype, owned);
                        }
                        let Some(iri) = this.datatypes.get(&datatype) else {
                            unreachable!("the datatype was cached above");
                        };
                        this.builder
                            .intern_literal_parts(lexical, Some(iri), language, direction)
                    }
                    TermRef::Triple { s, p, o } => return Ok(Nested::Triple(s, p, o)),
                }?;
                this.record(id, mapped)?;
                Ok(Nested::Leaf(mapped))
            },
            |this, id, s, p, o| {
                let mapped = this.builder.intern_triple(s, p, o)?;
                this.record(id, mapped)?;
                Ok(mapped)
            },
        )
    }

    /// Record that source term `id` was transferred as `mapped`.
    fn record(&mut self, id: D::Id, mapped: TermId) -> Result<(), StorageError> {
        self.terms
            .try_reserve(1)
            .map_err(|_| StorageError::AllocationFailed)?;
        self.terms.insert(id, mapped);
        self.stats.terms += 1;
        Ok(())
    }

    /// Replay the complete RDF surface exposed by the source view, keeping base
    /// quads, reifier bindings and annotations in their respective tables.
    /// Declaration-only named graphs survive even when no quad mentions them.
    ///
    /// `DatasetView` does not expose source locations or non-RDF lookaside
    /// records; owners must carry those sidecars separately. This operation does
    /// not invent or claim to transfer them.
    pub fn append(&mut self) -> Result<(), DatasetImportError<Infallible>>
    where
        D: DatasetView<ReadError = Infallible>,
    {
        self.try_append()
    }

    /// Replay every stream, refusing incomplete reads before returning success.
    ///
    /// # Errors
    /// A source read failure aborts the replay. The caller must discard the
    /// partially populated destination on error.
    pub fn try_append(&mut self) -> Result<(), DatasetImportError<D::ReadError>> {
        let view = self.view;
        view.checked_read(|_| {
            for quad in view.quads() {
                let s = self.try_term(quad.s)?;
                let p = self.try_term(quad.p)?;
                let o = self.try_term(quad.o)?;
                let g = quad.g.map(|g| self.try_term(g)).transpose()?;
                self.builder.push_quad(s, p, o, g)?;
                self.stats.quads += 1;
            }
            // The RDF 1.2 overlay has no count on the view seam, but its own iterator
            // states one: a backend reading columns off a side-table knows its row count
            // before it yields a row. A source that cannot say reports a zero lower bound
            // and the tables grow as they always did.
            let reifiers = view.reifier_quads();
            self.builder.reserve_reifiers(reifiers.size_hint().0)?;
            for quad in reifiers {
                let reifier = self.try_term(quad.s)?;
                let triple = self.try_term(quad.o)?;
                let graph = quad.g.map(|g| self.try_term(g)).transpose()?;
                self.builder.push_reifier_in_graph(reifier, triple, graph)?;
                self.stats.reifiers += 1;
            }
            let annotations = view.annotation_quads();
            self.builder
                .reserve_annotations(annotations.size_hint().0)?;
            for quad in annotations {
                let reifier = self.try_term(quad.s)?;
                let predicate = self.try_term(quad.p)?;
                let object = self.try_term(quad.o)?;
                let graph = quad.g.map(|g| self.try_term(g)).transpose()?;
                self.builder
                    .push_annotation_in_graph(reifier, predicate, object, graph)?;
                self.stats.annotations += 1;
            }
            if view.supports_named_graphs() {
                for graph in view.named_graphs() {
                    let graph = self.try_term(graph)?;
                    self.builder.declare_named_graph(graph)?;
                    self.stats.named_graphs += 1;
                }
            }
            Ok(())
        })
        .map_err(DatasetImportError::Read)?
    }

    /// Charge both transient maps at the view's fourfold table allowance
    /// and include the separate buffers of cached datatype names.
    pub(super) fn auxiliary_bytes(&self) -> usize {
        self.terms
            .len()
            .saturating_mul(4 * size_of::<(D::Id, TermId)>())
            .saturating_add(
                self.datatypes
                    .len()
                    .saturating_mul(4 * size_of::<(D::Id, String)>()),
            )
            .saturating_add(self.datatype_bytes)
    }

    /// Work performed by this import so far.
    #[must_use]
    pub const fn stats(&self) -> DatasetImportStats {
        self.stats
    }
}

#[cfg(test)]
mod term_walk_tests {
    //! The cross-dictionary lookup and the typed import against their recursive
    //! references.

    use super::{DatasetImporter, lookup_native_term};
    use crate::backend::TermFactory as _;
    use crate::hash::FastMap;
    use crate::term_fixture::TermShape;
    use crate::{
        DatasetView, RdfDataset, RdfDatasetBuilder, TermGuard, TermId, TermRef, TermValue,
    };
    use core::convert::Infallible;

    fn reference_lookup(
        source: &RdfDataset,
        target: &RdfDataset,
        id: TermId,
        memo: &mut FastMap<TermId, Option<TermId>>,
    ) -> Option<TermId> {
        if let Some(found) = memo.get(&id) {
            return *found;
        }
        let found = match source.resolve(id) {
            TermRef::Triple { s, p, o } => {
                let s = reference_lookup(source, target, s, memo);
                let p = reference_lookup(source, target, p, memo);
                let o = reference_lookup(source, target, o, memo);
                match (s, p, o) {
                    (Some(s), Some(p), Some(o)) => target.term_id_by_triple(s, p, o),
                    _ => None,
                }
            }
            _ => {
                let mut leaf = FastMap::default();
                lookup_native_term(source, target, id, Some, &mut leaf)
            }
        };
        memo.insert(id, found);
        found
    }

    fn reference_term<D: DatasetView<ReadError = Infallible>>(
        importer: &mut DatasetImporter<'_, '_, D>,
        id: D::Id,
    ) -> TermId {
        if let Some(mapped) = importer.terms.get(&id) {
            importer.stats.reused_terms += 1;
            return *mapped;
        }
        let mapped = match importer
            .view
            .resolve(id)
            .expect("resident fixture is readable")
            .term()
        {
            TermRef::Triple { s, p, o } => {
                let s = reference_term(importer, s);
                let p = reference_term(importer, p);
                let o = reference_term(importer, o);
                importer.builder.intern_triple(s, p, o).unwrap()
            }
            _ => {
                let mut single = DatasetImporter::new(importer.builder, importer.view).unwrap();
                single.term(id).unwrap()
            }
        };
        importer.terms.insert(id, mapped);
        importer.stats.terms += 1;
        mapped
    }

    /// A frozen dataset holding `value` as the object of one quad, and that object's id.
    fn holding(value: &TermValue) -> (std::sync::Arc<RdfDataset>, TermId) {
        let mut builder = RdfDatasetBuilder::new();
        let object = builder.intern_value(value).unwrap();
        let holder = builder.intern_iri("http://example.org/holder").unwrap();
        builder.push_quad(holder, holder, object, None).unwrap();
        let dataset = builder.freeze().expect("a generated term freezes");
        let object = dataset.quads().next().expect("one quad").o;
        (dataset, object)
    }

    /// Every generated stored term is looked up in a dictionary that holds it and in one
    /// that holds another, and imported twice into a fresh builder, exactly as the
    /// recursive references do: the same answers, memos, ids and counts.
    #[test]
    fn the_lookup_and_the_import_agree_with_their_recursive_references() {
        let mut found_any = 0;
        for seed in 0..300_u64 {
            let (mut state, mut budget) = (seed, 8);
            let value = crate::term_fixture::term_value(
                &mut state,
                purrdf_testkit::rng::splitmix64_next,
                &mut budget,
                TermShape::WellFormed,
            );
            let (mut state, mut budget) = (seed + 9_000, 8);
            let other = crate::term_fixture::term_value(
                &mut state,
                purrdf_testkit::rng::splitmix64_next,
                &mut budget,
                TermShape::WellFormed,
            );
            let (source, id) = holding(&value);
            for (target, _) in [holding(&value), holding(&other)] {
                let (mut memo, mut expected_memo) = (FastMap::default(), FastMap::default());
                let found = lookup_native_term(&source, &target, id, Some, &mut memo);
                assert_eq!(
                    found,
                    reference_lookup(&source, &target, id, &mut expected_memo),
                    "seed {seed}"
                );
                assert_eq!(memo, expected_memo, "seed {seed}");
                found_any += usize::from(found.is_some());
            }
            let (mut into, mut expected_into) =
                (RdfDatasetBuilder::new(), RdfDatasetBuilder::new());
            let mut importer = DatasetImporter::new(&mut into, &*source).unwrap();
            let mut expected = DatasetImporter::new(&mut expected_into, &*source).unwrap();
            for _ in 0..2 {
                assert_eq!(
                    importer.term(id).unwrap(),
                    reference_term(&mut expected, id),
                    "seed {seed}"
                );
            }
            assert_eq!(importer.stats(), expected.stats(), "seed {seed}");
        }
        assert!(found_any > 0, "some generated term is found");
    }
}
