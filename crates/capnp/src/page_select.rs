// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::convert::Infallible;
use std::ops::Range;

use purrdf_core::dataset_view::{DatasetView, TermGuard};
use purrdf_core::hash::{FastMap, reserve_map_with_retained_memory};
use purrdf_core::ir::{
    Nested, QuadIds, RdfDataset, RdfDatasetBuilder, TermId, TermRef, try_fold_nested_with_memory,
};
use purrdf_core::{SolutionRow, TermValue};
use purrdf_lex::allocation::{Ceiling, Memory};
use purrdf_sparql_eval::RetainedSparqlResult;

use crate::import::add;
use crate::page_completion::{preflight_completion, set_completion};
use crate::page_write::{emit_graph_items, start_page};
use crate::write::{Plan, text_size, transport_words, width};
use crate::{
    Dimension, Error, GraphItem, GraphKind, Limits, Membership, PageCompletion, Position, VERSION,
    WireRef, WriteError, WriteReceipt, bounded, charge_bytes, results_capnp as wire,
};

/// A caller-selected window of auxiliary graph records from the same SELECT
/// answer as the solution rows. Its IDs belong to `view`, and its blank nodes
/// use the solution's own blank-node namespace.
pub struct AuxiliaryGraph<'source> {
    /// The original auxiliary result view.
    pub view: &'source RdfDataset,
    /// The auxiliary records to include in this page.
    pub items: &'source mut dyn Iterator<Item = GraphItem<TermId>>,
}

purrdf_hash::debug_non_exhaustive!(['source] AuxiliaryGraph<'source> {});

pub(crate) struct SelectPlan {
    limits: Limits,
    variables: Vec<String>,
    header_bytes: usize,
    rows: usize,
    cells: Vec<Option<TermId>>,
    auxiliary: Vec<GraphItem<TermId>>,
    terms: RdfDatasetBuilder,
}

impl SelectPlan {
    pub(crate) fn new<E>(
        variables: impl ExactSizeIterator<Item = impl AsRef<str>>,
        limits: Limits,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<Self, Error<E>> {
        bounded(Dimension::Nodes, variables.len(), limits.nodes)?;
        let mut names = Vec::new();
        let mut header_bytes = 0;
        for name in variables {
            let name = name.as_ref();
            text_size(name.len())?;
            charge_bytes(&mut header_bytes, name.len(), limits.bytes)?;
            let owned = memory.string(name)?;
            memory.push(&mut names, owned)?;
        }
        Ok(Self {
            limits,
            variables: names,
            header_bytes,
            rows: 0,
            cells: Vec::new(),
            auxiliary: Vec::new(),
            terms: RdfDatasetBuilder::new(),
        })
    }

    pub(crate) fn open_row<E>(&mut self, width: usize) -> Result<(), Error<E>> {
        let columns = self.variables.len();
        if width > columns {
            return Err(Error::RowWidth {
                expected: columns,
                actual: width,
            });
        }
        let rows = add(self.rows, 1)?;
        let cells = add(self.cells.len(), columns)?;
        self.bound_records(rows, cells, self.auxiliary.len())?;
        self.rows = rows;
        Ok(())
    }

    fn bound_records<E>(&self, rows: usize, cells: usize, aux: usize) -> Result<(), Error<E>> {
        let demand = add(add(self.variables.len(), rows)?, add(cells, aux)?)?;
        bounded(Dimension::Nodes, demand, self.limits.nodes)
    }

    pub(crate) fn push_value<E>(
        &mut self,
        value: Option<&TermValue>,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<(), Error<E>> {
        let id = value
            .map(|value| self.terms.intern_value_with_memory(value, memory))
            .transpose()?;
        memory.push(&mut self.cells, id)?;
        Ok(())
    }

    pub(crate) fn close_row<E>(
        &mut self,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<(), Error<E>> {
        let expected = self
            .rows
            .checked_mul(self.variables.len())
            .ok_or(Error::Overflow)?;
        while self.cells.len() < expected {
            memory.push(&mut self.cells, None)?;
        }
        Ok(())
    }

    pub(crate) fn push_existing<D: DatasetView>(
        &mut self,
        source: &D,
        id: D::Id,
        cache: &mut SourceTerms<D::Id>,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<(), Error<D::ReadError>> {
        let id = cache.intern(source, id, &mut self.terms, self.limits, memory)?;
        memory.push(&mut self.cells, Some(id))?;
        Ok(())
    }

    fn add_auxiliary(
        &mut self,
        auxiliary: AuxiliaryGraph<'_>,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<(), Error> {
        let mut cache = SourceTerms::default();
        for item in auxiliary.items {
            if item.membership != Membership::Auxiliary {
                return Err(Error::ResultShape(
                    "primary record in SELECT auxiliary graph",
                ));
            }
            self.bound_records(self.rows, self.cells.len(), add(self.auxiliary.len(), 1)?)?;
            let kind = copy_graph_item(item.kind, |id| {
                cache.intern(auxiliary.view, id, &mut self.terms, self.limits, memory)
            })?;
            memory.push(
                &mut self.auxiliary,
                GraphItem {
                    membership: Membership::Auxiliary,
                    kind,
                },
            )?;
        }
        cache.release(memory)
    }

    pub(crate) fn write(
        self,
        ordinal: u64,
        completion: PageCompletion<'_>,
        target: &mut wire::page::Builder<'_>,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<WriteReceipt, WriteError> {
        let limits = self.limits;
        let Self {
            variables,
            header_bytes,
            cells,
            rows,
            auxiliary,
            terms,
            ..
        } = self;
        // A withheld result cannot publish this page's provisional rows.
        if completion.withheld() {
            drop((cells, auxiliary, terms));
            let bytes = preflight_completion(completion, limits).map_err(WriteError::Preflight)?;
            let bytes = add(header_bytes, bytes).map_err(WriteError::Preflight)?;
            bounded(Dimension::Bytes, bytes, limits.bytes).map_err(WriteError::Preflight)?;
            transport_words(variables.len(), bytes).map_err(WriteError::Preflight)?;
            let columns = width(variables.len()).map_err(WriteError::Preflight)?;
            let page = SelectOutput {
                terms: 0,
                row_count: 0,
                columns,
                auxiliary_count: 0,
                variables,
                refs: Vec::new(),
                auxiliary: Vec::new(),
            };
            start_page(target, ordinal);
            target.reborrow().init_terms(0);
            page.emit(target.reborrow().init_select())
                .map_err(WriteError::Emission)?;
            set_completion(target.reborrow().init_completion(), completion)
                .map_err(WriteError::Emission)?;
            target.set_version(VERSION);
            return Ok(WriteReceipt {
                terms: 0,
                records: 0,
            });
        }
        let dataset = terms
            .freeze_with_memory(memory)
            .map_err(|error| WriteError::Preflight(error.into()))?;
        let mut plan = Plan::new(&dataset, limits);
        let page = (|| {
            let extra = add(header_bytes, preflight_completion(completion, limits)?)?;
            plan.extra_bytes(extra)?;
            for _ in 0..rows {
                plan.record()?;
            }
            let cell_charge = cells
                .capacity()
                .checked_mul(size_of::<Option<TermId>>())
                .ok_or(Error::Overflow)?;
            let graph_charge = auxiliary
                .capacity()
                .checked_mul(size_of::<GraphItem<TermId>>())
                .ok_or(Error::Overflow)?;
            let mut refs = Vec::new();
            for cell in cells {
                let wire = cell.map(|id| plan.top(id, memory)).transpose()?;
                memory.push(&mut refs, wire)?;
            }
            memory.release_bytes(cell_charge)?;
            let auxiliary = plan.graph_records(auxiliary, memory)?;
            memory.release_bytes(graph_charge)?;
            let receipt = plan.receipt();
            let head_and_cells = add(variables.len(), refs.len())?;
            let demand = add(add(receipt.terms, receipt.records)?, head_and_cells)?;
            bounded(Dimension::Nodes, demand, limits.nodes)?;
            plan.transport_sizes_with(head_and_cells)?;
            Ok(SelectOutput {
                terms: width(receipt.terms)?,
                row_count: width(rows)?,
                columns: width(variables.len())?,
                auxiliary_count: width(auxiliary.len())?,
                variables,
                refs,
                auxiliary,
            })
        })()
        .map_err(WriteError::Preflight)?;
        (|| {
            start_page(target, ordinal);
            plan.emit_terms(target.reborrow().init_terms(page.terms))?;
            page.emit(target.reborrow().init_select())?;
            set_completion(target.reborrow().init_completion(), completion)?;
            target.set_version(VERSION);
            Ok(plan.receipt())
        })()
        .map_err(WriteError::Emission)
    }
}

struct SelectOutput {
    terms: u32,
    row_count: u32,
    columns: u32,
    auxiliary_count: u32,
    variables: Vec<String>,
    refs: Vec<Option<WireRef>>,
    auxiliary: Vec<GraphItem<WireRef>>,
}

impl SelectOutput {
    fn emit(&self, mut out: wire::solutions::Builder<'_>) -> Result<(), Error> {
        let mut variables = out.reborrow().init_variables(self.columns);
        for (index, variable) in self.variables.iter().enumerate() {
            variables.set(width(index)?, variable.as_str());
        }
        let mut rows = out.reborrow().init_rows(self.row_count);
        let mut cells = self.refs.iter();
        for index in 0..self.row_count {
            let mut row = rows.reborrow().get(index).init_cells(self.columns);
            for column in 0..self.columns {
                let id = cells
                    .next()
                    .ok_or(Error::ResultShape("missing planned solution cell"))?;
                row.set(column, id.map_or(0, WireRef::ordinal));
            }
        }
        emit_graph_items(&self.auxiliary, out.init_auxiliary(self.auxiliary_count))
    }
}

fn copy_graph_item<I, F, E>(
    kind: GraphKind<I>,
    mut intern: F,
) -> Result<GraphKind<TermId>, Error<E>>
where
    F: FnMut(I) -> Result<TermId, Error<E>>,
{
    let mut quad = |q: QuadIds<I>| -> Result<_, Error<E>> {
        Ok(QuadIds {
            s: intern(q.s)?,
            p: intern(q.p)?,
            o: intern(q.o)?,
            g: q.g.map(&mut intern).transpose()?,
        })
    };
    Ok(match kind {
        GraphKind::NamedGraph(graph) => GraphKind::NamedGraph(intern(graph)?),
        GraphKind::Asserted(row) => GraphKind::Asserted(quad(row)?),
        GraphKind::Annotation(row) => GraphKind::Annotation(quad(row)?),
        GraphKind::Reifier {
            resource,
            target,
            graph,
        } => GraphKind::Reifier {
            resource: intern(resource)?,
            target: intern(target)?,
            graph: graph.map(intern).transpose()?,
        },
    })
}

pub(crate) struct SourceTerms<I> {
    ids: FastMap<I, TermId>,
    memory: usize,
    visits: usize,
}

impl<I> Default for SourceTerms<I> {
    fn default() -> Self {
        Self {
            ids: FastMap::default(),
            memory: 0,
            visits: 0,
        }
    }
}

impl<I> SourceTerms<I> {
    pub(crate) fn release<E>(self, memory: &mut Memory<'_, Ceiling>) -> Result<(), Error<E>> {
        let charge = self.memory;
        drop(self);
        Ok(memory.release_bytes(charge)?)
    }
}

impl<I: purrdf_core::ViewTermId> SourceTerms<I> {
    fn intern<D: DatasetView<Id = I>>(
        &mut self,
        view: &D,
        id: I,
        builder: &mut RdfDatasetBuilder,
        limits: Limits,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<TermId, Error<D::ReadError>> {
        let mut copy = CopySource {
            view,
            builder,
            limits,
            cache: self,
        };
        try_fold_nested_with_memory(
            (id, 1usize),
            &mut copy,
            CopySource::enter,
            CopySource::triple,
            |_, _, _| {},
            |error, _| Error::Storage(error),
            memory,
        )
    }
}

struct CopySource<'a, D: DatasetView> {
    view: &'a D,
    builder: &'a mut RdfDatasetBuilder,
    limits: Limits,
    cache: &'a mut SourceTerms<D::Id>,
}

type CopyEntry<I, E> = Result<Nested<(I, usize), TermId>, Error<E>>;

impl<D: DatasetView> CopySource<'_, D> {
    fn enter(
        &mut self,
        (id, depth): (D::Id, usize),
        memory: &mut Memory<'_, Ceiling>,
    ) -> CopyEntry<D::Id, D::ReadError> {
        bounded(Dimension::Depth, depth, self.limits.term_depth as usize)?;
        if let Some(id) = self.cache.ids.get(&id) {
            return Ok(Nested::Leaf(*id));
        }
        self.cache.visits = add(self.cache.visits, 1)?;
        bounded(
            Dimension::ExpandedNodes,
            self.cache.visits,
            self.limits.expanded_nodes,
        )?;
        let guard = self.view.resolve(id).map_err(Error::View)?;
        let value = match guard.term() {
            TermRef::Iri(value) => self.builder.intern_iri_with_memory(value, memory)?,
            TermRef::Blank { label, scope } => self
                .builder
                .intern_blank_with_memory(label, scope, memory)?,
            TermRef::Literal {
                lexical,
                datatype,
                language,
                direction,
            } => {
                let datatype = self.view.resolve(datatype).map_err(Error::View)?;
                let TermRef::Iri(datatype) = datatype.term() else {
                    return Err(Error::Kind(Position::Datatype));
                };
                self.builder.intern_literal_parts_with_memory(
                    lexical,
                    Some(datatype),
                    language,
                    direction,
                    memory,
                )?
            }
            TermRef::Triple { s, p, o } => {
                let depth = add(depth, 1)?;
                return Ok(Nested::Triple((s, depth), (p, depth), (o, depth)));
            }
        };
        self.mark(id, value, memory).map(Nested::Leaf)
    }

    fn triple(
        &mut self,
        (id, _): (D::Id, usize),
        s: TermId,
        p: TermId,
        o: TermId,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<TermId, Error<D::ReadError>> {
        let value = self.builder.intern_triple_with_memory(s, p, o, memory)?;
        self.mark(id, value, memory)
    }

    fn mark(
        &mut self,
        id: D::Id,
        value: TermId,
        memory: &mut Memory<'_, Ceiling>,
    ) -> Result<TermId, Error<D::ReadError>> {
        let count = add(self.cache.ids.len(), 1)?;
        bounded(Dimension::Nodes, count, self.limits.nodes)?;
        reserve_map_with_retained_memory(
            &mut self.cache.ids,
            &mut self.cache.memory,
            count,
            memory,
        )?;
        self.cache.ids.insert(id, value);
        Ok(value)
    }
}

/// Write one window of retained SELECT rows with an optional auxiliary window.
///
/// Borrow rows from their original admitted owner. Each page interns its
/// local terms once and encodes rows in order, including duplicates.
///
/// # Errors
/// Refuses the wrong result form, an invalid range, invalid or over-budget
/// inputs or an unsuccessful write. Discard the target on emission failure.
pub fn write_retained_select_page(
    result: &RetainedSparqlResult,
    rows: Range<usize>,
    auxiliary: Option<AuxiliaryGraph<'_>>,
    ordinal: u64,
    completion: PageCompletion<'_>,
    target: &mut wire::page::Builder<'_>,
    limits: Limits,
) -> Result<WriteReceipt, WriteError> {
    let (variables, retained) = result
        .solutions()
        .ok_or(WriteError::Preflight(Error::ResultShape("expected SELECT")))?;
    let rows = retained
        .get(rows)
        .ok_or(WriteError::Preflight(Error::ResultShape(
            "invalid solution window",
        )))?;
    let mut ceiling = Ceiling(limits.working_bytes);
    let mut memory = Memory::new(&mut ceiling);
    let mut plan = SelectPlan::new::<Infallible>(variables.iter(), limits, &mut memory)
        .map_err(WriteError::Preflight)?;
    stage_solution_values(&mut plan, rows, &mut memory).map_err(WriteError::Preflight)?;
    if let Some(auxiliary) = auxiliary {
        plan.add_auxiliary(auxiliary, &mut memory)
            .map_err(WriteError::Preflight)?;
    }
    plan.write(ordinal, completion, target, &mut memory)
}

fn stage_solution_values(
    plan: &mut SelectPlan,
    rows: &[SolutionRow],
    memory: &mut Memory<'_, Ceiling>,
) -> Result<(), Error> {
    for row in rows {
        plan.open_row(row.len())?;
        for value in row {
            plan.push_value(value.as_ref(), memory)?;
        }
        plan.close_row(memory)?;
    }
    Ok(())
}
