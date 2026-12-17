// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_core::{
    DatasetView, GraphMatch, QuadIds, QuadValues, RecordKind, RecordValues, TermRef, TermValue,
    collections::{RdfListWalk, SoleObject},
};
use purrdf_iri::vocab::rdf;
use purrdf_lex::allocation::{Memory, Resident, StorageError};

use super::{
    Cardinality, Fault, Field, ListCell, ListLayer, ListSpine, Mapping, ReadError, ReadResource,
    Reification, ResourceModel, ResourceRef, ResourceTerm, StatementLayer, copy_graph,
    error::FieldFault, text,
};

/// A read of the declared fields in one already selected graph.
pub struct ResourceReader<'a, D: DatasetView> {
    view: &'a D,
    pub(super) mapping: &'a Mapping<'a>,
    subject: D::Id,
    class_assertion: (D::Id, D::Id),
    graph: GraphMatch<D::Id>,
    subject_value: &'a TermValue,
    graph_value: &'a purrdf_core::GraphSelector,
    predicates: Vec<Option<D::Id>>,
    taken: Vec<bool>,
    originals: Option<Vec<OriginalField>>,
    lists: Vec<ListSpine>,
    list_predicates: [Option<D::Id>; 2],
    cell_ids: Vec<D::Id>,
}

purrdf_hash::debug_non_exhaustive!(['a, D: DatasetView] ResourceReader<'a, D> { subject, graph });

type SelectedField<'a, Id> = (usize, Field<'a>, Option<Id>);

struct CountedObjects<Id> {
    first: Option<Id>,
    count: usize,
}

/// Read a resource in its exact requested graph, returning no resource if the
/// mapped class is not asserted for that subject in that graph.
///
/// Only ordinary assertions feed mapped fields and RDF collection cells.
/// The native reification layer is separate from the typed field values.
///
/// # Errors
/// Preserves the backing view's original failure even when it stops an
/// iterator early, or returns a localized mapping or field refusal.
pub fn read_resource<D: DatasetView, T: ResourceModel>(
    view: &D,
    mapping: &Mapping<'_>,
    reference: &ResourceRef<T>,
) -> Result<Option<ReadResource<T>>, ReadError<D::ReadError>> {
    view.checked_read(|view| read_inner(view, mapping, reference))
        .map_err(ReadError::Dataset)?
}

fn read_inner<D: DatasetView, T: ResourceModel>(
    view: &D,
    mapping: &Mapping<'_>,
    reference: &ResourceRef<T>,
) -> Result<Option<ReadResource<T>>, ReadError<D::ReadError>> {
    let Some(mut reader) = open_reader(view, mapping, reference)? else {
        return Ok(None);
    };
    let value = T::read(&mut reader)?;
    reader.finish()?;
    let statements = reader.statements()?;
    Ok(Some(ReadResource { value, statements }))
}

#[derive(Debug, Default)]
pub(super) struct OriginalField {
    pub(super) objects: Vec<TermValue>,
    pub(super) cells: Vec<ListCell>,
}

pub(super) struct EditRead<T> {
    pub(super) value: T,
    pub(super) original: Vec<OriginalField>,
}

pub(super) fn read_for_edit<D: DatasetView, T: ResourceModel>(
    view: &D,
    mapping: &Mapping<'_>,
    reference: &ResourceRef<T>,
) -> Result<Option<EditRead<T>>, ReadError<D::ReadError>> {
    view.checked_read(|view| {
        let Some(mut reader) = open_reader(view, mapping, reference)? else {
            return Ok(None);
        };
        let mut fields = Vec::new();
        Memory::new(&mut Resident).reserve(&mut fields, mapping.fields().len())?;
        fields.resize_with(mapping.fields().len(), OriginalField::default);
        reader.originals = Some(fields);
        let value = T::read(&mut reader)?;
        reader.finish()?;
        let original = reader
            .originals
            .ok_or(Fault::Mapping("missing edit state"))?;
        Ok(Some(EditRead { value, original }))
    })
    .map_err(ReadError::Dataset)?
}

fn open_reader<'a, D: DatasetView, T>(
    view: &'a D,
    mapping: &'a Mapping<'a>,
    reference: &'a ResourceRef<T>,
) -> Result<Option<ResourceReader<'a, D>>, ReadError<D::ReadError>> {
    reference.check_class(mapping)?;
    let Some(graph) = reference
        .graph()
        .resolve(view)
        .map_err(ReadError::Dataset)?
    else {
        return Ok(None);
    };
    let Some(subject) = view
        .term_id_by_value(reference.subject())
        .map_err(ReadError::Dataset)?
    else {
        return Ok(None);
    };
    let Some(ty) = lookup(view, rdf::TYPE)? else {
        return Ok(None);
    };
    let Some(class) = lookup(view, mapping.class())? else {
        return Ok(None);
    };
    if !exists(view, subject, ty, class, graph)? {
        return Ok(None);
    }
    let mut predicates = Vec::new();
    let mut taken = Vec::new();
    Memory::new(&mut Resident).reserve(&mut predicates, mapping.fields().len())?;
    Memory::new(&mut Resident).reserve(&mut taken, mapping.fields().len())?;
    for field in mapping.fields() {
        Resident::push(&mut predicates, lookup(view, field.predicate)?)?;
        Resident::push(&mut taken, false)?;
    }
    Ok(Some(ResourceReader {
        view,
        mapping,
        subject,
        class_assertion: (ty, class),
        graph,
        subject_value: reference.subject(),
        graph_value: reference.graph(),
        predicates,
        taken,
        originals: None,
        lists: Vec::new(),
        list_predicates: [None; 2],
        cell_ids: Vec::new(),
    }))
}

fn lookup<D: DatasetView>(view: &D, iri: &str) -> Result<Option<D::Id>, ReadError<D::ReadError>> {
    view.find_iri(iri, ReadError::Dataset)
}

fn exists<D: DatasetView>(
    view: &D,
    subject: D::Id,
    predicate: D::Id,
    object: D::Id,
    graph: GraphMatch<D::Id>,
) -> Result<bool, ReadError<D::ReadError>> {
    view.checked_read(|view| {
        view.quads_for_subject_predicate(subject, predicate, Some(object), graph)
            .next()
            .is_some()
    })
    .map_err(ReadError::Dataset)
}

pub(super) fn term<D: DatasetView>(
    view: &D,
    id: D::Id,
) -> Result<TermValue, ReadError<D::ReadError>> {
    view.term_value_with_memory(
        id,
        &mut Memory::new(&mut Resident),
        ReadError::from,
        |error, _| ReadError::from(error),
    )
}

impl<'a, D: DatasetView> ResourceReader<'a, D> {
    /// Current selected graph.
    pub const fn graph(&self) -> &purrdf_core::GraphSelector {
        self.graph_value
    }

    /// Original resource subject.
    pub const fn subject(&self) -> &TermValue {
        self.subject_value
    }

    /// Read a mandatory scalar.
    ///
    /// # Errors
    /// Refuses cardinality, native read or value failures at the field.
    pub fn scalar<V: ResourceTerm>(
        &mut self,
        name: &'static str,
    ) -> Result<V, ReadError<D::ReadError>> {
        let (index, field, predicate) = self.field(name, Cardinality::Scalar)?;
        let CountedObjects { first, count } = self.count_objects(predicate)?;
        let id = first.filter(|_| count == 1).ok_or_else(|| {
            self.field_fault(
                &field,
                FieldFault::Cardinality {
                    expected: field.cardinality,
                    actual: count,
                },
            )
        })?;
        self.value(index, &field, id)
    }

    /// Read zero or one value.
    ///
    /// # Errors
    /// Refuses conflicting objects, native read or value failures at the field.
    pub fn optional<V: ResourceTerm>(
        &mut self,
        name: &'static str,
    ) -> Result<Option<V>, ReadError<D::ReadError>> {
        let (index, field, predicate) = self.field(name, Cardinality::Optional)?;
        let CountedObjects { first, count } = self.count_objects(predicate)?;
        if count > 1 {
            return Err(self.field_fault(
                &field,
                FieldFault::Cardinality {
                    expected: field.cardinality,
                    actual: count,
                },
            ));
        }
        first.map(|id| self.value(index, &field, id)).transpose()
    }

    /// Read an unordered set, returned in native term order.
    ///
    /// # Errors
    /// Propagates native read or conversion refusal. Equality is native term equality.
    pub fn set<V: ResourceTerm>(
        &mut self,
        name: &'static str,
    ) -> Result<Vec<V>, ReadError<D::ReadError>> {
        let (index, field, predicate) = self.field(name, Cardinality::Set)?;
        let mut terms = Vec::new();
        for id in self.objects(predicate) {
            Resident::push(&mut terms, term(self.view, id)?)?;
        }
        self.view.checked_read(|_| ()).map_err(ReadError::Dataset)?;
        super::edit::sort_terms(&mut terms)?;
        let mut values = Vec::new();
        Memory::new(&mut Resident).reserve(&mut values, terms.len())?;
        for term in terms {
            self.capture(index, &term)?;
            let value = V::from_term(term, field.value, self.graph())
                .map_err(|error| self.field_fault(&field, FieldFault::Value(error)))?;
            Resident::push(&mut values, value)?;
        }
        Ok(values)
    }

    /// Read an RDF list in the selected graph, preserving order and duplicates.
    ///
    /// # Errors
    /// Returns native read failures, a bad list head cardinality, malformed
    /// list cells or a failed field conversion.
    pub fn list<V: ResourceTerm>(
        &mut self,
        name: &'static str,
    ) -> Result<Vec<V>, ReadError<D::ReadError>> {
        let (index, field, predicate) = self.field(name, Cardinality::List)?;
        let CountedObjects { first, count } = self.count_objects(predicate)?;
        let head = first.filter(|_| count == 1).ok_or_else(|| {
            self.field_fault(
                &field,
                FieldFault::Cardinality {
                    expected: field.cardinality,
                    actual: count,
                },
            )
        })?;
        let first = lookup(self.view, rdf::FIRST)?;
        let rest = lookup(self.view, rdf::REST)?;
        let nil = lookup(self.view, rdf::NIL)?;
        self.list_predicates = [first, rest];
        let edge = |predicate: Option<D::Id>, cell| {
            predicate.map_or(SoleObject::None, |predicate| {
                SoleObject::of(
                    self.view
                        .quads_for_subject_predicate(cell, predicate, None, self.graph)
                        .map(|row| row.o),
                )
            })
        };
        let mut walk =
            RdfListWalk::new(head, nil, |cell| edge(first, cell), |cell| edge(rest, cell));
        let mut values = Vec::new();
        let mut cells = Vec::new();
        while let Some(member) = walk.try_next_with_cell(&mut |_| {
            self.view.checked_read(|_| ()).map_err(ReadError::Dataset)
        })? {
            // An operational stop must win over a malformed prefix.
            self.view.checked_read(|_| ()).map_err(ReadError::Dataset)?;
            let (cell, member) =
                member.map_err(|fault| self.field_fault(&field, FieldFault::List(fault.kind)))?;
            let original = term(self.view, member)?;
            let value = self.convert(&field, original.try_clone().map_err(Fault::from)?)?;
            Resident::push(&mut values, value)?;
            Resident::push(
                &mut cells,
                ListCell {
                    identity: term(self.view, cell)?,
                    member: original,
                },
            )?;
            Resident::push(&mut self.cell_ids, cell)?;
        }
        self.view.checked_read(|_| ()).map_err(ReadError::Dataset)?;
        if let Some(originals) = &mut self.originals {
            originals[index].cells = cells;
            Resident::push(&mut originals[index].objects, term(self.view, head)?)?;
            return Ok(values);
        }
        let spine = ListSpine {
            field: field.name,
            predicate: text(field.predicate)?,
            cells,
        };
        Resident::push(&mut self.lists, spine)?;
        Ok(values)
    }

    fn field_fault(&self, field: &Field<'_>, kind: FieldFault) -> ReadError<D::ReadError> {
        Fault::field(self.subject(), self.graph(), field, kind).into()
    }

    fn field(
        &mut self,
        name: &'static str,
        cardinality: Cardinality,
    ) -> Result<SelectedField<'a, D::Id>, ReadError<D::ReadError>> {
        let (index, field) = self.mapping.field(name)?;
        if field.cardinality != cardinality {
            return Err(self.field_fault(field, FieldFault::Accessor));
        }
        if std::mem::replace(&mut self.taken[index], true) {
            return Err(self.field_fault(field, FieldFault::Binding));
        }
        Ok((index, *field, self.predicates[index]))
    }

    fn objects(&self, predicate: Option<D::Id>) -> impl Iterator<Item = D::Id> + '_ {
        predicate.into_iter().flat_map(|predicate| {
            self.view
                .quads_for_subject_predicate(self.subject, predicate, None, self.graph)
                .map(|row| row.o)
        })
    }

    fn count_objects(
        &self,
        predicate: Option<D::Id>,
    ) -> Result<CountedObjects<D::Id>, ReadError<D::ReadError>> {
        self.view
            .checked_read(|_| {
                let mut objects = self.objects(predicate);
                let first = objects.next();
                let count = objects.try_fold(usize::from(first.is_some()), |count, _| {
                    count.checked_add(1).ok_or(StorageError::SizeOverflow)
                })?;
                Ok(CountedObjects { first, count })
            })
            .map_err(ReadError::Dataset)?
    }

    fn capture(&mut self, index: usize, term: &TermValue) -> Result<(), Fault> {
        if let Some(originals) = &mut self.originals {
            Resident::push(&mut originals[index].objects, term.try_clone()?)?;
        }
        Ok(())
    }

    fn value<V: ResourceTerm>(
        &mut self,
        index: usize,
        field: &Field<'_>,
        id: D::Id,
    ) -> Result<V, ReadError<D::ReadError>> {
        let value = term(self.view, id)?;
        self.capture(index, &value)?;
        self.convert(field, value)
    }

    fn convert<V: ResourceTerm>(
        &self,
        field: &Field<'_>,
        value: TermValue,
    ) -> Result<V, ReadError<D::ReadError>> {
        V::from_term(value, field.value, self.graph())
            .map_err(|error| self.field_fault(field, FieldFault::Value(error)))
    }

    fn finish(&self) -> Result<(), ReadError<D::ReadError>> {
        if let Some(index) = self.taken.iter().position(|&taken| !taken) {
            return Err(self.field_fault(&self.mapping.fields()[index], FieldFault::Binding));
        }
        Ok(())
    }

    fn statements(mut self) -> Result<StatementLayer, ReadError<D::ReadError>> {
        let mut layer = StatementLayer::default();
        if !self.lists.is_empty() {
            layer.lists = Some(ListLayer {
                subject: self.subject_value.try_clone().map_err(Fault::from)?,
                graph: copy_graph(self.graph_value).map_err(Fault::from)?,
                spines: std::mem::take(&mut self.lists),
            });
        }
        self.cell_ids.sort_unstable();
        self.cell_ids.dedup();
        let mut reifiers = Vec::new();
        if self.view.statement_indexes().reifier_components {
            self.collect_reifications(Some(self.subject), &mut layer, &mut reifiers)?;
            for &cell in &self.cell_ids {
                if cell != self.subject {
                    self.collect_reifications(Some(cell), &mut layer, &mut reifiers)?;
                }
            }
        } else {
            self.collect_reifications(None, &mut layer, &mut reifiers)?;
        }
        reifiers.sort_unstable();
        reifiers.dedup();
        for reifier in reifiers {
            for (predicate, object, graph) in self
                .view
                .annotations_of_with_graph(reifier)
                .filter(|(_, _, graph)| self.graph.matches(*graph))
            {
                let quad = QuadIds {
                    s: reifier,
                    p: predicate,
                    o: object,
                    g: graph,
                };
                Resident::push(
                    &mut layer.annotations,
                    self.record(quad, RecordKind::Annotation)?,
                )?;
            }
        }
        self.view.checked_read(|_| ()).map_err(ReadError::Dataset)?;
        layer
            .reifications
            .sort_unstable_by(|left, right| left.binding.cmp(&right.binding));
        layer.annotations.sort_unstable();
        layer.annotations.dedup();
        Ok(layer)
    }

    fn collect_reifications(
        &self,
        bound: Option<D::Id>,
        layer: &mut StatementLayer,
        reifiers: &mut Vec<D::Id>,
    ) -> Result<(), ReadError<D::ReadError>> {
        let rows = self
            .view
            .try_reifier_quads_for_components([bound, None, None], self.graph)?;
        for binding in rows {
            let Some((s, p, o)) = self
                .view
                .with_term(binding.o, |term| {
                    if let TermRef::Triple { s, p, o } = term {
                        Some((s, p, o))
                    } else {
                        None
                    }
                })
                .map_err(ReadError::Dataset)?
            else {
                return Err(ReadError::ForeignTerm);
            };
            if bound.is_some_and(|id| id != s) {
                continue;
            }
            let mapped = s == self.subject
                && ((p, o) == self.class_assertion || self.predicates.contains(&Some(p)));
            let spine =
                self.cell_ids.binary_search(&s).is_ok() && self.list_predicates.contains(&Some(p));
            if !mapped && !spine {
                continue;
            }
            let asserted = exists(self.view, s, p, o, self.graph)?;
            let binding_record = self.record(binding, RecordKind::Reifier)?;
            Resident::push(reifiers, binding.s)?;
            Resident::push(
                &mut layer.reifications,
                Reification {
                    binding: binding_record,
                    asserted,
                },
            )?;
        }
        self.view.checked_read(|_| ()).map_err(ReadError::Dataset)
    }

    fn record(
        &self,
        row: QuadIds<D::Id>,
        kind: RecordKind,
    ) -> Result<RecordValues, ReadError<D::ReadError>> {
        Ok(RecordValues {
            kind,
            quad: QuadValues {
                s: term(self.view, row.s)?,
                p: term(self.view, row.p)?,
                o: term(self.view, row.o)?,
                g: row.g.map(|id| term(self.view, id)).transpose()?,
            },
        })
    }
}
