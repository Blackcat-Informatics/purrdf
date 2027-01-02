// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Immutable composition over shared native dictionaries and indexes.

use super::cursor::{Cursor, forward_flat_map, optional};
use super::view_accounting::WorkCounter;
use crate::ContentIdentified as _;
use crate::blank_label::{LabelAlphabet, decode_blank_label, encode_blank_label};
use crate::cdt_blank::{cdt_embedded_blanks, rewrite_cdt_blank_terms};
use crate::hash::FastMap;
use crate::{
    BlankScope, CursorDatasetView, DatasetView, DeltaDatasetView, DeltaViewId, GraphMatch, QuadIds,
    QuadProbePlan, RdfDataset, RdfDatasetBuilder, RdfDiagnostic, RdfStoreCapabilities, TermId,
    TermRef, TermValue, ViewLimits, ViewStats, ViewTermId, ViewWork,
};
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::hash::BuildHasher;
use std::sync::{Arc, LazyLock};

type LocalId = DeltaViewId;
type Pattern<I> = (Option<I>, Option<I>, Option<I>, GraphMatch<I>);
type ErasedRows<'a> = Box<dyn Iterator<Item = QuadIds<LocalId>> + Send + 'a>;

// Physical plans depend only on four bound-axis bits. Cache the small, fixed
// set once, including graph-unbound variants needed by placement and the
// all-SPO-bound variants used to suppress duplicates. No RDF values are retained.
fn physical_plan([s, p, o, graph_bound]: [bool; 4]) -> QuadProbePlan {
    static PLANS: LazyLock<[QuadProbePlan; 16]> = LazyLock::new(|| {
        std::array::from_fn(|mask| {
            RdfDataset::probe_plan(
                mask & 1 != 0,
                mask & 2 != 0,
                mask & 4 != 0,
                if mask & 8 == 0 {
                    GraphMatch::Any
                } else {
                    GraphMatch::Default
                },
            )
        })
    });
    PLANS
        [usize::from(s) | usize::from(p) << 1 | usize::from(o) << 2 | usize::from(graph_bound) << 3]
}

#[derive(Debug, Clone, Copy)]
enum SourceGraph {
    Preserve,
    Replace(Option<CompositeViewId>),
    Selected(Option<GraphMatch<LocalId>>),
}

impl SourceGraph {
    fn named(self) -> Option<CompositeViewId> {
        match self {
            Self::Preserve | Self::Selected(_) => None,
            Self::Replace(graph) => graph,
        }
    }
}

/// Placement of every RDF record and graph declaration from one source.
#[derive(Debug, Clone, Default)]
pub enum GraphPlacement {
    /// Retain every original graph, including declaration-only graphs.
    #[default]
    Preserve,
    /// Project every record into the default graph.
    Default,
    /// Project every record into one caller-supplied IRI or blank graph name.
    Named(TermValue),
    /// Present one physical graph as the logical default graph. `None`
    /// selects the source default. A missing name exposes no rows.
    /// The dictionary and blank scopes remain those of the retained source.
    Selected(Option<TermValue>),
}

/// How one source's blank node scopes bind to the composite's blank identity space.
///
/// Blank node identity is scoped, never global: the same label in two documents
/// names two different nodes unless a caller states otherwise. The binding is that
/// statement, made per source, so one composite can hold a delta that co-refers
/// with its own base beside an independently parsed contribution.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ScopeBinding {
    /// Standardize this source's blank scopes apart from every other source.
    #[default]
    Independent,
    /// Retain the supplied blank scopes. Equal label and scope name one node,
    /// whichever co-referent source contributed the occurrence.
    Shared,
}

#[derive(Debug, Clone)]
enum Carrier {
    Native(Arc<RdfDataset>),
    Delta(Arc<DeltaDatasetView>),
    Selected(Arc<SelectedGraphs>),
}

impl Carrier {
    /// The triple-term nesting bound the carried view vouches for.
    fn nesting_bound(&self) -> Option<usize> {
        match self {
            Self::Native(dataset) => dataset.triple_term_nesting_bound(),
            Self::Delta(view) => view.triple_term_nesting_bound(),
            Self::Selected(selection) => selection.view.triple_term_nesting_bound(),
        }
    }
}

/// One retained immutable source with its explicit graph placement and blank
/// scope binding.
#[derive(Debug, Clone)]
pub struct CompositeSource {
    carrier: Carrier,
    placement: GraphPlacement,
    binding: ScopeBinding,
    literals: Arc<ReboundLiterals>,
}

impl CompositeSource {
    /// Retain a frozen native dataset, with its graph placement unchanged.
    #[must_use]
    pub fn new(dataset: Arc<RdfDataset>) -> Self {
        Self {
            carrier: Carrier::Native(dataset),
            placement: GraphPlacement::Preserve,
            binding: ScopeBinding::Independent,
            literals: Arc::default(),
        }
    }
    /// Copy one graph into a default-graph source with its own dictionary.
    /// A missing name gives an empty source. Blank scopes, triple terms and
    /// the physical reifier and annotation tables survive the transfer.
    /// Use this when retaining the original dataset would exceed the view
    /// limits. Composition still charges all sources and view bookkeeping.
    ///
    /// # Errors
    /// Refuses a non-resource name, a projected source above the supplied
    /// retention limits, or a native import or freeze failure.
    pub fn from_compact_graph(
        data: &RdfDataset,
        name: Option<&TermValue>,
        limits: ViewLimits,
    ) -> Result<Self, RdfDiagnostic> {
        use super::import::{DatasetImporter, record_ids};
        let graph = match name {
            None => Some(GraphMatch::Default),
            Some(name @ (TermValue::Iri(_) | TermValue::Blank { .. })) => {
                data.term_id_by_value(name).map(GraphMatch::Named)
            }
            Some(_) => {
                return Err(RdfDiagnostic::error(
                    "view-graph-name",
                    "graph selection requires an IRI or blank node",
                ));
            }
        };
        let mut builder = RdfDatasetBuilder::new();
        let mut stats = ViewStats {
            retained_sources: 1,
            ..ViewStats::default()
        };
        limits.check(&stats)?;
        if let Some(graph) = graph {
            let mut importer = DatasetImporter::sparse(&mut builder, data);
            for (kind, row) in record_ids(data).filter(|(_, row)| graph.matches(row.g)) {
                let ids = QuadIds {
                    s: importer.term(row.s)?,
                    p: importer.term(row.p)?,
                    o: importer.term(row.o)?,
                    g: None,
                };
                importer.builder.push_record_ids(kind, ids)?;
                // These tables deduplicate on insertion. The projected source
                // has no graph declarations, so this is its exact frozen charge.
                (
                    stats.retained_terms,
                    stats.retained_rows,
                    stats.retained_payload_bytes,
                ) = importer.builder.pending_extent(0);
                stats.auxiliary_bytes = importer.auxiliary_bytes();
                limits.check(&stats)?;
            }
        }
        Ok(Self::new(builder.freeze()?))
    }

    /// Retain a delta snapshot without compacting its base.
    #[must_use]
    pub fn from_delta(view: Arc<DeltaDatasetView>) -> Self {
        Self {
            carrier: Carrier::Delta(view),
            placement: GraphPlacement::Preserve,
            binding: ScopeBinding::Independent,
            literals: Arc::default(),
        }
    }
    /// Retain a SELECTION of one composite's named graphs as a composable source,
    /// without flattening it and without copying a row, a string or a source handle.
    ///
    /// ## One selection, all four layers
    ///
    /// Selection is BY GRAPH and it is a single statement over everything a graph
    /// holds: an ordinary quad, a reifier declaration, an annotation row and the
    /// graph DECLARATION itself are each visible through this source exactly when
    /// the graph they belong to was named, and invisible through every accessor
    /// when it was not. A selected graph that holds no rows survives as what it was
    /// — a declaration — so [`DatasetView::named_graphs`] over the composite this
    /// source joins reports exactly the selected names.
    ///
    /// Rows in the retained composite's DEFAULT graph belong to no named graph and
    /// are therefore never selected: `graphs` names graphs, and the default graph
    /// has no name to give.
    ///
    /// ## Selection is not placement
    ///
    /// Select first, place after. A selected source accepts
    /// [`with_graph_placement`](Self::with_graph_placement) and
    /// [`with_scope_binding`](Self::with_scope_binding) exactly like a native or
    /// delta source; with the default [`GraphPlacement::Preserve`] the selected
    /// graphs keep their own names.
    ///
    /// ## Nothing is re-scoped, and nothing is re-owned
    ///
    /// Blank identity is answered by the retained composite in its own canonical
    /// space and handed through verbatim, so occurrences that co-refer inside the
    /// composite still co-refer inside the selection. The composite this source is
    /// later composed INTO is what decides whether that space is shared with its
    /// siblings, through the ordinary [`ScopeBinding`] this source carries. The
    /// underlying owners are RETAINED, not copied, so a
    /// [`RetentionLedger`](crate::RetentionLedger) that already sees one of them
    /// reports it once between the two carriers.
    ///
    /// # Errors
    /// `view-graph-name` if a selection entry is neither an IRI nor a blank node;
    /// `view-graph-selection` if an entry names a graph this composite does not
    /// hold (a declaration-only graph DOES count as held); `view-retention-limit`
    /// if the retained owners plus this projection's own bookkeeping exceed
    /// `limits`.
    pub fn from_selection(
        view: Arc<CompositeDatasetView>,
        graphs: impl IntoIterator<Item = TermValue>,
        limits: ViewLimits,
    ) -> Result<Self, RdfDiagnostic> {
        Ok(Self {
            carrier: Carrier::Selected(Arc::new(SelectedGraphs::project(view, graphs, limits)?)),
            placement: GraphPlacement::Preserve,
            binding: ScopeBinding::Independent,
            literals: Arc::default(),
        })
    }
    /// Select graph placement for this source's complete RDF surface.
    #[must_use]
    pub fn with_graph_placement(mut self, placement: GraphPlacement) -> Self {
        self.placement = placement;
        self
    }
    /// Select whether this source's blank scopes are standardized apart or
    /// co-referent with the composite's base blank identity space.
    #[must_use]
    pub fn with_scope_binding(mut self, binding: ScopeBinding) -> Self {
        self.binding = binding;
        self
    }
    /// The blank scope binding this source contributes under.
    #[must_use]
    pub const fn scope_binding(&self) -> ScopeBinding {
        self.binding
    }
    /// Original native source, including source-owned sidecars, when applicable.
    #[must_use]
    pub fn dataset(&self) -> Option<&Arc<RdfDataset>> {
        match &self.carrier {
            Carrier::Native(ds) => Some(ds),
            Carrier::Delta(_) | Carrier::Selected(_) => None,
        }
    }
    /// Original delta snapshot and its base-sidecar owner, when applicable.
    #[must_use]
    pub fn delta(&self) -> Option<&Arc<DeltaDatasetView>> {
        match &self.carrier {
            Carrier::Native(_) | Carrier::Selected(_) => None,
            Carrier::Delta(ds) => Some(ds),
        }
    }
    /// Original composite and the graph names selected from it, when applicable.
    /// The names are deduplicated and in canonical value order, so two selections
    /// that named the same graphs report the same list whatever order they were
    /// written in.
    #[must_use]
    pub fn selection(&self) -> Option<(&Arc<CompositeDatasetView>, &[TermValue])> {
        self.selected()
            .map(|selection| (&selection.view, &*selection.names))
    }
    fn native(&self) -> Option<&RdfDataset> {
        self.dataset().map(AsRef::as_ref)
    }
    fn delta_ref(&self) -> Option<&DeltaDatasetView> {
        self.delta().map(AsRef::as_ref)
    }
    fn selected(&self) -> Option<&Arc<SelectedGraphs>> {
        match &self.carrier {
            Carrier::Selected(selection) => Some(selection),
            Carrier::Native(_) | Carrier::Delta(_) => None,
        }
    }
    fn term_ids(&self) -> impl Iterator<Item = LocalId> + '_ {
        // A selection speaks the same dense `Base(index)` vocabulary a native
        // source does: its table is the projected handles, in the retained
        // composite's own ascending id order, so the local numbering is a function
        // of that view and of nothing transient.
        let dense = match &self.carrier {
            Carrier::Native(ds) => ds.as_ref().term_count(),
            Carrier::Selected(selection) => selection.ids.len(),
            Carrier::Delta(_) => 0,
        };
        (0..dense)
            .map(|i| {
                LocalId::Base(
                    TermId::from_index(u32::try_from(i).expect("source index fits u32"))
                        .expect("stored term index is representable"),
                )
            })
            .chain(
                self.delta_ref()
                    .into_iter()
                    .flat_map(DeltaDatasetView::term_ids),
            )
    }
    fn term_count(&self) -> usize {
        match &self.carrier {
            Carrier::Native(ds) => ds.as_ref().term_count(),
            Carrier::Delta(ds) => {
                usize::try_from(ds.term_count()).expect("resident delta has a local term table")
            }
            Carrier::Selected(selection) => selection.ids.len(),
        }
    }
    fn resolve_raw(&self, id: LocalId) -> TermRef<'_, LocalId> {
        match &self.carrier {
            Carrier::Native(ds) => {
                let LocalId::Base(id) = id else {
                    panic!("native source requires a native handle")
                };
                ds.as_ref().resolve(id).map_ids_scoped(LocalId::Base, |s| s)
            }
            Carrier::Delta(ds) => ds.resolve(id).expect("resident delta read is infallible"),
            Carrier::Selected(selection) => {
                let inner = selection
                    .inner(id)
                    .expect("selected source requires one of its own handles");
                // The scope arm is the identity ON PURPOSE: the retained composite
                // has already resolved this term into its canonical blank space and
                // selection is not a renaming of it.
                selection
                    .view
                    .resolve(inner)
                    .expect("resident composite read is infallible")
                    .map_ids_scoped(|id| selection.local(id), |scope| scope)
            }
        }
    }
    fn resolve(&self, id: LocalId) -> TermRef<'_, LocalId> {
        match self.resolve_raw(id) {
            TermRef::Literal {
                lexical,
                datatype,
                language,
                direction,
            } => TermRef::Literal {
                lexical: self
                    .literals
                    .values
                    .get(&id)
                    .map_or(lexical, String::as_str),
                datatype,
                language,
                direction,
            },
            term => term,
        }
    }
    fn blank_scopes(&self) -> BTreeSet<BlankScope> {
        let mut result = BTreeSet::new();
        for id in self.term_ids() {
            match self.resolve_raw(id) {
                TermRef::Blank { scope, .. } => {
                    result.insert(scope);
                }
                TermRef::Literal {
                    lexical, datatype, ..
                } => {
                    let TermRef::Iri(datatype) = self.resolve_raw(datatype) else {
                        unreachable!("native datatype is an IRI")
                    };
                    result.extend(
                        cdt_embedded_blanks(lexical, datatype)
                            .into_iter()
                            .map(|(_, scope)| scope),
                    );
                }
                _ => {}
            }
        }
        result
    }
    fn rebind_literals(&mut self, scopes: &BTreeMap<BlankScope, BlankScope>) -> ViewWork {
        let mut rebound = ReboundLiterals::default();
        let mut work = ViewWork::default();
        if scopes.iter().all(|(before, after)| before == after) {
            self.literals = Arc::default();
            return work;
        }
        for id in self.term_ids() {
            let TermRef::Literal {
                lexical, datatype, ..
            } = self.resolve_raw(id)
            else {
                continue;
            };
            let TermRef::Iri(datatype) = self.resolve_raw(datatype) else {
                unreachable!("native datatype is an IRI")
            };
            let rewritten = rewrite_cdt_blank_terms(lexical, datatype, &mut |token| {
                let (label, original) = decode_blank_label(token, LabelAlphabet::BlankNodeLabel);
                let mapped = scopes[&original];
                (mapped != original).then(|| {
                    format!(
                        "_:{}",
                        encode_blank_label(&label, mapped, LabelAlphabet::BlankNodeLabel)
                    )
                })
            });
            if let std::borrow::Cow::Owned(lexical) = rewritten {
                work.copied_text_bytes += lexical.len();
                work.copied_terms += 1;
                rebound.values.insert(id, lexical);
            }
        }
        for (&id, value) in &rebound.values {
            let hash = crate::hash::FastHasher::default().hash_one(value.as_str());
            rebound.index.insert_unique(hash, id, |id| {
                crate::hash::FastHasher::default().hash_one(rebound.values[id].as_str())
            });
        }
        work.copied_index_bytes =
            rebound.values.len() * (size_of::<(LocalId, String)>() + size_of::<LocalId>());
        self.literals = Arc::new(rebound);
        work
    }
    fn lookup_iri(&self, iri: &str) -> Option<LocalId> {
        match &self.carrier {
            Carrier::Native(ds) => ds.term_id_by_iri(iri).map(LocalId::Base),
            Carrier::Delta(ds) => ds.lookup_iri(iri),
            Carrier::Selected(selection) => selection.lookup_iri(iri),
        }
    }
    fn lookup_blank(&self, label: &str, scope: BlankScope) -> Option<LocalId> {
        match &self.carrier {
            Carrier::Native(ds) => ds.term_id_by_blank(label, scope).map(LocalId::Base),
            Carrier::Delta(ds) => ds.lookup_blank(label, scope),
            Carrier::Selected(selection) => selection.lookup(&TermValue::Blank {
                label: label.to_owned(),
                scope,
            }),
        }
    }
    fn lookup_literal(
        &self,
        lexical: &str,
        datatype: &str,
        language: Option<&str>,
        direction: Option<crate::RdfTextDirection>,
    ) -> Option<LocalId> {
        let original = match &self.carrier {
            Carrier::Native(ds) => ds
                .term_id_by_literal(lexical, datatype, language, direction)
                .map(LocalId::Base),
            Carrier::Delta(ds) => ds.lookup_literal(lexical, datatype, language, direction),
            Carrier::Selected(selection) => selection.lookup(&TermValue::Literal {
                lexical_form: lexical.to_owned(),
                datatype: datatype.to_owned(),
                language: language.map(str::to_owned),
                direction,
            }),
        };
        if let Some(id) = original.filter(|id| !self.literals.values.contains_key(id)) {
            return Some(id);
        }
        let hash = crate::hash::FastHasher::default().hash_one(lexical);
        self.literals
            .index
            .find(hash, |&id| {
                let TermRef::Literal {
                    lexical: value,
                    datatype: dt,
                    language: lang,
                    direction: dir,
                } = self.resolve(id)
                else {
                    unreachable!("rebound entry is a literal")
                };
                value == lexical
                    && lang == language
                    && dir == direction
                    && matches!(self.resolve_raw(dt), TermRef::Iri(iri) if iri == datatype)
            })
            .copied()
    }
    fn lookup_triple(&self, s: LocalId, p: LocalId, o: LocalId) -> Option<LocalId> {
        match &self.carrier {
            Carrier::Native(ds) => match (s, p, o) {
                (LocalId::Base(s), LocalId::Base(p), LocalId::Base(o)) => {
                    ds.term_id_by_triple(s, p, o).map(LocalId::Base)
                }
                _ => None,
            },
            Carrier::Delta(ds) => ds.lookup_triple(s, p, o),
            Carrier::Selected(selection) => {
                // A triple term is addressed by VALUE here, as everywhere else on
                // this seam: the retained composite owns the component identities
                // and only it can say which of its handles the whole term is.
                let component = |id: LocalId| {
                    selection
                        .inner(id)
                        .map(|inner| Box::new(owned_value(&*selection.view, inner)))
                };
                selection.lookup(&TermValue::Triple {
                    s: component(s)?.into(),
                    p: component(p)?.into(),
                    o: component(o)?.into(),
                })
            }
        }
    }
    /// The statement-layer rows this source exposes, optionally keyed by `subject`
    /// and scoped to `g`.
    ///
    /// `g` is a NARROWING key, never the only row predicate: the caller still applies
    /// `matches_pattern` to everything this yields. Its job is to reach each carrier's
    /// own graph seam — `reifier_quads_in_graph` / `annotation_quads_in_graph` — so a
    /// carrier able to skip storage units for `g` does so BEFORE any row is built,
    /// and so a carrier that cannot name `g` at all is skipped whole. Because every
    /// seam yields exactly the rows its unkeyed twin yields filtered by `g`, in the
    /// same order, threading `g` changes how much is visited and nothing else.
    fn metadata_rows(
        &self,
        table: Table,
        subject: Option<LocalId>,
        g: GraphMatch<LocalId>,
    ) -> impl Iterator<Item = QuadIds<LocalId>> + '_ {
        // Three carriers, so the fourth arm is never built.
        type Unused = std::iter::Empty<QuadIds<LocalId>>;
        match &self.carrier {
            Carrier::Native(ds) => {
                let Some(graph) = local_native_graph(g) else {
                    return Cursor::<_, _, ErasedRows<'_>, Unused>::Empty;
                };
                let subject = match subject {
                    None => None,
                    Some(LocalId::Base(id)) => Some(id),
                    Some(LocalId::Delta(_)) => return Cursor::Empty,
                };
                Cursor::First(
                    metadata_probe(ds.as_ref(), table, subject, graph)
                        .map(|q| q.map_ids(LocalId::Base)),
                )
            }
            Carrier::Delta(ds) => Cursor::Second(metadata_probe(ds.as_ref(), table, subject, g)),
            Carrier::Selected(selection) => {
                let Some(graph) = selection.graph_match(g) else {
                    return Cursor::Empty;
                };
                let narrowed = match subject {
                    None => None,
                    Some(id) => {
                        let Some(inner) = selection.inner(id) else {
                            return Cursor::Empty;
                        };
                        Some(inner)
                    }
                };
                // A statement row is visible exactly when its OWN graph slot was
                // selected, the same test the ordinary quads run: the statement
                // layer is keyed per graph, so a reifier declared in two graphs
                // contributes only the selected one's row.
                //
                // A selection's statement rows come FROM a composite, whose own
                // statement cursors are built from this one: a transparent arm
                // here would put the composite's opaque iterator inside itself,
                // so this arm alone is type-erased, as `probe_graph` is.
                let rows: ErasedRows<'_> = Box::new(
                    metadata_probe(selection.view.as_ref(), table, narrowed, graph)
                        .filter(move |q| q.g.is_some_and(|graph| selection.graphs.contains(&graph)))
                        .map(move |q| q.map_ids(|id| selection.local(id))),
                );
                Cursor::Third(rows)
            }
        }
    }

    /// Dispatch on the carrier and table BEFORE building a cursor: the result
    /// holds only the active branch's iterator, so it is as large as that one
    /// branch rather than the sum of every inactive indexed and statement-table
    /// branch, and the native and delta arms are built without allocating.
    /// Sources and values stay borrowed, including recursive selections.
    fn probe(
        &self,
        table: Table,
        plan: QuadProbePlan,
        (s, p, o, g): Pattern<LocalId>,
    ) -> impl Iterator<Item = QuadIds<LocalId>> + '_ {
        if !matches!(table, Table::Ordinary) {
            return Cursor::Fourth(
                self.metadata_rows(table, s, g)
                    .filter(move |q| matches_pattern(*q, s, p, o, g)),
            );
        }
        // The native and delta arms name the INHERENT probes, whose cursors
        // capture only the source borrow (`use<'_>`). Method syntax on the
        // carried `Arc` resolves to the `DatasetView for Arc<T>` forwarder
        // instead, and a trait method's opaque return type captures every input
        // lifetime, so the cursor would hold the borrow of the local `plan` and
        // outlive it: rejected on the MSRV compiler.
        match &self.carrier {
            Carrier::Native(ds) => {
                let Some((s, p, o, g)) = local_native_pattern(s, p, o, g) else {
                    return Cursor::Empty;
                };
                Cursor::First(
                    RdfDataset::quads_for_pattern_with_plan(ds, &plan, s, p, o, g)
                        .map(|q| q.map_ids(LocalId::Base)),
                )
            }
            Carrier::Delta(ds) => Cursor::Second(DeltaDatasetView::quads_for_pattern_with_plan(
                ds, &plan, s, p, o, g,
            )),
            Carrier::Selected(selection) => {
                // The projection reads the retained composite ONE selected graph
                // at a time, so the physical pattern is graph-bound however the
                // logical one was spelled. The caller's plan describes a
                // different graph-boundness and a graph-bound prefix chosen for
                // it would name the wrong rows, so this axis is re-planned here —
                // the same reason placement re-plans its sources.
                let selected_plan = physical_plan([s.is_some(), p.is_some(), o.is_some(), true]);
                Cursor::Third(
                    selection
                        .probe_pattern((s, p, o, g))
                        .into_iter()
                        .flat_map(move |(s, p, o, only)| {
                            selection.targets(only).flat_map(move |graph| {
                                selection.probe_graph(selected_plan, s, p, o, graph)
                            })
                        })
                        .map(move |q| q.map_ids(|id| selection.local(id))),
                )
            }
        }
    }
    fn estimate(
        &self,
        s: Option<LocalId>,
        p: Option<LocalId>,
        o: Option<LocalId>,
        g: GraphMatch<LocalId>,
    ) -> u64 {
        match &self.carrier {
            Carrier::Native(ds) => local_native_pattern(s, p, o, g)
                .map_or(0, |(s, p, o, g)| ds.cardinality_estimate(s, p, o, g)),
            Carrier::Delta(ds) => ds.cardinality_estimate(s, p, o, g),
            Carrier::Selected(selection) => {
                selection
                    .probe_pattern((s, p, o, g))
                    .map_or(0, |(s, p, o, only)| {
                        selection.targets(only).fold(0_u64, |total, graph| {
                            total.saturating_add(selection.view.cardinality_estimate(
                                s,
                                p,
                                o,
                                GraphMatch::Named(graph),
                            ))
                        })
                    })
            }
        }
    }
    /// Whether [`graphs`](Self::graphs) yields `local`, answered without
    /// enumerating the source's graphs.
    fn has_graph(&self, local: LocalId) -> bool {
        match &self.carrier {
            Carrier::Native(ds) => matches!(local, LocalId::Base(id) if ds.has_named_graph(id)),
            Carrier::Delta(view) => view.has_named_graph(local),
            Carrier::Selected(selection) => match local {
                LocalId::Base(id) => selection
                    .ids
                    .get(id.index())
                    .is_some_and(|handle| selection.graphs.contains(handle)),
                LocalId::Delta(_) => false,
            },
        }
    }
    fn graphs(&self) -> impl Iterator<Item = LocalId> + '_ {
        self.native()
            .into_iter()
            .flat_map(|ds| ds.named_graphs().map(LocalId::Base))
            .chain(
                self.delta_ref()
                    .into_iter()
                    .flat_map(DeltaDatasetView::named_graphs),
            )
            .chain(self.selected().into_iter().flat_map(|selection| {
                // Exactly the selected names, declaration-only ones included.
                selection
                    .graphs
                    .iter()
                    .map(move |&graph| selection.local(graph))
            }))
    }
    fn retain(&self, stats: &mut ViewStats) {
        match &self.carrier {
            Carrier::Native(ds) => stats.retain(ds),
            Carrier::Delta(ds) => {
                stats.retain(ds.base());
                stats.retain(ds.delta());
                stats.auxiliary_bytes = stats
                    .auxiliary_bytes
                    .saturating_add(ds.stats().auxiliary_bytes);
            }
            Carrier::Selected(selection) => {
                // The SAME owners the retained composite holds, charged the way it
                // charges them — a selection keeps every one of them alive and is
                // honest about that. Deduplication across carriers is the
                // RetentionLedger's question, not admission's: `ViewStats` is
                // deliberately per-view and unconditional, so discounting a base
                // because the inner view also names it would understate this
                // source's own ceilings.
                for source in &*selection.view.sources {
                    source.retain(stats);
                }
                stats.auxiliary_bytes = stats
                    .auxiliary_bytes
                    .saturating_add(selection.view.stats.auxiliary_bytes)
                    .saturating_add(selection.ids.len().saturating_mul(selection_term_bytes()));
            }
        }
    }
}

#[derive(Debug, Default)]
struct ReboundLiterals {
    values: FastMap<LocalId, String>,
    index: crate::hash::table::HashTable<LocalId>,
}

/// A probe translated into the retained composite's handles: the three term
/// axes plus the one selected graph the cursor may read (`None` = every
/// selected graph).
type SelectedProbe = (
    Option<CompositeViewId>,
    Option<CompositeViewId>,
    Option<CompositeViewId>,
    Option<CompositeViewId>,
);

/// One composite view projected onto a chosen set of its named graphs.
///
/// The projection is a RENAMING, never a rebuild. [`ids`](Self::ids) is the dense
/// table of the retained view's canonical handles the selected rows reach, so a
/// selected source speaks the ordinary `LocalId::Base(index)` vocabulary every
/// other source speaks, while every VALUE — IRI text, blank label and blank scope
/// alike — is still answered by the retained view itself. No dictionary is built,
/// no string is copied and no row is moved.
///
/// # Why co-reference survives
///
/// Two selected occurrences that name one node inside the composite resolve
/// through ONE canonical handle there, so they land on one entry of this table and
/// remain one term here. Nothing in this projection reads, mints or renumbers a
/// [`BlankScope`]: the scopes it hands out are the retained view's canonical ones
/// verbatim. The composite this source is composed INTO is therefore the only
/// thing that can rename them, through the ordinary [`ScopeBinding`] every source
/// carries — [`Shared`](ScopeBinding::Shared) keeps them, so the selection
/// co-refers with anything else composed over the same identity space, and
/// [`Independent`](ScopeBinding::Independent) standardizes the WHOLE selection
/// apart under one injective map, which preserves internal co-reference by
/// construction.
#[derive(Debug)]
struct SelectedGraphs {
    /// The retained composite. Its sources — and therefore its owners — are kept
    /// alive by this handle; none of them is copied.
    view: Arc<CompositeDatasetView>,
    /// The selected graph names, deduplicated, in canonical value order.
    names: Arc<[TermValue]>,
    /// The selected graphs' canonical handles in [`view`](Self::view), ascending.
    graphs: BTreeSet<CompositeViewId>,
    /// Local index -> canonical handle, ascending.
    ids: Vec<CompositeViewId>,
    /// The inverse of [`ids`](Self::ids).
    index: FastMap<CompositeViewId, TermId>,
    /// What the SELECTED subset exposes — not what the whole composite does.
    capabilities: RdfStoreCapabilities,
}

impl SelectedGraphs {
    fn project(
        view: Arc<CompositeDatasetView>,
        graphs: impl IntoIterator<Item = TermValue>,
        limits: ViewLimits,
    ) -> Result<Self, RdfDiagnostic> {
        let inner: &CompositeDatasetView = &view;
        // A declaration-only graph is HELD, so it is selectable: the whole point of
        // carrying a selection forward is that it says the same thing the composite
        // said about those graphs, and "this graph exists and is empty" is one of
        // the things it said.
        let held: BTreeSet<CompositeViewId> = inner.named_graphs().collect();
        let mut selected: BTreeSet<CompositeViewId> = BTreeSet::new();
        let mut names: Vec<TermValue> = Vec::new();
        for name in graphs {
            if !matches!(name, TermValue::Iri(_) | TermValue::Blank { .. }) {
                return Err(RdfDiagnostic::error(
                    "view-graph-name",
                    "view graph selection requires an IRI or blank node",
                ));
            }
            let Some(graph) = inner.term_id_if_ready(&name).filter(|id| held.contains(id)) else {
                return Err(RdfDiagnostic::error(
                    "view-graph-selection",
                    "view graph selection names a graph this composite does not hold",
                ));
            };
            if selected.insert(graph) {
                names.push(name);
            }
        }
        names.sort();

        // Every handle a selected row reaches, the selected graph NAMES included so
        // an empty selected graph still has a name to declare.
        let mut ids: BTreeSet<CompositeViewId> = selected.clone();
        let mut reifiers = false;
        let mut annotations = false;
        for &graph in &selected {
            for q in inner.quads_for_pattern(None, None, None, GraphMatch::Named(graph)) {
                ids.extend([q.s, q.p, q.o]);
                ids.extend(q.g);
            }
        }
        for q in inner.reifier_quads() {
            if q.g.is_some_and(|graph| selected.contains(&graph)) {
                reifiers = true;
                ids.extend([q.s, q.p, q.o]);
                ids.extend(q.g);
            }
        }
        for q in inner.annotation_quads() {
            if q.g.is_some_and(|graph| selected.contains(&graph)) {
                annotations = true;
                ids.extend([q.s, q.p, q.o]);
                ids.extend(q.g);
            }
        }

        // A literal's datatype and a triple term's components are referenced BY
        // HANDLE, so the projection must close over them or `resolve` would name a
        // term this table does not hold. Bounded: the set only grows and can never
        // exceed the retained view's own term count.
        let mut queue: Vec<CompositeViewId> = ids.iter().copied().collect();
        let mut quoted = false;
        while let Some(id) = queue.pop() {
            match inner
                .resolve(id)
                .expect("resident composite read is infallible")
            {
                TermRef::Literal { datatype, .. } => {
                    if ids.insert(datatype) {
                        queue.push(datatype);
                    }
                }
                TermRef::Triple { s, p, o } => {
                    quoted = true;
                    for component in [s, p, o] {
                        if ids.insert(component) {
                            queue.push(component);
                        }
                    }
                }
                TermRef::Iri(_) | TermRef::Blank { .. } => {}
            }
        }

        let ids: Vec<CompositeViewId> = ids.into_iter().collect();
        if u32::try_from(ids.len()).is_err() {
            return Err(RdfDiagnostic::error(
                "view-term-count",
                "selected term count exceeds the source handle space",
            ));
        }
        let index: FastMap<CompositeViewId, TermId> = ids
            .iter()
            .enumerate()
            .map(|(local, &id)| {
                (
                    id,
                    TermId::from_index(u32::try_from(local).expect("checked against u32 above"))
                        .expect("stored term index is representable"),
                )
            })
            .collect();

        let mut stats = ViewStats::default();
        for source in &*inner.sources {
            source.retain(&mut stats);
        }
        stats.auxiliary_bytes = stats
            .auxiliary_bytes
            .saturating_add(inner.stats.auxiliary_bytes)
            .saturating_add(ids.len().saturating_mul(selection_term_bytes()))
            .saturating_add(
                selected
                    .len()
                    .saturating_mul(4 * size_of::<CompositeViewId>()),
            )
            .saturating_add(names.iter().map(graph_name_bytes).sum::<usize>());
        limits.check(&stats)?;

        // Honest for the SUBSET: the statement layers are claimed only when a
        // selected graph actually declares one, and the named-graph layer only when
        // something was selected. The three sidecar flags are the retained view's
        // unchanged — they describe owners this source keeps alive, and a selection
        // neither adds nor removes one.
        let capabilities = RdfStoreCapabilities {
            named_graphs: !selected.is_empty(),
            quoted_triples: quoted,
            reifiers,
            annotations,
            ..inner.capabilities()
        };

        Ok(Self {
            view,
            names: names.into(),
            graphs: selected,
            ids,
            index,
            capabilities,
        })
    }

    /// The retained view's handle one of this source's local handles names, or
    /// `None` when the handle names nothing this projection holds.
    fn inner(&self, id: LocalId) -> Option<CompositeViewId> {
        match id {
            LocalId::Base(id) => self.ids.get(id.index()).copied(),
            LocalId::Delta(_) => None,
        }
    }

    /// This source's local handle for one retained-view handle.
    fn local(&self, id: CompositeViewId) -> LocalId {
        LocalId::Base(
            self.index
                .get(&id)
                .copied()
                .expect("the projection closes over every handle a selected row reaches"),
        )
    }

    /// Resolve a term value against the retained view, admitting it only when the
    /// selection actually holds the resulting handle.
    fn lookup(&self, value: &TermValue) -> Option<LocalId> {
        if let TermValue::Iri(iri) = value {
            return self.lookup_iri(iri);
        }
        self.view
            .term_id_if_ready(value)
            .and_then(|id| self.index.get(&id).copied())
            .map(LocalId::Base)
    }

    fn lookup_iri(&self, iri: &str) -> Option<LocalId> {
        self.view
            .lookup_iri(iri)
            .and_then(|id| self.index.get(&id).copied())
            .map(LocalId::Base)
    }

    /// One graph constraint translated into the retained view's handles, or `None`
    /// when this projection can hold no row in it: a handle the projection does not
    /// carry, a graph outside the selection, or the default graph, which selection by
    /// graph name never admits.
    ///
    /// The narrowing twin of [`probe_pattern`](Self::probe_pattern) for the statement
    /// layer, which reads the retained composite whole rather than one selected graph
    /// at a time.
    fn graph_match(&self, g: GraphMatch<LocalId>) -> Option<GraphMatch<CompositeViewId>> {
        match g {
            GraphMatch::Any => Some(GraphMatch::Any),
            GraphMatch::Default => None,
            GraphMatch::Named(id) => {
                let graph = self.inner(id)?;
                self.graphs
                    .contains(&graph)
                    .then_some(GraphMatch::Named(graph))
            }
        }
    }

    /// One pattern translated into the retained view's handles, paired with the
    /// selected graph it may read: `Some(graph)` for a single graph, `None` for
    /// every selected graph.
    ///
    /// `None` for the whole result means the pattern names nothing here — a bound
    /// axis this projection does not hold, a graph outside the selection, or the
    /// default graph, which selection by graph name never admits.
    fn probe_pattern(&self, (s, p, o, g): Pattern<LocalId>) -> Option<SelectedProbe> {
        let axis = |value: Option<LocalId>| match value {
            None => Some(None),
            Some(id) => self.inner(id).map(Some),
        };
        let graph = match g {
            GraphMatch::Any => None,
            GraphMatch::Default => return None,
            GraphMatch::Named(id) => {
                let graph = self.inner(id)?;
                if !self.graphs.contains(&graph) {
                    return None;
                }
                Some(graph)
            }
        };
        Some((axis(s)?, axis(p)?, axis(o)?, graph))
    }

    /// The selected graphs one probe visits, ascending — deterministic, and a
    /// single graph when the pattern bound one.
    fn targets(&self, only: Option<CompositeViewId>) -> impl Iterator<Item = CompositeViewId> + '_ {
        self.graphs
            .iter()
            .copied()
            .filter(move |graph| only.is_none_or(|want| want == *graph))
    }

    /// Probe ONE selected graph of the retained composite. The plan is taken by
    /// value so the returned cursor borrows the view alone. The cursor is
    /// type-erased: a selection reads THROUGH the composite's own probe, so a
    /// transparent return type here would make the composite's opaque iterator
    /// contain itself (a selection is a composite source whose rows come from a
    /// composite). One boxed hop per selected-graph probe severs that cycle and
    /// costs nothing on the native and delta arms, which never take it.
    fn probe_graph(
        &self,
        plan: QuadProbePlan,
        s: Option<CompositeViewId>,
        p: Option<CompositeViewId>,
        o: Option<CompositeViewId>,
        graph: CompositeViewId,
    ) -> Box<dyn Iterator<Item = QuadIds<CompositeViewId>> + Send + '_> {
        Box::new(CompositeDatasetView::quads_for_pattern_with_plan(
            &self.view,
            &plan,
            s,
            p,
            o,
            GraphMatch::Named(graph),
        ))
    }
}

/// Per selected term: the dense handle table plus its reverse index, the latter
/// charged at four times its payload for hash-table slack — the same conservative
/// convention the alias maps are charged under.
fn selection_term_bytes() -> usize {
    size_of::<CompositeViewId>() + 4 * size_of::<(CompositeViewId, TermId)>()
}

/// The caller-owned bytes one selected graph name retains.
fn graph_name_bytes(name: &TermValue) -> usize {
    match name {
        TermValue::Iri(iri) => iri.len(),
        TermValue::Blank { label, .. } => label.len(),
        TermValue::Literal { .. } | TermValue::Triple { .. } => 0,
    }
}

/// An opaque handle local to one composite view. Source-local integer equality
/// never establishes cross-source RDF equality; construction resolves typed values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CompositeViewId {
    source: u32,
    local: LocalId,
}
impl ViewTermId for CompositeViewId {
    type JoinKeyAtom = u128;
    fn encode(self) -> u128 {
        (u128::from(self.source) << 34) | u128::from(self.local.encode())
    }
    fn encode_computed(index: u32) -> u128 {
        (1_u128 << 96) | u128::from(index)
    }
}

/// Immutable, indexed set union of retained sources. Construction copies alias
/// handles, without copying base rows or unchanged strings. Composite literals
/// referencing renamed blanks own only their rebound lexical forms. Independent mode
/// remaps blank scopes by source order; shared mode preserves the supplied scope
/// identities. Graph projection is explicit. No pointer or work counter affects RDF.
#[derive(Debug, Clone)]
pub struct CompositeDatasetView {
    /// Sealed on the first identity request; clones share the cell.
    snapshot_identity: Arc<std::sync::OnceLock<purrdf_hash::hex::Digest32>>,
    sources: Arc<[CompositeSource]>,
    mappings: Arc<[Arc<AliasMap>]>,
    reverse: Arc<[Arc<ReverseMap>]>,
    scopes: Arc<[BTreeMap<BlankScope, BlankScope>]>,
    placement: Arc<[SourceGraph]>,
    prefix: PrefixState,
    user_sources: usize,
    unique_terms: usize,
    stats: ViewStats,
    work: Arc<WorkCounter>,
}

/// Everything an appended source needs of the sources already composed: which
/// blank scopes are spoken for, how far the standardizing counter has walked, and
/// the accounting owed by the user sources alone.
///
/// The derived graph dictionary is deliberately absent from [`stats`](Self::stats)
/// and [`unique_terms`](Self::unique_terms) — it is rebuilt from the full placement
/// list every time, so what it RETAINS is never charged twice. [`work`](Self::work)
/// is the opposite case and carries it: the dictionary's freeze and copied terms
/// are work that was genuinely performed, and dropping them at the prefix boundary
/// is what once made an append chain report one freeze and one dictionary's copied
/// terms however many appends it had run.
#[derive(Debug, Clone)]
struct PrefixState {
    reserved: Arc<BTreeSet<BlankScope>>,
    assigned: Arc<BTreeSet<BlankScope>>,
    next: u32,
    /// Retention owed by the user sources alone — dictionary EXCLUDED.
    stats: ViewStats,
    /// Every counter the whole composition, dictionary INCLUDED, has charged.
    work: ViewWork,
    /// Canonical term count of the user sources alone — dictionary EXCLUDED.
    unique_terms: usize,
}

impl CompositeDatasetView {
    fn seal_content_identity(&self) -> Result<purrdf_hash::hex::Digest32, RdfDiagnostic> {
        const SNAPSHOT: purrdf_hash::Domain =
            purrdf_hash::Domain::new(b"purrdf-core/composite-snapshot/v1");
        let mut hash = purrdf_hash::blake3::Hasher::new();
        hash.update(SNAPSHOT.as_bytes());
        hash.update(&(self.sources.len() as u64).to_le_bytes());
        let mut resident = purrdf_lex::allocation::Resident;
        let mut memory = purrdf_lex::allocation::Memory::new(&mut resident);
        for (source, scopes) in self.sources.iter().zip(self.scopes.iter()) {
            match &source.carrier {
                Carrier::Native(dataset) => {
                    hash.update(&[0]);
                    hash.update(dataset.frozen_snapshot_identity()?.as_bytes());
                }
                Carrier::Delta(view) => {
                    hash.update(&[1]);
                    hash.update(view.content_identity()?.as_bytes());
                }
                Carrier::Selected(selection) => {
                    hash.update(&[2]);
                    hash.update(selection.view.content_identity()?.as_bytes());
                    hash.update(&(selection.names.len() as u64).to_le_bytes());
                    for name in selection.names.iter() {
                        name.visit_canonical_bytes_with_memory(
                            |bytes| {
                                hash.update(bytes);
                            },
                            &mut memory,
                        )?;
                    }
                }
            }
            hash.update(&[match source.binding {
                ScopeBinding::Independent => 0,
                ScopeBinding::Shared => 1,
            }]);
            hash.update(&(scopes.len() as u64).to_le_bytes());
            for (original, assigned) in scopes {
                hash.update(&original.ordinal().to_le_bytes());
                hash.update(&assigned.ordinal().to_le_bytes());
            }
            match &source.placement {
                GraphPlacement::Preserve => {
                    hash.update(&[0]);
                }
                GraphPlacement::Default => {
                    hash.update(&[1]);
                }
                GraphPlacement::Selected(None) => {
                    hash.update(&[3]);
                }
                GraphPlacement::Named(name) | GraphPlacement::Selected(Some(name)) => {
                    hash.update(&[if matches!(source.placement, GraphPlacement::Named(_)) {
                        2
                    } else {
                        4
                    }]);
                    name.visit_canonical_bytes_with_memory(
                        |bytes| {
                            hash.update(bytes);
                        },
                        &mut memory,
                    )?;
                }
            }
        }
        Ok(purrdf_hash::hex::Digest32::new(*hash.finalize().as_bytes()))
    }

    /// Compose independently parsed documents, standardizing blanks apart.
    /// # Errors
    /// Refuses invalid graph names, exhausted scope IDs or retention ceilings.
    pub fn new(sources: Vec<Arc<RdfDataset>>, limits: ViewLimits) -> Result<Self, RdfDiagnostic> {
        Self::from_sources(
            sources.into_iter().map(CompositeSource::new).collect(),
            limits,
        )
    }
    /// Compose contributions whose supplied blank scopes already express identity.
    /// # Errors
    /// Refuses invalid graph names or retention ceilings.
    pub fn with_shared_scopes(
        sources: Vec<Arc<RdfDataset>>,
        limits: ViewLimits,
    ) -> Result<Self, RdfDiagnostic> {
        Self::from_shared_sources(
            sources.into_iter().map(CompositeSource::new).collect(),
            limits,
        )
    }
    /// Compose independent documents with explicit graph placement.
    /// # Errors
    /// Refuses invalid graph names, exhausted scope IDs or retention ceilings.
    pub fn from_sources(
        sources: Vec<CompositeSource>,
        limits: ViewLimits,
    ) -> Result<Self, RdfDiagnostic> {
        Self::from_bound_sources(rebind(sources, ScopeBinding::Independent), limits)
    }
    /// Compose source contributions in an explicitly shared blank identity space.
    /// # Errors
    /// Refuses invalid graph names or retention ceilings.
    pub fn from_shared_sources(
        sources: Vec<CompositeSource>,
        limits: ViewLimits,
    ) -> Result<Self, RdfDiagnostic> {
        Self::from_bound_sources(rebind(sources, ScopeBinding::Shared), limits)
    }
    /// Compose sources that each state their own blank scope binding.
    ///
    /// This is the general form the two modal constructors are endpoints of:
    /// [`from_sources`](Self::from_sources) declares every source
    /// [`Independent`](ScopeBinding::Independent) and
    /// [`from_shared_sources`](Self::from_shared_sources) declares every source
    /// [`Shared`](ScopeBinding::Shared), overriding whatever binding the supplied
    /// sources carried. Mixed lists are the point: a delta may co-refer with the
    /// base it branched from while a third contribution stays standardized apart.
    ///
    /// A shared source's supplied scopes are reserved before any standardization
    /// runs, so an independent source is never renamed *onto* a co-referent scope.
    ///
    /// # Errors
    /// Refuses invalid graph names, exhausted scope IDs or retention ceilings.
    pub fn from_bound_sources(
        sources: Vec<CompositeSource>,
        limits: ViewLimits,
    ) -> Result<Self, RdfDiagnostic> {
        // Refuse oversized owners before walking their dictionaries to
        // collect blank scopes. Prefix admission adds the mapping charges.
        let mut retained = ViewStats::default();
        for source in &sources {
            source.retain(&mut retained);
            limits.check(&retained)?;
        }
        let blanks: Vec<BTreeSet<BlankScope>> =
            sources.iter().map(CompositeSource::blank_scopes).collect();
        let mut prefix = Prefix::default();
        for (source, blank) in sources.iter().zip(&blanks) {
            prefix.reserved.extend(reservations(source, blank));
        }
        for (source, blank) in sources.into_iter().zip(blanks) {
            prefix.append(source, blank, limits)?;
        }
        prefix.assemble(limits)
    }

    /// Compose one more source onto this view, aliasing only the new contribution
    /// against the identity space the retained sources already agreed on.
    ///
    /// The result is the view [`from_bound_sources`](Self::from_bound_sources)
    /// would have built from this view's sources followed by `source`: the same
    /// rows, the same canonical identity, the same named graphs and the same
    /// retention.
    ///
    /// ## What appending actually saves
    ///
    /// Not asymptotically more than it can. Appending still aliases `source`
    /// against EVERY retained source, so one append costs
    /// O(retained sources × `source`'s terms) and a chain of N appends stays
    /// quadratic in N — the same number of source pairs a single N-source
    /// composition visits. What appending does not do is re-alias the pairs the
    /// retained sources already settled: rebuilding a k-source view from scratch
    /// costs O(k² × terms) every time, so accumulating BY REBUILD would pay that
    /// again at every step. The saving is that cubic-in-N rebuild cost, not the
    /// quadratic composition cost itself.
    ///
    /// ## What it costs on the counters
    ///
    /// [`ViewWork`] records work actually PERFORMED, so an append chain reports
    /// more of it than one from-scratch build of the same source list: each
    /// append that carries an IRI- or blank-named [`GraphPlacement`] freezes its
    /// own derived graph dictionary, and every one of those freezes is charged.
    /// The counters are monotone non-decreasing across a chain and are never an
    /// RDF identity input; [`stats`](Self::stats)'s retention figures, which are,
    /// match the from-scratch build exactly.
    ///
    /// Appending does not mutate this view; both remain usable and independent.
    ///
    /// # Errors
    /// Refuses invalid graph names, exhausted scope IDs or retention ceilings —
    /// the same refusals, with the same diagnostics, as composing from scratch.
    pub fn extend(
        &self,
        source: CompositeSource,
        limits: ViewLimits,
    ) -> Result<Self, RdfDiagnostic> {
        let blank = source.blank_scopes();
        // Reserving a scope that standardization already handed out would shift
        // every earlier renaming, so the incremental prefix no longer describes
        // the composition being asked for. Recompose instead of answering wrongly.
        if self
            .prefix
            .assigned
            .is_disjoint(&reservations(&source, &blank))
        {
            let mut prefix = self.retained_prefix();
            prefix.append(source, blank, limits)?;
            return prefix.assemble(limits);
        }
        let mut sources = self.sources().to_vec();
        sources.push(source);
        Self::from_bound_sources(sources, limits)
    }

    fn retained_prefix(&self) -> Prefix {
        Prefix {
            sources: self.sources[..self.user_sources].to_vec(),
            scopes: self.scopes[..self.user_sources].to_vec(),
            mappings: self.mappings[..self.user_sources].to_vec(),
            reverse: self.reverse[..self.user_sources].to_vec(),
            reserved: (*self.prefix.reserved).clone(),
            assigned: (*self.prefix.assigned).clone(),
            next: self.prefix.next,
            stats: self.prefix.stats,
            work: self.prefix.work,
            unique_terms: self.prefix.unique_terms,
        }
    }

    /// The retained user sources, including their sidecar owners and placement.
    #[must_use]
    pub fn sources(&self) -> &[CompositeSource] {
        &self.sources[..self.user_sources]
    }
    /// Translate a native source handle into this view's canonical identity.
    #[must_use]
    pub fn source_id(&self, source: usize, id: TermId) -> CompositeViewId {
        self.map_id(source, LocalId::Base(id))
    }
    /// Translate a delta source handle into this view's canonical identity.
    #[must_use]
    pub fn delta_source_id(&self, source: usize, id: DeltaViewId) -> CompositeViewId {
        self.map_id(source, id)
    }
    /// All canonical handles, including caller-supplied graph-name terms.
    pub fn term_ids(&self) -> impl Iterator<Item = CompositeViewId> + '_ {
        self.sources
            .iter()
            .enumerate()
            .flat_map(move |(index, source)| {
                source.term_ids().filter_map(move |id| {
                    let mapped = self.map_id(index, id);
                    (mapped.source as usize == index && mapped.local == id).then_some(mapped)
                })
            })
    }
    /// Resolve an owned value only at a caller-requested materialization boundary.
    #[must_use]
    pub fn term_value(&self, id: CompositeViewId) -> TermValue {
        owned_value(self, id)
    }
    /// Look up a borrowed IRI through the retained dictionaries, returning the
    /// same first-source canonical handle as the owned-value lookup.
    #[must_use]
    pub fn lookup_iri(&self, iri: &str) -> Option<CompositeViewId> {
        self.sources.iter().enumerate().find_map(|(index, source)| {
            source
                .lookup_iri(iri)
                .map(|local| self.map_id(index, local))
        })
    }
    /// Retained dimensions and successful work shared by clones.
    #[must_use]
    pub fn stats(&self) -> ViewStats {
        ViewStats {
            work: self.work.get(),
            ..self.stats
        }
    }
    /// Materialize the complete RDF surface at an explicit ownership boundary.
    /// # Errors
    /// Returns admission errors without publishing a partial dataset.
    pub fn materialize(&self) -> Result<Arc<RdfDataset>, crate::DatasetMaterializationError> {
        // Rebuilt under the configuration the sources agree on, by `union`'s rule.
        let result =
            crate::ir::pack::certify::dataset_from_view_into(self, self.rewrite_builder())?;
        self.work.add(ViewWork {
            copied_terms: result.as_ref().term_count(),
            copied_rows: result.rdf_row_count(),
            freezes: 1,
            materializations: 1,
            copied_text_bytes: result.rdf_text_bytes(),
            ..Default::default()
        });
        Ok(result)
    }
    /// The frozen datasets whose configuration this view's user sources were built
    /// under: a native source itself, a delta's base, and a selection's retained
    /// composite's own, in source order.
    fn configured_datasets<'a>(&'a self, out: &mut Vec<&'a RdfDataset>) {
        for source in &self.sources[..self.user_sources] {
            match &source.carrier {
                Carrier::Native(dataset) => out.push(dataset),
                Carrier::Delta(view) => out.push(view.base()),
                Carrier::Selected(selection) => selection.view.configured_datasets(out),
            }
        }
    }
    fn map_id(&self, source: usize, local: LocalId) -> CompositeViewId {
        if source == 0 {
            CompositeViewId { source: 0, local }
        } else {
            self.mappings[source][&local]
        }
    }
    fn local_id(&self, source: usize, id: CompositeViewId) -> Option<LocalId> {
        if source == 0 {
            (id.source == 0).then_some(id.local)
        } else {
            self.reverse[source].get(&id).copied()
        }
    }
    fn map_row(&self, index: usize, q: QuadIds<LocalId>) -> QuadIds<CompositeViewId> {
        let mut q = q.map_ids(|id| self.map_id(index, id));
        match self.placement[index] {
            SourceGraph::Preserve => {}
            SourceGraph::Replace(graph) => q.g = graph,
            SourceGraph::Selected(_) => q.g = None,
        }
        q
    }
    fn pattern(
        &self,
        index: usize,
        s: Option<CompositeViewId>,
        p: Option<CompositeViewId>,
        o: Option<CompositeViewId>,
        g: GraphMatch<CompositeViewId>,
    ) -> Option<Pattern<LocalId>> {
        let local = |value| match value {
            Some(id) => self.local_id(index, id).map(Some),
            None => Some(None),
        };
        let graph = match self.placement[index] {
            SourceGraph::Replace(placed) => {
                if g.matches(placed) {
                    GraphMatch::Any
                } else {
                    return None;
                }
            }
            SourceGraph::Selected(selected) => {
                if !g.matches(None) {
                    return None;
                }
                selected?
            }
            SourceGraph::Preserve => match g {
                GraphMatch::Any => GraphMatch::Any,
                GraphMatch::Default => GraphMatch::Default,
                GraphMatch::Named(id) => GraphMatch::Named(self.local_id(index, id)?),
            },
        };
        Some((local(s)?, local(p)?, local(o)?, graph))
    }
    fn contains(&self, index: usize, table: Table, q: QuadIds<CompositeViewId>) -> bool {
        self.pattern(
            index,
            Some(q.s),
            Some(q.p),
            Some(q.o),
            q.g.map_or(GraphMatch::Default, GraphMatch::Named),
        )
        .is_some_and(|(s, p, o, g)| {
            self.sources[index]
                .probe(
                    table,
                    physical_plan([true, true, true, !matches!(g, GraphMatch::Any)]),
                    (s, p, o, g),
                )
                .next()
                .is_some()
        })
    }
    /// Query with a plan prepared for these bound axes and graph constraint.
    ///
    /// The plan is copied into the cursor, which borrows only this view. Results
    /// and iteration order match [`DatasetView::quads_for_pattern`].
    pub fn quads_for_pattern_with_plan(
        &self,
        plan: &QuadProbePlan,
        s: Option<CompositeViewId>,
        p: Option<CompositeViewId>,
        o: Option<CompositeViewId>,
        g: GraphMatch<CompositeViewId>,
    ) -> impl Iterator<Item = QuadIds<CompositeViewId>> + '_ + use<'_> {
        self.probe(Table::Ordinary, *plan, (s, p, o, g))
    }

    fn probe(
        &self,
        table: Table,
        plan: QuadProbePlan,
        (s, p, o, g): Pattern<CompositeViewId>,
    ) -> impl Iterator<Item = QuadIds<CompositeViewId>> + '_ {
        // Sources are walked forward only, so the cursor keeps ONE source's
        // rows live at a time rather than `flat_map`'s front and back pair.
        forward_flat_map(
            self.sources[..self.user_sources].iter().enumerate(),
            move |(index, source)| {
                // Placement removes the logical graph constraint from the physical
                // pattern. A graph-bound prefix would be invalid for that source;
                // retain the caller's plan everywhere the bound axes stay intact.
                let source_plan = if matches!(self.placement[index], SourceGraph::Selected(_)) {
                    physical_plan([s.is_some(), p.is_some(), o.is_some(), true])
                } else if matches!(self.placement[index], SourceGraph::Replace(_))
                    && !matches!(g, GraphMatch::Any)
                {
                    physical_plan([s.is_some(), p.is_some(), o.is_some(), false])
                } else {
                    plan
                };
                // One source's cursor, or none: a source the pattern cannot name
                // contributes an empty arm rather than a `flat_map`, which would
                // reserve room for two copies of the source cursor.
                optional(
                    self.pattern(index, s, p, o, g)
                        .map(|pattern| source.probe(table, source_plan, pattern)),
                )
                .filter(move |q| {
                    !matches!(self.placement[index], SourceGraph::Replace(_))
                        || source
                            .probe(
                                table,
                                physical_plan([true, true, true, false]),
                                (Some(q.s), Some(q.p), Some(q.o), GraphMatch::Any),
                            )
                            .next()
                            .is_some_and(|first| first == *q)
                })
                .map(move |q| self.map_row(index, q))
                .filter(move |q| !(0..index).any(|earlier| self.contains(earlier, table, *q)))
            },
        )
    }
    /// The handle source `index` holds for `value`, or `None`.
    ///
    /// A triple term's components are looked up over [`TermValue::try_fold`]'s work
    /// list — subject, predicate, object, each fully before the next, and the lookup
    /// ends at the first component the source lacks — then the triple is looked up by
    /// those handles.
    fn lookup_value(&self, index: usize, value: &TermValue) -> Option<LocalId> {
        let source = &self.sources[index];
        value
            .try_fold(
                |leaf| {
                    match leaf {
                        TermValue::Iri(iri) => source.lookup_iri(iri),
                        TermValue::Blank { label, scope } => self.scopes[index]
                            .iter()
                            .find_map(|(original, mapped)| (*mapped == *scope).then_some(*original))
                            .and_then(|scope| source.lookup_blank(label, scope)),
                        TermValue::Literal {
                            lexical_form,
                            datatype,
                            language,
                            direction,
                        } => source.lookup_literal(
                            lexical_form,
                            datatype,
                            language.as_deref(),
                            *direction,
                        ),
                        TermValue::Triple { .. } => {
                            unreachable!("a triple term is assembled from its components")
                        }
                    }
                    .ok_or(())
                },
                |s, p, o| source.lookup_triple(s, p, o).ok_or(()),
            )
            .ok()
    }
}

type AliasMap = FastMap<LocalId, CompositeViewId>;
type ReverseMap = FastMap<CompositeViewId, LocalId>;

/// Per-source retained bookkeeping: the source handle, both alias maps, the scope
/// map, the resolved placement and the derived graph handle.
fn source_bookkeeping_bytes() -> usize {
    size_of::<CompositeSource>()
        + 2 * size_of::<AliasMap>()
        + size_of::<BTreeMap<BlankScope, BlankScope>>()
        + size_of::<SourceGraph>()
        + size_of::<Option<TermId>>()
}

/// Two retained alias maps plus one temporary recursive lookup map, each charged
/// at four times its payload for hash-table slack.
fn alias_term_bytes() -> usize {
    4 * (2 * size_of::<(LocalId, CompositeViewId)>() + size_of::<(LocalId, Option<LocalId>)>())
}

fn rebind(sources: Vec<CompositeSource>, binding: ScopeBinding) -> Vec<CompositeSource> {
    sources
        .into_iter()
        .map(|source| source.with_scope_binding(binding))
        .collect()
}

/// The scopes one source forbids standardization from handing out: a caller-supplied
/// blank graph name keeps its own scope, and a co-referent source keeps all of them.
fn reservations(source: &CompositeSource, blank: &BTreeSet<BlankScope>) -> BTreeSet<BlankScope> {
    let mut reserved = BTreeSet::new();
    if let GraphPlacement::Named(TermValue::Blank { scope, .. }) = &source.placement {
        reserved.insert(*scope);
    }
    if matches!(source.binding, ScopeBinding::Shared) {
        reserved.extend(blank.iter().copied());
    }
    reserved
}

/// The user-source half of a composition, in the order the sources were supplied.
/// Composing from scratch appends every source to an empty prefix; extending an
/// existing view appends one source to the prefix that view retained.
#[derive(Debug, Default)]
struct Prefix {
    sources: Vec<CompositeSource>,
    scopes: Vec<BTreeMap<BlankScope, BlankScope>>,
    mappings: Vec<Arc<AliasMap>>,
    reverse: Vec<Arc<ReverseMap>>,
    reserved: BTreeSet<BlankScope>,
    assigned: BTreeSet<BlankScope>,
    next: u32,
    stats: ViewStats,
    work: ViewWork,
    unique_terms: usize,
}

impl Prefix {
    fn append(
        &mut self,
        mut source: CompositeSource,
        blank: BTreeSet<BlankScope>,
        limits: ViewLimits,
    ) -> Result<(), RdfDiagnostic> {
        let index = self.sources.len();
        source.retain(&mut self.stats);
        let graph_bytes = match &source.placement {
            GraphPlacement::Selected(Some(name)) => graph_name_bytes(name),
            GraphPlacement::Named(TermValue::Iri(iri)) => iri.len(),
            GraphPlacement::Named(TermValue::Blank { label, .. }) => label.len(),
            _ => 0,
        };
        self.stats.auxiliary_bytes = self
            .stats
            .auxiliary_bytes
            .saturating_add(graph_bytes)
            .saturating_add(source_bookkeeping_bytes());
        if index > 0 {
            // The first source uses identity translation and owns no alias map.
            self.stats.auxiliary_bytes = self
                .stats
                .auxiliary_bytes
                .saturating_add(source.term_count().saturating_mul(alias_term_bytes()));
        }
        limits.check(&self.stats)?;

        self.reserved.extend(reservations(&source, &blank));
        let shared = matches!(source.binding, ScopeBinding::Shared);
        let mut mapping = BTreeMap::new();
        for scope in blank {
            let mapped = if shared {
                scope
            } else {
                while self.reserved.contains(&BlankScope(self.next)) {
                    self.next = self.next.checked_add(1).ok_or_else(|| {
                        RdfDiagnostic::error(
                            "view-blank-scope",
                            "composite blank scope space exhausted",
                        )
                    })?;
                }
                let mapped = BlankScope(self.next);
                self.reserved.insert(mapped);
                self.assigned.insert(mapped);
                mapped
            };
            mapping.insert(scope, mapped);
        }
        self.stats.auxiliary_bytes = self.stats.auxiliary_bytes.saturating_add(
            mapping
                .len()
                .saturating_mul(8 * size_of::<(BlankScope, BlankScope)>()),
        );
        limits.check(&self.stats)?;
        self.work.copied_index_bytes += mapping.len() * size_of::<(BlankScope, BlankScope)>();

        let work = source.rebind_literals(&mapping);
        self.stats.auxiliary_bytes = self
            .stats
            .auxiliary_bytes
            .saturating_add(work.copied_text_bytes)
            .saturating_add(work.copied_index_bytes.saturating_mul(4));
        limits.check(&self.stats)?;
        self.work.copied_terms += work.copied_terms;
        self.work.copied_text_bytes += work.copied_text_bytes;
        self.work.copied_index_bytes += work.copied_index_bytes;

        self.sources.push(source);
        self.scopes.push(mapping);
        self.unique_terms += alias_last(
            &self.sources,
            &self.scopes,
            &mut self.mappings,
            &mut self.reverse,
            &mut self.work,
        )?;
        Ok(())
    }

    fn assemble(self, limits: ViewLimits) -> Result<CompositeDatasetView, RdfDiagnostic> {
        let Self {
            mut sources,
            mut scopes,
            mut mappings,
            mut reverse,
            reserved,
            assigned,
            next,
            stats: base_stats,
            work: base_work,
            unique_terms: base_unique_terms,
        } = self;
        let user_sources = sources.len();
        let mut graph_builder = RdfDatasetBuilder::new();
        let mut graph_ids = Vec::with_capacity(user_sources);
        let mut graph_count = 0_usize;
        for source in &sources {
            let id = match &source.placement {
                GraphPlacement::Named(TermValue::Iri(iri)) => Some(graph_builder.intern_iri(iri)?),
                GraphPlacement::Named(TermValue::Blank { label, scope }) => {
                    Some(graph_builder.intern_blank(label, *scope)?)
                }
                GraphPlacement::Named(_) => {
                    return Err(RdfDiagnostic::error(
                        "view-graph-name",
                        "view graph placement requires an IRI or blank node",
                    ));
                }
                _ => None,
            };
            if let Some(id) = id {
                graph_builder.declare_named_graph(id)?;
                graph_count += 1;
            }
            graph_ids.push(id);
        }
        let mut stats = base_stats;
        let mut work = base_work;
        let mut unique_terms = base_unique_terms;
        if graph_count > 0 {
            let graphs = graph_builder.freeze()?;
            stats.retain(&graphs);
            stats.auxiliary_bytes = stats
                .auxiliary_bytes
                .saturating_add(
                    graphs
                        .as_ref()
                        .term_count()
                        .saturating_mul(alias_term_bytes()),
                )
                .saturating_add(size_of::<CompositeSource>());
            limits.check(&stats)?;
            // Charge the dictionary's own freeze and copied terms into the SAME
            // running total the prefix carries forward, so an append chain reports
            // the freeze each append actually paid for rather than the last one's
            // alone. Charging it here rather than onto the finished view is the
            // whole of that fix: the counters are identical for a single
            // from-scratch construction, which adds this once either way.
            work.copied_terms += graphs.as_ref().term_count();
            work.copied_text_bytes += graphs.rdf_text_bytes();
            work.freezes += 1;
            // The derived dictionary owns the caller's own graph names, so its
            // scopes are the supplied ones verbatim — already reserved above.
            let dictionary = CompositeSource::new(graphs).with_scope_binding(ScopeBinding::Shared);
            let mapping: BTreeMap<_, _> = dictionary
                .blank_scopes()
                .into_iter()
                .map(|scope| (scope, scope))
                .collect();
            stats.auxiliary_bytes = stats.auxiliary_bytes.saturating_add(
                mapping
                    .len()
                    .saturating_mul(8 * size_of::<(BlankScope, BlankScope)>()),
            );
            limits.check(&stats)?;
            work.copied_index_bytes += mapping.len() * size_of::<(BlankScope, BlankScope)>();
            sources.push(dictionary);
            scopes.push(mapping);
            unique_terms += alias_last(&sources, &scopes, &mut mappings, &mut reverse, &mut work)?;
        }
        let mut view = CompositeDatasetView {
            snapshot_identity: Arc::default(),
            sources: sources.into(),
            mappings: mappings.into(),
            reverse: reverse.into(),
            scopes: scopes.into(),
            placement: vec![SourceGraph::Preserve; user_sources + usize::from(graph_count > 0)]
                .into(),
            prefix: PrefixState {
                reserved: Arc::new(reserved),
                assigned: Arc::new(assigned),
                next,
                stats: base_stats,
                // The FULL accumulated work, dictionary included — see `PrefixState`.
                work,
                unique_terms: base_unique_terms,
            },
            user_sources,
            unique_terms,
            stats,
            work: Arc::default(),
        };
        let mut placement = Vec::with_capacity(view.sources.len());
        for (index, source) in view.sources.iter().enumerate() {
            placement.push(match &source.placement {
                GraphPlacement::Preserve => SourceGraph::Preserve,
                GraphPlacement::Default => SourceGraph::Replace(None),
                GraphPlacement::Selected(name) => SourceGraph::Selected(match name {
                    None => Some(GraphMatch::Default),
                    Some(TermValue::Iri(iri)) => source.lookup_iri(iri).map(GraphMatch::Named),
                    Some(TermValue::Blank { label, scope }) => {
                        source.lookup_blank(label, *scope).map(GraphMatch::Named)
                    }
                    Some(_) => {
                        return Err(RdfDiagnostic::error(
                            "view-graph-name",
                            "graph selection requires an IRI or blank node",
                        ));
                    }
                }),
                GraphPlacement::Named(_) => SourceGraph::Replace(Some(view.map_id(
                    user_sources,
                    LocalId::Base(graph_ids[index].expect("named placement has a graph ID")),
                ))),
            });
        }
        view.placement = placement.into();
        // One charge, and it already includes the derived dictionary's freeze.
        view.work.add(work);
        Ok(view)
    }
}

/// Alias the last pushed source against every source composed before it, and
/// report how many of its terms stay canonical in their own right.
fn alias_last(
    sources: &[CompositeSource],
    scopes: &[BTreeMap<BlankScope, BlankScope>],
    mappings: &mut Vec<Arc<AliasMap>>,
    reverse: &mut Vec<Arc<ReverseMap>>,
    work: &mut ViewWork,
) -> Result<usize, RdfDiagnostic> {
    let index = sources.len() - 1;
    let source = &sources[index];
    let source_index = u32::try_from(index)
        .map_err(|_| RdfDiagnostic::error("view-source-count", "source count exceeds u32"))?;
    let mut mapping: AliasMap = if index == 0 {
        AliasMap::default()
    } else {
        source
            .term_ids()
            .map(|local| {
                (
                    local,
                    CompositeViewId {
                        source: source_index,
                        local,
                    },
                )
            })
            .collect()
    };
    for previous in 0..index {
        // One memo at a time bounds transient storage by this contribution,
        // independent of the number or size of earlier dictionaries.
        let mut memo = FastMap::default();
        for id in source.term_ids() {
            if mapping[&id].source != source_index {
                continue;
            }
            if let Some(found) = lookup_source_term(
                source,
                &sources[previous],
                id,
                |scope| {
                    let mapped = scopes[index][&scope];
                    scopes[previous]
                        .iter()
                        .find_map(|(old, new)| (*new == mapped).then_some(*old))
                },
                &mut memo,
            ) {
                let canonical = if previous == 0 {
                    CompositeViewId {
                        source: 0,
                        local: found,
                    }
                } else {
                    mappings[previous][&found]
                };
                mapping.insert(id, canonical);
            }
        }
    }
    let back: ReverseMap = mapping
        .iter()
        .map(|(&local, &canonical)| (canonical, local))
        .collect();
    work.copied_index_bytes += mapping.len() * 2 * size_of::<(LocalId, CompositeViewId)>();
    // The first source translates by identity and owns no map, so every one of its
    // terms is canonical; later sources keep the ones no earlier source answered for.
    let canonical = if index == 0 {
        source.term_ids().count()
    } else {
        mapping
            .values()
            .filter(|id| id.source == source_index)
            .count()
    };
    mappings.push(Arc::new(mapping));
    reverse.push(Arc::new(back));
    Ok(canonical)
}

/// The identity binds every source's identity, its scope binding and blank-scope
/// mapping, and its graph placement; it is sealed on the first request.
impl crate::ContentIdentified for CompositeDatasetView {
    type IdentityError = RdfDiagnostic;

    fn content_identity(&self) -> Result<purrdf_hash::hex::Digest32, RdfDiagnostic> {
        crate::dataset_view::sealed_identity(&self.snapshot_identity, || {
            self.seal_content_identity()
        })
    }
}

impl DatasetView for CompositeDatasetView {
    fn with_cursor_reads<U: crate::CursorReads<Self>>(user: U) -> Option<U::Output> {
        Some(user.with_cursor())
    }

    fn rewrite_builder(&self) -> RdfDatasetBuilder {
        let mut configured = Vec::new();
        self.configured_datasets(&mut configured);
        RdfDataset::agreed_builder(&configured)
    }
    fn retained_view_stats(&self) -> Option<ViewStats> {
        Some(self.stats())
    }
    type Id = CompositeViewId;
    type ReadError = Infallible;
    type TermGuard<'a>
        = TermRef<'a, Self::Id>
    where
        Self: 'a;
    type ProbePlan = QuadProbePlan;

    fn reserve_owned_workspace(
        &self,
        _: u64,
    ) -> Option<Result<crate::OwnedWorkspaceReservation<Self::ReadError>, Self::ReadError>> {
        Some(Ok(crate::NoopReservation::owned()))
    }
    /// The widest bound any retained source vouches for.
    fn triple_term_nesting_bound(&self) -> Option<usize> {
        crate::dataset_view::widest_nesting_bound(
            self.sources
                .iter()
                .map(|source| source.carrier.nesting_bound()),
        )
    }
    fn quads(&self) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        self.quads_for_pattern(None, None, None, GraphMatch::Any)
    }
    fn resolve(&self, id: Self::Id) -> Result<Self::TermGuard<'_>, Self::ReadError> {
        Ok({
            let index = id.source as usize;
            self.sources[index].resolve(id.local).map_ids_scoped(
                |local| self.map_id(index, local),
                |scope| self.scopes[index][&scope],
            )
        })
    }
    fn find_iri<E: From<purrdf_lex::allocation::StorageError>>(
        &self,
        iri: &str,
        _read_error: impl FnOnce(Self::ReadError) -> E,
    ) -> Result<Option<Self::Id>, E> {
        Ok(self.lookup_iri(iri))
    }

    fn term_id_by_value(&self, value: &TermValue) -> Result<Option<Self::Id>, Self::ReadError> {
        if let TermValue::Iri(iri) = value {
            return Ok(self.lookup_iri(iri));
        }
        Ok({
            (0..self.sources.len()).find_map(|index| {
                self.lookup_value(index, value)
                    .map(|local| self.map_id(index, local))
            })
        })
    }
    fn capabilities(&self) -> RdfStoreCapabilities {
        self.sources
            .iter()
            .fold(RdfStoreCapabilities::default(), |caps, source| {
                caps.union(match &source.carrier {
                    Carrier::Native(ds) => ds.capabilities(),
                    Carrier::Delta(ds) => ds.capabilities(),
                    // The SELECTED subset's own claim, not the retained view's.
                    Carrier::Selected(selection) => selection.capabilities,
                })
            })
    }
    fn term_count(&self) -> u64 {
        u64::try_from(self.unique_terms).expect("bounded local count fits u64")
    }
    fn probe_plan(&self, s: bool, p: bool, o: bool, g: GraphMatch<Self::Id>) -> Self::ProbePlan {
        physical_plan([s, p, o, !matches!(g, GraphMatch::Any)])
    }
    /// A lookup is answered by an index or prunes storage units.
    fn lookup_reads_every_quad(&self) -> bool {
        false
    }

    fn quads_for_pattern(
        &self,
        s: Option<Self::Id>,
        p: Option<Self::Id>,
        o: Option<Self::Id>,
        g: GraphMatch<Self::Id>,
    ) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        let plan = self.probe_plan(s.is_some(), p.is_some(), o.is_some(), g);
        self.probe(Table::Ordinary, plan, (s, p, o, g))
    }
    fn quads_for_pattern_with_plan(
        &self,
        plan: &Self::ProbePlan,
        s: Option<Self::Id>,
        p: Option<Self::Id>,
        o: Option<Self::Id>,
        g: GraphMatch<Self::Id>,
    ) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        Self::quads_for_pattern_with_plan(self, plan, s, p, o, g)
    }
    fn cardinality_estimate(
        &self,
        s: Option<Self::Id>,
        p: Option<Self::Id>,
        o: Option<Self::Id>,
        g: GraphMatch<Self::Id>,
    ) -> u64 {
        self.sources[..self.user_sources].iter().enumerate().fold(
            0_u64,
            |total, (index, source)| {
                total.saturating_add(
                    self.pattern(index, s, p, o, g)
                        .map_or(0, |(s, p, o, g)| source.estimate(s, p, o, g)),
                )
            },
        )
    }
    fn stats_fingerprint(&self) -> u64 {
        (self.stats.retained_rows as u64).rotate_left(32) ^ self.unique_terms as u64
    }
    fn reifier_quads(&self) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        self.probe(
            Table::Reifier,
            physical_plan([false, false, false, false]),
            (None, None, None, GraphMatch::Any),
        )
    }
    fn reifier_quads_of(&self, s: Self::Id) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        self.probe(
            Table::Reifier,
            physical_plan([true, false, false, false]),
            (Some(s), None, None, GraphMatch::Any),
        )
    }
    fn annotation_quads(&self) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        self.probe(
            Table::Annotation,
            physical_plan([false, false, false, false]),
            (None, None, None, GraphMatch::Any),
        )
    }
    fn annotations_of_with_graph(
        &self,
        s: Self::Id,
    ) -> impl Iterator<Item = (Self::Id, Self::Id, Option<Self::Id>)> + '_ {
        self.probe(
            Table::Annotation,
            physical_plan([true, false, false, false]),
            (Some(s), None, None, GraphMatch::Any),
        )
        .map(|q| (q.p, q.o, q.g))
    }
    /// Narrows to sources whose own handle space can name `g` before any of them is
    /// touched, then applies each survivor's own graph seam through `metadata_rows` —
    /// see [`DatasetView::reifier_quads_in_graph`] for the trait contract this
    /// satisfies. The trait default would probe every source's whole reifier table.
    fn reifier_quads_in_graph(
        &self,
        g: GraphMatch<Self::Id>,
    ) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        // The composition is per source and per row, so it composes with the graph
        // seam rather than erasing it: this is `reifier_quads` with the graph axis
        // BOUND instead of `Any`, which is exactly how `quads` and
        // `quads_for_pattern` already relate. The same `probe` performs the same
        // per-source placement rewrite and the same earlier-source deduplication, in
        // the same source order, so the result is the unkeyed stream filtered by `g`.
        // What the bound axis adds is narrowing at two depths: a source whose handle
        // space cannot name `g` is dropped by `pattern` before it is touched, and the
        // survivors reach their carrier's own graph seam through `metadata_rows`.
        // Taking the trait default here would scan every source's whole side table.
        self.probe(
            Table::Reifier,
            physical_plan([false, false, false, !matches!(g, GraphMatch::Any)]),
            (None, None, None, g),
        )
    }
    /// See [`reifier_quads_in_graph`](DatasetView::reifier_quads_in_graph) above: the
    /// same per-source narrowing, over the ANNOTATION stream.
    fn annotation_quads_in_graph(
        &self,
        g: GraphMatch<Self::Id>,
    ) -> impl Iterator<Item = QuadIds<Self::Id>> + '_ {
        // See `reifier_quads_in_graph` above: the same narrowing over the ANNOTATION
        // stream.
        self.probe(
            Table::Annotation,
            physical_plan([false, false, false, !matches!(g, GraphMatch::Any)]),
            (None, None, None, g),
        )
    }
    fn named_graphs(&self) -> impl Iterator<Item = Self::Id> + '_ {
        self.sources[..self.user_sources]
            .iter()
            .enumerate()
            .flat_map(|(index, source)| {
                source
                    .graphs()
                    .filter_map(move |id| match self.placement[index] {
                        SourceGraph::Preserve => Some(self.map_id(index, id)),
                        SourceGraph::Replace(graph) => graph,
                        SourceGraph::Selected(_) => None,
                    })
                    .chain(self.placement[index].named())
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
    }
    /// Membership in [`named_graphs`](DatasetView::named_graphs), source by source:
    /// a replacing placement names its one graph (or none, for the default graph),
    /// and a preserving source is asked about its own local id for `graph`.
    fn has_named_graph(&self, graph: Self::Id) -> bool {
        self.sources[..self.user_sources]
            .iter()
            .enumerate()
            .any(|(index, source)| match self.placement[index] {
                SourceGraph::Preserve => self
                    .local_id(index, graph)
                    .is_some_and(|local| source.has_graph(local)),
                SourceGraph::Replace(placed) => placed == Some(graph),
                SourceGraph::Selected(_) => false,
            })
    }
}

/// A composite faults nowhere a frozen source would not: it retains its sources,
/// reads through their resident indexes and mints no request of its own, so every
/// checkpoint is [`Ready`](crate::ViewOperationStatus::Ready) — the same standing
/// [`RdfDataset`] reports, preserved through composition rather than lost at it.
impl crate::FallibleDatasetView for CompositeDatasetView {
    type Error = Infallible;
    type Evidence = ();

    #[inline]
    fn operation_status(&self) -> crate::ViewOperationStatus<Self::Error, Self::Evidence> {
        crate::ViewOperationStatus::Ready { evidence: () }
    }
}

#[derive(Clone, Copy)]
enum Table {
    Ordinary,
    Reifier,
    Annotation,
}
/// One active statement-table cursor over any borrowed dataset view, built
/// without allocating. Carrier adapters retain their own graph/identity
/// translations.
fn metadata_probe<D: CursorDatasetView>(
    source: &D,
    table: Table,
    subject: Option<D::Id>,
    graph: GraphMatch<D::Id>,
) -> impl Iterator<Item = QuadIds<D::Id>> + Send + '_ {
    match (table, subject) {
        (Table::Ordinary, _) => Cursor::Empty,
        (Table::Reifier, Some(subject)) => Cursor::First(source.cursor_reifier_quads_of(subject)),
        (Table::Reifier, None) => Cursor::Second(source.cursor_reifier_quads_in_graph(graph)),
        (Table::Annotation, Some(subject)) => Cursor::Third(
            source
                .cursor_annotations_of_with_graph(subject)
                .map(move |(p, o, g)| QuadIds {
                    s: subject,
                    p,
                    o,
                    g,
                }),
        ),
        (Table::Annotation, None) => {
            Cursor::Fourth(source.cursor_annotation_quads_for_pattern(None, None, graph))
        }
    }
}

fn matches_pattern<I: Copy + Eq>(
    q: QuadIds<I>,
    s: Option<I>,
    p: Option<I>,
    o: Option<I>,
    g: GraphMatch<I>,
) -> bool {
    s.is_none_or(|id| id == q.s)
        && p.is_none_or(|id| id == q.p)
        && o.is_none_or(|id| id == q.o)
        && g.matches(q.g)
}
fn local_native_pattern(
    s: Option<LocalId>,
    p: Option<LocalId>,
    o: Option<LocalId>,
    g: GraphMatch<LocalId>,
) -> Option<Pattern<TermId>> {
    let local = |id| match id {
        None => Some(None),
        Some(LocalId::Base(id)) => Some(Some(id)),
        Some(LocalId::Delta(_)) => None,
    };
    Some((local(s)?, local(p)?, local(o)?, local_native_graph(g)?))
}
/// One graph constraint translated into a native carrier's own handle space, or
/// `None` when that carrier can hold no row in it.
///
/// `None` is a proof of emptiness, not an error: every row a native carrier yields
/// carries a graph slot drawn from its own dictionary, spelled `LocalId::Base`, so a
/// delta-only handle names a graph it can never have written. A caller may therefore
/// skip the carrier whole instead of scanning it.
fn local_native_graph(g: GraphMatch<LocalId>) -> Option<GraphMatch<TermId>> {
    match g {
        GraphMatch::Any => Some(GraphMatch::Any),
        GraphMatch::Default => Some(GraphMatch::Default),
        GraphMatch::Named(LocalId::Base(id)) => Some(GraphMatch::Named(id)),
        GraphMatch::Named(LocalId::Delta(_)) => None,
    }
}
/// The handle `target` holds for `source`'s term `id`, or `None`, memoised in
/// `memo` by the source handle.
///
/// The walk runs over a work list rather than the call stack. A term is entered by
/// first consulting `memo`; a triple term's subject, predicate and object are each
/// looked up fully, in that order — every one of them, whether or not an earlier one
/// was found — and the triple is looked up by their handles once all three answers
/// exist. Every term's answer is recorded in `memo` as soon as it is known.
fn lookup_source_term(
    source: &CompositeSource,
    target: &CompositeSource,
    id: LocalId,
    scope: impl Fn(BlankScope) -> Option<BlankScope> + Copy,
    memo: &mut FastMap<LocalId, Option<LocalId>>,
) -> Option<LocalId> {
    enum Step {
        /// Look this source term up, unless `memo` already answers for it.
        Enter(LocalId),
        /// Look this source triple term up by its three components' answers.
        Assemble(LocalId),
    }
    use std::collections::hash_map::Entry;

    // Start with the root alone. Only a triple has pending children or needs
    // storage for partial answers. Scalar misses use the entry probe once.
    let mut steps = Vec::new();
    let mut answers = Vec::new();
    let mut step = Step::Enter(id);
    loop {
        let found = match step {
            Step::Enter(id) => match memo.entry(id) {
                Entry::Occupied(entry) => *entry.get(),
                Entry::Vacant(entry) => {
                    let found = match source.resolve(id) {
                        TermRef::Iri(iri) => target.lookup_iri(iri),
                        TermRef::Blank { label, scope: old } => {
                            scope(old).and_then(|scope| target.lookup_blank(label, scope))
                        }
                        TermRef::Literal {
                            lexical,
                            datatype,
                            language,
                            direction,
                        } => {
                            let TermRef::Iri(datatype) = source.resolve(datatype) else {
                                unreachable!("native literal datatype is IRI")
                            };
                            target.lookup_literal(lexical, datatype, language, direction)
                        }
                        TermRef::Triple { s, p, o } => {
                            steps.extend([Step::Assemble(id), Step::Enter(o), Step::Enter(p)]);
                            step = Step::Enter(s);
                            continue;
                        }
                    };
                    *entry.insert(found)
                }
            },
            Step::Assemble(id) => {
                let o = answers.pop().expect("a triple term's object is looked up");
                let p = answers
                    .pop()
                    .expect("a triple term's predicate is looked up");
                let s = answers.pop().expect("a triple term's subject is looked up");
                let found = match (s, p, o) {
                    (Some(s), Some(p), Some(o)) => target.lookup_triple(s, p, o),
                    _ => None,
                };
                memo.insert(id, found);
                found
            }
        };
        let Some(next) = steps.pop() else {
            return found;
        };
        answers.push(found);
        step = next;
    }
}
/// The dataset-independent value of the term `id` names in `view`, for an id `view`
/// itself minted: [`DatasetView::term_value`], which cannot refuse such an id.
///
/// # Panics
///
/// On an id `view` did not mint.
pub(crate) fn owned_value<D: DatasetView<ReadError = Infallible>>(
    view: &D,
    id: D::Id,
) -> TermValue {
    view.term_value(id)
        .expect("an id the view minted resolves to a value")
}
