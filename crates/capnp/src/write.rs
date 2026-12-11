// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::fmt;

use purrdf_core::dataset_view::{DatasetView, TermGuard};
use purrdf_core::hash::{FastMap, reserve_map_with_retained_memory};
use purrdf_core::ir::{Nested, QuadIds, TermRef, try_fold_nested_with_memory};
use purrdf_events::TextDirection;
use purrdf_lex::allocation::{Ceiling, Memory};

use crate::import::{Extent, add};
use crate::{
    Dimension, Error, Limits, Position, VERSION, WireRef, bounded, rdf_capnp, require, terms_capnp,
};

const MAX_LIST_ELEMENTS: usize = (1 << 29) - 1;

fn text_size<E>(bytes: usize) -> Result<(), Error<E>> {
    // Cap’n Proto Text is a byte list whose element count includes its NUL.
    if bytes >= MAX_LIST_ELEMENTS {
        return Err(Error::Overflow);
    }
    Ok(())
}

/// The phase at which writing a caller-owned builder failed.
#[derive(Debug)]
#[non_exhaustive]
pub enum WriteError<View = std::convert::Infallible> {
    /// No target field has been changed.
    Preflight(Error<View>),
    /// Target fields may have changed. Discard the incomplete target.
    Emission(Error<View>),
}

impl<View: fmt::Display> fmt::Display for WriteError<View> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Preflight(error) => write!(out, "RDF message preflight failed: {error}"),
            Self::Emission(error) => write!(out, "RDF message emission failed: {error}"),
        }
    }
}

impl<View: std::error::Error + 'static> std::error::Error for WriteError<View> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Preflight(error) | Self::Emission(error) => Some(error),
        }
    }
}

/// Counts in a successfully completed message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WriteReceipt {
    /// Number of term rows written by the flat adapter, or term occurrences
    /// written by the nested adapter.
    pub terms: usize,
    /// Number of asserted, reifier, annotation and named-graph records.
    pub records: usize,
}

#[derive(Clone, Copy)]
enum Shape {
    Iri,
    Blank(u32),
    Literal(WireRef),
    Triple([WireRef; 3]),
}

impl Shape {
    const fn resource(self) -> bool {
        matches!(self, Self::Iri | Self::Blank(_))
    }
}

#[derive(Clone, Copy)]
struct Staged<I> {
    id: I,
    shape: Shape,
    extent: Extent,
}

#[derive(Clone, Copy)]
struct Entry<I> {
    id: I,
    depth: usize,
}

type PlanEntry<Id, ReadError> = Result<Nested<Entry<Id>, WireRef>, Error<ReadError>>;

#[derive(Clone, Copy)]
struct Statement {
    subject: WireRef,
    predicate: WireRef,
    object: WireRef,
    graph: Option<WireRef>,
}

#[derive(Clone, Copy)]
struct Reifier {
    resource: WireRef,
    target: WireRef,
    graph: Option<WireRef>,
}

struct Plan<'view, D: DatasetView + ?Sized> {
    view: &'view D,
    limits: Limits,
    ids: FastMap<D::Id, WireRef>,
    id_charge: usize,
    terms: Vec<Staged<D::Id>>,
    asserted: Vec<Statement>,
    reifiers: Vec<Reifier>,
    annotations: Vec<Statement>,
    graphs: Vec<WireRef>,
    records: usize,
    bytes: usize,
    expanded: usize,
    expanded_bytes: usize,
}

impl<'view, D: DatasetView + ?Sized> Plan<'view, D> {
    fn new(view: &'view D, limits: Limits) -> Self {
        Self {
            view,
            limits,
            ids: FastMap::default(),
            id_charge: 0,
            terms: Vec::new(),
            asserted: Vec::new(),
            reifiers: Vec::new(),
            annotations: Vec::new(),
            graphs: Vec::new(),
            records: 0,
            bytes: 0,
            expanded: 0,
            expanded_bytes: 0,
        }
    }

    fn ready(&self) -> Result<(), Error<D::ReadError>> {
        if let Some(cause) = self.view.read_error() {
            return Err(Error::View(cause));
        }
        Ok(())
    }

    fn receipt(&self) -> WriteReceipt {
        WriteReceipt {
            terms: self.terms.len(),
            records: self.records,
        }
    }

    fn transport_sizes(&self) -> Result<(), Error<D::ReadError>> {
        // Inline-composite lists use a 29-bit word count. The largest
        // possible single allocation also fits under the same word bound.
        let rows = add(self.terms.len(), self.records)?;
        let per_record = rows.checked_mul(16).ok_or(Error::Overflow)?;
        let words = add(add(per_record, self.bytes.div_ceil(8))?, 32)?;
        if words > MAX_LIST_ELEMENTS {
            return Err(Error::Overflow);
        }
        Ok(())
    }

    fn charge_rows(&self, terms: usize, statements: usize) -> Result<(), Error<D::ReadError>> {
        bounded(Dimension::Nodes, add(terms, statements)?, self.limits.nodes)
    }

    fn record(&mut self) -> Result<(), Error<D::ReadError>> {
        self.records = add(self.records, 1)?;
        self.charge_rows(self.terms.len(), self.records)
    }

    fn charge_top(&mut self, id: WireRef) -> Result<(), Error<D::ReadError>> {
        let extent = self.terms[id.index()].extent;
        self.expanded = add(self.expanded, extent.nodes)?;
        self.expanded_bytes = add(self.expanded_bytes, extent.bytes)?;
        bounded(
            Dimension::ExpandedNodes,
            self.expanded,
            self.limits.expanded_nodes,
        )?;
        bounded(Dimension::Bytes, self.expanded_bytes, self.limits.bytes)
    }

    fn add_term(
        &mut self,
        id: D::Id,
        shape: Shape,
        extent: Extent,
        bytes: usize,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<WireRef, Error<D::ReadError>> {
        extent.check(self.limits)?;
        let count = add(self.terms.len(), 1)?;
        let raw = u32::try_from(count).map_err(|_| Error::Overflow)?;
        let wire = WireRef::new(raw).ok_or(Error::Overflow)?;
        self.charge_rows(count, self.records)?;
        self.bytes = add(self.bytes, bytes)?;
        bounded(Dimension::Bytes, self.bytes, self.limits.bytes)?;
        reserve_map_with_retained_memory(&mut self.ids, &mut self.id_charge, count, memory)?;
        memory.push(&mut self.terms, Staged { id, shape, extent })?;
        self.ids.insert(id, wire);
        Ok(wire)
    }

    fn enter(
        &mut self,
        entry: Entry<D::Id>,
        memory: &mut Memory<'_, Ceiling>,
    ) -> PlanEntry<D::Id, D::ReadError> {
        bounded(
            Dimension::Depth,
            entry.depth,
            self.limits.term_depth as usize,
        )?;
        if let Some(&prior) = self.ids.get(&entry.id) {
            return Ok(Nested::Leaf(prior));
        }
        let guard = self.view.resolve(entry.id).map_err(Error::View)?;
        let id = entry.id;
        let wire = match guard.term() {
            TermRef::Iri(iri) => {
                text_size(iri.len())?;
                self.add_term(id, Shape::Iri, Extent::leaf(iri.len()), iri.len(), memory)?
            }
            TermRef::Blank { label, scope } => {
                text_size(label.len())?;
                self.add_term(
                    id,
                    Shape::Blank(scope.ordinal()),
                    Extent::leaf(label.len()),
                    label.len(),
                    memory,
                )?
            }
            TermRef::Literal {
                lexical,
                datatype,
                language,
                ..
            } => {
                let language_len = language.map_or(0, str::len);
                text_size(lexical.len())?;
                text_size(language_len)?;
                let base = add(lexical.len(), language_len)?;
                let dtype = self.datatype(datatype, memory)?;
                let mut extent = Extent::leaf(add(base, self.terms[dtype.index()].extent.bytes)?);
                extent.nodes = 2;
                self.add_term(id, Shape::Literal(dtype), extent, base, memory)?
            }
            TermRef::Triple { s, p, o } => {
                let depth = add(entry.depth, 1)?;
                return Ok(Nested::Triple(
                    Entry { id: s, depth },
                    Entry { id: p, depth },
                    Entry { id: o, depth },
                ));
            }
        };
        Ok(Nested::Leaf(wire))
    }

    fn datatype(
        &mut self,
        id: D::Id,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<WireRef, Error<D::ReadError>> {
        if let Some(&wire) = self.ids.get(&id) {
            if matches!(self.terms[wire.index()].shape, Shape::Iri) {
                return Ok(wire);
            }
            return Err(Error::Kind(Position::Datatype));
        }
        let pin = self.view.resolve(id).map_err(Error::View)?;
        let TermRef::Iri(iri) = pin.term() else {
            return Err(Error::Kind(Position::Datatype));
        };
        text_size(iri.len())?;
        self.add_term(id, Shape::Iri, Extent::leaf(iri.len()), iri.len(), memory)
    }

    fn triple(
        &mut self,
        root: Entry<D::Id>,
        s: WireRef,
        p: WireRef,
        o: WireRef,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<WireRef, Error<D::ReadError>> {
        let [subject, predicate, object] = [s, p, o].map(|wire| self.terms[wire.index()]);
        require(subject.shape.resource(), Position::Subject)?;
        require(matches!(predicate.shape, Shape::Iri), Position::Predicate)?;
        let extent = Extent::triple([subject.extent, predicate.extent, object.extent])?;
        self.add_term(root.id, Shape::Triple([s, p, o]), extent, 0, memory)
    }

    fn top(
        &mut self,
        id: D::Id,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<WireRef, Error<D::ReadError>> {
        let wire = try_fold_nested_with_memory(
            Entry { id, depth: 1 },
            self,
            Self::enter,
            Self::triple,
            |_, _, _| {},
            |error, _| Error::Storage(error),
            memory,
        )?;
        self.charge_top(wire)?;
        Ok(wire)
    }

    fn graph(
        &mut self,
        id: D::Id,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<WireRef, Error<D::ReadError>> {
        let wire = self.top(id, memory)?;
        require(self.terms[wire.index()].shape.resource(), Position::Graph)?;
        Ok(wire)
    }

    fn statement(
        &mut self,
        row: QuadIds<D::Id>,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<Statement, Error<D::ReadError>> {
        self.record()?;
        let subject = self.top(row.s, memory)?;
        let predicate = self.top(row.p, memory)?;
        let object = self.top(row.o, memory)?;
        let graph = row.g.map(|id| self.graph(id, memory)).transpose()?;
        require(
            self.terms[subject.index()].shape.resource(),
            Position::Subject,
        )?;
        require(
            matches!(self.terms[predicate.index()].shape, Shape::Iri),
            Position::Predicate,
        )?;
        Ok(Statement {
            subject,
            predicate,
            object,
            graph,
        })
    }

    fn dataset(&mut self, memory: &mut Memory<'_, Ceiling>) -> Result<(), Error<D::ReadError>> {
        let view = self.view;
        for row in view.quads() {
            let statement = self.statement(row, memory)?;
            memory.push(&mut self.asserted, statement)?;
        }
        for row in view.reifier_quads() {
            self.record()?;
            let resource = self.top(row.s, memory)?;
            let target = self.top(row.o, memory)?;
            let graph = row.g.map(|id| self.graph(id, memory)).transpose()?;
            require(
                self.terms[resource.index()].shape.resource(),
                Position::Reifier,
            )?;
            require(
                matches!(self.terms[target.index()].shape, Shape::Triple(_)),
                Position::Target,
            )?;
            memory.push(
                &mut self.reifiers,
                Reifier {
                    resource,
                    target,
                    graph,
                },
            )?;
        }
        for row in view.annotation_quads() {
            let statement = self.statement(row, memory)?;
            memory.push(&mut self.annotations, statement)?;
        }
        if view.supports_named_graphs() {
            for id in view.named_graphs() {
                self.record()?;
                let wire = self.graph(id, memory)?;
                memory.push(&mut self.graphs, wire)?;
            }
        }
        self.ready()?;
        self.transport_sizes()
    }

    fn emit_terms(
        &self,
        mut target: capnp::struct_list::Builder<'_, terms_capnp::term::Owned>,
    ) -> Result<(), Error<D::ReadError>> {
        for (raw, term) in self.terms.iter().enumerate() {
            let raw = width(raw)?;
            let mut out = target.reborrow().get(raw);
            let pin = self.view.resolve(term.id).map_err(Error::View)?;
            match (term.shape, pin.term()) {
                (Shape::Iri, TermRef::Iri(iri)) => {
                    text_size(iri.len())?;
                    out.set_iri(iri);
                }
                (Shape::Blank(scope), TermRef::Blank { label, .. }) => {
                    text_size(label.len())?;
                    let mut blank = out.init_blank();
                    blank.set_scope(scope);
                    blank.set_label(label);
                }
                (
                    Shape::Literal(datatype),
                    TermRef::Literal {
                        lexical,
                        language,
                        direction,
                        ..
                    },
                ) => {
                    text_size(lexical.len())?;
                    text_size(language.map_or(0, str::len))?;
                    let mut literal = out.init_literal();
                    literal.set_lexical(lexical);
                    literal.set_datatype(datatype.ordinal());
                    if let Some(language) = language {
                        literal.set_language(language);
                    }
                    literal.set_direction(direction_to_wire(direction));
                }
                (Shape::Triple([s, p, o]), TermRef::Triple { .. }) => {
                    let mut triple = out.init_triple();
                    triple.set_subject(s.ordinal());
                    triple.set_predicate(p.ordinal());
                    triple.set_object(o.ordinal());
                }
                _ => return Err(Error::Missing("original planned RDF term shape")),
            }
        }
        self.ready()
    }

    fn emit_term(
        &self,
        root: WireRef,
        target: &mut rdf_capnp::message::Builder<'_>,
    ) -> Result<(), Error<D::ReadError>> {
        target.set_version(0);
        let mut term = target.reborrow().init_term();
        term.set_root(root.ordinal());
        self.emit_terms(term.init_terms(width(self.terms.len())?))?;
        target.set_version(VERSION);
        Ok(())
    }

    fn emit_dataset(
        &self,
        target: &mut rdf_capnp::message::Builder<'_>,
    ) -> Result<(), Error<D::ReadError>> {
        target.set_version(0);
        let mut output = target.reborrow().init_dataset();
        self.emit_terms(output.reborrow().init_terms(width(self.terms.len())?))?;
        emit_statements(
            &self.asserted,
            output.reborrow().init_asserted(width(self.asserted.len())?),
        )?;
        emit_statements(
            &self.annotations,
            output
                .reborrow()
                .init_annotations(width(self.annotations.len())?),
        )?;
        let mut reifiers = output.reborrow().init_reifiers(width(self.reifiers.len())?);
        for (at, row) in self.reifiers.iter().enumerate() {
            let mut reifier = reifiers.reborrow().get(width(at)?);
            reifier.set_reifier(row.resource.ordinal());
            reifier.set_target(row.target.ordinal());
            reifier.set_graph(graph_ordinal(row.graph));
        }
        let mut graphs = output.init_named_graphs(width(self.graphs.len())?);
        for (at, graph) in self.graphs.iter().enumerate() {
            graphs.set(width(at)?, graph.ordinal());
        }
        self.ready()?;
        target.set_version(VERSION);
        Ok(())
    }
}

fn width<E>(value: usize) -> Result<u32, Error<E>> {
    u32::try_from(value).map_err(|_| Error::Overflow)
}

fn graph_ordinal(graph: Option<WireRef>) -> u32 {
    graph.map_or(0, WireRef::ordinal)
}

pub(crate) const fn direction_to_wire(direction: Option<TextDirection>) -> terms_capnp::Direction {
    match direction {
        None => terms_capnp::Direction::None,
        Some(TextDirection::Ltr) => terms_capnp::Direction::Ltr,
        Some(TextDirection::Rtl) => terms_capnp::Direction::Rtl,
    }
}

fn emit_statements<E>(
    statements: &[Statement],
    mut output: capnp::struct_list::Builder<'_, rdf_capnp::statement::Owned>,
) -> Result<(), Error<E>> {
    for (at, row) in statements.iter().enumerate() {
        let mut output = output.reborrow().get(width(at)?);
        output.set_subject(row.subject.ordinal());
        output.set_predicate(row.predicate.ordinal());
        output.set_object(row.object.ordinal());
        output.set_graph(graph_ordinal(row.graph));
    }
    Ok(())
}

/// Emit a single term from its owning dataset view into a caller-owned message.
///
/// # Errors
/// Structural, byte, work or native view failures during preflight leave the
/// builder untouched. A backing read failure during emission leaves an
/// incomplete version-zero message and no receipt.
pub fn write_term<D: DatasetView + ?Sized>(
    view: &D,
    id: D::Id,
    target: &mut rdf_capnp::message::Builder<'_>,
    limits: Limits,
) -> Result<WriteReceipt, WriteError<D::ReadError>> {
    let mut ceiling = Ceiling(limits.working_bytes);
    let mut memory = Memory::new(&mut ceiling);
    let mut plan = Plan::new(view, limits);
    plan.ready().map_err(WriteError::Preflight)?;
    let root = plan.top(id, &mut memory).map_err(WriteError::Preflight)?;
    plan.transport_sizes().map_err(WriteError::Preflight)?;
    plan.ready().map_err(WriteError::Preflight)?;
    plan.emit_term(root, target).map_err(WriteError::Emission)?;
    Ok(plan.receipt())
}

/// Emit the named-graph declarations and all three statement streams of a
/// view directly into a caller-owned message.
///
/// Term ordinals follow first encounter in view order, with children before
/// parents. No native ids or owned term trees enter the wire form.
///
/// # Errors
/// A failed preflight leaves the builder untouched. A late read failure
/// leaves version zero and does not return a completed receipt.
pub fn write_dataset<D: DatasetView + ?Sized>(
    view: &D,
    target: &mut rdf_capnp::message::Builder<'_>,
    limits: Limits,
) -> Result<WriteReceipt, WriteError<D::ReadError>> {
    let mut ceiling = Ceiling(limits.working_bytes);
    let mut memory = Memory::new(&mut ceiling);
    let mut plan = Plan::new(view, limits);
    plan.ready().map_err(WriteError::Preflight)?;
    plan.dataset(&mut memory).map_err(WriteError::Preflight)?;
    plan.emit_dataset(target).map_err(WriteError::Emission)?;
    Ok(plan.receipt())
}

#[cfg(test)]
mod tests {
    use super::{Error, MAX_LIST_ELEMENTS, text_size};
    use std::convert::Infallible;

    #[test]
    fn capnp_text_requires_an_element_for_its_nul() {
        assert!(text_size::<Infallible>(MAX_LIST_ELEMENTS - 1).is_ok());
        assert!(matches!(
            text_size::<Infallible>(MAX_LIST_ELEMENTS),
            Err(Error::Overflow)
        ));
    }
}
