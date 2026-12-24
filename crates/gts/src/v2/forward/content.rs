// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;
use core::ops::Range;

use crate::v2::fields::Fields;
use crate::v2::rdf::dictionary::ByReferenceTerms;
use crate::v2::read::blob::forward::{self as blobs, Record};
use crate::v2::references::{
    EntryAdmission, Leaf, LeafNode, LocalTerms, decode_bindings, decode_suppressions,
};
use crate::v2::{
    Binding, DefinitionFindings, FormedBudget, FrameEnvelope, FrameField, FrameType, LinkState,
    PayloadBudget, ReadFailure, RowFindings, RowHeader, Suppression,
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
pub(super) struct Content<'a> {
    segment: u64,
    registry: NonZeroU64,
    dictionary: Dictionary<'a>,
    rows: Rows,
    /// Comparison inputs from the last decoded row frame.
    retained: Option<RetainedRows>,
    /// The unit occurrences of the last unit frame, with the decoded payload
    /// ranges of verified units, for comparison with a string index.
    units: Option<RetainedUnits>,
    /// The source records of the last clear terms, bindings, suppression or
    /// blob frame, for the comparison of a `source_index`.
    source: Option<crate::v2::summary::Source>,
}

#[derive(Debug)]
pub(super) struct RetainedRows {
    pub(super) layout: crate::v2::rows::RowLayout,
    pub(super) scope: crate::v2::rdf::RowScope,
    pub(super) complete: bool,
}

/// The occurrences of one unit frame as the forward read saw them.
#[derive(Debug)]
pub(super) struct RetainedUnits {
    pub(super) kind: FrameType,
    /// One entry per member of a pack, or the one entry of a blob or chunk:
    /// its occurrence and the range of its verified bytes.
    pub(super) members: Vec<(crate::v2::summary::Occurrence, Option<Range<usize>>)>,
}

impl Content<'_> {
    pub(super) fn new(segment: u64, registry: NonZeroU64) -> Self {
        Self {
            segment,
            registry,
            dictionary: Dictionary::new(segment),
            rows: Rows::default(),
            retained: None,
            units: None,
            source: None,
        }
    }

    pub(super) fn suffix(&self) -> Content<'_> {
        Content {
            segment: self.segment,
            registry: self.registry,
            dictionary: self.dictionary.suffix(),
            rows: self.rows,
            retained: None,
            units: None,
            source: None,
        }
    }

    /// Take the admitted row layout for comparison over the direct payload.
    pub(super) const fn take_rows(&mut self) -> Option<RetainedRows> {
        self.retained.take()
    }

    /// Take the source records the last frame retained.
    pub(super) fn take_source(&mut self) -> Option<crate::v2::summary::Source> {
        self.source.take()
    }

    /// Take the unit occurrences the last unit frame retained.
    pub(super) fn take_units(&mut self) -> Option<RetainedUnits> {
        self.units.take()
    }

    pub(super) fn position_payload(
        &self,
        budget: &mut PayloadBudget,
        summaries: &crate::v2::summary::Intervals,
        ordinary: u64,
    ) {
        budget.at_frame(
            self.dictionary.terms().next_id(),
            summaries.summary_window(ordinary),
        );
    }

    /// The dictionary and fold a summary comparison resolves rows in.
    pub(super) fn comparison_context(
        &self,
    ) -> (&crate::v2::rdf::SegmentDictionary, &crate::v2::RdfFold) {
        (self.dictionary.terms(), &self.dictionary.fold)
    }

    /// Earlier definitions admitted by reference under forward access.
    pub(super) fn comparison_references(&self) -> &ByReferenceTerms {
        &self.dictionary.references
    }

    /// The settled prefix a suffix content resolves identifiers in.
    pub(super) fn comparison_prefix(
        &self,
    ) -> Option<crate::v2::rdf::dictionary::DictionaryPrefix<'_>> {
        self.dictionary.prefix
    }

    pub(super) fn mark_doubt(&mut self) {
        self.dictionary.mark_doubt();
    }

    pub(super) fn omit(
        &mut self,
        envelope: &FrameEnvelope<'_>,
        (kind, link, verified): (Option<FrameType>, LinkState, bool),
        budget: &PayloadBudget,
        values: &mut Values<'_>,
        stopped: bool,
    ) -> Result<(), ReadFailure> {
        if link == LinkState::Broken && !envelope.transparent() {
            self.dictionary.mark_broken_link();
        }
        let Some(kind) = kind else {
            return Ok(());
        };
        self.rows.opaque(kind);
        if kind == FrameType::Terms && !stopped {
            if !budget.admits_content(envelope.field_length(FrameField::Content)) {
                self.dictionary.forget_term_order();
                return Ok(());
            }
            let reservation = crate::v2::terms::reserve_content(
                envelope.read_field(FrameField::Content),
                self.dictionary.terms().next_id(),
                self.registry,
                verified && link != LinkState::Broken,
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
        options: ContentOptions,
        values: &mut Values<'_>,
        formed: &mut FormedBudget,
        emit: impl FnMut(Arrival, Value<'_>),
    ) -> Result<ContentChecks, ReadFailure> {
        self.admit(position, input, options, values, formed, Some(emit))
    }

    pub(super) fn check(
        &mut self,
        input: Input<'_>,
        options: ContentOptions,
        values: &mut Values<'_>,
        formed: &mut FormedBudget,
    ) -> Result<ContentChecks, ReadFailure> {
        self.admit(
            0,
            input,
            options,
            values,
            formed,
            None::<fn(Arrival, Value<'_>)>,
        )
    }

    fn admit(
        &mut self,
        position: u64,
        input: Input<'_>,
        ContentOptions {
            capture_units,
            compare_sources,
        }: ContentOptions,
        values: &mut Values<'_>,
        formed: &mut FormedBudget,
        mut emit: Option<impl FnMut(Arrival, Value<'_>)>,
    ) -> Result<ContentChecks, ReadFailure> {
        let Input {
            kind,
            content,
            bytes,
        } = input;
        let segment = self.segment;
        let arrivals = emit.is_some();
        let mut deliver = |index, category, source, status, foreign, value: Value<'_>| {
            if let Some(emit) = &mut emit {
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
            }
        };
        let mut checks = ContentChecks::default();
        let compare_sources =
            compare_sources && self.registry >= crate::v2::snapshot::transport::REGISTRY;
        if let Some(rows) = RowHeader::read_verified(kind, content, self.registry) {
            let row_header = match rows {
                Ok(header) => header,
                Err(cause) => {
                    self.rows.opaque(kind);
                    return Err(ReadFailure::Content(cause));
                }
            };
            let scope = self.dictionary.terms().row_scope();
            let (order, rows, layout) = self.rows.observe(
                kind,
                row_header,
                bytes,
                &mut self.dictionary,
                arrivals.then_some(|index, row, status| {
                    deliver(
                        index,
                        ArrivalKind::Row,
                        kind,
                        status,
                        false,
                        Value::Row(row),
                    );
                }),
            )?;
            checks.order_violated = order;
            checks.rows = rows;
            self.retained = compare_sources.then_some(RetainedRows {
                layout,
                scope,
                complete: rows == RowFindings::default(),
            });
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
                let source = if compare_sources
                    && let (Ok(first), Ok(count)) = (
                        u64::try_from(reservation.start),
                        u64::try_from(reservation.end - reservation.start),
                    ) {
                    crate::v2::summary::retain_term_marks(first, &decoded.terms).map(|marks| {
                        crate::v2::summary::Source::Terms {
                            first,
                            count,
                            marks,
                        }
                    })
                } else {
                    None
                };
                checks.terms = Some(
                    self.dictionary
                        .observe(values, &reservation, Some(decoded))
                        .map_err(ReadFailure::Fold)?,
                );
                self.source = source;
                if arrivals {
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
            }
            FrameType::Bindings => {
                let mut content = content;
                content.record(1)?;
                let count = content.uint()?;
                let bindings =
                    decode_bindings(bytes, count, self.registry).map_err(ReadFailure::Content)?;
                let terms = self.local_terms();
                for (index, binding) in bindings.iter().copied().enumerate() {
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
                if compare_sources {
                    self.source = crate::v2::summary::retain_bindings(
                        bindings,
                        (self.dictionary.terms(), self.dictionary.prefix),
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
                for (index, entry) in entries.iter().copied().enumerate() {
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
                if compare_sources {
                    self.source = crate::v2::summary::retain_suppressions(
                        entries,
                        (self.dictionary.terms(), self.dictionary.prefix),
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
                let mut blob_names = compare_sources.then(Vec::new);
                let mut retained = ((compare_sources || capture_units)
                    && matches!(kind, FrameType::Chunk | FrameType::Blob | FrameType::Pack))
                .then(|| RetainedUnits {
                    kind,
                    members: Vec::new(),
                });
                checks.unit_mismatches =
                    blobs::inspect(kind, content, bytes, self.registry, |index, record| {
                        if matches!(record, Record::Unit { .. } | Record::UnitMismatch(_)) {
                            checks.unit_count += 1;
                        }
                        if let Some(retained) = &mut retained {
                            retained.observe(index, &record, bytes)?;
                        }
                        if let Record::Declaration {
                            kind: FrameType::Blob | FrameType::Recipe | FrameType::External,
                            name,
                            ..
                        } = &record
                        {
                            push_source_record(&mut blob_names, (index, name.digest));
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
                self.units = retained;
                self.source = blob_names
                    .filter(|names| packed || !names.is_empty())
                    .map(crate::v2::summary::Source::Blobs);
            }
            FrameType::Commit
            | FrameType::Index
            | FrameType::StructuralIndex
            | FrameType::Parity
            | FrameType::Snapshot
            | FrameType::Certification
            | FrameType::Summary
            | FrameType::StatePage
            | FrameType::Executable
            | FrameType::StringIndex
            | FrameType::SourceIndex => {}
            _ => return Err(ReadFailure::Frame(kind)),
        }
        Ok(checks)
    }

    fn local_terms(&self) -> LocalTerms<'_> {
        let dictionary = self.dictionary.terms();
        LocalTerms::new(dictionary, dictionary.row_scope(), &self.dictionary.fold)
            .with_prefix(self.dictionary.prefix)
    }
}

fn push_source_record<T>(records: &mut Option<Vec<T>>, record: T) {
    let Some(retained) = records else {
        return;
    };
    if retained.try_reserve(1).is_err() {
        *records = None;
        return;
    }
    retained.push(record);
}

#[derive(Clone, Copy, Default)]
pub(super) struct ContentOptions {
    pub(super) capture_units: bool,
    pub(super) compare_sources: bool,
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

impl RetainedUnits {
    /// Retain an occurrence at the member position assigned by the decoder.
    fn observe(
        &mut self,
        index: u64,
        record: &Record<'_>,
        payload: &[u8],
    ) -> Result<(), ReadFailure> {
        use crate::v2::fields::push;
        use crate::v2::summary::Occurrence;

        let at = usize::try_from(index).map_err(|_| ReadFailure::ForwardInputTooLong)?;
        let entry = match record {
            Record::Unit { name, bytes } => {
                // The decoder returns the entire payload or a pack member
                // borrowed from it. Record only the checked subslice range.
                let start = bytes
                    .as_ptr()
                    .addr()
                    .checked_sub(payload.as_ptr().addr())
                    .ok_or(ReadFailure::MissingContent)?;
                let end = start
                    .checked_add(bytes.len())
                    .filter(|&end| end <= payload.len())
                    .ok_or(ReadFailure::MissingContent)?;
                (
                    Occurrence::Verified {
                        digest: name.digest,
                        length: name.length,
                    },
                    Some(start..end),
                )
            }
            Record::UnitMismatch(_) => (Occurrence::Unavailable, None),
            Record::Declaration { kind, .. }
                if self.kind == FrameType::Pack
                    && matches!(kind, FrameType::Recipe | FrameType::Value) =>
            {
                (Occurrence::Ineligible, None)
            }
            Record::Declaration { .. } => return Ok(()),
        };
        while self.members.len() < at {
            push(&mut self.members, (Occurrence::Unavailable, None))?;
        }
        if self.members.len() == at {
            push(&mut self.members, entry)?;
        }
        Ok(())
    }
}
