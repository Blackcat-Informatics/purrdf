// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::borrow::Cow;

use purrdf_core::blank_label::{
    LabelAlphabet, decode_blank_label_with_memory, encode_blank_label_with_memory,
    first_free_scope_after,
};
use purrdf_core::cdt_blank::rewrite_cdt_blank_terms_with_memory;
use purrdf_core::dataset_view::{DatasetView, TermLookupError};
use purrdf_core::hash::{FastMap, reserve_map_with_retained_memory};
use purrdf_core::ir::{BlankScope, RdfDatasetBuilder, TermId, TermValue};
use purrdf_core::{RdfDataset, RdfLiteral};
use purrdf_events::{EventTerm, EventTermId, EventTriple, ScopeId};
use purrdf_lex::allocation::{CapacitySpace, Ceiling, Memory, StorageError};

use crate::read::{Content, reference};
use crate::{
    Dimension, Document, Error, Flat, Limits, Position, Term, WireRef, bounded, charge_bytes,
    rdf_capnp, require,
};

#[derive(Clone, Copy)]
pub(crate) struct Extent {
    pub(crate) nodes: usize,
    pub(crate) bytes: usize,
    depth: u32,
}

impl Extent {
    pub(crate) const fn leaf(bytes: usize) -> Self {
        Self {
            nodes: 1,
            bytes,
            depth: 1,
        }
    }

    pub(crate) fn triple<E>(children: [Self; 3]) -> Result<Self, Error<E>> {
        let mut extent = Self::leaf(0);
        for child in children {
            extent.nodes = add(extent.nodes, child.nodes)?;
            extent.bytes = add(extent.bytes, child.bytes)?;
            extent.depth = extent.depth.max(child.depth.checked_add(1).ok_or_else(|| {
                Error::overflow(
                    "term-depth",
                    u128::from(child.depth) + 1,
                    u128::from(u32::MAX),
                )
            })?);
        }
        Ok(extent)
    }

    pub(crate) fn check<E>(self, limits: Limits) -> Result<(), Error<E>> {
        bounded(
            Dimension::Depth,
            self.depth as usize,
            limits.term_depth as usize,
        )?;
        bounded(Dimension::ExpandedNodes, self.nodes, limits.expanded_nodes)?;
        bounded(Dimension::Bytes, self.bytes, limits.bytes)
    }
}

pub(crate) fn add<E>(a: usize, b: usize) -> Result<usize, Error<E>> {
    a.checked_add(b)
        .ok_or_else(|| Error::overflow("count-sum", a as u128 + b as u128, usize::MAX as u128))
}

#[derive(Clone, Copy)]
enum Kind {
    Iri,
    Blank,
    Literal,
    Triple,
}

impl Kind {
    const fn resource(self) -> bool {
        matches!(self, Self::Iri | Self::Blank)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Row {
    id: TermId,
    extent: Extent,
    kind: Kind,
}

#[derive(Default)]
pub(crate) struct ScopeMap {
    ids: FastMap<u32, BlankScope>,
    retained: usize,
}

impl ScopeMap {
    pub(crate) fn bind(
        &mut self,
        wire: u32,
        highest: &mut u32,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<BlankScope, StorageError> {
        if let Some(scope) = self.ids.get(&wire) {
            return Ok(*scope);
        }
        let scope = first_free_scope_after(CapacitySpace::ImportBlankScopes, *highest)?;
        let length = self
            .ids
            .len()
            .checked_add(1)
            .ok_or(StorageError::SizeOverflow)?;
        reserve_map_with_retained_memory(&mut self.ids, &mut self.retained, length, memory)?;
        self.ids.insert(wire, scope);
        *highest = scope.ordinal();
        Ok(scope)
    }

    pub(crate) fn release(self, memory: &mut Memory<'_, Ceiling>) -> Result<(), Error> {
        let charge = self.retained;
        drop(self);
        Ok(memory.release_bytes(charge)?)
    }
}

pub(crate) struct Import {
    pub(crate) builder: RdfDatasetBuilder,
    limits: Limits,
    highest_scope: u32,
    nodes: usize,
    bytes: usize,
    expanded_nodes: usize,
    expanded_bytes: usize,
}

impl Import {
    pub(crate) fn new(limits: Limits) -> Self {
        Self {
            builder: RdfDatasetBuilder::new(),
            limits,
            highest_scope: 0,
            nodes: 0,
            bytes: 0,
            expanded_nodes: 0,
            expanded_bytes: 0,
        }
    }

    pub(crate) fn charge_rows(&mut self, count: usize) -> Result<(), Error> {
        self.nodes = add(self.nodes, count)?;
        bounded(Dimension::Nodes, self.nodes, self.limits.nodes)
    }

    fn charge_top(&mut self, extent: Extent) -> Result<(), Error> {
        self.expanded_nodes = add(self.expanded_nodes, extent.nodes)?;
        self.expanded_bytes = add(self.expanded_bytes, extent.bytes)?;
        bounded(
            Dimension::ExpandedNodes,
            self.expanded_nodes,
            self.limits.expanded_nodes,
        )?;
        bounded(Dimension::Bytes, self.expanded_bytes, self.limits.bytes)
    }

    fn rebind_literal<'value>(
        &mut self,
        lexical: &'value str,
        datatype: &str,
        scopes: &mut ScopeMap,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<Cow<'value, str>, StorageError> {
        let alphabet = LabelAlphabet::BlankNodeLabel;
        rewrite_cdt_blank_terms_with_memory(
            lexical,
            datatype,
            &mut |token, memory| {
                let (label, old) = decode_blank_label_with_memory(token, alphabet, memory)?;
                let new = scopes.bind(old.ordinal(), &mut self.highest_scope, memory)?;
                let rewritten = if old == new {
                    None
                } else {
                    let encoded = encode_blank_label_with_memory(&label, new, alphabet, memory)?;
                    let replacement = memory.format(&format_args!("_:{encoded}"))?;
                    if let Cow::Owned(encoded) = encoded {
                        memory.release_string(encoded)?;
                    }
                    Some(replacement)
                };
                if let Cow::Owned(label) = label {
                    memory.release_string(label)?;
                }
                Ok(rewritten)
            },
            memory,
        )
    }

    pub(crate) fn table(
        &mut self,
        view: Flat<'_>,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<Vec<Row>, Error> {
        self.rows(
            view.len() as usize,
            (1..=view.len()).map(|raw| view.term(reference(raw, view.len(), Position::Root)?)),
            memory,
        )
    }

    fn rows<'value>(
        &mut self,
        count: usize,
        values: impl IntoIterator<Item = Result<Term<'value>, Error>>,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<Vec<Row>, Error> {
        let mut known = Vec::new();
        let mut scopes = ScopeMap::default();
        memory.reserve(&mut known, count)?;
        for value in values {
            let row = self.term(value?, &known, &mut scopes, memory)?;
            memory.push(&mut known, row)?;
        }
        scopes.release(memory)?;
        Ok(known)
    }

    fn term(
        &mut self,
        term: Term<'_>,
        known: &[Row],
        scopes: &mut ScopeMap,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<Row, Error> {
        let (kind, extent, id) = match term {
            Term::Iri(iri) => {
                charge_bytes(&mut self.bytes, iri.len(), self.limits.bytes)?;
                (
                    Kind::Iri,
                    Extent::leaf(iri.len()),
                    self.intern_event(EventTerm::Iri(iri), known, memory)?,
                )
            }
            Term::Blank { label, scope } => {
                charge_bytes(&mut self.bytes, label.len(), self.limits.bytes)?;
                let scope = scopes.bind(scope, &mut self.highest_scope, memory)?;
                (
                    Kind::Blank,
                    Extent::leaf(label.len()),
                    self.intern_event(
                        EventTerm::Blank {
                            label,
                            scope: ScopeId(scope.ordinal()),
                        },
                        known,
                        memory,
                    )?,
                )
            }
            Term::Literal {
                lexical,
                datatype,
                language,
                direction,
            } => {
                if RdfLiteral::datatype_iri_from_parts(Some(datatype), language, direction)
                    != datatype
                {
                    return Err(Error::Kind(Position::Datatype));
                }
                let lexical_bytes = add(lexical.len(), language.map_or(0, str::len))?;
                charge_bytes(&mut self.bytes, lexical_bytes, self.limits.bytes)?;
                let extent = Extent {
                    nodes: 2,
                    bytes: add(lexical_bytes, datatype.len())?,
                    depth: 1,
                };
                let rebound = self.rebind_literal(lexical, datatype, scopes, memory)?;
                let id = self.intern_event(
                    EventTerm::Literal {
                        lexical: &rebound,
                        datatype,
                        language,
                        direction,
                    },
                    known,
                    memory,
                )?;
                if let Cow::Owned(text) = rebound {
                    memory.release_string(text)?;
                }
                (Kind::Literal, extent, id)
            }
            Term::Triple(children) => {
                let [s, p, o] = children.map(|child| known[child.index()]);
                require(s.kind.resource(), Position::Subject)?;
                require(matches!(p.kind, Kind::Iri), Position::Predicate)?;
                let extent = Extent::triple([s.extent, p.extent, o.extent])?;
                extent.check(self.limits)?;
                let [s, p, o] = children.map(|child| EventTermId(u64::from(child.ordinal())));
                let id =
                    self.intern_event(EventTerm::Triple(EventTriple { s, p, o }), known, memory)?;
                (Kind::Triple, extent, id)
            }
        };
        extent.check(self.limits)?;
        Ok(Row { id, extent, kind })
    }

    fn intern_event(
        &mut self,
        term: EventTerm<'_>,
        known: &[Row],
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<TermId, Error> {
        self.builder.intern_event_term_with_memory(
            term,
            |id| {
                let raw = u32::try_from(id.0).map_err(|_| {
                    Error::overflow("term-reference", u128::from(id.0), u128::from(u32::MAX))
                })?;
                let maximum = u32::try_from(known.len()).map_err(|_| {
                    Error::overflow("term-reference", known.len() as u128, u128::from(u32::MAX))
                })?;
                let wire = reference(raw, maximum, Position::Root)?;
                Ok(known[wire.index()].id)
            },
            Error::Storage,
            memory,
        )
    }

    fn dataset(
        &mut self,
        data: rdf_capnp::dataset::Reader<'_>,
        known: &[Row],
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<(), Error> {
        for row in data.get_asserted()? {
            self.statement(row, known, false, memory)?;
        }
        for row in data.get_reifiers()? {
            let reifier = lookup(known, row.get_reifier(), Position::Reifier)?;
            let target = lookup(known, row.get_target(), Position::Target)?;
            let graph = graph(known, row.get_graph())?;
            require(reifier.kind.resource(), Position::Reifier)?;
            require(matches!(target.kind, Kind::Triple), Position::Target)?;
            self.charge_top(reifier.extent)?;
            self.charge_top(target.extent)?;
            let graph = self.charge_graph(graph)?;
            self.builder
                .push_reifier_in_graph_with_memory(reifier.id, target.id, graph, memory)?;
        }
        for row in data.get_annotations()? {
            self.statement(row, known, true, memory)?;
        }
        for raw in data.get_named_graphs()? {
            let row = lookup(known, raw, Position::Graph)?;
            require(row.kind.resource(), Position::Graph)?;
            self.charge_top(row.extent)?;
            self.builder
                .declare_named_graph_with_memory(row.id, memory)?;
        }
        Ok(())
    }

    fn statement(
        &mut self,
        row: rdf_capnp::statement::Reader<'_>,
        known: &[Row],
        annotation: bool,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<(), Error> {
        let s = lookup(known, row.get_subject(), Position::Subject)?;
        let p = lookup(known, row.get_predicate(), Position::Predicate)?;
        let o = lookup(known, row.get_object(), Position::Object)?;
        let graph = graph(known, row.get_graph())?;
        require(s.kind.resource(), Position::Subject)?;
        require(matches!(p.kind, Kind::Iri), Position::Predicate)?;
        for row in [s, p, o] {
            self.charge_top(row.extent)?;
        }
        let graph = self.charge_graph(graph)?;
        if annotation {
            self.builder
                .push_annotation_in_graph_with_memory(s.id, p.id, o.id, graph, memory)?;
        } else {
            self.builder
                .push_quad_with_memory(s.id, p.id, o.id, graph, memory)?;
        }
        Ok(())
    }

    fn charge_graph(&mut self, graph: Option<Row>) -> Result<Option<TermId>, Error> {
        if let Some(graph) = graph {
            self.charge_top(graph.extent)?;
            Ok(Some(graph.id))
        } else {
            Ok(None)
        }
    }

    pub(crate) fn result_bytes(&mut self, bytes: usize) -> Result<(), Error> {
        charge_bytes(&mut self.bytes, bytes, self.limits.bytes)
    }

    pub(crate) fn result_term(
        &mut self,
        terms: &[Row],
        source: WireRef,
        position: Position,
    ) -> Result<TermId, Error> {
        let row = lookup(terms, source.ordinal(), position)?;
        match position {
            Position::Root | Position::Object => {}
            Position::Subject | Position::Graph | Position::Reifier => {
                require(row.kind.resource(), position)?;
            }
            Position::Predicate | Position::Datatype => {
                require(matches!(row.kind, Kind::Iri), position)?;
            }
            Position::Target => require(matches!(row.kind, Kind::Triple), position)?,
        }
        self.charge_top(row.extent)?;
        Ok(row.id)
    }
}

fn lookup(known: &[Row], raw: u32, position: Position) -> Result<Row, Error> {
    let max = u32::try_from(known.len()).map_err(|_| {
        Error::overflow("term-reference", known.len() as u128, u128::from(u32::MAX))
    })?;
    Ok(known[reference(raw, max, position)?.index()])
}

fn graph(known: &[Row], raw: u32) -> Result<Option<Row>, Error> {
    if raw == 0 {
        return Ok(None);
    }
    let row = lookup(known, raw, Position::Graph)?;
    require(row.kind.resource(), Position::Graph)?;
    Ok(Some(row))
}

/// Import a standalone term, returning an owned native value that outlives its message.
///
/// # Errors
/// Refuses an incorrect payload, invalid reference, RDF term shape or native
/// validation error, or a transport or model resource failure. No partially
/// constructed value is returned.
pub fn import_term(document: Document<'_>, limits: Limits) -> Result<TermValue, Error> {
    let Content::Term(root) = document.content() else {
        return Err(Error::Missing("standalone term payload"));
    };
    let mut ceiling = Ceiling(limits.working_bytes);
    let mut memory = Memory::new(&mut ceiling);
    let mut import = Import::new(limits);
    import.charge_rows(document.rows)?;
    let known = import.table(document.terms(), &mut memory)?;
    let (dataset, id) = finish_term(import, known, root, &mut memory)?;
    value_from_dataset(&dataset, id, &mut memory)
}

fn finish_term(
    mut import: Import,
    known: Vec<Row>,
    root: WireRef,
    memory: &mut Memory<'_, Ceiling>,
) -> Result<(RdfDataset, TermId), Error> {
    let row = known[root.index()];
    import.charge_top(row.extent)?;
    memory.release_vec(known)?;
    let dataset = import.builder.freeze_with_memory(memory)?;
    Ok((dataset, row.id))
}

pub(crate) fn validate_term_rows(
    values: &[Term<'_>],
    root: WireRef,
    limits: Limits,
    memory: &mut Memory<'_, Ceiling>,
) -> Result<(RdfDataset, TermId), Error> {
    let mut import = Import::new(limits);
    import.charge_rows(values.len())?;
    let known = import.rows(values.len(), values.iter().copied().map(Ok), memory)?;
    finish_term(import, known, root, memory)
}

pub(crate) fn value_from_dataset(
    dataset: &RdfDataset,
    id: TermId,
    memory: &mut Memory<'_, Ceiling>,
) -> Result<TermValue, Error> {
    dataset.term_value_with_memory(
        id,
        memory,
        |error| match error {
            TermLookupError::ForeignId => Error::Kind(Position::Root),
            TermLookupError::Read(error) => match error {},
        },
        |error, _| Error::Storage(error),
    )
}

/// Import all dataset payloads into one owned native dataset.
///
/// Wire IDs and blank scopes do not couple any two inputs. The operation
/// preserves asserted quads, reifiers, annotations and graph declarations.
///
/// # Errors
/// Returns the first structural, validation or admission refusal. The
/// private builder is never published unless all inputs validate.
pub fn import_datasets<'message>(
    documents: impl IntoIterator<Item = Document<'message>>,
    limits: Limits,
) -> Result<RdfDataset, Error> {
    let mut ceiling = Ceiling(limits.working_bytes);
    let mut memory = Memory::new(&mut ceiling);
    let mut import = Import::new(limits);
    for document in documents {
        let Content::Dataset(data) = document.content() else {
            return Err(Error::Missing("dataset payload"));
        };
        import.charge_rows(document.rows)?;
        let known = import.table(document.terms(), &mut memory)?;
        import.dataset(data, &known, &mut memory)?;
        memory.release_vec(known)?;
    }
    Ok(import.builder.freeze_with_memory(&mut memory)?)
}
