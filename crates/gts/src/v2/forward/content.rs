// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;

use crate::v2::fields::Fields;
use crate::v2::read::blob::forward::{self as blobs, Record};
use crate::v2::references::{
    EntryAdmission, Leaf, LeafNode, LocalTerms, decode_bindings, decode_suppressions,
};
use crate::v2::{
    Binding, DefinitionFindings, FormedBudget, FrameCheck, FrameEnvelope, FrameField, FrameType,
    LinkState, PayloadBudget, ReadFailure, RowFindings, RowHeader, Suppression,
};

use super::arrival::{Arrival, ArrivalKind, ArrivalStatus, finality};
use super::dictionary::{Dictionary, TermValue, Values};
use super::rows::{RowValue, Rows};

/// Value associated with a forward arrival.
#[derive(Debug)]
#[non_exhaustive]
pub enum Value<'a> {
    /// Local term ID and its definition when readable.
    Term(u64, Option<TermValue<'a>>),
    /// Admitted or held row.
    Row(RowValue<'a>),
    /// Parsed reference binding.
    Binding(Binding<Leaf<'a>>),
    /// Parsed suppression entry.
    Entry(Suppression<Leaf<'a>>),
    /// Declaration or unit produced by a blob-family frame.
    Blob(Record<'a>),
}

/// Findings from admitting decoded frame content.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct ContentChecks {
    pub(super) skipped_rebuilds: Vec<Option<u64>>,
    /// Term-definition admission findings.
    pub terms: Option<DefinitionFindings>,
    /// Row and reference admission findings.
    pub rows: RowFindings,
    /// The frame violates its declared row order.
    pub order_violated: bool,
    /// Number of unit declarations whose bytes have a different digest.
    pub unit_mismatches: u64,
    pub(super) unit_count: u64,
}

impl ContentChecks {
    fn skip_rebuild(&mut self, packed: bool, index: u64) -> Result<(), ReadFailure> {
        Ok(crate::v2::fields::push(
            &mut self.skipped_rebuilds,
            packed.then_some(index),
        )?)
    }
}

#[derive(Debug)]
pub(super) struct Content {
    segment: u64,
    registry: NonZeroU64,
    dictionary: Dictionary,
    rows: Rows,
}

impl Content {
    pub(super) fn new(segment: u64, registry: NonZeroU64) -> Self {
        Self {
            segment,
            registry,
            dictionary: Dictionary::new(segment),
            rows: Rows::default(),
        }
    }

    pub(super) fn next_term(&self) -> u128 {
        self.dictionary.terms().next_id()
    }

    pub(super) fn mark_doubt(&mut self) {
        self.dictionary.mark_doubt();
    }

    pub(super) fn omit(
        &mut self,
        envelope: &FrameEnvelope<'_>,
        checked: &FrameCheck<'_>,
        budget: &PayloadBudget,
        values: &mut Values,
        stopped: bool,
    ) -> Result<(), ReadFailure> {
        if checked.link.state == LinkState::Broken && !envelope.transparent() {
            self.dictionary.mark_broken_link();
        }
        let Some(kind) = checked.kind else {
            return Ok(());
        };
        self.rows.opaque(kind);
        if kind == FrameType::Terms && !stopped {
            let reservation = crate::v2::terms::reserve(
                envelope,
                checked,
                self.dictionary.terms().next_id(),
                self.registry,
                budget.admits_content(envelope.field_length(FrameField::Content)),
                false,
            )
            .map_err(ReadFailure::Framing)?;
            self.dictionary
                .observe(values, &reservation, None)
                .map_err(ReadFailure::Fold)?;
        }
        Ok(())
    }

    pub(super) fn observe(
        &mut self,
        position: u64,
        input: Input<'_>,
        values: &mut Values,
        formed: &mut FormedBudget,
        mut emit: impl FnMut(Arrival, Value<'_>),
    ) -> Result<ContentChecks, ReadFailure> {
        let Input {
            kind,
            content,
            bytes,
        } = input;
        let segment = self.segment;
        let mut deliver = |index, category, source, status, foreign, value: Value<'_>| {
            emit(
                Arrival {
                    kind: category,
                    segment,
                    position,
                    index,
                    status,
                    finality: finality(category, status, source, foreign),
                },
                value,
            );
        };
        let mut checks = ContentChecks::default();
        if let Some(rows) = RowHeader::read_verified(kind, content, self.registry) {
            let row_header = match rows {
                Ok(header) => header,
                Err(cause) => {
                    self.rows.opaque(kind);
                    return Err(ReadFailure::Content(cause));
                }
            };
            let (order, rows) = self.rows.observe(
                kind,
                row_header,
                bytes,
                &mut self.dictionary,
                |index, row, status| {
                    deliver(
                        index,
                        ArrivalKind::Row,
                        kind,
                        status,
                        false,
                        Value::Row(row),
                    );
                },
            )?;
            checks.order_violated = order;
            checks.rows = rows;
            return Ok(checks);
        }
        match kind {
            FrameType::Terms => {
                let dictionary = self.dictionary.terms();
                let reservation = crate::v2::terms::reserve_verified(
                    content,
                    dictionary.next_id(),
                    self.registry,
                )
                .map_err(ReadFailure::Framing)?;
                let decoded = if let Some(Ok(header)) = &reservation.content {
                    header.decode(bytes, formed)
                } else {
                    self.dictionary
                        .observe(values, &reservation, None)
                        .map_err(ReadFailure::Fold)?;
                    return Err(match reservation.content {
                        Some(Err(cause)) => ReadFailure::Content(cause),
                        _ => ReadFailure::Frame(kind),
                    });
                };
                let decoded = match decoded {
                    Ok(decoded) => decoded,
                    Err(cause) => {
                        self.dictionary
                            .observe(values, &reservation, None)
                            .map_err(ReadFailure::Fold)?;
                        return Err(ReadFailure::Content(cause));
                    }
                };
                checks.terms = Some(
                    self.dictionary
                        .observe(values, &reservation, Some(decoded))
                        .map_err(ReadFailure::Fold)?,
                );
                for at in reservation.start..reservation.end {
                    let id = at as u64;
                    let value = self.dictionary.term(id);
                    let status = match value {
                        Some(TermValue::Resolved(..)) => ArrivalStatus::Folded,
                        Some(TermValue::ByReference(_)) => ArrivalStatus::ByReference,
                        None => ArrivalStatus::Unreadable,
                    };
                    deliver(
                        (at - reservation.start) as u64,
                        ArrivalKind::Term,
                        kind,
                        status,
                        false,
                        Value::Term(id, value),
                    );
                }
            }
            FrameType::Bindings => {
                let mut content = content;
                content.record(1)?;
                let count = content.uint()?;
                let bindings =
                    decode_bindings(bytes, count, self.registry).map_err(ReadFailure::Content)?;
                let terms = self.local_terms();
                for (index, binding) in bindings.into_iter().enumerate() {
                    let admission = terms
                        .binding_status(binding, &self.dictionary.references)
                        .map_err(ReadFailure::Fold)?;
                    let status = entry_status(&admission, &mut checks.rows);
                    deliver(
                        index as u64,
                        ArrivalKind::Binding,
                        kind,
                        status,
                        foreign(binding.term),
                        Value::Binding(binding),
                    );
                }
            }
            FrameType::Suppress => {
                let mut content = content;
                content.record(1)?;
                let count = content.uint()?;
                let entries = decode_suppressions(bytes, count, self.registry)
                    .map_err(ReadFailure::Content)?;
                let terms = self.local_terms();
                for (index, entry) in entries.into_iter().enumerate() {
                    let admission = terms
                        .suppression_status(entry, &self.dictionary.references)
                        .map_err(ReadFailure::Fold)?;
                    let status = entry_status(&admission, &mut checks.rows);
                    let has_foreign = LocalTerms::suppression_leaves(entry)
                        .into_iter()
                        .flatten()
                        .any(foreign);
                    deliver(
                        index as u64,
                        ArrivalKind::Suppression,
                        kind,
                        status,
                        has_foreign,
                        Value::Entry(entry),
                    );
                }
            }
            FrameType::Chunk
            | FrameType::Blob
            | FrameType::Recipe
            | FrameType::Value
            | FrameType::Pack
            | FrameType::External => {
                let packed = kind == FrameType::Pack;
                checks.unit_mismatches =
                    blobs::inspect(kind, content, bytes, self.registry, |index, record| {
                        if matches!(record, Record::Unit { .. } | Record::UnitMismatch(_)) {
                            checks.unit_count += 1;
                        }
                        let (category, source) = match record {
                            Record::Declaration {
                                kind,
                                name,
                                entries,
                                ..
                            } => {
                                if entries.is_some() {
                                    checks.skip_rebuild(packed, index)?;
                                }
                                if kind == FrameType::Value {
                                    values.declare(name)?;
                                }
                                (ArrivalKind::Declaration, kind)
                            }
                            Record::Unit { .. } => (ArrivalKind::Unit, kind),
                            Record::UnitMismatch(..) => return Ok(()),
                        };
                        deliver(
                            index,
                            category,
                            source,
                            ArrivalStatus::Folded,
                            false,
                            Value::Blob(record),
                        );
                        Ok(())
                    })?;
            }
            FrameType::Commit | FrameType::Index | FrameType::Parity | FrameType::Snapshot => {}
            _ => return Err(ReadFailure::Frame(kind)),
        }
        Ok(checks)
    }

    fn local_terms(&self) -> LocalTerms<'_> {
        let dictionary = self.dictionary.terms();
        LocalTerms::new(dictionary, dictionary.row_scope(), &self.dictionary.fold)
    }
}

/// Check content that a declared end exposes while recovery holds its arrivals.
pub(super) fn check_held(
    input: Input<'_>,
    registry: NonZeroU64,
    next_term: &mut u128,
    formed: &mut FormedBudget,
) -> Result<ContentChecks, ReadFailure> {
    let mut checks = ContentChecks::default();
    let Input {
        kind,
        mut content,
        bytes,
    } = input;
    if let Some(header) = RowHeader::read_verified(kind, content, registry) {
        header
            .and_then(|header| header.decode(bytes))
            .map_err(ReadFailure::Content)?;
        return Ok(checks);
    }
    match kind {
        FrameType::Terms => {
            let reservation = crate::v2::terms::reserve_verified(content, *next_term, registry)
                .map_err(ReadFailure::Framing)?;
            *next_term = reservation.end;
            reservation
                .content
                .ok_or(ReadFailure::Frame(kind))?
                .and_then(|header| header.decode(bytes, formed).map(drop))
                .map_err(ReadFailure::Content)?;
        }
        FrameType::Bindings => {
            content.record(1)?;
            decode_bindings(bytes, content.uint()?, registry).map_err(ReadFailure::Content)?;
        }
        FrameType::Suppress => {
            content.record(1)?;
            decode_suppressions(bytes, content.uint()?, registry).map_err(ReadFailure::Content)?;
        }
        FrameType::Chunk
        | FrameType::Blob
        | FrameType::Recipe
        | FrameType::Value
        | FrameType::Pack
        | FrameType::External => {
            checks.unit_mismatches =
                blobs::inspect(kind, content, bytes, registry, |index, record| {
                    if matches!(
                        record,
                        Record::Declaration {
                            entries: Some(_),
                            ..
                        }
                    ) {
                        checks.skip_rebuild(kind == FrameType::Pack, index)?;
                    }
                    checks.unit_count += u64::from(matches!(
                        record,
                        Record::Unit { .. } | Record::UnitMismatch(_)
                    ));
                    Ok(())
                })?;
        }
        FrameType::Commit | FrameType::Index | FrameType::Parity | FrameType::Snapshot => {}
        _ => return Err(ReadFailure::Frame(kind)),
    }
    Ok(checks)
}

#[derive(Clone, Copy)]
pub(super) struct Input<'a> {
    pub(super) kind: FrameType,
    pub(super) content: Fields<'a>,
    pub(super) bytes: &'a [u8],
}

fn foreign(leaf: Leaf<'_>) -> bool {
    leaf.nodes()
        .any(|node| matches!(node, LeafNode::Blank { .. }))
}

fn entry_status(admission: &EntryAdmission<bool>, findings: &mut RowFindings) -> ArrivalStatus {
    match admission {
        EntryAdmission::Accepted(false) => ArrivalStatus::Folded,
        EntryAdmission::Accepted(true) => ArrivalStatus::ByReference,
        EntryAdmission::HeldUntilCommit(_) | EntryAdmission::OpaqueTerm => {
            findings.opaque_term = true;
            ArrivalStatus::Held
        }
        EntryAdmission::ForwardReference => {
            findings.forward_reference = true;
            ArrivalStatus::Dropped
        }
    }
}
