// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::{convert::Infallible, fmt};

use purrdf_core::{
    DatasetView, DeltaDatasetView, DeltaViewId, GraphMatch, GraphSelector, MutableDataset,
    QuadValues, RecordKind, RecordValues, TermValue, ViewLimits,
    collections::{ListVocab, try_build_rdf_list},
    ir::NativeBuildError,
};
use purrdf_iri::vocab::rdf;
use purrdf_lex::allocation::Resident;
use thin_rust_error::StructuredError;

use super::{
    Cardinality, Fault, Field, FieldFault, Mapping, ReadError, ResourceModel, ResourceRef,
    read::{EditRead, OriginalField, read_for_edit, term},
    text, validate_resource,
    write::encode_fields,
};

/// A typed resource and the exact graph facts observed before editing.
pub struct ResourceEdit<'a, T> {
    /// Change declared fields through the same model used to read the resource.
    pub value: T,
    mapping: &'a Mapping<'a>,
    reference: &'a ResourceRef<T>,
    original: Vec<OriginalField>,
    encoded: Vec<Option<Vec<TermValue>>>,
}

purrdf_hash::debug_non_exhaustive!(['a, T: fmt::Debug] ResourceEdit<'a, T> { value });

/// A by-value patch bound to a resource and its affected field facts.
#[derive(Debug)]
pub struct ResourceEditPlan<'a, T> {
    mapping: &'a Mapping<'a>,
    reference: &'a ResourceRef<T>,
    checks: Vec<FieldCheck>,
    remove: Vec<RecordValues>,
    insert: Vec<RecordValues>,
    fresh: Vec<TermValue>,
}

#[derive(Debug)]
struct FieldCheck {
    index: usize,
    predicate: TermValue,
    original: OriginalField,
}

/// Failure preparing or publishing a typed resource edit.
#[derive(Debug)]
#[non_exhaustive]
pub enum EditError {
    /// A field conflict or an invalid typed value.
    Resource(Fault),
    /// Original native validation or storage failure.
    Native(NativeBuildError),
    /// The exact resource class assertion is no longer present.
    ResourceMissing,
    /// Supplied provenance does not describe an added assertion.
    Claim(&'static str),
}

thin_rust_error::variant_from!(EditError { Resource(Fault), Native(NativeBuildError) });
thin_rust_error::error_sources!(EditError, Resource, Native);

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Resource(error) => error.fmt(f),
            Self::Native(error) => error.fmt(f),
            Self::ResourceMissing => {
                f.write_str("the mapped resource class assertion is no longer present")
            }
            Self::Claim(reason) => f.write_str(reason),
        }
    }
}

impl StructuredError for EditError {
    thin_rust_error::error_visit! {
        Resource(cause) => "rdf-resource-edit" { "cause" => Cause(cause) },
        Native(cause) => "rdf-resource-edit-native" { "cause" => Cause(cause) },
        ResourceMissing => "rdf-resource-edit-resource-missing" {},
        Claim(reason) => "rdf-resource-edit-claim" { "reason" => Text(reason) },
    }
}

/// Open a resource in one exact graph and bind subsequent edits to the
/// original ordinary facts. The view need not stay alive after this returns.
/// It must present one consistent state for the call, as every read of a
/// [`DatasetView`] does; the recorded facts and the model come from that state,
/// and [`ResourceEditPlan::apply`] refuses any later change to them.
///
/// # Errors
/// Returns the native read, typed field, or initial encoding refusal.
pub fn open_resource_edit<'a, D: DatasetView, T: ResourceModel>(
    view: &D,
    mapping: &'a Mapping<'a>,
    reference: &'a ResourceRef<T>,
) -> Result<Option<ResourceEdit<'a, T>>, ReadError<D::ReadError>> {
    let Some(EditRead { value, original }) = read_for_edit(view, mapping, reference)? else {
        return Ok(None);
    };
    let encoded = normalized_fields(mapping, reference, &value)?;
    Ok(Some(ResourceEdit {
        value,
        mapping,
        reference,
        original,
        encoded,
    }))
}

impl<'a, T: ResourceModel> ResourceEdit<'a, T> {
    /// Plan only changed ordinary assertions. A changed list gets new cells
    /// rather than rewriting its old spine, which may belong to other heads.
    /// A field cannot change a first or rest row on an opened list cell or
    /// its terminator, even when the list is empty or its head is replaced.
    /// The factory supplies a fresh native cell for each new list member.
    ///
    /// # Errors
    /// Returns an incompatible typed value, a retained-spine conflict,
    /// an invalid fresh cell or a storage refusal.
    pub fn plan(
        self,
        mut list_cell: impl FnMut(&Field<'_>, usize) -> Result<TermValue, Fault>,
    ) -> Result<ResourceEditPlan<'a, T>, Fault> {
        let updated = normalized_fields(self.mapping, self.reference, &self.value)?;
        self.check_retained_spine(&updated)?;
        let mut plan = ResourceEditPlan {
            mapping: self.mapping,
            reference: self.reference,
            checks: Vec::new(),
            remove: Vec::new(),
            insert: Vec::new(),
            fresh: Vec::new(),
        };
        for (index, ((original, initial), updated)) in self
            .original
            .into_iter()
            .zip(self.encoded)
            .zip(updated)
            .enumerate()
        {
            if fields_equal(initial.as_deref(), updated.as_deref())? {
                continue;
            }
            let Some(updated) = updated else {
                return Err(Fault::Mapping("an edited field was not encoded"));
            };
            plan.add_field(index, original, &updated, &mut list_cell)?;
        }
        Ok(plan)
    }

    fn check_retained_spine(&self, updated: &[Option<Vec<TermValue>>]) -> Result<(), Fault> {
        // The first list-edge field this edit changes, and the first one that
        // adds an object its original assertions did not carry.
        let mut changed = None;
        let mut added = None;
        for (field, ((original, initial), updated)) in self
            .mapping
            .fields()
            .iter()
            .zip(self.original.iter().zip(&self.encoded).zip(updated))
        {
            if !is_list_edge(field.predicate) {
                continue;
            }
            let Some(values) = updated.as_deref() else {
                continue;
            };
            if fields_equal(initial.as_deref(), Some(values))?
                || !changes_assertions(field, original, values)?
            {
                continue;
            }
            changed = changed.or(Some(field));
            if added.is_none() {
                for value in values {
                    if !contains_sorted(&original.objects, value)? {
                        added = Some(field);
                        break;
                    }
                }
            }
        }
        let Some(changed) = changed else {
            return Ok(());
        };
        let subject = self.reference.subject();
        // The terminator ends every list in the graph, so an edit may not give
        // it a first or rest edge, whatever this mapping declares. Removing an
        // edge it already carries repairs it, and an untouched stray edge is
        // not this edit's to refuse.
        let terminator_edge =
            added.filter(|_| matches!(subject, TermValue::Iri(iri) if iri == rdf::NIL));
        let mut is_cell = false;
        for cell in self.original.iter().flat_map(|field| &field.cells) {
            if cell.identity.try_eq(subject)? {
                is_cell = true;
                break;
            }
        }
        if let Some(field) = terminator_edge.or_else(|| is_cell.then_some(changed)) {
            return Err(Fault::field(
                subject,
                self.reference.graph(),
                field,
                FieldFault::ListIdentity,
            ));
        }
        Ok(())
    }
}

/// Whether a predicate is one of the two edges of a list cell.
fn is_list_edge(predicate: &str) -> bool {
    matches!(predicate, rdf::FIRST | rdf::REST)
}

/// Equality of two normalized encodings through the fallible term comparison.
fn fields_equal(a: Option<&[TermValue]>, b: Option<&[TermValue]>) -> Result<bool, Fault> {
    match (a, b) {
        (None, None) => Ok(true),
        (Some(a), Some(b)) => terms_equal(a, b),
        _ => Ok(false),
    }
}

fn terms_equal(a: &[TermValue], b: &[TermValue]) -> Result<bool, Fault> {
    if a.len() != b.len() {
        return Ok(false);
    }
    for (a, b) in a.iter().zip(b) {
        if !a.try_eq(b)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Sort and deduplicate terms, returning the first comparison storage refusal.
pub(super) fn sort_terms(values: &mut Vec<TermValue>) -> Result<(), Fault> {
    purrdf_lex::walk::try_sort_unstable_by(values, TermValue::try_cmp)?;
    purrdf_lex::walk::try_dedup_by(values, TermValue::try_eq)?;
    Ok(())
}

/// Membership in a term slice ordered by [`sort_terms`].
fn contains_sorted(sorted: &[TermValue], value: &TermValue) -> Result<bool, Fault> {
    let (mut low, mut high) = (0, sorted.len());
    while low < high {
        let middle = low + (high - low) / 2;
        match sorted[middle].try_cmp(value)? {
            std::cmp::Ordering::Equal => return Ok(true),
            std::cmp::Ordering::Less => low = middle + 1,
            std::cmp::Ordering::Greater => high = middle,
        }
    }
    Ok(false)
}

fn changes_assertions(
    field: &Field<'_>,
    original: &OriginalField,
    updated: &[TermValue],
) -> Result<bool, Fault> {
    if field.cardinality == Cardinality::List {
        if original.cells.len() != updated.len() {
            return Ok(true);
        }
        for (cell, member) in original.cells.iter().zip(updated) {
            if !cell.member.try_eq(member)? {
                return Ok(true);
            }
        }
        Ok(false)
    } else {
        Ok(!terms_equal(&original.objects, updated)?)
    }
}

impl<T> ResourceEditPlan<'_, T> {
    /// An empty plan reads and mutates nothing when applied without claims.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.checks.is_empty()
    }

    /// Exact new ordinary rows, including the new spine of a changed list.
    /// Explicit replacement claims may target these rows only.
    pub fn ordinary_additions(&self) -> &[RecordValues] {
        &self.insert
    }

    /// Apply this plan and any explicitly supplied new reifier or annotation rows.
    ///
    /// An annotation must name a reifier supplied by this call. A replacement
    /// reifier must have no existing bindings or annotations in this graph.
    /// Untouched field assertions, original claims, and unrelated graph
    /// declarations keep their physical identity.
    ///
    /// # Errors
    /// Refuses stale affected facts, missing class, claims outside this patch,
    /// and native validation or admission. On refusal no record is changed.
    pub fn apply(
        &self,
        dataset: &mut MutableDataset,
        claims: &[RecordValues],
    ) -> Result<(), EditError> {
        self.apply_with_limits(dataset, claims, ViewLimits::default())
    }

    /// [`Self::apply`] with the retention ceilings of the snapshot that checks
    /// the affected facts. Use it when the dataset is larger than the default
    /// ceilings admit.
    ///
    /// # Errors
    /// The refusals of [`Self::apply`], and a native refusal when the snapshot
    /// exceeds `limits`.
    pub fn apply_with_limits(
        &self,
        dataset: &mut MutableDataset,
        claims: &[RecordValues],
        limits: ViewLimits,
    ) -> Result<(), EditError> {
        if self.is_empty() {
            return if claims.is_empty() {
                Ok(())
            } else {
                Err(EditError::Claim("an empty edit has no replacement targets"))
            };
        }
        let view = dataset
            .snapshot_view_with_limits(limits)
            .map_err(NativeBuildError::from)?;
        let graph = self.check_snapshot(&view)?;
        self.check_claims(&view, graph, claims)?;
        drop(view);
        let graph_value = graph_value(self.reference.graph());
        if claims.is_empty() {
            dataset.apply_record_patch(graph_value, &self.remove, &self.insert, &self.fresh)?;
        } else {
            let mut rows = Vec::new();
            for row in self.insert.iter().chain(claims) {
                let q = &row.quad;
                Resident::push(&mut rows, record(row.kind, &q.s, &q.p, &q.o, q.g.as_ref())?)
                    .map_err(Fault::from)?;
            }
            dataset.apply_record_patch(graph_value, &self.remove, &rows, &self.fresh)?;
        }
        Ok(())
    }

    fn add_field(
        &mut self,
        index: usize,
        original: OriginalField,
        updated: &[TermValue],
        list_cell: &mut impl FnMut(&Field<'_>, usize) -> Result<TermValue, Fault>,
    ) -> Result<(), Fault> {
        let field = &self.mapping.fields()[index];
        if !changes_assertions(field, &original, updated)? {
            return Ok(());
        }
        let predicate = iri(field.predicate)?;
        if field.cardinality == Cardinality::List {
            self.replace_list(field, &predicate, &original.objects, updated, list_cell)?;
        } else {
            self.diff_values(&predicate, &original.objects, updated)?;
        }
        Resident::push(
            &mut self.checks,
            FieldCheck {
                index,
                predicate,
                original,
            },
        )?;
        Ok(())
    }

    fn diff_values(
        &mut self,
        predicate: &TermValue,
        original: &[TermValue],
        updated: &[TermValue],
    ) -> Result<(), Fault> {
        let subject = self.reference.subject();
        let graph = graph_value(self.reference.graph());
        for old in original {
            if !contains_sorted(updated, old)? {
                Resident::push(&mut self.remove, ordinary(subject, predicate, old, graph)?)?;
            }
        }
        for new in updated {
            if !contains_sorted(original, new)? {
                Resident::push(&mut self.insert, ordinary(subject, predicate, new, graph)?)?;
            }
        }
        Ok(())
    }

    fn replace_list(
        &mut self,
        field: &Field<'_>,
        predicate: &TermValue,
        heads: &[TermValue],
        updated: &[TermValue],
        list_cell: &mut impl FnMut(&Field<'_>, usize) -> Result<TermValue, Fault>,
    ) -> Result<(), Fault> {
        let subject = self.reference.subject();
        let graph = self.reference.graph();
        let graph_value = graph_value(graph);
        let first_cell = self.fresh.len();
        for index in 0..updated.len() {
            let cell = list_cell(field, index)?;
            if validate_resource(&cell).is_err() {
                return Err(Fault::field(subject, graph, field, FieldFault::ListCell));
            }
            Resident::push(&mut self.fresh, cell)?;
        }
        let cells = &self.fresh[first_cell..];
        let vocab = list_vocabulary()?;
        let borrowed = ListVocab {
            first: &vocab.first,
            rest: &vocab.rest,
            nil: &vocab.nil,
        };
        let head = try_build_rdf_list(
            updated,
            &borrowed,
            |index| Ok::<_, Fault>(&cells[index]),
            |s, p, o| {
                Resident::push(&mut self.insert, ordinary(s, p, o, graph_value)?)?;
                Ok(())
            },
        )?;
        for old in heads {
            Resident::push(
                &mut self.remove,
                ordinary(subject, predicate, old, graph_value)?,
            )?;
        }
        Resident::push(
            &mut self.insert,
            ordinary(subject, predicate, head, graph_value)?,
        )?;
        Ok(())
    }

    fn check_snapshot(
        &self,
        view: &DeltaDatasetView,
    ) -> Result<GraphMatch<DeltaViewId>, EditError> {
        let Some(graph) = resident(self.reference.graph().resolve(view)) else {
            return Err(EditError::ResourceMissing);
        };
        let Some(subject) = lookup(view, self.reference.subject()) else {
            return Err(EditError::ResourceMissing);
        };
        let ty = iri(rdf::TYPE)?;
        let class = iri(self.mapping.class())?;
        if !lookup(view, &ty)
            .zip(lookup(view, &class))
            .is_some_and(|(p, o)| {
                view.quads_for_pattern(Some(subject), Some(p), Some(o), graph)
                    .next()
                    .is_some()
            })
        {
            return Err(EditError::ResourceMissing);
        }
        for check in &self.checks {
            let field = &self.mapping.fields()[check.index];
            if !match_objects(
                view,
                graph,
                subject,
                &check.predicate,
                &check.original.objects,
            )? || (field.cardinality == Cardinality::List
                && !match_spine(view, graph, &check.original)?)
            {
                return Err(Fault::field(
                    self.reference.subject(),
                    self.reference.graph(),
                    field,
                    FieldFault::Conflict,
                )
                .into());
            }
        }
        Ok(graph)
    }

    fn check_claims(
        &self,
        view: &DeltaDatasetView,
        graph: GraphMatch<DeltaViewId>,
        claims: &[RecordValues],
    ) -> Result<(), EditError> {
        if claims.is_empty() {
            return Ok(());
        }
        let graph_value = graph_value(self.reference.graph());
        for claim in claims {
            let q = &claim.quad;
            if q.g.as_ref() != graph_value {
                return Err(EditError::Claim(
                    "a replacement claim must name the selected graph",
                ));
            }
            match claim.kind {
                RecordKind::Reifier => {
                    if !self.targets_addition(&q.o)? {
                        return Err(EditError::Claim(
                            "a replacement claim must target an added assertion",
                        ));
                    }
                    if lookup(view, &q.s).is_some_and(|id| {
                        view.reifier_quads_of(id).any(|row| graph.matches(row.g))
                            || view
                                .annotations_of_with_graph(id)
                                .any(|(_, _, g)| graph.matches(g))
                    }) {
                        return Err(EditError::Claim(
                            "a replacement reifier already owns statement metadata in this graph",
                        ));
                    }
                }
                RecordKind::Annotation => {
                    if !claims
                        .iter()
                        .any(|binding| binding.kind == RecordKind::Reifier && binding.quad.s == q.s)
                    {
                        return Err(EditError::Claim(
                            "an annotation must name a supplied replacement reifier",
                        ));
                    }
                }
                _ => {
                    return Err(EditError::Claim(
                        "replacement claims must be reifier or annotation records",
                    ));
                }
            }
        }
        Ok(())
    }

    fn targets_addition(&self, target: &TermValue) -> Result<bool, Fault> {
        let TermValue::Triple { s, p, o } = target else {
            return Ok(false);
        };
        let object = o.language_identity()?;
        for record in &self.insert {
            let q = &record.quad;
            if q.s.try_eq(s)? && q.p.try_eq(p)? && q.o.try_eq(object.as_ref())? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn normalized_fields<T: ResourceModel>(
    mapping: &Mapping<'_>,
    reference: &ResourceRef<T>,
    value: &T,
) -> Result<Vec<Option<Vec<TermValue>>>, Fault> {
    let mut writer = encode_fields(mapping, reference, value)?;
    for (field, values) in mapping.fields().iter().zip(&mut writer.fields) {
        if let Some(values) = values {
            for value in values.iter_mut() {
                if let std::borrow::Cow::Owned(identity) =
                    value.language_identity().map_err(Fault::from)?
                {
                    *value = identity;
                }
            }
            if field.cardinality == Cardinality::Set {
                sort_terms(values)?;
            }
        }
    }
    Ok(writer.fields)
}

fn match_objects(
    view: &DeltaDatasetView,
    graph: GraphMatch<DeltaViewId>,
    subject: DeltaViewId,
    predicate: &TermValue,
    expected: &[TermValue],
) -> Result<bool, EditError> {
    let Some(predicate) = lookup(view, predicate) else {
        return Ok(expected.is_empty());
    };
    let mut remaining = expected.len();
    for row in view.quads_for_pattern(Some(subject), Some(predicate), None, graph) {
        if remaining == 0 {
            return Ok(false);
        }
        if !contains_sorted(expected, &term(view, row.o).map_err(read_error)?)? {
            return Ok(false);
        }
        remaining -= 1;
    }
    Ok(remaining == 0)
}

fn match_spine(
    view: &DeltaDatasetView,
    graph: GraphMatch<DeltaViewId>,
    original: &OriginalField,
) -> Result<bool, EditError> {
    let vocabulary = list_vocabulary()?;
    for (index, cell) in original.cells.iter().enumerate() {
        let Some(id) = lookup(view, &cell.identity) else {
            return Ok(false);
        };
        let next = original
            .cells
            .get(index + 1)
            .map_or(&vocabulary.nil, |cell| &cell.identity);
        if !match_objects(
            view,
            graph,
            id,
            &vocabulary.first,
            std::slice::from_ref(&cell.member),
        )? || !match_objects(
            view,
            graph,
            id,
            &vocabulary.rest,
            std::slice::from_ref(next),
        )? {
            return Ok(false);
        }
    }
    let Some(nil) = lookup(view, &vocabulary.nil) else {
        return Ok(false);
    };
    Ok(match_objects(view, graph, nil, &vocabulary.first, &[])?
        && match_objects(view, graph, nil, &vocabulary.rest, &[])?)
}

fn list_vocabulary() -> Result<ListVocab<TermValue>, Fault> {
    Ok(ListVocab {
        first: iri(rdf::FIRST)?,
        rest: iri(rdf::REST)?,
        nil: iri(rdf::NIL)?,
    })
}

fn graph_value(graph: &GraphSelector) -> Option<&TermValue> {
    match graph {
        GraphSelector::Named(value) => Some(value),
        GraphSelector::Default => None,
        GraphSelector::Any => unreachable!("resource references admit only exact graph selectors"),
    }
}

fn record(
    kind: RecordKind,
    s: &TermValue,
    p: &TermValue,
    o: &TermValue,
    g: Option<&TermValue>,
) -> Result<RecordValues, Fault> {
    Ok(RecordValues {
        kind,
        quad: QuadValues {
            s: s.try_clone()?,
            p: p.try_clone()?,
            o: o.try_clone()?,
            g: g.map(TermValue::try_clone).transpose()?,
        },
    })
}

fn ordinary(
    s: &TermValue,
    p: &TermValue,
    o: &TermValue,
    g: Option<&TermValue>,
) -> Result<RecordValues, Fault> {
    record(RecordKind::Ordinary, s, p, o, g)
}

fn iri(value: &str) -> Result<TermValue, Fault> {
    Ok(TermValue::Iri(text(value)?))
}

fn resident<T>(value: Result<T, Infallible>) -> T {
    match value {
        Ok(value) => value,
        Err(never) => match never {},
    }
}

fn lookup(view: &DeltaDatasetView, value: &TermValue) -> Option<DeltaViewId> {
    resident(view.term_id_by_value(value))
}

fn read_error(error: ReadError<Infallible>) -> EditError {
    match error {
        ReadError::Resource(fault) => fault.into(),
        ReadError::Dataset(never) => match never {},
        ReadError::ForeignTerm => NativeBuildError::from(purrdf_core::RdfDiagnostic::error(
            "rdf-ir-edit-foreign-term",
            "a native edit snapshot returned a foreign term",
        ))
        .into(),
    }
}
