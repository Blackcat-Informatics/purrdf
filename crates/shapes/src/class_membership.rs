// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Validation-scoped asserted-subclass class membership.
//!
//! [`ClassMembershipView`] exposes the SHACL instance relation as a read-only
//! [`DatasetView`]. The effective relation is the asserted default-graph
//! `rdf:type` set plus unique virtual `(subject, rdf:type, superclass)` rows
//! reachable through one or more asserted default-graph `rdfs:subClassOf`
//! edges. No subclass row or other RDFS/OWL consequence is virtualized.
//!
//! A view may also carry a SUPPLEMENT of `rdfs:subClassOf` edges that are not
//! triples of the data graph: the shapes graph's, when the caller sets
//! `subClassOfInShapesGraph` (SHACL 1.2 Core §6.3: the parameter "should alter the
//! definition of SHACL Type so that the rdfs:subClassOf triples are queried from the
//! shapes graph in addition to the data graph"). The supplement joins the edge set
//! memberships are derived from and nothing else: it adds no row a pattern over
//! `rdfs:subClassOf` can match, so every constraint that reads the data graph sees
//! exactly the data graph.

use crate::data_view::{DataIdentityError, ShaclDatasetView, ShaclRead};
use purrdf_core::ContentIdentified as _;
use std::hash::Hasher as _;
use std::sync::{Arc, OnceLock};

use ::purrdf_rdf::ir::QuadProbePlan;
use ::purrdf_rdf::{
    DatasetView, FastMap, FastSet, GraphMatch, QuadIds, RdfDataset, RdfStoreCapabilities, SmallVec,
    TermId, TermValue,
};

use crate::model::{rdf, rdfs};

#[cfg(test)]
thread_local! {
    static THREAD_INDEX_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// One asserted type row, sorted by `(class, subject)` while the compact index
/// is built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct TypeRow {
    class: TermId,
    subject: TermId,
}

/// The compact ranges owned by one exact asserted type.
#[derive(Debug)]
struct TypedClass {
    class: TermId,
    subject_start: usize,
    subject_end: usize,
    ancestor_start: usize,
    ancestor_end: usize,
}

/// Exact asserted types whose subjects derive one superclass membership.
#[derive(Debug)]
struct SuperclassSources {
    class: TermId,
    source_start: usize,
    source_end: usize,
}

/// Frozen compact state shared by every probe over one dataset.
#[derive(Debug)]
struct ClassMembershipIndex {
    typed_classes: Box<[TypedClass]>,
    subjects: Box<[TermId]>,
    ancestors: Box<[TermId]>,
    superclasses: Box<[SuperclassSources]>,
    source_classes: Box<[u32]>,
    virtual_upper_bound: usize,
    fingerprint: u64,
}

impl ClassMembershipIndex {
    fn typed_class(&self, class: TermId) -> Option<(usize, &TypedClass)> {
        self.typed_classes
            .binary_search_by_key(&class, |entry| entry.class)
            .ok()
            .map(|index| (index, &self.typed_classes[index]))
    }

    fn subjects(&self, class: &TypedClass) -> &[TermId] {
        &self.subjects[class.subject_start..class.subject_end]
    }

    fn ancestors(&self, class: &TypedClass) -> &[TermId] {
        &self.ancestors[class.ancestor_start..class.ancestor_end]
    }

    fn proper_ancestors(&self, class: TermId) -> &[TermId] {
        self.typed_class(class)
            .map_or(&[], |(_, entry)| self.ancestors(entry))
    }

    fn direct_subjects(&self, class: TermId) -> &[TermId] {
        self.typed_class(class)
            .map_or(&[], |(_, entry)| self.subjects(entry))
    }

    fn source_class_indexes(&self, superclass: TermId) -> &[u32] {
        let Ok(index) = self
            .superclasses
            .binary_search_by_key(&superclass, |entry| entry.class)
        else {
            return &[];
        };
        let entry = &self.superclasses[index];
        &self.source_classes[entry.source_start..entry.source_end]
    }
}

/// Lazily initialized state. Cloned views over the same `Arc<RdfDataset>` share
/// this cell, so prepared validation and parallel workers build the index once.
#[derive(Debug, Default)]
struct SharedIndex {
    index: OnceLock<Option<ClassMembershipIndex>>,
    /// The view's content identity, sealed on the first request. Hashing a
    /// frozen dataset's content is paid only by a caller that asks for it, never
    /// by a bind, a validation or a query.
    snapshot: OnceLock<purrdf_hash::hex::Digest32>,
    #[cfg(test)]
    builds: std::sync::atomic::AtomicUsize,
}

/// A validation-scoped view over a frozen dataset.
#[derive(Debug, Clone)]
pub(crate) struct ClassMembershipView {
    base: Arc<ShaclDatasetView>,
    rdf_type: Option<TermId>,
    subclass_of: Option<TermId>,
    /// The supplementary `(subclass, superclass)` edges, sorted and deduplicated;
    /// `None` unless the caller asked for the shapes graph's and it has some (see the
    /// module docs). An `Option` so the common view allocates nothing for it.
    supplement: Option<Arc<[(TermId, TermId)]>>,
    shared: Arc<SharedIndex>,
}

impl ClassMembershipView {
    pub(crate) fn new(base: Arc<RdfDataset>) -> Self {
        Self::from_view(Arc::new(ShaclDatasetView::native(base)))
    }

    pub(crate) fn from_view(base: Arc<ShaclDatasetView>) -> Self {
        Self::from_view_with_supplement(base, &[])
    }

    /// A view whose SHACL type also follows `supplement`, `(subclass, superclass)`
    /// IRI pairs that are not triples of `base` (see the module docs). A pair naming
    /// an IRI `base` does not intern is skipped: no data node can be typed with, or
    /// derive a membership through, a class the data graph cannot name — the caller
    /// interns every IRI of the pairs into the data view before building this one.
    pub(crate) fn from_view_with_supplement(
        base: Arc<ShaclDatasetView>,
        supplement: &[(String, String)],
    ) -> Self {
        let rdf_type = base.term_id_by_iri(rdf::TYPE);
        let subclass_of = base.term_id_by_iri(rdfs::SUB_CLASS_OF);
        let mut edges: Vec<(TermId, TermId)> = supplement
            .iter()
            .filter_map(|(child, parent)| {
                Some((base.term_id_by_iri(child)?, base.term_id_by_iri(parent)?))
            })
            .collect();
        edges.sort_unstable();
        edges.dedup();
        Self {
            base,
            rdf_type,
            subclass_of,
            supplement: (!edges.is_empty()).then(|| edges.into()),
            shared: Arc::new(SharedIndex::default()),
        }
    }

    /// The supplementary edges, empty when there are none.
    fn supplement(&self) -> &[(TermId, TermId)] {
        self.supplement.as_deref().unwrap_or_default()
    }

    /// The supplementary superclasses of `class` (see the module docs).
    fn supplementary_parents(&self, class: TermId) -> impl Iterator<Item = TermId> + '_ {
        let supplement = self.supplement();
        let start = supplement.partition_point(|&(child, _)| child < class);
        supplement[start..]
            .iter()
            .take_while(move |&&(child, _)| child == class)
            .map(|&(_, parent)| parent)
    }

    /// Build the immutable index at the preparation boundary.
    pub(crate) fn prepare(&self) {
        let _ = self.index();
    }

    /// The frozen asserted dataset wrapped by this view.
    #[inline]
    #[cfg(test)]
    pub(crate) fn base(&self) -> &Arc<RdfDataset> {
        self.base.materialized().expect("authored native fixture")
    }

    /// Whether `subject` is directly or transitively an asserted SHACL instance
    /// of `class` in the default data graph.
    pub(crate) fn is_instance(&self, subject: TermId, class: TermId) -> bool {
        let Some(rdf_type) = self.rdf_type else {
            return false;
        };
        if self
            .base
            .quads_for_pattern(
                Some(subject),
                Some(rdf_type),
                Some(class),
                GraphMatch::Default,
            )
            .next()
            .is_some()
        {
            return true;
        }
        self.has_derived_membership(subject, class)
    }

    /// Whether one or more asserted default-graph `rdfs:subClassOf` edges lead
    /// from `class` to any member of `ancestors` — the `rdfs:subClassOf+` half of
    /// `sh:rootClass`, over the same edge set this view derives memberships from.
    ///
    /// A fresh walk from `class` rather than a lookup in the frozen index: the
    /// index keeps ancestry only for classes something is TYPED with, and a
    /// `sh:rootClass` value node is a class that need have no instance at all.
    /// The frontier and the visited set live inline for the shallow hierarchies
    /// class trees usually are, so a conforming value node allocates nothing; a
    /// walk that outgrows the inline visited set moves it to a hash set, so a
    /// deep or wide hierarchy costs linear rather than quadratic time.
    pub(crate) fn reaches_by_subclass(&self, class: TermId, ancestors: &FastSet<TermId>) -> bool {
        const INLINE_VISITED: usize = 32;
        if self.subclass_of.is_none() && self.supplement.is_none() {
            return false;
        }
        if ancestors.is_empty() {
            return false;
        }
        let mut frontier: SmallVec<[TermId; 8]> = SmallVec::new();
        frontier.push(class);
        let mut visited_inline: SmallVec<[TermId; INLINE_VISITED]> = SmallVec::new();
        visited_inline.push(class);
        let mut visited_spilled: Option<FastSet<TermId>> = None;
        while let Some(current) = frontier.pop() {
            let asserted = self.subclass_of.into_iter().flat_map(|subclass_of| {
                self.base
                    .quads_for_pattern(Some(current), Some(subclass_of), None, GraphMatch::Default)
                    .map(|quad| quad.o)
            });
            for parent in asserted.chain(self.supplementary_parents(current)) {
                if ancestors.contains(&parent) {
                    return true;
                }
                let fresh = match &mut visited_spilled {
                    Some(visited) => visited.insert(parent),
                    None if visited_inline.contains(&parent) => false,
                    None if visited_inline.len() < INLINE_VISITED => {
                        visited_inline.push(parent);
                        true
                    }
                    None => {
                        let mut visited: FastSet<TermId> = visited_inline.iter().copied().collect();
                        visited.insert(parent);
                        visited_spilled = Some(visited);
                        true
                    }
                };
                if fresh {
                    frontier.push(parent);
                }
            }
        }
        false
    }

    /// Every class `subject` is a direct or transitive asserted SHACL instance
    /// of, in unspecified order.
    ///
    /// The DUAL of [`Self::is_instance`]. That answers "is this node in THAT
    /// class", one candidate class at a time, which is quadratic for a caller
    /// holding a set of candidate classes; this answers "which classes is this
    /// node in" in one pass, which is what a target dispatch inverted onto the
    /// focus node needs.
    ///
    /// The two agree by construction rather than by coincidence: `is_instance`
    /// is a direct `rdf:type` quad OR a derived membership through the subclass
    /// closure, and this chains exactly those two sources — the direct
    /// `rdf:type` objects, and the same [`Self::derived_types`] whose ancestor
    /// arrays `has_derived_membership` searches.
    pub(crate) fn classes_of(&self, subject: TermId) -> impl Iterator<Item = TermId> + '_ {
        self.rdf_type
            .into_iter()
            .flat_map(move |rdf_type| {
                self.base
                    .quads_for_pattern(Some(subject), Some(rdf_type), None, GraphMatch::Default)
                    .map(|quad| quad.o)
            })
            .chain(self.derived_types(subject))
    }

    /// Every direct or derived instance of `class`, sorted within the asserted
    /// and virtual portions and duplicate-free across them.
    pub(crate) fn instances_of(&self, class: TermId) -> impl Iterator<Item = TermId> + '_ {
        self.rdf_type
            .into_iter()
            .flat_map(move |rdf_type| {
                self.base
                    .quads_for_pattern(None, Some(rdf_type), Some(class), GraphMatch::Default)
                    .map(|quad| quad.s)
            })
            .chain(self.derived_subjects(class))
    }

    fn index(&self) -> Option<&ClassMembershipIndex> {
        let rdf_type = self.rdf_type?;
        if self.subclass_of.is_none() && self.supplement.is_none() {
            return None;
        }
        self.shared
            .index
            .get_or_init(|| {
                #[cfg(test)]
                {
                    self.shared
                        .builds
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    THREAD_INDEX_BUILDS.with(|builds| builds.set(builds.get() + 1));
                }
                build_index(&self.base, rdf_type, self.subclass_of, self.supplement())
            })
            .as_ref()
    }

    fn is_derived(&self, subject: TermId, class: TermId) -> bool {
        let Some(rdf_type) = self.rdf_type else {
            return false;
        };
        if self
            .base
            .quads_for_pattern(
                Some(subject),
                Some(rdf_type),
                Some(class),
                GraphMatch::Default,
            )
            .next()
            .is_some()
        {
            return false;
        }
        self.has_derived_membership(subject, class)
    }

    fn has_derived_membership(&self, subject: TermId, class: TermId) -> bool {
        let (Some(rdf_type), Some(index)) = (self.rdf_type, self.index()) else {
            return false;
        };
        self.base
            .quads_for_pattern(Some(subject), Some(rdf_type), None, GraphMatch::Default)
            .any(|quad| index.proper_ancestors(quad.o).binary_search(&class).is_ok())
    }

    fn derived_subjects(&self, class: TermId) -> MergedSubjects<'_> {
        self.index().map_or_else(MergedSubjects::empty, |index| {
            MergedSubjects::new(index, class)
        })
    }

    fn derived_types(&self, subject: TermId) -> MergedTypes<'_> {
        let (Some(rdf_type), Some(index)) = (self.rdf_type, self.index()) else {
            return MergedTypes::empty();
        };
        let mut direct: SmallVec<[TermId; 4]> = self
            .base
            .quads_for_pattern(Some(subject), Some(rdf_type), None, GraphMatch::Default)
            .map(|quad| quad.o)
            .collect();
        direct.sort_unstable();
        direct.dedup();
        MergedTypes::new(index, direct)
    }

    fn derived_for_pattern(
        &self,
        s: Option<TermId>,
        p: Option<TermId>,
        o: Option<TermId>,
        g: GraphMatch,
    ) -> DerivedPattern<'_> {
        let Some(rdf_type) = self.rdf_type else {
            return DerivedPattern::Empty;
        };
        if matches!(g, GraphMatch::Named(_)) || p.is_some_and(|bound| bound != rdf_type) {
            return DerivedPattern::Empty;
        }
        match (s, o) {
            (Some(subject), Some(class)) => DerivedPattern::One(
                self.is_derived(subject, class)
                    .then_some(QuadIds {
                        s: subject,
                        p: rdf_type,
                        o: class,
                        g: None,
                    })
                    .into_iter(),
            ),
            (Some(subject), None) => DerivedPattern::Types {
                subject,
                rdf_type,
                types: self.derived_types(subject),
            },
            (None, Some(class)) => DerivedPattern::Subjects {
                class,
                rdf_type,
                subjects: self.derived_subjects(class),
            },
            (None, None) => {
                self.index()
                    .map_or(DerivedPattern::Empty, |index| DerivedPattern::All {
                        rdf_type,
                        rows: AllDerived::new(index),
                    })
            }
        }
    }

    fn derived_cardinality_upper_bound(&self, s: Option<TermId>, o: Option<TermId>) -> usize {
        let Some(index) = self.index() else {
            return 0;
        };
        match (s, o) {
            (Some(subject), Some(class)) => usize::from(self.is_derived(subject, class)),
            (Some(subject), None) => {
                let Some(rdf_type) = self.rdf_type else {
                    return 0;
                };
                self.base
                    .quads_for_pattern(Some(subject), Some(rdf_type), None, GraphMatch::Default)
                    .map(|quad| index.proper_ancestors(quad.o).len())
                    .fold(0usize, usize::saturating_add)
            }
            (None, Some(class)) => index
                .source_class_indexes(class)
                .iter()
                .map(|&source| {
                    let source = usize::try_from(source).expect("u32 class index fits usize");
                    index.subjects(&index.typed_classes[source]).len()
                })
                .fold(0usize, usize::saturating_add),
            (None, None) => index.virtual_upper_bound,
        }
    }

    #[cfg(test)]
    pub(crate) fn build_count(&self) -> usize {
        self.shared
            .builds
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn dimensions(&self) -> [usize; 6] {
        self.index().map_or([0; 6], |index| {
            [
                index.typed_classes.len(),
                index.subjects.len(),
                index.ancestors.len(),
                index.superclasses.len(),
                index.source_classes.len(),
                index.virtual_upper_bound,
            ]
        })
    }
}

/// Bind the asserted-subclass law and its supplementary IRI edges, without
/// building or scanning the lazy membership index. Called on the first request
/// for the view's identity, not when the view is built.
///
/// The edges come from a shapes graph or ontology another party may supply, so
/// they enter as BLAKE3 over their sorted edge digests: no constructed edge set
/// shares the identity of another, as it could share an additive sum.
fn class_snapshot(
    base: &ShaclDatasetView,
    edges: &[(TermId, TermId)],
) -> Result<purrdf_hash::hex::Digest32, DataIdentityError> {
    let source = base.content_identity()?;
    let mut members = Vec::new();
    members.try_reserve_exact(edges.len()).map_err(|_| {
        DataIdentityError::Source(purrdf_lex::allocation::StorageError::AllocationFailed.into())
    })?;
    for &edge in edges {
        let mut member = purrdf_hash::blake3::Streaming::<1024>::new();
        for id in <[TermId; 2]>::from(edge) {
            // INVARIANT: `from_view_with_supplement` resolves every edge endpoint
            // through `term_id_by_iri`, so each one names an IRI.
            let purrdf_core::TermRef::Iri(iri) = base.resolve_term(id) else {
                unreachable!("a supplementary edge endpoint is resolved by its IRI")
            };
            purrdf_hash::frame::frame_le_with(iri.as_bytes(), &mut |bytes| {
                member.update(bytes);
            });
        }
        members.push(*member.finalize().as_bytes());
    }
    // The edges are sorted by dictionary ID; the identity is of their content.
    members.sort_unstable();
    Ok(class_identity(source, &members))
}

/// The class-membership identity over a base identity and ascending edge
/// digests.
fn class_identity(
    source: purrdf_hash::hex::Digest32,
    members: &[[u8; 32]],
) -> purrdf_hash::hex::Digest32 {
    const DOMAIN: purrdf_hash::Domain =
        purrdf_hash::Domain::new(b"purrdf-shapes/class-membership-snapshot/v2");
    const EDGES: purrdf_hash::Domain =
        purrdf_hash::Domain::new(b"purrdf-shapes/class-membership-edges/v1");
    let mut hash = purrdf_hash::blake3::Streaming::<1024>::new();
    hash.update(DOMAIN.as_bytes());
    hash.update(source.as_bytes());
    hash.update(&purrdf_hash::multiset::sorted_fingerprint(
        EDGES,
        members.iter().copied(),
    ));
    purrdf_hash::hex::Digest32::new(*hash.finalize().as_bytes())
}

#[cfg(test)]
pub(crate) fn reset_thread_index_builds() {
    THREAD_INDEX_BUILDS.with(|builds| builds.set(0));
}

#[cfg(test)]
pub(crate) fn thread_index_builds() -> usize {
    THREAD_INDEX_BUILDS.with(std::cell::Cell::get)
}

/// A cursor into one canonically sorted `TermId` slice.
#[derive(Debug, Clone, Copy)]
struct SortedCursor<'a> {
    values: &'a [TermId],
    position: usize,
}

impl<'a> SortedCursor<'a> {
    const fn new(values: &'a [TermId]) -> Self {
        Self {
            values,
            position: 0,
        }
    }
}

/// The ascending, duplicate-free union of several sorted `TermId` slices, minus
/// the sorted `directly_asserted` set.
///
/// The one k-way merge behind both derived views: the subjects entailed for a
/// class (the asserted subjects of every exact type below it) and the types
/// entailed for a subject (the proper ancestors of every type asserted for it).
/// Both are "union the sorted slices, drop what is asserted directly", so the
/// merge exists once and each view names only where its slices and its
/// exclusions come from.
#[derive(Debug)]
struct MergedExcept<'a, D> {
    cursors: SmallVec<[SortedCursor<'a>; 4]>,
    directly_asserted: D,
}

/// Merge the asserted subjects of every exact type below one superclass.
type MergedSubjects<'a> = MergedExcept<'a, &'a [TermId]>;

/// Merge the proper ancestors of every exact type asserted for one subject.
type MergedTypes<'a> = MergedExcept<'a, SmallVec<[TermId; 4]>>;

impl<D: Default> MergedExcept<'_, D> {
    fn empty() -> Self {
        Self {
            cursors: SmallVec::new(),
            directly_asserted: D::default(),
        }
    }
}

impl<'a> MergedSubjects<'a> {
    fn new(index: &'a ClassMembershipIndex, class: TermId) -> Self {
        let cursors = index
            .source_class_indexes(class)
            .iter()
            .map(|&source| {
                let source = usize::try_from(source).expect("u32 class index fits usize");
                SortedCursor::new(index.subjects(&index.typed_classes[source]))
            })
            .collect();
        Self {
            cursors,
            directly_asserted: index.direct_subjects(class),
        }
    }
}

impl<'a> MergedTypes<'a> {
    fn new(index: &'a ClassMembershipIndex, directly_asserted: SmallVec<[TermId; 4]>) -> Self {
        let cursors = directly_asserted
            .iter()
            .map(|&class| SortedCursor::new(index.proper_ancestors(class)))
            .collect();
        Self {
            cursors,
            directly_asserted,
        }
    }
}

impl<D: AsRef<[TermId]>> Iterator for MergedExcept<'_, D> {
    type Item = TermId;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let next = self
                .cursors
                .iter()
                .filter_map(|cursor| cursor.values.get(cursor.position).copied())
                .min()?;
            for cursor in &mut self.cursors {
                while cursor.values.get(cursor.position) == Some(&next) {
                    cursor.position += 1;
                }
            }
            if self
                .directly_asserted
                .as_ref()
                .binary_search(&next)
                .is_err()
            {
                return Some(next);
            }
        }
    }
}

/// Full deterministic virtual-row scan, grouped by superclass then subject.
#[derive(Debug)]
struct AllDerived<'a> {
    index: &'a ClassMembershipIndex,
    superclass: usize,
    current: MergedSubjects<'a>,
}

impl<'a> AllDerived<'a> {
    fn new(index: &'a ClassMembershipIndex) -> Self {
        Self {
            index,
            superclass: 0,
            current: MergedSubjects::empty(),
        }
    }
}

impl Iterator for AllDerived<'_> {
    type Item = (TermId, TermId);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(subject) = self.current.next() {
                let class = self.index.superclasses[self.superclass - 1].class;
                return Some((subject, class));
            }
            let superclass = self.index.superclasses.get(self.superclass)?;
            self.superclass += 1;
            self.current = MergedSubjects::new(self.index, superclass.class);
        }
    }
}

/// The virtual portion of one pattern probe.
#[derive(Debug)]
enum DerivedPattern<'a> {
    Empty,
    One(std::option::IntoIter<QuadIds>),
    Types {
        subject: TermId,
        rdf_type: TermId,
        types: MergedTypes<'a>,
    },
    Subjects {
        class: TermId,
        rdf_type: TermId,
        subjects: MergedSubjects<'a>,
    },
    All {
        rdf_type: TermId,
        rows: AllDerived<'a>,
    },
}

impl Iterator for DerivedPattern<'_> {
    type Item = QuadIds;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Empty => None,
            Self::One(row) => row.next(),
            Self::Types {
                subject,
                rdf_type,
                types,
            } => types.next().map(|class| QuadIds {
                s: *subject,
                p: *rdf_type,
                o: class,
                g: None,
            }),
            Self::Subjects {
                class,
                rdf_type,
                subjects,
            } => subjects.next().map(|subject| QuadIds {
                s: subject,
                p: *rdf_type,
                o: *class,
                g: None,
            }),
            Self::All { rdf_type, rows } => rows.next().map(|(subject, class)| QuadIds {
                s: subject,
                p: *rdf_type,
                o: class,
                g: None,
            }),
        }
    }
}

impl crate::sparql::FocusGraphSource for ClassMembershipView {
    /// The frozen asserted graph this view wraps — the `focusGraph` an
    /// expression-bodied SPARQL function's body is evaluated against (SHACL 1.2
    /// SPARQL Extensions §7.3).
    ///
    /// It is the ASSERTED base, not the view: the view's derived `rdf:type` closure
    /// is a read-side convenience for class checks, while a node expression's own
    /// `shnex:instancesOf` computes that closure for itself from the same base. A
    /// caller building a fresh view over this graph therefore gets the same answers
    /// this one gives.
    fn focus_graph(&self) -> Result<Option<&Arc<RdfDataset>>, crate::error::ShapesError> {
        self.base.materialized().map(Some)
    }
}

/// The identity binds the base view's identity and the supplementary subclass
/// edges; it is sealed on the first request and shared by clones.
impl purrdf_core::ContentIdentified for ClassMembershipView {
    type IdentityError = DataIdentityError;

    fn content_identity(&self) -> Result<purrdf_hash::hex::Digest32, DataIdentityError> {
        if let Some(identity) = self.shared.snapshot.get() {
            return Ok(*identity);
        }
        let identity = class_snapshot(&self.base, self.supplement())?;
        Ok(*self.shared.snapshot.get_or_init(|| identity))
    }
}

impl DatasetView for ClassMembershipView {
    type Id = TermId;
    type ReadError = std::convert::Infallible;
    type TermGuard<'a>
        = purrdf_core::TermRef<'a, Self::Id>
    where
        Self: 'a;
    type ProbePlan = QuadProbePlan;

    fn reserve_owned_workspace(
        &self,
        bytes: u64,
    ) -> Option<Result<purrdf_core::OwnedWorkspaceReservation<Self::ReadError>, Self::ReadError>>
    {
        self.base.reserve_owned_workspace(bytes)
    }

    fn quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
        self.base
            .quads()
            .chain(self.derived_for_pattern(None, None, None, GraphMatch::Any))
    }

    #[inline]
    fn resolve(&self, id: TermId) -> Result<Self::TermGuard<'_>, Self::ReadError> {
        Ok(self.base.resolve_term(id))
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
        self.base
            .quads_for_pattern(s, p, o, g)
            .chain(self.derived_for_pattern(s, p, o, g))
    }

    #[inline]
    fn term_id_by_value(&self, value: &TermValue) -> Result<Option<Self::Id>, Self::ReadError> {
        self.base.term_id_by_value(value)
    }

    #[inline]
    fn capabilities(&self) -> RdfStoreCapabilities {
        self.base.capabilities()
    }

    fn len_hint(&self) -> Option<u64> {
        if self.rdf_type.is_none() || self.index().is_none() {
            self.base.len_hint()
        } else {
            None
        }
    }

    #[inline]
    fn probe_plan(
        &self,
        s_bound: bool,
        p_bound: bool,
        o_bound: bool,
        g: GraphMatch,
    ) -> QuadProbePlan {
        self.base.probe_plan(s_bound, p_bound, o_bound, g)
    }

    fn quads_for_pattern_with_plan(
        &self,
        plan: &QuadProbePlan,
        s: Option<TermId>,
        p: Option<TermId>,
        o: Option<TermId>,
        g: GraphMatch,
    ) -> impl Iterator<Item = QuadIds> + '_ {
        self.base
            .quads_for_pattern_with_plan(plan, s, p, o, g)
            .chain(self.derived_for_pattern(s, p, o, g))
    }

    fn cardinality_estimate(
        &self,
        s: Option<TermId>,
        p: Option<TermId>,
        o: Option<TermId>,
        g: GraphMatch,
    ) -> u64 {
        {
            let asserted = self.base.cardinality_estimate(s, p, o, g);
            let can_match_virtual = !matches!(g, GraphMatch::Named(_))
                && self
                    .rdf_type
                    .is_some_and(|rdf_type| p.is_none_or(|bound| bound == rdf_type));
            if !can_match_virtual {
                return asserted;
            }
            asserted.saturating_add(
                u64::try_from(self.derived_cardinality_upper_bound(s, o))
                    .expect("resident row bound fits u64"),
            )
        }
    }

    #[inline]
    fn term_count(&self) -> u64 {
        self.base.term_count()
    }

    fn stats_fingerprint(&self) -> u64 {
        const VIEW_TAG: u64 = 0x5348_4143_4c54_5950;
        let base = self.base.stats_fingerprint() ^ VIEW_TAG;
        self.index().map_or(base, |index| base ^ index.fingerprint)
    }

    #[inline]
    fn reifier_quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
        self.base.reifier_quads()
    }

    #[inline]
    fn reifier_quads_of(&self, reifier: TermId) -> impl Iterator<Item = QuadIds> + '_ {
        // Forwarded (not defaulted) so the base's indexed run lookup is not degraded
        // into a full-table filter by this wrapper — the virtual `rdf:type` closure
        // this view adds touches the base quads only, never the reifier side table.
        self.base.reifier_quads_of(reifier)
    }

    #[inline]
    fn annotation_quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
        self.base.annotation_quads()
    }

    #[inline]
    fn annotations_of_with_graph(
        &self,
        reifier: TermId,
    ) -> impl Iterator<Item = (TermId, TermId, Option<TermId>)> + '_ {
        self.base.annotations_of_with_graph(reifier)
    }

    #[inline]
    fn named_graphs(&self) -> impl Iterator<Item = TermId> + '_ {
        self.base.named_graphs()
    }

    #[inline]
    fn has_named_graph(&self, graph: TermId) -> bool {
        self.base.has_named_graph(graph)
    }
}

fn build_index(
    dataset: &impl ShaclRead,
    rdf_type: TermId,
    subclass_of: Option<TermId>,
    supplement: &[(TermId, TermId)],
) -> Option<ClassMembershipIndex> {
    let mut parents: FastMap<TermId, Vec<TermId>> = FastMap::default();
    let mut asserted_type_classes = FastSet::default();
    let mut previous_type = None;
    // The `rdf:type` rows are counted on THIS pass so the row buffer below can be
    // sized exactly instead of doubling its way up. A `Vec` that grows to R
    // reallocates about log2(R) times, and R is the instance count — so an
    // unsized buffer is a term in the graph size charged once per bind, which is
    // precisely what the bind seam is asserted not to carry.
    let mut type_rows = 0usize;
    for quad in dataset.quads() {
        if quad.g.is_some() {
            continue;
        }
        if quad.p == rdf_type {
            type_rows += 1;
            if previous_type != Some(quad.o) {
                asserted_type_classes.insert(quad.o);
                previous_type = Some(quad.o);
            }
        } else if Some(quad.p) == subclass_of {
            parents.entry(quad.s).or_default().push(quad.o);
        }
    }
    for &(child, parent) in supplement {
        parents.entry(child).or_default().push(parent);
    }
    if parents.is_empty() {
        return None;
    }
    for direct in parents.values_mut() {
        direct.sort_unstable();
        direct.dedup();
    }

    // Freeze ancestry before retaining any subject rows. Only an exact type with
    // at least one proper ancestor can source a virtual membership. A directly
    // asserted ancestor also needs its subject slice so object-bound enumeration
    // can suppress direct-plus-derived duplicates. Every other asserted root is
    // irrelevant to this view and must not inflate the compact index.
    let mut ancestry: FastMap<TermId, Box<[TermId]>> = FastMap::default();
    let mut retained_classes = FastSet::default();
    let mut marks = vec![
        0u32;
        usize::try_from(dataset.term_count())
            .expect("admitted local term count fits usize")
    ];
    let mut generation = 0u32;
    let mut frontier = Vec::new();
    for &class in &asserted_type_classes {
        if !parents.contains_key(&class) {
            continue;
        }
        generation = generation.checked_add(1).unwrap_or_else(|| {
            marks.fill(0);
            1
        });
        marks[class.index()] = generation;
        frontier.clear();
        frontier.push(class);
        let mut proper = Vec::new();
        while let Some(child) = frontier.pop() {
            if let Some(direct) = parents.get(&child) {
                for &parent in direct {
                    if marks[parent.index()] != generation {
                        marks[parent.index()] = generation;
                        proper.push(parent);
                        frontier.push(parent);
                    }
                }
            }
        }
        if proper.is_empty() {
            continue;
        }
        proper.sort_unstable();
        retained_classes.insert(class);
        for &ancestor in &proper {
            if asserted_type_classes.contains(&ancestor) {
                retained_classes.insert(ancestor);
            }
        }
        ancestry.insert(class, proper.into_boxed_slice());
    }
    if ancestry.is_empty() {
        return None;
    }

    let mut rows: Vec<TypeRow> = Vec::with_capacity(type_rows);
    rows.extend(
        dataset
            .quads()
            .filter(|quad| {
                quad.g.is_none() && quad.p == rdf_type && retained_classes.contains(&quad.o)
            })
            .map(|quad| TypeRow {
                class: quad.o,
                subject: quad.s,
            }),
    );
    rows.sort_unstable();
    rows.dedup();

    let mut subjects = Vec::with_capacity(rows.len());
    let mut ancestors = Vec::new();
    let mut typed_classes = Vec::new();
    let mut position = 0usize;
    let mut virtual_upper_bound = 0usize;
    // The index's contribution to `stats_fingerprint`, a cache discriminator: every
    // class, subject and ancestor id in build order, through the fixed-key table
    // hasher (one fold per id, never persisted).
    let mut fingerprint = purrdf_hash::fixed::FixedHasher::default();

    while position < rows.len() {
        let class = rows[position].class;
        fingerprint.write_usize(class.index());
        let subject_start = subjects.len();
        while position < rows.len() && rows[position].class == class {
            subjects.push(rows[position].subject);
            fingerprint.write_usize(rows[position].subject.index());
            position += 1;
        }
        let subject_end = subjects.len();

        let ancestor_start = ancestors.len();
        if let Some(proper) = ancestry.remove(&class) {
            ancestors.extend_from_slice(&proper);
        }
        let ancestor_end = ancestors.len();
        for &ancestor in &ancestors[ancestor_start..ancestor_end] {
            fingerprint.write_usize(ancestor.index());
        }
        virtual_upper_bound = virtual_upper_bound.saturating_add(
            (subject_end - subject_start).saturating_mul(ancestor_end - ancestor_start),
        );
        typed_classes.push(TypedClass {
            class,
            subject_start,
            subject_end,
            ancestor_start,
            ancestor_end,
        });
    }

    if virtual_upper_bound == 0 {
        return None;
    }

    let mut source_pairs = Vec::new();
    for (source, class) in typed_classes.iter().enumerate() {
        let source = u32::try_from(source).expect("term table bounds typed classes to u32");
        for &superclass in &ancestors[class.ancestor_start..class.ancestor_end] {
            source_pairs.push((superclass, source));
        }
    }
    source_pairs.sort_unstable();
    source_pairs.dedup();

    let mut source_classes = Vec::with_capacity(source_pairs.len());
    let mut superclasses = Vec::new();
    let mut source_position = 0usize;
    while source_position < source_pairs.len() {
        let class = source_pairs[source_position].0;
        let source_start = source_classes.len();
        while source_position < source_pairs.len() && source_pairs[source_position].0 == class {
            source_classes.push(source_pairs[source_position].1);
            source_position += 1;
        }
        superclasses.push(SuperclassSources {
            class,
            source_start,
            source_end: source_classes.len(),
        });
    }

    Some(ClassMembershipIndex {
        typed_classes: typed_classes.into_boxed_slice(),
        subjects: subjects.into_boxed_slice(),
        ancestors: ancestors.into_boxed_slice(),
        superclasses: superclasses.into_boxed_slice(),
        source_classes: source_classes.into_boxed_slice(),
        virtual_upper_bound,
        fingerprint: fingerprint.finish(),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;
    use ::purrdf_rdf::{BlankScope, RdfDatasetBuilder};
    use purrdf_testkit::prop::prelude::*;

    const EX: &str = "https://example.org/class-membership/";

    /// A latched stop signal: every canonicalization it controls refuses.
    #[derive(Debug)]
    struct Latched;

    impl purrdf_core::StopSignal for Latched {
        fn stopped(&self) -> bool {
            true
        }
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn a_canonical_stop_crosses_resident_shacl_adapters() {
        use purrdf_core::{CanonError, try_canonicalize_view};
        use purrdf_rdf::ir::{CompositeDatasetView, MutableDataset, ViewLimits};

        for stopped in [false, true] {
            let iri = EX;
            let mut builder = RdfDatasetBuilder::new();
            let subject = builder.intern_iri(iri).unwrap();
            let predicate = builder.intern_iri("urn:predicate").unwrap();
            builder
                .push_quad(subject, predicate, subject, None)
                .unwrap();
            let source = builder.freeze().unwrap();
            let composite = Arc::new(
                CompositeDatasetView::new(vec![Arc::clone(&source)], ViewLimits::default())
                    .unwrap(),
            );
            let delta = Arc::new(
                MutableDataset::new(Arc::clone(&source))
                    .snapshot_view()
                    .unwrap(),
            );
            let views = [
                ShaclDatasetView::native(source),
                ShaclDatasetView::composite(composite, false, ViewLimits::default()).unwrap(),
                ShaclDatasetView::delta(delta, false, ViewLimits::default()).unwrap(),
            ];
            for view in views {
                let view = Arc::new(view);
                let plain = try_canonicalize_view(
                    view.as_ref(),
                    &mut purrdf_core::CanonicalizationControl::new(
                        purrdf_core::CANON_CORPUS_POLICY,
                        stopped.then_some(&Latched as &dyn purrdf_core::StopSignal),
                    ),
                );
                let membership = ClassMembershipView::from_view(view);
                let derived = try_canonicalize_view(
                    &membership,
                    &mut purrdf_core::CanonicalizationControl::new(
                        purrdf_core::CANON_CORPUS_POLICY,
                        stopped.then_some(&Latched as &dyn purrdf_core::StopSignal),
                    ),
                );
                drop(membership);
                for result in [plain, derived] {
                    match (stopped, result) {
                        (true, Err(CanonError::Stopped)) | (false, Ok(_)) => {}
                        (_, result) => panic!("unexpected wrapped canonicalization: {result:?}"),
                    }
                }
            }
        }
    }

    fn fixture() -> (ClassMembershipView, [TermId; 8]) {
        let mut builder = RdfDatasetBuilder::new();
        let rdf_type = builder.intern_iri(rdf::TYPE).unwrap();
        let subclass = builder.intern_iri(rdfs::SUB_CLASS_OF).unwrap();
        let sub = builder.intern_iri(&format!("{EX}Sub")).unwrap();
        let mid = builder.intern_iri(&format!("{EX}Mid")).unwrap();
        let top = builder.intern_iri(&format!("{EX}Top")).unwrap();
        let other = builder.intern_iri(&format!("{EX}Other")).unwrap();
        let alice = builder.intern_iri(&format!("{EX}alice")).unwrap();
        let bob = builder.intern_iri(&format!("{EX}bob")).unwrap();
        builder.push_quad(sub, subclass, mid, None).unwrap();
        builder.push_quad(mid, subclass, top, None).unwrap();
        builder.push_quad(alice, rdf_type, sub, None).unwrap();
        builder.push_quad(alice, rdf_type, top, None).unwrap();
        builder.push_quad(bob, rdf_type, other, None).unwrap();
        let dataset = builder.freeze().expect("fixture freezes");
        (
            ClassMembershipView::new(dataset),
            [rdf_type, subclass, sub, mid, top, other, alice, bob],
        )
    }

    /// Building a view hashes nothing; the first read of its identity hashes the base once
    /// and every clone then reports the same value.
    #[test]
    fn the_view_identity_is_bound_on_first_request_and_shared_by_clones() {
        let (view, _) = fixture();
        let sealed = |view: &ClassMembershipView| {
            !format!("{:?}", view.base()).contains("snapshot_identity: OnceLock(<uninit>)")
        };
        assert!(!sealed(&view));
        let clone = view.clone();
        let identity = clone.content_identity().unwrap();
        assert!(sealed(&view));
        assert_eq!(view.content_identity().unwrap(), identity);
    }

    /// Supplementary edges another party supplies enter as BLAKE3 over their
    /// sorted digests: two edge sets whose additive sums and populations agree
    /// give two identities, while one edge set keeps one identity.
    #[test]
    fn class_identity_distinguishes_an_additive_collision() {
        use purrdf_hash::multiset::Multiset256;
        let digest = |seed: u8| *purrdf_hash::blake3::hash(&[seed]).as_bytes();
        let (a, b, c) = (digest(1), digest(2), digest(3));
        let mut d = Multiset256::default();
        d.insert(a).unwrap();
        d.insert(b).unwrap();
        d.remove(c).unwrap();
        let d = *d.sum();
        let sorted = |mut edges: Vec<[u8; 32]>| {
            edges.sort_unstable();
            edges
        };
        let source = purrdf_hash::hex::Digest32::new([5; 32]);
        let left = class_identity(source, &sorted(vec![a, b]));
        assert_ne!(left, class_identity(source, &sorted(vec![c, d])));
        assert_eq!(left, class_identity(source, &sorted(vec![b, a])));
    }

    #[test]
    fn bound_membership_is_transitive_unique_and_built_once() {
        let (view, [rdf_type, _, sub, mid, top, _, alice, _]) = fixture();
        let snapshot = view.content_identity().unwrap();
        assert_eq!(view.build_count(), 0);
        let supplemented = ClassMembershipView::from_view_with_supplement(
            Arc::clone(&view.base),
            &[(format!("{EX}Other"), format!("{EX}Top"))],
        );
        assert_ne!(supplemented.content_identity().unwrap(), snapshot);
        assert_eq!(supplemented.build_count(), 0);
        assert!(view.is_instance(alice, sub));
        assert!(view.is_instance(alice, mid));
        assert!(view.is_instance(alice, top));
        assert_eq!(view.build_count(), 1);

        assert_eq!(view.content_identity().unwrap(), snapshot);

        assert_eq!(
            view.quads_for_pattern(Some(alice), Some(rdf_type), Some(top), GraphMatch::Default)
                .count(),
            1,
            "direct-plus-derived type stays unique"
        );
        assert_eq!(view.build_count(), 1);
    }

    #[test]
    fn parallel_probes_initialize_the_shared_index_once() {
        let (view, [_, _, _, mid, _, _, alice, _]) = fixture();
        purrdf_par::for_each_index(256, |_| {
            assert!(view.is_instance(alice, mid));
        });
        assert_eq!(view.build_count(), 1);
    }

    #[test]
    fn variable_patterns_return_only_the_effective_type_relation() {
        let (view, [rdf_type, subclass, sub, mid, top, other, alice, bob]) = fixture();
        let alice_types: Vec<_> = view
            .quads_for_pattern(Some(alice), Some(rdf_type), None, GraphMatch::Default)
            .map(|quad| quad.o)
            .collect();
        assert_eq!(alice_types, vec![sub, top, mid]);

        let mid_instances: Vec<_> = view.instances_of(mid).collect();
        assert_eq!(mid_instances, vec![alice]);

        assert_eq!(
            view.quads_for_pattern(None, Some(subclass), None, GraphMatch::Default)
                .count(),
            2,
            "subclass rows themselves are never virtualized"
        );
        assert_eq!(
            view.quads_for_pattern(Some(bob), Some(rdf_type), Some(other), GraphMatch::Default,)
                .count(),
            1
        );
    }

    #[test]
    fn cycles_terminate_and_named_graphs_do_not_contribute() {
        let mut builder = RdfDatasetBuilder::new();
        let rdf_type = builder.intern_iri(rdf::TYPE).unwrap();
        let subclass = builder.intern_iri(rdfs::SUB_CLASS_OF).unwrap();
        let a = builder.intern_iri(&format!("{EX}A")).unwrap();
        let b = builder.intern_iri(&format!("{EX}B")).unwrap();
        let hidden = builder.intern_iri(&format!("{EX}Hidden")).unwrap();
        let subject = builder.intern_iri(&format!("{EX}subject")).unwrap();
        let graph = builder.intern_iri(&format!("{EX}shapes")).unwrap();
        builder.push_quad(a, subclass, b, None).unwrap();
        builder.push_quad(b, subclass, a, None).unwrap();
        builder.push_quad(a, subclass, a, None).unwrap();
        builder.push_quad(a, subclass, hidden, Some(graph)).unwrap();
        builder.push_quad(subject, rdf_type, a, None).unwrap();
        let view = ClassMembershipView::new(builder.freeze().expect("fixture freezes"));

        assert!(view.is_instance(subject, a));
        assert!(view.is_instance(subject, b));
        assert!(!view.is_instance(subject, hidden));
        assert_eq!(
            view.quads_for_pattern(Some(subject), Some(rdf_type), None, GraphMatch::Default,)
                .count(),
            2
        );
        assert_eq!(view.named_graphs().collect::<Vec<_>>(), vec![graph]);
    }

    #[test]
    fn unrelated_rdfs_and_owl_terms_never_create_membership() {
        let mut builder = RdfDatasetBuilder::new();
        let rdf_type = builder.intern_iri(rdf::TYPE).unwrap();
        let person = builder.intern_iri(&format!("{EX}Person")).unwrap();
        let other = builder.intern_iri(&format!("{EX}Other")).unwrap();
        let alice = builder.intern_iri(&format!("{EX}alice")).unwrap();
        let bob = builder.intern_iri(&format!("{EX}bob")).unwrap();
        let property = builder.intern_iri(&format!("{EX}property")).unwrap();
        let value = builder.intern_iri(&format!("{EX}value")).unwrap();
        let domain = builder
            .intern_iri("http://www.w3.org/2000/01/rdf-schema#domain")
            .unwrap();
        let range = builder
            .intern_iri("http://www.w3.org/2000/01/rdf-schema#range")
            .unwrap();
        let subproperty = builder
            .intern_iri("http://www.w3.org/2000/01/rdf-schema#subPropertyOf")
            .unwrap();
        let equivalent = builder
            .intern_iri("http://www.w3.org/2002/07/owl#equivalentClass")
            .unwrap();
        builder.push_quad(property, domain, person, None).unwrap();
        builder.push_quad(property, range, person, None).unwrap();
        builder
            .push_quad(property, subproperty, rdf_type, None)
            .unwrap();
        builder.push_quad(other, equivalent, person, None).unwrap();
        builder.push_quad(alice, property, value, None).unwrap();
        builder.push_quad(bob, rdf_type, other, None).unwrap();
        let view = ClassMembershipView::new(builder.freeze().expect("fixture freezes"));

        assert!(!view.is_instance(alice, person));
        assert!(!view.is_instance(value, person));
        assert!(!view.is_instance(bob, person));
        assert_eq!(view.quads().count(), 6);
    }

    #[test]
    fn no_hierarchy_is_an_identity_view() {
        let mut builder = RdfDatasetBuilder::new();
        let subject = builder.intern_iri(&format!("{EX}subject")).unwrap();
        let predicate = builder.intern_iri(&format!("{EX}predicate")).unwrap();
        let object = builder.intern_iri(&format!("{EX}object")).unwrap();
        builder.push_quad(subject, predicate, object, None).unwrap();
        let dataset = builder.freeze().expect("fixture freezes");
        let view = ClassMembershipView::new(Arc::clone(&dataset));
        assert_eq!(
            view.quads().collect::<Vec<_>>(),
            dataset.quads().collect::<Vec<_>>()
        );
        assert_eq!(view.len_hint(), Some(1));
        assert_eq!(view.build_count(), 0, "missing vocabulary skips the scan");
    }

    #[test]
    fn direct_root_types_do_not_retain_an_empty_index() {
        let mut builder = RdfDatasetBuilder::new();
        let rdf_type = builder.intern_iri(rdf::TYPE).unwrap();
        let subclass = builder.intern_iri(rdfs::SUB_CLASS_OF).unwrap();
        let child = builder.intern_iri(&format!("{EX}Child")).unwrap();
        let root = builder.intern_iri(&format!("{EX}Root")).unwrap();
        let subject = builder.intern_iri(&format!("{EX}subject")).unwrap();
        builder.push_quad(child, subclass, root, None).unwrap();
        builder.push_quad(subject, rdf_type, root, None).unwrap();
        let dataset = builder.freeze().expect("fixture freezes");
        let view = ClassMembershipView::new(Arc::clone(&dataset));

        view.prepare();
        assert_eq!(view.dimensions(), [0; 6]);
        assert_eq!(
            view.quads().collect::<Vec<_>>(),
            dataset.quads().collect::<Vec<_>>()
        );
        assert_eq!(
            view.len_hint(),
            Some(u64::try_from(dataset.quad_count()).unwrap())
        );
        assert_eq!(view.build_count(), 1);
    }

    #[test]
    fn mixed_abox_retains_only_membership_relevant_type_rows() {
        let mut builder = RdfDatasetBuilder::new();
        let rdf_type = builder.intern_iri(rdf::TYPE).unwrap();
        let subclass = builder.intern_iri(rdfs::SUB_CLASS_OF).unwrap();
        let leaf = builder.intern_iri(&format!("{EX}Leaf")).unwrap();
        let root = builder.intern_iri(&format!("{EX}Root")).unwrap();
        let active_a = builder.intern_iri(&format!("{EX}active-a")).unwrap();
        let active_b = builder.intern_iri(&format!("{EX}active-b")).unwrap();
        builder.push_quad(leaf, subclass, root, None).unwrap();
        builder.push_quad(active_a, rdf_type, leaf, None).unwrap();
        builder.push_quad(active_a, rdf_type, root, None).unwrap();
        builder.push_quad(active_b, rdf_type, leaf, None).unwrap();

        for index in 0..512usize {
            let class = builder
                .intern_iri(&format!("{EX}unrelated-class-{index}"))
                .unwrap();
            let subject = builder
                .intern_iri(&format!("{EX}unrelated-subject-{index}"))
                .unwrap();
            builder.push_quad(subject, rdf_type, class, None).unwrap();
        }

        let dataset = builder.freeze().expect("fixture freezes");
        let view = ClassMembershipView::new(Arc::clone(&dataset));
        view.prepare();

        assert_eq!(
            view.dimensions(),
            [2, 3, 1, 1, 1, 2],
            "unrelated asserted roots must not survive in the compact index"
        );
        assert_eq!(
            view.instances_of(root).collect::<Vec<_>>(),
            vec![active_a, active_b],
            "direct-plus-derived membership stays unique"
        );
        assert_eq!(
            view.quads().count(),
            dataset.quad_count() + 1,
            "only active-b gains one virtual root type"
        );
    }

    #[test]
    fn rdf12_side_tables_are_forwarded_verbatim() {
        let mut builder = RdfDatasetBuilder::new();
        let s = builder.intern_iri(&format!("{EX}s")).unwrap();
        let p = builder.intern_iri(&format!("{EX}p")).unwrap();
        let o = builder.intern_iri(&format!("{EX}o")).unwrap();
        let triple = builder.intern_triple(s, p, o).unwrap();
        let reifier = builder.intern_iri(&format!("{EX}r")).unwrap();
        let annotation_p = builder.intern_iri(&format!("{EX}source")).unwrap();
        let annotation_o = builder
            .intern_literal(::purrdf_rdf::RdfLiteral::simple("test"))
            .unwrap();
        builder.push_reifier(reifier, triple).unwrap();
        builder
            .push_annotation(reifier, annotation_p, annotation_o)
            .unwrap();
        let dataset = builder.freeze().expect("fixture freezes");
        let view = ClassMembershipView::new(Arc::clone(&dataset));
        assert_eq!(
            view.reifier_quads().collect::<Vec<_>>(),
            dataset.reifier_quads().collect::<Vec<_>>()
        );
        assert_eq!(
            view.annotation_quads().collect::<Vec<_>>(),
            dataset.annotation_quads().collect::<Vec<_>>()
        );
        assert_eq!(view.resolve(triple), dataset.resolve(triple));
    }

    #[test]
    fn blank_resources_and_triple_term_classes_participate_in_membership() {
        let mut builder = RdfDatasetBuilder::new();
        let rdf_type = builder.intern_iri(rdf::TYPE).unwrap();
        let subclass = builder.intern_iri(rdfs::SUB_CLASS_OF).unwrap();
        let base_s = builder
            .intern_iri(&format!("{EX}embedded-subject"))
            .unwrap();
        let base_p = builder
            .intern_iri(&format!("{EX}embedded-predicate"))
            .unwrap();
        let base_o = builder.intern_iri(&format!("{EX}embedded-object")).unwrap();
        let iri_subject = builder.intern_iri(&format!("{EX}iri-subject")).unwrap();
        let triple_class = builder.intern_triple(base_o, base_p, base_s).unwrap();
        let blank_subject = builder
            .intern_blank("subject", BlankScope::DEFAULT)
            .unwrap();
        let blank_class = builder.intern_blank("class", BlankScope::DEFAULT).unwrap();
        let leaf = builder.intern_iri(&format!("{EX}Leaf")).unwrap();
        builder
            .push_quad(leaf, subclass, triple_class, None)
            .unwrap();
        builder
            .push_quad(leaf, subclass, blank_class, None)
            .unwrap();
        builder
            .push_quad(iri_subject, rdf_type, leaf, None)
            .unwrap();
        builder
            .push_quad(blank_subject, rdf_type, leaf, None)
            .unwrap();
        let view = ClassMembershipView::new(builder.freeze().expect("fixture freezes"));

        assert!(view.is_instance(iri_subject, triple_class));
        assert!(view.is_instance(blank_subject, blank_class));
        assert_eq!(
            view.quads_for_pattern(
                Some(iri_subject),
                Some(rdf_type),
                Some(triple_class),
                GraphMatch::Default,
            )
            .count(),
            1
        );
        assert_eq!(
            view.quads_for_pattern(
                Some(blank_subject),
                Some(rdf_type),
                Some(blank_class),
                GraphMatch::Default,
            )
            .count(),
            1
        );

        let targets = crate::sparql::eval_target_view(
            &view,
            "SELECT ?this WHERE { ?this a ?class . FILTER(isTriple(?class)) }",
            &[],
        )
        .expect("SPARQL sees the virtual triple-term class");
        assert_eq!(
            targets,
            vec![
                crate::term::term_id_to_native(view.base(), iri_subject),
                crate::term::term_id_to_native(view.base(), blank_subject),
            ]
        );
    }

    #[test]
    fn diamond_derivations_and_insertion_order_are_unique_and_deterministic() {
        fn build(reverse: bool) -> ClassMembershipView {
            let mut builder = RdfDatasetBuilder::new();
            let rdf_type = builder.intern_iri(rdf::TYPE).unwrap();
            let subclass = builder.intern_iri(rdfs::SUB_CLASS_OF).unwrap();
            let leaf = builder.intern_iri(&format!("{EX}Leaf")).unwrap();
            let left = builder.intern_iri(&format!("{EX}Left")).unwrap();
            let right = builder.intern_iri(&format!("{EX}Right")).unwrap();
            let top = builder.intern_iri(&format!("{EX}Top")).unwrap();
            let subject = builder.intern_iri(&format!("{EX}subject")).unwrap();
            let mut rows = vec![
                (leaf, subclass, left),
                (leaf, subclass, right),
                (left, subclass, top),
                (right, subclass, top),
                (subject, rdf_type, leaf),
                (subject, rdf_type, top),
            ];
            if reverse {
                rows.reverse();
            }
            for (s, p, o) in rows {
                builder.push_quad(s, p, o, None).unwrap();
            }
            ClassMembershipView::new(builder.freeze().expect("fixture freezes"))
        }

        let forward = build(false);
        let reverse = build(true);
        let forward_rows: Vec<_> = forward.quads().collect();
        let reverse_rows: Vec<_> = reverse.quads().collect();
        assert_eq!(forward_rows, reverse_rows);
        assert_eq!(forward_rows, forward.quads().collect::<Vec<_>>());

        let rdf_type = forward
            .term_id_by_value(&TermValue::iri(rdf::TYPE))
            .expect("resident dictionary read")
            .expect("rdf:type is interned");
        let top = forward
            .term_id_by_value(&TermValue::iri(format!("{EX}Top")))
            .expect("resident dictionary read")
            .expect("top is interned");
        let subject = forward
            .term_id_by_value(&TermValue::iri(format!("{EX}subject")))
            .expect("resident dictionary read")
            .expect("subject is interned");
        assert_eq!(
            forward
                .quads_for_pattern(
                    Some(subject),
                    Some(rdf_type),
                    Some(top),
                    GraphMatch::Default,
                )
                .count(),
            1
        );
    }

    fn row_key(quad: QuadIds) -> (usize, usize, usize, Option<usize>) {
        (
            quad.s.index(),
            quad.p.index(),
            quad.o.index(),
            quad.g.map(TermId::index),
        )
    }

    fn eager_oracle(dataset: &RdfDataset, rdf_type: TermId, subclass: TermId) -> Vec<QuadIds> {
        let mut parents: BTreeMap<TermId, BTreeSet<TermId>> = BTreeMap::new();
        let mut asserted_types = BTreeSet::new();
        let mut rows: Vec<_> = dataset.quads().collect();
        for quad in dataset.quads().filter(|quad| quad.g.is_none()) {
            if quad.p == rdf_type {
                asserted_types.insert((quad.s, quad.o));
            } else if quad.p == subclass {
                parents.entry(quad.s).or_default().insert(quad.o);
            }
        }

        let mut virtual_rows = BTreeSet::new();
        for &(subject, exact_class) in &asserted_types {
            let mut seen = BTreeSet::from([exact_class]);
            let mut frontier = vec![exact_class];
            while let Some(class) = frontier.pop() {
                for &parent in parents.get(&class).into_iter().flatten() {
                    if seen.insert(parent) {
                        frontier.push(parent);
                        if !asserted_types.contains(&(subject, parent)) {
                            virtual_rows.insert((subject, parent));
                        }
                    }
                }
            }
        }
        rows.extend(virtual_rows.into_iter().map(|(s, o)| QuadIds {
            s,
            p: rdf_type,
            o,
            g: None,
        }));
        rows
    }

    fn matches_pattern(
        quad: QuadIds,
        s: Option<TermId>,
        p: Option<TermId>,
        o: Option<TermId>,
        g: GraphMatch,
    ) -> bool {
        s.is_none_or(|bound| quad.s == bound)
            && p.is_none_or(|bound| quad.p == bound)
            && o.is_none_or(|bound| quad.o == bound)
            && g.matches(quad.g)
    }

    fn property_config() -> Config {
        Config::with_cases(96)
    }

    prop_test! {
        #![prop_config(property_config())]

        #[test]
        fn every_probe_shape_matches_an_eager_oracle(
            class_count in 1usize..=5,
            subject_count in 1usize..=4,
            subclass_bits in prop::collection::vec(any::<bool>(), 25),
            type_bits in prop::collection::vec(any::<bool>(), 20),
            named_subclass_bits in prop::collection::vec(any::<bool>(), 25),
            named_type_bits in prop::collection::vec(any::<bool>(), 20),
            reverse in any::<bool>(),
        ) {
            let mut builder = RdfDatasetBuilder::new();
            let rdf_type = builder.intern_iri(rdf::TYPE).unwrap();
            let subclass = builder.intern_iri(rdfs::SUB_CLASS_OF).unwrap();
            let other_predicate = builder.intern_iri(&format!("{EX}other")).unwrap();
            let graph = builder.intern_iri(&format!("{EX}named")).unwrap();
            let classes: Vec<_> = (0..class_count)
                .map(|index| builder.intern_iri(&format!("{EX}class-{index}")).unwrap())
                .collect();
            let subjects: Vec<_> = (0..subject_count)
                .map(|index| builder.intern_iri(&format!("{EX}subject-{index}")).unwrap())
                .collect();
            builder.declare_named_graph(graph).unwrap();
            let mut rows = Vec::new();
            for child in 0..class_count {
                for parent in 0..class_count {
                    let bit = child * 5 + parent;
                    if subclass_bits[bit] {
                        rows.push((classes[child], subclass, classes[parent], None));
                    }
                    if named_subclass_bits[bit] {
                        rows.push((classes[child], subclass, classes[parent], Some(graph)));
                    }
                }
            }
            for (subject_index, &subject) in subjects.iter().enumerate() {
                for (class_index, &class) in classes.iter().enumerate() {
                    let bit = subject_index * 5 + class_index;
                    if type_bits[bit] {
                        rows.push((subject, rdf_type, class, None));
                    }
                    if named_type_bits[bit] {
                        rows.push((subject, rdf_type, class, Some(graph)));
                    }
                }
                rows.push((subject, other_predicate, classes[0], None));
            }
            if reverse {
                rows.reverse();
            }
            for (s, p, o, g) in rows {
                builder.push_quad(s, p, o, g).unwrap();
            }

            let dataset = builder.freeze().expect("generated dataset freezes");
            let oracle = eager_oracle(&dataset, rdf_type, subclass);
            let view = ClassMembershipView::new(Arc::clone(&dataset));
            view.prepare();
            assert!(std::ptr::eq(view.base().as_ref(), dataset.as_ref()));

            let subject_choices = [None, Some(subjects[0]), Some(classes[0])];
            let predicate_choices = [None, Some(rdf_type), Some(other_predicate)];
            let object_choices = [None, Some(classes[0]), Some(subjects[0])];
            let graph_choices = [GraphMatch::Any, GraphMatch::Default, GraphMatch::Named(graph)];

            for s in subject_choices {
                for p in predicate_choices {
                    for o in object_choices {
                        for g in graph_choices {
                            let actual: Vec<_> = view.quads_for_pattern(s, p, o, g).collect();
                            let repeated: Vec<_> = view.quads_for_pattern(s, p, o, g).collect();
                            assert_eq!(actual, repeated, "probe ordering must be deterministic");

                            let plan = view.probe_plan(s.is_some(), p.is_some(), o.is_some(), g);
                            let planned: Vec<_> = view
                                .quads_for_pattern_with_plan(&plan, s, p, o, g)
                                .collect();
                            assert_eq!(actual, planned, "planned and ordinary probes diverged");

                            let mut actual_keys: Vec<_> = actual.iter().copied().map(row_key).collect();
                            let actual_len = actual_keys.len();
                            actual_keys.sort_unstable();
                            actual_keys.dedup();
                            assert_eq!(actual_len, actual_keys.len(), "probe emitted a duplicate row");

                            let mut expected: Vec<_> = oracle
                                .iter()
                                .copied()
                                .filter(|quad| matches_pattern(*quad, s, p, o, g))
                                .map(row_key)
                                .collect();
                            expected.sort_unstable();
                            expected.dedup();
                            assert_eq!(actual_keys, expected, "probe differed from eager closure");
                            assert!(
                                view.cardinality_estimate(s, p, o, g) >= u64::try_from(actual_len).unwrap(),
                                "cardinality estimate must be a sound upper bound"
                            );
                        }
                    }
                }
            }
        }
    }
}
