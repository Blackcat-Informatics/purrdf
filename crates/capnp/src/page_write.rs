// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_core::DatasetView;
use purrdf_lex::allocation::{Ceiling, Memory};

use crate::page::validate_ask;
use crate::page_completion::{preflight_completion, set_completion};
use crate::write::{Plan, set_reifier, set_statement, width};
use crate::{
    Dimension, Error, GraphItem, GraphKind, Limits, Membership, PageCompletion, VERSION, WireRef,
    WriteError, WriteReceipt, bounded, results_capnp as wire,
};

pub(crate) fn emit_graph_items<E>(
    items: &[GraphItem<WireRef>],
    mut output: capnp::struct_list::Builder<'_, wire::graph_item::Owned>,
) -> Result<(), Error<E>> {
    for (at, item) in items.iter().enumerate() {
        let mut writer = output.reborrow().get(width(at)?);
        writer.set_membership(match item.membership {
            Membership::Primary => wire::Membership::Primary,
            Membership::Auxiliary => wire::Membership::Auxiliary,
        });
        match item.kind {
            GraphKind::Asserted(statement) => set_statement(writer.init_asserted(), statement),
            GraphKind::Annotation(statement) => set_statement(writer.init_annotation(), statement),
            GraphKind::Reifier {
                resource,
                target,
                graph,
            } => {
                set_reifier(writer.init_reifier(), resource, target, graph);
            }
            GraphKind::NamedGraph(graph) => writer.set_named_graph(graph.ordinal()),
        }
    }
    Ok(())
}

pub(crate) fn start_page(target: &mut wire::page::Builder<'_>, ordinal: u64) {
    target.set_version(0);
    target.set_ordinal(ordinal);
}

/// Iterate the asserted statements, reifiers, annotations and named graph
/// declarations of a dataset view in that order, with the given membership.
///
/// A failing backing view can stop iteration early. Pass that same view to
/// the page writer, which checks its original failure latch.
pub fn graph_items<D: DatasetView + ?Sized>(
    view: &D,
    membership: Membership,
) -> impl Iterator<Item = GraphItem<D::Id>> + '_ {
    let asserted = std::iter::once_with(move || view.quads())
        .flatten()
        .map(GraphKind::Asserted);
    let reifiers = std::iter::once_with(move || view.reifier_quads())
        .flatten()
        .map(|row| GraphKind::Reifier {
            resource: row.s,
            target: row.o,
            graph: row.g,
        });
    let annotations = std::iter::once_with(move || view.annotation_quads())
        .flatten()
        .map(GraphKind::Annotation);
    let graphs =
        std::iter::once_with(move || view.supports_named_graphs().then(|| view.named_graphs()))
            .flatten()
            .flatten()
            .map(GraphKind::NamedGraph);
    asserted
        .chain(reifiers)
        .chain(annotations)
        .chain(graphs)
        .map(move |kind| GraphItem { membership, kind })
}

/// Write one ordered window of graph records into a caller-owned page builder.
///
/// The records' term IDs must belong to `view`. Admission includes their
/// shared references and their expanded term occurrences. The writer
/// consumes only the supplied window and never builds owned result terms.
///
/// # Errors
/// Invalid or over-budget input and early source failures leave the target
/// unchanged. On late failure, discard the incomplete version-zero target.
pub fn write_graph_page<D: DatasetView + ?Sized>(
    view: &D,
    rows: impl IntoIterator<Item = GraphItem<D::Id>>,
    ordinal: u64,
    completion: PageCompletion<'_>,
    target: &mut wire::page::Builder<'_>,
    limits: Limits,
) -> Result<WriteReceipt, WriteError<D::ReadError>> {
    let mut ceiling = Ceiling(limits.working_bytes);
    let mut memory = Memory::new(&mut ceiling);
    let mut plan = Plan::new(view, limits);
    let (rows, terms, count) = (|| {
        plan.ready()?;
        plan.extra_bytes(preflight_completion(completion, limits)?)?;
        let rows = plan.graph_records(rows, &mut memory)?;
        if completion.withheld() && !rows.is_empty() {
            return Err(Error::ResultShape("withheld graph has records"));
        }
        plan.transport_sizes()?;
        plan.ready()?;
        let terms = width(plan.receipt().terms)?;
        let count = width(rows.len())?;
        Ok((rows, terms, count))
    })()
    .map_err(WriteError::Preflight)?;
    (|| {
        start_page(target, ordinal);
        plan.emit_terms(target.reborrow().init_terms(terms))?;
        emit_graph_items(&rows, target.reborrow().init_graph(count))?;
        set_completion(target.reborrow().init_completion(), completion)?;
        plan.ready()?;
        target.set_version(VERSION);
        Ok(plan.receipt())
    })()
    .map_err(WriteError::Emission)
}

/// Write an ASK answer with explicit source completion.
///
/// # Errors
/// Refuses a completion value or result record that does not fit the page
/// limits. A preflight failure leaves the target unchanged.
pub fn write_ask_page(
    answer: Option<bool>,
    ordinal: u64,
    completion: PageCompletion<'_>,
    target: &mut wire::page::Builder<'_>,
    limits: Limits,
) -> Result<WriteReceipt, WriteError> {
    bounded(Dimension::Nodes, 1, limits.nodes).map_err(WriteError::Preflight)?;
    validate_ask(answer, completion).map_err(WriteError::Preflight)?;
    preflight_completion(completion, limits).map_err(WriteError::Preflight)?;
    start_page(target, ordinal);
    target.reborrow().init_terms(0);
    let mut ask = target.reborrow().init_ask();
    match answer {
        Some(value) => ask.set_value(value),
        None => ask.set_absent(()),
    }
    set_completion(target.reborrow().init_completion(), completion)
        .map_err(WriteError::Emission)?;
    target.set_version(VERSION);
    Ok(WriteReceipt {
        terms: 0,
        records: 1,
    })
}
