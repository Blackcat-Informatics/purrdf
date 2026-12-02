// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::{fmt, num::NonZeroU64};

use crate::v2::rows::OrderKey;
use crate::v2::{
    DecodedRows, FoldError, FrameType, MalformedReason, ReadFailure, Row, RowDisposition,
    RowFindings, RowHeader, RowOrder, WireError,
};

use super::arrival::ArrivalStatus;
use super::dictionary::{Dictionary, TermValue};

/// A row as delivered by the forward reader.
#[derive(Debug)]
#[non_exhaustive]
pub enum RowValue<'a> {
    /// Row whose terms have readable representations.
    Typed(TypedRow<'a>),
    /// Written IDs of a held or dropped row.
    Encoded(EncodedRow),
}

/// Written columns of an unresolved row.
#[derive(Debug)]
pub struct EncodedRow {
    /// Local ID of the named graph, or absence.
    pub graph: Option<u64>,
    columns: [u64; 4],
    count: usize,
}

impl EncodedRow {
    const fn read(row: Row) -> Self {
        let (graph, columns, count) = match row {
            Row::Quad([s, p, o], graph) => (graph, [p, o, s, 0], 3),
            Row::ReifierBinding([r, t], graph) => (graph, [r, t, 0, 0], 2),
            Row::Annotation([r, p, o], count, graph) => (graph, [r, p, o, count.get()], 4),
            Row::EmptyGraph(id) => (None, [id, 0, 0, 0], 1),
        };
        Self {
            graph,
            columns,
            count,
        }
    }

    /// Columns in the row type’s encoded order.
    #[must_use]
    pub fn columns(&self) -> &[u64] {
        &self.columns[..self.count]
    }
}

/// Row whose local terms resolve to typed or by-reference values.
#[non_exhaustive]
pub enum TypedRow<'a> {
    /// Subject, predicate, object and optional graph.
    Quad([TermValue<'a>; 3], Option<TermValue<'a>>),
    /// Reifier, triple term and optional graph.
    ReifierBinding([TermValue<'a>; 2], Option<TermValue<'a>>),
    /// Reifier, predicate, object, multiplicity and optional graph.
    Annotation([TermValue<'a>; 3], NonZeroU64, Option<TermValue<'a>>),
    /// Explicit empty named graph.
    EmptyGraph(TermValue<'a>),
}

impl fmt::Debug for TypedRow<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Quad(terms, graph) => f.debug_tuple("Quad").field(terms).field(graph).finish(),
            Self::ReifierBinding(terms, graph) => f
                .debug_tuple("ReifierBinding")
                .field(terms)
                .field(graph)
                .finish(),
            Self::Annotation(terms, count, graph) => f
                .debug_tuple("Annotation")
                .field(terms)
                .field(count)
                .field(graph)
                .finish(),
            Self::EmptyGraph(graph) => f.debug_tuple("EmptyGraph").field(graph).finish(),
        }
    }
}

impl<'a> TypedRow<'a> {
    fn read(row: Row, dictionary: &'a Dictionary) -> Result<Self, ReadFailure> {
        let term = |id| dictionary.term(id).ok_or(ReadFailure::MissingContent);
        let graph = |id: Option<u64>| id.map(term).transpose();
        Ok(match row {
            Row::Quad([s, p, o], g) => Self::Quad([term(s)?, term(p)?, term(o)?], graph(g)?),
            Row::ReifierBinding([r, t], g) => Self::ReifierBinding([term(r)?, term(t)?], graph(g)?),
            Row::Annotation([r, p, o], count, g) => {
                Self::Annotation([term(r)?, term(p)?, term(o)?], count, graph(g)?)
            }
            Row::EmptyGraph(g) => Self::EmptyGraph(term(g)?),
        })
    }
}

#[derive(Debug, Default)]
pub(super) struct Rows {
    last: [Option<OrderKey>; 3],
}

impl Rows {
    pub(super) fn opaque(&mut self, kind: FrameType) {
        if let Some(slot) = slot(kind) {
            self.last[slot] = None;
        }
    }

    pub(super) fn observe<'a>(
        &mut self,
        kind: FrameType,
        header: RowHeader,
        payload: &[u8],
        dictionary: &'a mut Dictionary,
        deliver: impl FnMut(u64, RowValue<'a>, ArrivalStatus),
    ) -> Result<(bool, RowFindings), ReadFailure> {
        let previous = slot(kind).and_then(|slot| self.last[slot].take());
        let mut decoded = header.decode(payload).map_err(ReadFailure::Content)?;
        dictionary
            .check_annotations(&decoded.rows)
            .map_err(|error| match error {
                FoldError::RepeatedAnnotation => ReadFailure::Content(
                    WireError::new(MalformedReason::UnorderedOrRepeated, 0).into(),
                ),
                other => ReadFailure::Fold(other),
            })?;
        let findings = admit(&decoded, dictionary, deliver)?;
        if let Some(slot) = slot(kind)
            && decoded.order == Some(RowOrder::Canonical)
        {
            if let (Some(previous), Some(first)) = (previous, decoded.rows.first()) {
                decoded.declared_order_violated |= previous >= first.order_key();
            }
            self.last[slot] = decoded.rows.last().map(|row| row.order_key());
        }
        Ok((decoded.declared_order_violated, findings))
    }
}

fn slot(kind: FrameType) -> Option<usize> {
    match kind {
        FrameType::Quads => Some(0),
        FrameType::ReifierBindings => Some(1),
        FrameType::Annotations => Some(2),
        _ => None,
    }
}

fn admit<'a>(
    decoded: &DecodedRows,
    dictionary: &'a Dictionary,
    mut deliver: impl FnMut(u64, RowValue<'a>, ArrivalStatus),
) -> Result<RowFindings, ReadFailure> {
    let mut findings = RowFindings::default();
    for (index, &row) in decoded.rows.iter().enumerate() {
        let (value, status) = match dictionary.row(row) {
            Ok(by_reference) => (
                RowValue::Typed(TypedRow::read(row, dictionary)?),
                if by_reference {
                    ArrivalStatus::ByReference
                } else {
                    ArrivalStatus::Folded
                },
            ),
            Err(RowDisposition::Held) => {
                findings.opaque_term = true;
                (
                    RowValue::Encoded(EncodedRow::read(row)),
                    ArrivalStatus::Held,
                )
            }
            Err(RowDisposition::ForwardReference) => {
                findings.forward_reference = true;
                (
                    RowValue::Encoded(EncodedRow::read(row)),
                    ArrivalStatus::Dropped,
                )
            }
            Err(RowDisposition::PositionConstraint) => {
                findings.position_constraint = true;
                (
                    RowValue::Encoded(EncodedRow::read(row)),
                    ArrivalStatus::Dropped,
                )
            }
            Err(RowDisposition::Accepted(_)) => unreachable!("admission errors name a refusal"),
        };
        deliver(index as u64, value, status);
    }
    Ok(findings)
}
