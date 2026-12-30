// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Shared native carriers for SHACL, with compact validation-local term handles.

mod admission;
pub use admission::ViewAdmissionError;

use purrdf_core::TermBox;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use ::purrdf_rdf::ir::{
    CompositeDatasetView, DeltaDatasetView, QuadProbePlan, ViewLimits, import::DatasetImporter,
};
use ::purrdf_rdf::{
    BlankScope, DatasetView, FastMap, FastSet, GraphMatch, QuadIds, RdfDataset, RdfDatasetBuilder,
    RdfStoreCapabilities, RdfTextDirection, TermId, TermRef, TermValue,
};
use purrdf_core::SmallVec;

/// Native term lookup used by SHACL traversal, without an owned RDF row boundary.
/// Implementations preserve one validation-local `TermId` namespace.
pub trait ShaclRead: DatasetView<Id = TermId, ReadError = Infallible> + Sync {
    /// Borrow a term from this resident carrier without creating an owned pin.
    fn resolve_term(&self, id: TermId) -> TermRef<'_>;
    /// Look up an IRI by borrowed spelling.
    fn term_id_by_iri(&self, iri: &str) -> Option<TermId>;
    /// Look up a scope-qualified blank node.
    fn term_id_by_blank(&self, label: &str, scope: BlankScope) -> Option<TermId>;
    /// Look up the complete RDF 1.2 literal identity.
    fn term_id_by_literal(
        &self,
        lexical: &str,
        datatype: &str,
        language: Option<&str>,
        direction: Option<RdfTextDirection>,
    ) -> Option<TermId>;
    /// Look up a quoted triple within this view's term namespace.
    fn term_id_by_triple(&self, s: TermId, p: TermId, o: TermId) -> Option<TermId>;
}

impl ShaclRead for RdfDataset {
    fn resolve_term(&self, id: TermId) -> TermRef<'_> {
        self.resolve(id)
    }
    fn term_id_by_iri(&self, iri: &str) -> Option<TermId> {
        self.term_id_by_iri(iri)
    }
    fn term_id_by_blank(&self, label: &str, scope: BlankScope) -> Option<TermId> {
        self.term_id_by_blank(label, scope)
    }
    fn term_id_by_literal(
        &self,
        lexical: &str,
        datatype: &str,
        language: Option<&str>,
        direction: Option<RdfTextDirection>,
    ) -> Option<TermId> {
        self.term_id_by_literal(lexical, datatype, language, direction)
    }
    fn term_id_by_triple(&self, s: TermId, p: TermId, o: TermId) -> Option<TermId> {
        self.term_id_by_triple(s, p, o)
    }
}

impl<T: ShaclRead + Send> ShaclRead for Arc<T> {
    fn resolve_term(&self, id: TermId) -> TermRef<'_> {
        self.as_ref().resolve_term(id)
    }
    fn term_id_by_iri(&self, iri: &str) -> Option<TermId> {
        self.as_ref().term_id_by_iri(iri)
    }
    fn term_id_by_blank(&self, label: &str, scope: BlankScope) -> Option<TermId> {
        self.as_ref().term_id_by_blank(label, scope)
    }
    fn term_id_by_literal(
        &self,
        lexical: &str,
        datatype: &str,
        language: Option<&str>,
        direction: Option<RdfTextDirection>,
    ) -> Option<TermId> {
        self.as_ref()
            .term_id_by_literal(lexical, datatype, language, direction)
    }
    fn term_id_by_triple(&self, s: TermId, p: TermId, o: TermId) -> Option<TermId> {
        self.as_ref().term_id_by_triple(s, p, o)
    }
}

/// Explicit work and retention dimensions for a prepared SHACL carrier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShaclViewStats {
    /// Compact term-handle mappings retained by this adapter.
    pub mapped_terms: usize,
    /// Conservative auxiliary allocation bound charged at construction.
    pub auxiliary_bytes: usize,
    /// Owned datasets materialized through a compatibility or function boundary.
    pub materializations: usize,
}

#[derive(Debug)]
struct Dense<D: DatasetView> {
    source: Arc<D>,
    mapping: Mapping<D::Id>,
    auxiliary_bytes: usize,
}

/// How a [`Dense`] adapter numbers its source's terms: local handle `i` is the `i`-th
/// term the source lists.
#[derive(Debug)]
enum Mapping<I> {
    /// Both directions tabled: the general case.
    Table {
        /// Local handle → source id.
        ids: Box<[I]>,
        /// Source id → local handle.
        local_ids: FastMap<I, TermId>,
    },
    /// A mutation snapshot, whose source lists its base's `base` terms first, as the
    /// base's own dense ids, and then the terms it adds: the base half is numbered by
    /// arithmetic and only the added half is tabled, so building the adapter costs time
    /// in the size of the delta rather than of the base.
    Layered {
        /// The base's term count.
        base: usize,
        /// Local handle `base + i` → the `i`-th added term.
        added: Box<[I]>,
        /// Added term → local handle.
        added_local: FastMap<I, TermId>,
        /// A source id's base index, or `None` for an added term.
        lower: fn(I) -> Option<usize>,
        /// The source id of base index `i`.
        lift: fn(usize) -> I,
    },
}

/// A local handle from a position the admission check bounded.
fn local_handle(index: usize) -> TermId {
    TermId::from_index(u32::try_from(index).expect("admitted mapping fits"))
        .expect("stored term index is representable")
}

impl<D> Dense<D>
where
    for<'a> D: DatasetView<ReadError = Infallible, TermGuard<'a> = TermRef<'a, <D as DatasetView>::Id>>
        + 'static,
{
    /// The retention charge of a `count`-term adapter, refused past `limits`.
    fn admit(count: u64, limits: ViewLimits) -> Result<usize, ViewAdmissionError> {
        let bytes_per_term = size_of::<D::Id>() * 3 + size_of::<TermId>() * 2 + 16;
        let local_count = usize::try_from(count).map_err(|cause| {
            ViewAdmissionError::mapping(count, limits, bytes_per_term, None, Some(cause))
        })?;
        let auxiliary_bytes = local_count.checked_mul(bytes_per_term).ok_or_else(|| {
            ViewAdmissionError::mapping(count, limits, bytes_per_term, None, None)
        })?;
        if local_count > limits.max_terms
            || local_count >= u32::MAX as usize
            || auxiliary_bytes > limits.max_auxiliary_bytes
        {
            return Err(ViewAdmissionError::mapping(
                count,
                limits,
                bytes_per_term,
                Some(auxiliary_bytes),
                None,
            ));
        }
        Ok(auxiliary_bytes)
    }

    fn new(
        source: Arc<D>,
        ids: impl FnOnce(&D) -> Box<[D::Id]>,
        limits: ViewLimits,
    ) -> Result<Self, ViewAdmissionError> {
        let auxiliary_bytes = Self::admit(source.term_count(), limits)?;
        let ids = ids(&source);
        let local_ids = ids
            .iter()
            .copied()
            .enumerate()
            .map(|(index, id)| (id, local_handle(index)))
            .collect();
        Ok(Self {
            source,
            mapping: Mapping::Table { ids, local_ids },
            auxiliary_bytes,
        })
    }

    /// An adapter numbering the base half of a layered source arithmetically (see
    /// [`Mapping::Layered`]).
    fn layered(
        source: Arc<D>,
        base: usize,
        added: Box<[D::Id]>,
        lower: fn(D::Id) -> Option<usize>,
        lift: fn(usize) -> D::Id,
        limits: ViewLimits,
    ) -> Result<Self, ViewAdmissionError> {
        let auxiliary_bytes = Self::admit(source.term_count(), limits)?;
        let added_local = added
            .iter()
            .copied()
            .enumerate()
            .map(|(index, id)| (id, local_handle(base + index)))
            .collect();
        Ok(Self {
            source,
            mapping: Mapping::Layered {
                base,
                added,
                added_local,
                lower,
                lift,
            },
            auxiliary_bytes,
        })
    }

    /// The local handle of a source id this adapter maps, or `None`.
    fn local(&self, source: D::Id) -> Option<TermId> {
        match &self.mapping {
            Mapping::Table { local_ids, .. } => local_ids.get(&source).copied(),
            Mapping::Layered {
                base,
                added_local,
                lower,
                ..
            } => match lower(source) {
                Some(index) => (index < *base).then(|| local_handle(index)),
                None => added_local.get(&source).copied(),
            },
        }
    }

    fn id(&self, source: D::Id) -> TermId {
        self.local(source)
            .expect("a source id this adapter's source returned is mapped")
    }
    fn source_id(&self, id: TermId) -> D::Id {
        match &self.mapping {
            Mapping::Table { ids, .. } => ids[id.index()],
            Mapping::Layered {
                base, added, lift, ..
            } => match id.index().checked_sub(*base) {
                None => lift(id.index()),
                Some(offset) => added[offset],
            },
        }
    }
    /// The number of terms mapped.
    fn len(&self) -> usize {
        match &self.mapping {
            Mapping::Table { ids, .. } => ids.len(),
            Mapping::Layered { base, added, .. } => base + added.len(),
        }
    }
    fn graph(&self, graph: GraphMatch) -> GraphMatch<D::Id> {
        match graph {
            GraphMatch::Any => GraphMatch::Any,
            GraphMatch::Default => GraphMatch::Default,
            GraphMatch::Named(id) => GraphMatch::Named(self.source_id(id)),
        }
    }
    fn quad(&self, row: QuadIds<D::Id>) -> QuadIds {
        QuadIds {
            s: self.id(row.s),
            p: self.id(row.p),
            o: self.id(row.o),
            g: row.g.map(|id| self.id(id)),
        }
    }
    fn resolve(&self, id: TermId) -> TermRef<'_> {
        match self.source.resolve(self.source_id(id)).unwrap() {
            TermRef::Iri(iri) => TermRef::Iri(iri),
            TermRef::Blank { label, scope } => TermRef::Blank { label, scope },
            TermRef::Literal {
                lexical,
                datatype,
                language,
                direction,
            } => TermRef::Literal {
                lexical,
                datatype: self.id(datatype),
                language,
                direction,
            },
            TermRef::Triple { s, p, o } => TermRef::Triple {
                s: self.id(s),
                p: self.id(p),
                o: self.id(o),
            },
        }
    }
}

#[derive(Debug)]
enum Source {
    Native(Arc<RdfDataset>),
    Composite(Dense<CompositeDatasetView>),
    Delta(Dense<DeltaDatasetView>),
}

#[derive(Debug, Clone)]
enum Selection {
    Any,
    Default,
    Named(TermId),
    // No local handle exists. Keep the validated name for snapshot identity.
    Absent(purrdf_lex::allocation::Shared<TermValue>),
}

/// Shared SHACL data view over native, composite or mutation-snapshot carriers.
///
/// The adapter maps compact term handles while borrowing original term payloads
/// and indexes. `projected` views flatten graphs and expose RDF 1.2 overlays as
/// ordinary SHACL data triples. The original carrier is retained by `Arc`; owned
/// materialization happens only when a caller asks for the compatibility dataset.
#[derive(Debug)]
pub struct ShaclDatasetView {
    source: Source,
    projected: bool,
    /// One physical graph read as the default. Any leaves graph selection
    /// to the probe or the whole-dataset union projection.
    selected_graph: Selection,
    statements_projected: bool,
    /// Whether this source can put the SAME projected row on the wire twice, and
    /// therefore whether a probe has to dedup at all. Decided once, here, from
    /// facts about the carrier; see [`Self::source_can_duplicate`].
    source_can_duplicate: bool,
    // Only a complete scan of both statement tables can prove this.
    selected_statements_empty: AtomicBool,
    materialized: OnceLock<Result<Arc<RdfDataset>, crate::error::ShapesError>>,
    materializations: AtomicUsize,
    /// The mutation snapshot this view reads THROUGH a composite that added terms to
    /// it ([`Self::with_extra_terms`]), as source 0 of that composite; `None` for
    /// every other view.
    wrapped_delta: Option<Arc<DeltaDatasetView>>,
}

impl ShaclDatasetView {
    /// Borrow one immutable native dataset, preserving its graphs and local IDs.
    #[must_use]
    pub fn native(source: Arc<RdfDataset>) -> Self {
        Self::new(Source::Native(source), false)
    }

    /// Read one named graph as the default graph, borrowing the native dictionary
    /// and indexes. The source's default graph and every other named graph are
    /// invisible, and this view exposes no named graphs.
    ///
    /// RDF 1.2 reifier declarations and annotations in the selected graph are
    /// projected as default-graph triples, with duplicate triples collapsed.
    /// Term IDs and borrowed payloads retain their source identity. Construction
    /// copies no row, builds no index and allocates no term mapping; an absent or
    /// declared-empty graph yields an empty view. `graph` is source-local, like
    /// every [`GraphMatch::Named`] argument.
    #[must_use]
    pub fn named_graph(source: Arc<RdfDataset>, graph: TermId) -> Self {
        Self::selected(source, Selection::Named(graph))
    }

    /// Read only the physical default graph, projecting its statement layers.
    #[must_use]
    pub fn default_graph(source: Arc<RdfDataset>) -> Self {
        Self::selected(source, Selection::Default)
    }

    pub(crate) fn absent_graph(
        source: Arc<RdfDataset>,
        name: &TermValue,
    ) -> Result<Self, purrdf_lex::allocation::StorageError> {
        use purrdf_lex::allocation::{Shared, StorageError};
        let value = name
            .try_clone()
            .map_err(|_| StorageError::AllocationFailed)?;
        let name = Shared::try_new(value).map_err(|_| StorageError::AllocationFailed)?;
        Ok(Self::selected(source, Selection::Absent(name)))
    }

    fn selected(source: Arc<RdfDataset>, graph: Selection) -> Self {
        let mut view = Self::new(Source::Native(source), false);
        view.selected_graph = graph;
        view.statements_projected = true;
        // Restriction never merges two physical graphs. Only the statement layers
        // can restate a native base row, so unrelated named graphs need no dedup.
        let Source::Native(source) = &view.source else {
            unreachable!("a native named-graph view retains its native source");
        };
        view.source_can_duplicate =
            source.reifier_quads().next().is_some() || source.annotation_quads().next().is_some();
        view
    }

    /// Read a native dataset through SHACL's graph-union and statement projection.
    #[must_use]
    pub fn project(source: Arc<RdfDataset>) -> Self {
        Self::new(Source::Native(source), true)
    }

    /// Read an admitted composite carrier without rebuilding its base dictionaries.
    /// `projected` selects SHACL's graph-union and statement projection.
    ///
    /// # Errors
    /// Refuses a validation-local handle mapping exceeding the supplied limits.
    pub fn composite(
        source: Arc<CompositeDatasetView>,
        projected: bool,
        limits: ViewLimits,
    ) -> Result<Self, ViewAdmissionError> {
        let dense = Dense::new(source, |source| source.term_ids().collect(), limits)?;
        Ok(Self::new(Source::Composite(dense), projected))
    }

    /// Read an admitted mutation snapshot, retaining its shared immutable base.
    /// `projected` selects SHACL's graph-union and statement projection.
    ///
    /// An unprojected delta view is a legitimate graph-scoped read of the
    /// snapshot, but it is NOT a carrier the incremental change path can be sound
    /// over: that path's guarantee is stated over the projected union, so
    /// `PreparedValidator::affected_focus_node_ids` refuses a binding whose
    /// [`Self::statements_projected`] answers `false`. Use
    /// `PreparedShapes::bind_delta_with_shapes_graph` for the change path.
    ///
    /// # Errors
    /// Refuses a validation-local handle mapping exceeding the supplied limits.
    pub fn delta(
        source: Arc<DeltaDatasetView>,
        projected: bool,
        limits: ViewLimits,
    ) -> Result<Self, ViewAdmissionError> {
        let base = source.base().as_ref().term_count();
        let added = source.added_term_ids().collect();
        let dense = Dense::layered(
            source,
            base,
            added,
            |id| match id {
                ::purrdf_rdf::ir::DeltaViewId::Base(id) => Some(id.index()),
                ::purrdf_rdf::ir::DeltaViewId::Delta(_) => None,
            },
            |index| ::purrdf_rdf::ir::DeltaViewId::Base(local_handle(index)),
            limits,
        )?;
        Ok(Self::new(Source::Delta(dense), projected))
    }

    /// Whether reads through this view union the RDF 1.2 statement tables onto
    /// the plain stream — SHACL's statement projection.
    ///
    /// This is a property of the view, not of the carrier: a reifier or
    /// annotation row is READ here when this answers `true`, and is invisible to
    /// [`Self::quads_for_pattern_with_plan`] when it answers `false`. Exposed
    /// because it decides how wide this view's read surface is, and a consumer
    /// whose correctness argument is stated over that surface — the incremental
    /// change path is the one in this crate — has to be able to CHECK it rather
    /// than assume the constructor it was handed chose the wide one.
    #[must_use]
    pub const fn statements_projected(&self) -> bool {
        self.statements_projected
    }

    pub(crate) fn with_statement_projection(mut self) -> Self {
        self.statements_projected = true;
        self
    }

    fn new(source: Source, projected: bool) -> Self {
        let source_can_duplicate = Self::source_can_duplicate(&source);
        Self {
            source,
            projected,
            selected_graph: Selection::Any,
            statements_projected: projected,
            source_can_duplicate,
            selected_statements_empty: AtomicBool::new(false),
            materialized: OnceLock::new(),
            materializations: AtomicUsize::new(0),
            wrapped_delta: None,
        }
    }

    /// This view with the terms of `terms` added to its term table and nothing else:
    /// the same rows, read the same way (graph union and statement projection as this
    /// view reads them), the same blank-node identities, and every IRI `terms` interns
    /// now resolvable through [`ShaclRead::term_id_by_iri`].
    ///
    /// `terms` must hold no row; it is how a term the data graph never mentions — a
    /// class only the shapes graph names, read under `subClassOfInShapesGraph` — gets
    /// an id in this validation's id space. A view over a mutation snapshot stays
    /// usable by the change path: [`Self::delta_source`] and [`Self::local_delta_id`]
    /// answer for the snapshot it wraps.
    ///
    /// # Errors
    /// Refuses a composite or handle mapping exceeding `limits`.
    pub(crate) fn with_extra_terms(
        &self,
        terms: Arc<RdfDataset>,
        limits: ViewLimits,
    ) -> Result<Self, ViewAdmissionError> {
        debug_assert_eq!(terms.quad_count(), 0, "a term supplement carries no rows");
        let extra = ::purrdf_rdf::ir::CompositeSource::new(terms);
        let (composite, wrapped_delta) = match &self.source {
            Source::Native(native) => (
                CompositeDatasetView::from_shared_sources(
                    vec![
                        ::purrdf_rdf::ir::CompositeSource::new(Arc::clone(native)),
                        extra,
                    ],
                    limits,
                ),
                None,
            ),
            Source::Delta(dense) => (
                CompositeDatasetView::from_shared_sources(
                    vec![
                        ::purrdf_rdf::ir::CompositeSource::from_delta(Arc::clone(&dense.source)),
                        extra,
                    ],
                    limits,
                ),
                Some(Arc::clone(&dense.source)),
            ),
            Source::Composite(dense) => (
                dense.source.extend(extra, limits),
                self.wrapped_delta.clone(),
            ),
        };
        let composite = composite.map_err(ViewAdmissionError::composite)?;
        let dense = Dense::new(
            Arc::new(composite),
            |source| source.term_ids().collect(),
            limits,
        )?;
        let mut view = Self::new(Source::Composite(dense), self.projected);
        view.statements_projected = self.statements_projected;
        // The composite has a new id space. Resolve the selected graph's complete
        // identity there rather than carrying a numerically equal, foreign id.
        view.selected_graph = match self.selected_graph {
            Selection::Named(graph) => {
                let value = self
                    .term_value(graph)
                    .expect("resident selected graph resolves");
                Selection::Named(
                    view.term_id_by_value(&value)
                        .expect("resident composite lookup")
                        .expect("the retained source's graph term stays interned"),
                )
            }
            ref other => other.clone(),
        };
        view.wrapped_delta = wrapped_delta;
        Ok(view)
    }

    /// Whether the statement projection over `source` can yield one row twice.
    ///
    /// There are exactly three ways it can, and a carrier that admits none of
    /// them needs no dedup — which matters because dedup is not free: a set that
    /// must hold a whole probe's rows is an allocation on the first row and a
    /// reallocation every time it doubles, charged to EVERY probe, and SHACL
    /// probes once per focus node per path step.
    ///
    /// 1. **The graph union.** Projection drops each row's graph slot, so one
    ///    triple asserted in two graphs collapses onto one row twice. Impossible
    ///    with no named graph.
    /// 2. **The RDF 1.2 overlay stream.** Reifier and annotation quads are
    ///    chained onto the base probe and may restate a row it already produced.
    ///    Impossible with no reifier and no annotation quad.
    /// 3. **The carrier itself.** A native [`RdfDataset`] answers a pattern from
    ///    an index over a deduplicated quad set, so its rows are distinct by
    ///    construction. A composite or delta carrier unions several bases, and
    ///    whether those bases overlap is not this adapter's fact to assume — so
    ///    those keep deduping unconditionally.
    ///
    /// Evaluated once per view, against the RAW source: [`Self::named_graphs`]
    /// and [`Self::reifier_quads`] are already projected (they answer empty under
    /// projection), so asking THEM would answer the wrong question and quietly
    /// switch dedup off for the carriers that need it most.
    fn source_can_duplicate(source: &Source) -> bool {
        let Source::Native(native) = source else {
            return true;
        };
        native.named_graphs().next().is_some()
            || native.reifier_quads().next().is_some()
            || native.annotation_quads().next().is_some()
    }

    /// Return an immutable owned dataset at an explicit compatibility boundary.
    /// Repeated requests share one materialization; ordinary validation never
    /// calls this method. Native unprojected views return their original `Arc`.
    pub fn materialized(&self) -> Result<&Arc<RdfDataset>, crate::error::ShapesError> {
        if let Source::Native(source) = &self.source
            && !self.projected
            && matches!(self.selected_graph, Selection::Any)
            && !self.statements_projected
        {
            return Ok(source);
        }
        self.materialized
            .get_or_init(|| {
                let mut builder = RdfDatasetBuilder::new();
                DatasetImporter::new(&mut builder, self)?.append()?;
                let dataset = builder.freeze()?;
                self.record_materialization();
                Ok(dataset)
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    /// The mutation snapshot this view reads, when it reads one.
    ///
    /// Exposed so the incremental change path can prove the delta a caller hands
    /// it is the delta this binding was built over. The alternative — trusting the
    /// caller — would answer with ids from one dataset about changes in another,
    /// and every one of those ids would be a valid index into the wrong table.
    pub(crate) fn delta_source(&self) -> Option<&Arc<DeltaDatasetView>> {
        match &self.source {
            Source::Delta(dense) => Some(&dense.source),
            Source::Composite(_) => self.wrapped_delta.as_ref(),
            Source::Native(_) => None,
        }
    }

    /// This view's own handle for a snapshot term, or `None` when the term is not
    /// one this view maps.
    pub(crate) fn local_delta_id(&self, id: ::purrdf_rdf::ir::DeltaViewId) -> Option<TermId> {
        match &self.source {
            Source::Delta(dense) => dense.local(id),
            // The wrapped snapshot is source 0 of the composite (see
            // `Self::with_extra_terms`).
            Source::Composite(dense) if self.wrapped_delta.is_some() => {
                dense.local(dense.source.delta_source_id(0, id))
            }
            Source::Native(_) | Source::Composite(_) => None,
        }
    }

    pub(crate) fn record_materialization(&self) {
        self.materializations.fetch_add(1, Ordering::Relaxed);
    }

    /// Retained handle mapping and explicit materialization work.
    #[must_use]
    pub fn stats(&self) -> ShaclViewStats {
        let (mapped_terms, auxiliary_bytes) = match &self.source {
            Source::Native(_) => (0, 0),
            Source::Composite(dense) => (dense.len(), dense.auxiliary_bytes),
            Source::Delta(dense) => (dense.len(), dense.auxiliary_bytes),
        };
        ShaclViewStats {
            mapped_terms,
            auxiliary_bytes,
            materializations: self.materializations.load(Ordering::Relaxed),
        }
    }

    /// Probe with a plan prepared by [`DatasetView::probe_plan`]. The source
    /// pattern, including any graph-union transformation, is planned once and
    /// the supplied plan is forwarded to the retained native indexes.
    pub fn quads_for_pattern_with_plan(
        &self,
        plan: &QuadProbePlan,
        s: Option<TermId>,
        p: Option<TermId>,
        o: Option<TermId>,
        g: GraphMatch,
    ) -> impl Iterator<Item = QuadIds> + '_ + use<'_> {
        let source_graph = self.source_graph(g);
        let allowed = self.graph_allowed(g);
        if let Source::Native(source) = &self.source
            && (!self.statements_projected
                || source.statement_layer_is_empty()
                || self.selected_statements_empty.load(Ordering::Relaxed))
        {
            // Keep the native index cursor independent of the overlay iterator
            // and its duplicate table, even when reading a union.
            let flatten = self.projected || !matches!(self.selected_graph, Selection::Any);
            let dedup = self.projected && self.source_can_duplicate;
            let mut previous = None;
            return Either::Left(
                source
                    .as_ref()
                    .quads_for_pattern_with_plan(plan, s, p, o, source_graph)
                    .take(if allowed { usize::MAX } else { 0 })
                    .filter_map(move |mut row| {
                        if flatten {
                            row.g = None;
                        }
                        if dedup && previous.replace(row) == Some(row) {
                            None
                        } else {
                            Some(row)
                        }
                    }),
            );
        }
        // Each native statement table is sorted by SPO with graph last.
        // A dense overlay warrants a linear merge against the ordinary rows.
        // Sparse overlays and selective probes retain indexed membership.
        let mut merge = match &self.source {
            Source::Native(source)
                if self.projected
                    && allowed
                    && s.is_none()
                    && p.is_none()
                    && o.is_none()
                    && source.rdf_row_count() - source.quad_count() > source.quad_count() / 16 =>
            {
                Some((source, source.quads().peekable(), None))
            }
            _ => None,
        };
        let native = matches!(self.source, Source::Native(_));
        let overlays = (allowed && self.statements_projected)
            .then(|| self.raw_overlay_probe(s, p, o, source_graph))
            .into_iter()
            .flatten();
        let dedup = self.statements_projected && self.source_can_duplicate;
        // Native union probes bind no graph. SPOG, POSG, OSPG and the
        // sequential SPOG fallback all keep equal triples adjacent.
        let mut previous = None;
        let mut seen = ProjectionDedup::default();
        Either::Right(
            self.raw_probe(*plan, s, p, o, source_graph)
                .take(if allowed { usize::MAX } else { 0 })
                .map(|q| (q, false))
                .chain(overlays.map(|q| (q, true)))
                .filter_map(move |(mut q, overlay)| {
                    if !allowed {
                        return None;
                    }
                    if self.projected || !matches!(self.selected_graph, Selection::Any) {
                        q.g = None;
                    }
                    // Native selection cannot duplicate a base row. Reject an overlay
                    // restating one with an indexed membership probe, and retain only
                    // overlay identities for overlay-to-overlay dedup. Metadata in an
                    // invisible graph therefore never makes a wide base probe allocate.
                    if native && !overlay {
                        if self.projected && dedup && previous.replace(q) == Some(q) {
                            return None;
                        }
                        return Some(q);
                    }
                    if let Some((source, rows, last)) = &mut merge {
                        let key = (q.s, q.p, q.o);
                        // The reifier and annotation streams can overlap.
                        if last.replace(key).is_some_and(|prior| prior > key) {
                            *rows = source.quads().peekable();
                        }
                        while rows.next_if(|row| (row.s, row.p, row.o) < key).is_some() {}
                        if rows.peek().is_some_and(|row| (row.s, row.p, row.o) == key) {
                            return None;
                        }
                    } else if native
                        && self
                            .raw_probe(
                                RdfDataset::probe_plan(true, true, true, source_graph),
                                Some(q.s),
                                Some(q.p),
                                Some(q.o),
                                source_graph,
                            )
                            .next()
                            .is_some()
                    {
                        return None;
                    }
                    if dedup && !seen.insert(q) {
                        return None;
                    }
                    Some(q)
                }),
        )
    }
    /// Translate one logical graph constraint to the retained source's index.
    fn source_graph(&self, graph: GraphMatch) -> GraphMatch {
        match self.selected_graph {
            Selection::Any if self.projected => GraphMatch::Any,
            Selection::Any => graph,
            Selection::Named(id) => GraphMatch::Named(id),
            Selection::Default | Selection::Absent(_) => GraphMatch::Default,
        }
    }

    fn graph_allowed(&self, graph: GraphMatch) -> bool {
        match self.selected_graph {
            Selection::Absent(_) => false,
            Selection::Any if !self.projected => true,
            _ => !matches!(graph, GraphMatch::Named(_)),
        }
    }

    fn raw_probe(
        &self,
        plan: QuadProbePlan,
        s: Option<TermId>,
        p: Option<TermId>,
        o: Option<TermId>,
        g: GraphMatch,
    ) -> impl Iterator<Item = QuadIds> + '_ {
        match &self.source {
            Source::Native(source) => Either::Left(
                source
                    .as_ref()
                    .quads_for_pattern_with_plan(&plan, s, p, o, g),
            ),
            Source::Composite(dense) => Either::Right(boxed(
                dense
                    .source
                    .as_ref()
                    .quads_for_pattern_with_plan(
                        &plan,
                        s.map(|id| dense.source_id(id)),
                        p.map(|id| dense.source_id(id)),
                        o.map(|id| dense.source_id(id)),
                        dense.graph(g),
                    )
                    .map(|row| dense.quad(row)),
            )),
            Source::Delta(dense) => Either::Right(boxed(
                dense
                    .source
                    .as_ref()
                    .quads_for_pattern_with_plan(
                        &plan,
                        s.map(|id| dense.source_id(id)),
                        p.map(|id| dense.source_id(id)),
                        o.map(|id| dense.source_id(id)),
                        dense.graph(g),
                    )
                    .map(|row| dense.quad(row)),
            )),
        }
    }
    fn raw_overlay_probe(
        &self,
        s: Option<TermId>,
        p: Option<TermId>,
        o: Option<TermId>,
        g: GraphMatch,
    ) -> impl Iterator<Item = QuadIds> + '_ {
        match &self.source {
            Source::Native(source) => {
                let full_selection = s.is_none()
                    && matches!(
                        self.selected_graph,
                        Selection::Named(_) | Selection::Default
                    );
                let mut empty = full_selection.then_some(&self.selected_statements_empty);
                let mut rows = overlay_rows(source.as_ref(), s, g);
                Either::Left(std::iter::from_fn(move || {
                    for q in rows.by_ref() {
                        // A predicate or object miss still witnesses a visible statement.
                        empty = None;
                        if overlay_matches(&q, p, o) {
                            return Some(q);
                        }
                    }
                    // Missing this hint only repeats a scan of the immutable source.
                    if let Some(flag) = empty.take() {
                        flag.store(true, Ordering::Relaxed);
                    }
                    None
                }))
            }
            Source::Composite(dense) => Either::Right(dense_overlay_probe(dense, s, p, o, g)),
            Source::Delta(dense) => Either::Right(dense_overlay_probe(dense, s, p, o, g)),
        }
    }
    // Named-base rules read the original graph before union and statement projection.
    // When a caller supplied one selected graph, that selection is its logical default.
    pub(crate) const fn rule_base_graph(&self) -> Option<TermId> {
        match self.selected_graph {
            Selection::Named(id) => Some(id),
            Selection::Default | Selection::Absent(_) | Selection::Any => None,
        }
    }

    pub(crate) fn rule_base_quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
        let graph = self
            .rule_base_graph()
            .map_or(GraphMatch::Default, GraphMatch::Named);
        self.raw_probe(
            RdfDataset::probe_plan(false, false, false, graph),
            None,
            None,
            None,
            graph,
        )
    }

    pub(crate) fn has_rule_base_collision(&self, iri: &str) -> bool {
        matches!(self.selected_graph, Selection::Any)
            && self
                .term_id_by_iri(iri)
                .is_some_and(|id| match &self.source {
                    Source::Native(source) => source.has_named_graph(id),
                    Source::Composite(dense) => dense.source.has_named_graph(dense.source_id(id)),
                    Source::Delta(dense) => dense.source.has_named_graph(dense.source_id(id)),
                })
    }

    pub(crate) const fn missing_graph(&self) -> bool {
        matches!(self.selected_graph, Selection::Absent(_))
    }

    pub(crate) fn raw_reifiers(&self) -> impl Iterator<Item = QuadIds> + '_ {
        match &self.source {
            Source::Native(source) => Either::Left(source.reifier_quads()),
            Source::Composite(dense) => {
                Either::Right(boxed(dense.source.reifier_quads().map(|q| dense.quad(q))))
            }
            Source::Delta(dense) => {
                Either::Right(boxed(dense.source.reifier_quads().map(|q| dense.quad(q))))
            }
        }
    }
    pub(crate) fn raw_annotations(&self) -> impl Iterator<Item = QuadIds> + '_ {
        match &self.source {
            Source::Native(source) => Either::Left(source.annotation_quads()),
            Source::Composite(dense) => Either::Right(boxed(
                dense.source.annotation_quads().map(|q| dense.quad(q)),
            )),
            Source::Delta(dense) => Either::Right(boxed(
                dense.source.annotation_quads().map(|q| dense.quad(q)),
            )),
        }
    }
}

/// First-seen membership over the rows one projected probe has already yielded,
/// allocation-free while that row set is small.
///
/// The statement projection has to dedup: the graph union collapses the same
/// triple asserted in two graphs onto one row, and the RDF 1.2 overlay stream can
/// restate a row the base probe already produced. A `HashSet` is the right shape
/// for that, and it is also one heap allocation on its FIRST insert — charged to
/// every probe that matches even a single quad. SHACL evaluates a path and a
/// class membership per focus node, so that was one allocation per probe per
/// focus node for a set that almost always holds one or two rows.
///
/// So membership is answered by a linear scan over an inline row buffer until it
/// reaches [`Self::LINEAR_MAX`], and only a probe that really is wide pays for a
/// table. Both regimes answer the same question in the same order, so the rows a
/// probe yields and the order it yields them in are unchanged; the asymptotics
/// are unchanged too, because the scanned regime is bounded by a constant.
#[derive(Default)]
struct ProjectionDedup {
    /// The rows admitted so far, while the scan is still the cheaper answer.
    inline: SmallVec<[QuadIds; Self::LINEAR_MAX]>,
    /// The hashed set, once the row set has outgrown the scan. `None` until then,
    /// and a `None` here has never allocated.
    hashed: Option<FastSet<QuadIds>>,
}

impl ProjectionDedup {
    /// The row count past which probing switches from a linear scan to a hash
    /// lookup. A scan of this many 16-byte `Copy` rows is a few cache lines and
    /// beats hashing one; past it the scan would cost more than the allocation it
    /// avoids.
    const LINEAR_MAX: usize = 16;

    /// Whether `quad` is the first occurrence of that row in this probe.
    fn insert(&mut self, quad: QuadIds) -> bool {
        if let Some(set) = &mut self.hashed {
            return set.insert(quad);
        }
        if self.inline.contains(&quad) {
            return false;
        }
        if self.inline.len() < Self::LINEAR_MAX {
            self.inline.push(quad);
            return true;
        }
        let mut set: FastSet<QuadIds> = FastSet::with_capacity_and_hasher(
            self.inline.len() * 2,
            ::purrdf_rdf::FastHasher::default(),
        );
        set.extend(self.inline.iter().copied());
        let fresh = set.insert(quad);
        self.hashed = Some(set);
        fresh
    }
}

fn overlay_matches<I: Eq>(q: &QuadIds<I>, p: Option<I>, o: Option<I>) -> bool {
    p.is_none_or(|id| q.p == id) && o.is_none_or(|id| q.o == id)
}

fn overlay_rows<D: DatasetView>(
    source: &D,
    s: Option<D::Id>,
    g: GraphMatch<D::Id>,
) -> impl Iterator<Item = QuadIds<D::Id>> + '_ {
    let reifiers = s
        .into_iter()
        .flat_map(|subject| source.reifier_quads_of(subject))
        .chain(
            source
                .reifier_quads()
                .take(if s.is_none() { usize::MAX } else { 0 }),
        );
    let annotations = s
        .into_iter()
        .flat_map(|subject| {
            source
                .annotations_of_with_graph(subject)
                .map(move |(p, o, g)| QuadIds {
                    s: subject,
                    p,
                    o,
                    g,
                })
        })
        .chain(
            source
                .annotation_quads()
                .take(if s.is_none() { usize::MAX } else { 0 }),
        );
    reifiers.chain(annotations).filter(move |q| g.matches(q.g))
}

// Composite and delta iterators contain several indexed source alternatives.
// Erasing just those branches bounds callers' stack frames while native probes
// keep their allocation-free iterator representation.
/// The RDF 1.2 overlay probe of a dense (composite or delta) carrier, boxed.
///
/// Out of line, one instance per carrier type, so each carrier's overlay
/// iterator is built in its own stack frame. Built inline in
/// `raw_overlay_probe`, both carriers' iterators, each a deep nest of
/// chained and flattened pattern scans, occupied that one frame together,
/// although a call only ever builds one of them.
#[inline(never)]
fn dense_overlay_probe<D>(
    dense: &Dense<D>,
    s: Option<TermId>,
    p: Option<TermId>,
    o: Option<TermId>,
    g: GraphMatch,
) -> Box<dyn Iterator<Item = QuadIds> + '_>
where
    for<'a> D: DatasetView<ReadError = Infallible, TermGuard<'a> = TermRef<'a, <D as DatasetView>::Id>>
        + 'static,
{
    let p = p.map(|id| dense.source_id(id));
    let o = o.map(|id| dense.source_id(id));
    boxed(
        overlay_rows(
            dense.source.as_ref(),
            s.map(|id| dense.source_id(id)),
            dense.graph(g),
        )
        .filter(move |q| overlay_matches(q, p, o))
        .map(|q| dense.quad(q)),
    )
}

fn boxed<'a, T>(iter: impl Iterator<Item = T> + 'a) -> Box<dyn Iterator<Item = T> + 'a> {
    Box::new(iter)
}

enum Either<A, B> {
    Left(A),
    Right(B),
}
impl<T, A: Iterator<Item = T>, B: Iterator<Item = T>> Iterator for Either<A, B> {
    type Item = T;
    fn next(&mut self) -> Option<T> {
        match self {
            Self::Left(iter) => iter.next(),
            Self::Right(iter) => iter.next(),
        }
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Left(iter) => iter.size_hint(),
            Self::Right(iter) => iter.size_hint(),
        }
    }
}

/// Why a SHACL data view cannot report a content identity.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum DataIdentityError {
    /// The view selects its graph by a literal or triple term, which names no graph.
    SelectedGraphNotAName,
    /// The composed source could not seal its own identity.
    Source(purrdf_core::RdfDiagnostic),
}

impl std::fmt::Display for DataIdentityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SelectedGraphNotAName => {
                f.write_str("the view selects its graph by a term that names no graph")
            }
            Self::Source(error) => write!(f, "source content identity: {error}"),
        }
    }
}

impl std::error::Error for DataIdentityError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Source(error) => Some(error),
            Self::SelectedGraphNotAName => None,
        }
    }
}

impl thin_rust_error::StructuredError for DataIdentityError {
    thin_rust_error::error_visit! {
        SelectedGraphNotAName => "shacl-data-identity-selected-graph-not-a-name" {},
        Source(error) => "shacl-data-identity-source" { "cause" => Record(error) },
    }
}

/// The view's identity binds its source's content identity, the projection flags
/// and the selected graph name; it is computed on each request.
impl purrdf_core::ContentIdentified for ShaclDatasetView {
    type IdentityError = DataIdentityError;

    fn content_identity(&self) -> Result<purrdf_hash::hex::Digest32, DataIdentityError> {
        // Refuse before hashing the source: a refused request computes nothing.
        if let Selection::Named(graph) = self.selected_graph
            && matches!(
                self.resolve_term(graph),
                TermRef::Literal { .. } | TermRef::Triple { .. }
            )
        {
            return Err(DataIdentityError::SelectedGraphNotAName);
        }
        let source = match &self.source {
            Source::Native(source) => source
                .content_identity()
                .map_err(|error| DataIdentityError::Source(error.into()))?,
            Source::Composite(dense) => dense
                .source
                .content_identity()
                .map_err(DataIdentityError::Source)?,
            Source::Delta(dense) => dense
                .source
                .content_identity()
                .map_err(DataIdentityError::Source)?,
        };
        const DOMAIN: purrdf_hash::Domain =
            purrdf_hash::Domain::new(b"purrdf-shapes/data-view-snapshot/v1");
        let mut hash = purrdf_hash::blake3::Streaming::<1024>::new();
        hash.update(DOMAIN.as_bytes());
        hash.update(source.as_bytes());
        hash.update(&[
            u8::from(self.projected),
            u8::from(self.statements_projected),
        ]);
        let name = match &self.selected_graph {
            Selection::Any => {
                hash.update(&[0]);
                None
            }
            Selection::Default => {
                hash.update(&[3]);
                None
            }
            Selection::Named(graph) => Some(self.resolve_term(*graph)),
            Selection::Absent(value) => Some(match value.as_ref() {
                TermValue::Iri(iri) => TermRef::Iri(iri),
                TermValue::Blank { label, scope } => TermRef::Blank {
                    label,
                    scope: *scope,
                },
                _ => return Err(DataIdentityError::SelectedGraphNotAName),
            }),
        };
        if let Some(name) = name {
            match name {
                TermRef::Iri(iri) => {
                    hash.update(&[1]);
                    purrdf_hash::frame::frame_le_with(iri.as_bytes(), &mut |bytes| {
                        hash.update(bytes);
                    });
                }
                TermRef::Blank { label, scope } => {
                    hash.update(&[2]);
                    hash.update(&scope.0.to_le_bytes());
                    purrdf_hash::frame::frame_le_with(label.as_bytes(), &mut |bytes| {
                        hash.update(bytes);
                    });
                }
                // RDF graph names have exactly these two native representations.
                // A caller selecting another term has not supplied a graph identity.
                TermRef::Literal { .. } | TermRef::Triple { .. } => {
                    return Err(DataIdentityError::SelectedGraphNotAName);
                }
            }
        }
        Ok(purrdf_hash::hex::Digest32::new(*hash.finalize().as_bytes()))
    }
}

impl DatasetView for ShaclDatasetView {
    type Id = TermId;
    type ReadError = Infallible;
    type TermGuard<'a>
        = TermRef<'a, Self::Id>
    where
        Self: 'a;
    type ProbePlan = QuadProbePlan;
    fn reserve_owned_workspace(
        &self,
        bytes: u64,
    ) -> Option<Result<purrdf_core::OwnedWorkspaceReservation<Self::ReadError>, Self::ReadError>>
    {
        match &self.source {
            Source::Native(source) => source.reserve_owned_workspace(bytes),
            Source::Composite(dense) => dense.source.reserve_owned_workspace(bytes),
            Source::Delta(dense) => dense.source.reserve_owned_workspace(bytes),
        }
    }
    fn quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
        self.quads_for_pattern(None, None, None, GraphMatch::Any)
    }
    fn resolve(&self, id: TermId) -> Result<Self::TermGuard<'_>, Self::ReadError> {
        Ok(self.resolve_term(id))
    }
    /// A lookup is answered by an index or prunes storage units.
    fn lookup_reads_every_quad(&self) -> bool {
        false
    }

    fn quads_for_pattern(
        &self,
        s: Option<TermId>,
        p: Option<TermId>,
        o: Option<TermId>,
        g: GraphMatch,
    ) -> impl Iterator<Item = QuadIds> + '_ {
        let plan = self.probe_plan(s.is_some(), p.is_some(), o.is_some(), g);
        self.quads_for_pattern_with_plan(&plan, s, p, o, g)
    }
    fn term_id_by_value(&self, value: &TermValue) -> Result<Option<Self::Id>, Self::ReadError> {
        Ok(match &self.source {
            Source::Native(source) => source.as_ref().term_id_by_value(value),
            Source::Composite(dense) => dense
                .source
                .term_id_by_value(value)
                .unwrap()
                .map(|id| dense.id(id)),
            Source::Delta(dense) => dense
                .source
                .term_id_by_value(value)
                .unwrap()
                .map(|id| dense.id(id)),
        })
    }
    fn capabilities(&self) -> RdfStoreCapabilities {
        match &self.source {
            Source::Native(source) => source.capabilities(),
            Source::Composite(dense) => dense.source.capabilities(),
            Source::Delta(dense) => dense.source.capabilities(),
        }
    }
    fn probe_plan(&self, s: bool, p: bool, o: bool, g: GraphMatch) -> QuadProbePlan {
        // The union projection removes the physical graph constraint. Plan for
        // that source pattern once, before the plan is reused across probe rows.
        RdfDataset::probe_plan(s, p, o, self.source_graph(g))
    }
    fn quads_for_pattern_with_plan(
        &self,
        plan: &QuadProbePlan,
        s: Option<TermId>,
        p: Option<TermId>,
        o: Option<TermId>,
        g: GraphMatch,
    ) -> impl Iterator<Item = QuadIds> + '_ {
        Self::quads_for_pattern_with_plan(self, plan, s, p, o, g)
    }
    fn len_hint(&self) -> Option<u64> {
        if self.projected || self.statements_projected {
            return None;
        }
        match &self.source {
            Source::Native(source) => {
                Some(u64::try_from(source.quad_count()).expect("resident row count fits u64"))
            }
            Source::Composite(dense) => dense.source.len_hint(),
            Source::Delta(dense) => dense.source.len_hint(),
        }
    }
    fn cardinality_estimate(
        &self,
        s: Option<TermId>,
        p: Option<TermId>,
        o: Option<TermId>,
        g: GraphMatch,
    ) -> u64 {
        if !self.graph_allowed(g) {
            return 0;
        }
        if !matches!(self.source, Source::Native(_))
            && matches!(self.selected_graph, Selection::Any)
            && (self.projected || self.statements_projected)
        {
            return u64::try_from(self.quads_for_pattern(s, p, o, g).count())
                .expect("resident row count fits u64");
        }
        let source_graph = self.source_graph(g);
        if let Source::Native(source) = &self.source
            && self.statements_projected
            && s.is_none()
            && p.is_none()
            && o.is_none()
            && matches!(source_graph, GraphMatch::Any)
        {
            return source.rdf_row_count() as u64;
        }
        let asserted = match &self.source {
            Source::Native(source) => source.cardinality_estimate(s, p, o, source_graph),
            Source::Composite(dense) => dense.source.cardinality_estimate(
                s.map(|id| dense.source_id(id)),
                p.map(|id| dense.source_id(id)),
                o.map(|id| dense.source_id(id)),
                dense.graph(source_graph),
            ),
            Source::Delta(dense) => dense.source.cardinality_estimate(
                s.map(|id| dense.source_id(id)),
                p.map(|id| dense.source_id(id)),
                o.map(|id| dense.source_id(id)),
                dense.graph(source_graph),
            ),
        };
        if !self.statements_projected {
            return asserted;
        }
        if let Source::Native(source) = &self.source {
            if source.statement_layer_is_empty() {
                return asserted;
            }
            // Subject ranges use the existing statement order. Other
            // selective estimates must not build cold secondary indexes.
            if s.is_some() {
                let pattern = purrdf_core::ProbePattern {
                    s,
                    p,
                    o,
                    g: source_graph,
                };
                let overlays = source
                    .statement_cardinality_estimate(pattern, [None; 3])
                    .unwrap_or(u64::MAX);
                return asserted.saturating_add(overlays);
            }
            if p.is_some() || o.is_some() {
                return asserted
                    .saturating_add((source.rdf_row_count() - source.quad_count()) as u64);
            }
            // Preserve an exact zero for declaration-only graphs.
            if self.selected_statements_empty.load(Ordering::Relaxed) {
                return asserted;
            }
        }
        let overlays = u64::try_from(self.raw_overlay_probe(s, p, o, source_graph).count())
            .expect("resident overlay count fits u64");
        asserted.saturating_add(overlays)
    }
    fn stats_fingerprint(&self) -> u64 {
        let source = match &self.source {
            Source::Native(source) => source.stats_fingerprint(),
            Source::Composite(dense) => dense.source.stats_fingerprint(),
            Source::Delta(dense) => dense.source.stats_fingerprint(),
        };
        let graph = match self.selected_graph {
            Selection::Any => 0,
            Selection::Absent(_) => 1 << 60,
            Selection::Default => 1 << 61,
            Selection::Named(graph) => purrdf_hash::mix::splitmix64_step(
                u64::try_from(graph.index()).expect("resident term index fits u64"),
            ),
        };
        source
            ^ graph
            ^ (u64::from(self.projected) << 62)
            ^ (u64::from(self.statements_projected) << 63)
    }
    fn term_count(&self) -> u64 {
        match &self.source {
            Source::Native(source) => source.term_count(),
            Source::Composite(dense) => {
                u64::try_from(dense.len()).expect("resident mapping fits u64")
            }
            Source::Delta(dense) => u64::try_from(dense.len()).expect("resident mapping fits u64"),
        }
    }
    /// A native source holding no reifier and no annotation leaves this view with none
    /// whatever its projection or graph selection, which only ever remove rows.
    fn statement_layer_is_empty(&self) -> bool {
        matches!(&self.source, Source::Native(source) if source.statement_layer_is_empty())
    }
    fn reifier_quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
        self.raw_reifiers().take(if self.statements_projected {
            0
        } else {
            usize::MAX
        })
    }
    fn annotation_quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
        self.raw_annotations().take(if self.statements_projected {
            0
        } else {
            usize::MAX
        })
    }
    fn named_graphs(&self) -> impl Iterator<Item = TermId> + '_ {
        let graphs = match &self.source {
            Source::Native(source) => Either::Left(source.named_graphs()),
            Source::Composite(dense) => {
                Either::Right(boxed(dense.source.named_graphs().map(|id| dense.id(id))))
            }
            Source::Delta(dense) => {
                Either::Right(boxed(dense.source.named_graphs().map(|id| dense.id(id))))
            }
        };
        graphs.take(
            if self.projected || !matches!(self.selected_graph, Selection::Any) {
                0
            } else {
                usize::MAX
            },
        )
    }
    /// Membership in [`named_graphs`](DatasetView::named_graphs): the source answers
    /// for its own id, behind the same projection gate that empties the enumeration.
    fn has_named_graph(&self, graph: TermId) -> bool {
        !self.projected
            && matches!(self.selected_graph, Selection::Any)
            && match &self.source {
                Source::Native(source) => source.has_named_graph(graph),
                Source::Composite(dense) => dense.source.has_named_graph(dense.source_id(graph)),
                Source::Delta(dense) => dense.source.has_named_graph(dense.source_id(graph)),
            }
    }
}

impl ShaclRead for ShaclDatasetView {
    fn resolve_term(&self, id: TermId) -> TermRef<'_> {
        match &self.source {
            Source::Native(source) => source.as_ref().resolve(id),
            Source::Composite(dense) => dense.resolve(id),
            Source::Delta(dense) => dense.resolve(id),
        }
    }
    fn term_id_by_iri(&self, iri: &str) -> Option<TermId> {
        match &self.source {
            Source::Native(source) => source.term_id_by_iri(iri),
            Source::Composite(dense) => dense.source.lookup_iri(iri).map(|id| dense.id(id)),
            Source::Delta(dense) => dense.source.lookup_iri(iri).map(|id| dense.id(id)),
        }
    }
    fn term_id_by_blank(&self, label: &str, scope: BlankScope) -> Option<TermId> {
        if let Source::Native(source) = &self.source {
            return source.term_id_by_blank(label, scope);
        }
        self.term_id_by_value(&TermValue::Blank {
            label: label.to_owned(),
            scope,
        })
        .unwrap()
    }
    fn term_id_by_literal(
        &self,
        lexical: &str,
        datatype: &str,
        language: Option<&str>,
        direction: Option<RdfTextDirection>,
    ) -> Option<TermId> {
        if let Source::Native(source) = &self.source {
            return source.term_id_by_literal(lexical, datatype, language, direction);
        }
        self.term_id_by_value(&TermValue::Literal {
            lexical_form: lexical.to_owned(),
            datatype: datatype.to_owned(),
            language: language.map(str::to_owned),
            direction,
        })
        .unwrap()
    }
    fn term_id_by_triple(&self, s: TermId, p: TermId, o: TermId) -> Option<TermId> {
        if let Source::Native(source) = &self.source {
            return source.term_id_by_triple(s, p, o);
        }
        self.term_id_by_value(&TermValue::Triple {
            s: TermBox::new(crate::term::term_id_to_native(self, s).to_term_value()),
            p: TermBox::new(crate::term::term_id_to_native(self, p).to_term_value()),
            o: TermBox::new(crate::term::term_id_to_native(self, o).to_term_value()),
        })
        .unwrap()
    }
}

#[cfg(test)]
mod statement_layer_tests {
    use super::*;
    use purrdf_core::RdfDatasetBuilder;

    fn source(reified: bool, annotated: bool) -> Arc<RdfDataset> {
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("http://example.org/s").unwrap();
        let p = b.intern_iri("http://example.org/p").unwrap();
        let o = b.intern_iri("http://example.org/o").unwrap();
        b.push_quad(s, p, o, None).unwrap();
        let reifier = b.intern_iri("http://example.org/r").unwrap();
        if reified {
            let statement = b.intern_triple(s, p, o).unwrap();
            b.push_reifier(reifier, statement).unwrap();
        }
        if annotated {
            b.push_annotation(reifier, p, o).unwrap();
        }
        b.freeze().unwrap()
    }

    /// An uninterned graph name selects no source rows and keeps its snapshot identity.
    #[test]
    fn absent_graph_identity_includes_the_requested_name() {
        use purrdf_core::ContentIdentified as _;
        let data = source(true, true);
        let select = |name| {
            ShaclDatasetView::absent_graph(Arc::clone(&data), &TermValue::iri(name)).unwrap()
        };
        let first = select("https://example.org/a");
        let second = select("https://example.org/b");
        assert_eq!(first.quads().count(), 0);
        assert_eq!(
            first.cardinality_estimate(None, None, None, GraphMatch::Any),
            0
        );
        assert_ne!(
            first.content_identity().unwrap(),
            second.content_identity().unwrap()
        );
        assert_eq!(first.stats().materializations, 0);
    }

    /// The certificate is forwarded from a native source and withheld when that source
    /// holds a reifier or an annotation, so a probe of the statement layer is skipped only where it
    /// would find nothing.
    #[test]
    fn a_native_view_forwards_the_empty_statement_layer_certificate() {
        use purrdf_core::DatasetView;
        assert!(ShaclDatasetView::native(source(false, false)).statement_layer_is_empty());
        // Either table alone is a statement layer: the certificate needs both empty.
        assert!(!ShaclDatasetView::native(source(true, false)).statement_layer_is_empty());
        assert!(!ShaclDatasetView::native(source(false, true)).statement_layer_is_empty());
    }

    /// Only a native, unrestricted-by-composition source certifies an empty layer: a
    /// projected or graph-selected view over a source holding a reifier does not, and
    /// a composite or mutation-snapshot source keeps the default (`false`) even when it
    /// holds no statement.
    #[test]
    fn restricted_and_layered_views_do_not_certify_an_empty_statement_layer() {
        use purrdf_core::DatasetView;
        use purrdf_rdf::ir::{CompositeDatasetView, MutableDataset, ViewLimits};
        let with_reifier = source(true, false);
        let graph = with_reifier
            .term_id_by_value(&TermValue::iri("http://example.org/s"))
            .expect("lookup succeeds")
            .expect("the subject is interned");
        assert!(!ShaclDatasetView::project(Arc::clone(&with_reifier)).statement_layer_is_empty());
        assert!(
            !ShaclDatasetView::named_graph(Arc::clone(&with_reifier), graph)
                .statement_layer_is_empty()
        );
        let plain = source(false, false);
        let composite = Arc::new(
            CompositeDatasetView::new(vec![Arc::clone(&plain)], ViewLimits::default()).unwrap(),
        );
        let delta = Arc::new(
            MutableDataset::new(Arc::clone(&plain))
                .snapshot_view()
                .unwrap(),
        );
        assert!(
            !ShaclDatasetView::composite(composite, false, ViewLimits::default())
                .unwrap()
                .statement_layer_is_empty()
        );
        assert!(
            !ShaclDatasetView::delta(delta, false, ViewLimits::default())
                .unwrap()
                .statement_layer_is_empty()
        );
    }
}
