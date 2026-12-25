// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::collections::TryReserveError;

use purrdf_hash::blake3::Hasher;

use super::{DecodeErrorKind, GraphReader, HeldItems, RESYNC_MAX_BYTES, ReadError, ReadFailure};
use crate::FastMap;
use crate::v2::{
    fields::push,
    header::ResyncDeclaration,
    rdf::{UNIT_CONTEXT, unit_digest},
};

/// How the reader reached a resync opener.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ResyncReach {
    /// The framing walk delimited the item in sequence.
    Walked,
    /// A scan accepted the item after losing framing.
    Scanned,
}

/// Result of checking the declared digest of the bytes before a resync opener.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ResyncPast {
    /// The opener declares no past digest.
    Absent,
    /// The unit digest of the admitted range equals the declaration.
    Matches,
    /// The unit digest of the admitted range differs from the declaration.
    Differs,
    /// The range, algorithm or independent byte budget prevents the check.
    NotChecked,
}

/// A decoded resync opener and the reader's past check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResyncOpener {
    /// File-relative segment ordinal.
    pub segment: u64,
    /// Byte offset where the reader found the opener.
    pub offset: usize,
    /// Byte offset recorded in the opener.
    pub declared_offset: u64,
    /// Whether the opener was walked or scanned.
    pub reach: ResyncReach,
    /// Result of checking the past digest without changing the payload budget.
    pub past: ResyncPast,
    /// Advisory marks that do not apply to this reader.
    pub marks_ignored: u64,
}

struct PastCheck<'a> {
    opener: usize,
    start: usize,
    end: usize,
    digest: &'a [u8],
}

pub(super) struct PastChecks<'a> {
    ends: FastMap<usize, usize>,
    pending: Vec<PastCheck<'a>>,
    remaining: Option<u64>,
}

impl<'a> PastChecks<'a> {
    pub(super) fn new(limit: u64) -> Self {
        Self {
            ends: FastMap::default(),
            pending: Vec::new(),
            remaining: Some(limit),
        }
    }

    pub(super) fn admit(
        &mut self,
        opener: usize,
        at: usize,
        declaration: ResyncDeclaration<'a>,
        hash_available: bool,
    ) -> Result<ResyncPast, TryReserveError> {
        let Some(digest) = declaration.past else {
            return Ok(ResyncPast::Absent);
        };
        let Some(remaining) = self.remaining else {
            return Ok(ResyncPast::NotChecked);
        };
        let Some(start) = usize::try_from(declaration.offset)
            .ok()
            .and_then(|length| at.checked_sub(length))
            .filter(|_| hash_available)
        else {
            return Ok(ResyncPast::NotChecked);
        };
        if start == at {
            return Ok(past_outcome(digest, &unit_digest(&[])));
        }
        // The framing walk gives each checked range with the same start
        // an increasing end. Charge the new bytes in file order.
        let end = self.ends.get(&start).copied();
        self.remaining = remaining.checked_sub((at - end.unwrap_or(start)) as u64);
        if self.remaining.is_none() {
            return Ok(ResyncPast::NotChecked);
        }
        if end.is_none() {
            self.ends.try_reserve(1)?;
        }
        push(
            &mut self.pending,
            PastCheck {
                opener,
                start,
                end: at,
                digest,
            },
        )?;
        self.ends.insert(start, at);
        Ok(ResyncPast::NotChecked)
    }

    pub(super) fn finish(self, bytes: &[u8], openers: &mut [ResyncOpener]) {
        let Self { mut pending, .. } = self;
        // Past checks do not affect the fold. Group the admitted ranges so
        // one live hash suffices while sharing work for equal starts.
        pending.sort_unstable_by_key(|check| (check.start, check.end));
        for group in pending.chunk_by(|a, b| a.start == b.start) {
            if let [check] = group {
                openers[check.opener].past =
                    past_outcome(check.digest, &unit_digest(&bytes[check.start..check.end]));
                continue;
            }
            let mut hash = Hasher::new_derive_key(UNIT_CONTEXT);
            let mut end = group[0].start;
            for check in group {
                hash.update(&bytes[end..check.end]);
                end = check.end;
                openers[check.opener].past = past_outcome(check.digest, hash.finalize().as_bytes());
            }
        }
    }
}

pub(in crate::v2) fn past_outcome(expected: &[u8], actual: &[u8; 32]) -> ResyncPast {
    if expected == actual {
        ResyncPast::Matches
    } else {
        ResyncPast::Differs
    }
}

impl<'a> GraphReader<'a, '_> {
    pub(super) fn count_held_items(
        &mut self,
        failed_end: usize,
        items: &mut HeldItems<'a>,
    ) -> Result<(), ReadError> {
        if items.region_counted {
            return Ok(());
        }
        let scan_end = self.scan_end();
        let limit = failed_end.saturating_add(RESYNC_MAX_BYTES).min(scan_end);
        let mut offset = if items.complete.is_empty() {
            failed_end
        } else {
            items.complete_end
        };
        while offset < limit && self.items < self.item_limit {
            // The immediate next item's extent can move the decision point
            // past the byte lookahead. Later items count only within it.
            let full_input = offset == failed_end || limit == scan_end;
            let next = if full_input {
                items.next.take().unwrap_or_else(|| self.next_item(offset))
            } else {
                self.delimit_item(limit, offset)
            };
            match next {
                Ok(Some(item)) => {
                    items.complete.try_reserve(1).map_err(|error| ReadError {
                        offset,
                        failure: error.into(),
                    })?;
                    self.count_item(offset)?;
                    offset += item.bytes().len();
                    items.complete.push_back(item);
                    items.complete_end = offset;
                }
                Ok(None) => break,
                // The first item at depth `limit + 1` ends the held run at its
                // first byte; the read decides it as an item of the segment
                // when it reaches it (P1 section 6.3a).
                Err(
                    error @ ReadError {
                        failure: ReadFailure::ItemDepth { limit, .. },
                        ..
                    },
                ) if limit >= crate::v2::NESTING_LIMIT => {
                    if full_input {
                        items.next = Some(Err(error));
                    }
                    break;
                }
                Err(error) => {
                    let ReadFailure::Framing(cause) = &error.failure else {
                        return Err(error);
                    };
                    match cause.kind() {
                        // A held undelimitable region extends to the end of
                        // the input for the purpose of the item count.
                        DecodeErrorKind::Malformed(_) => {
                            self.count_item(offset)?;
                            items.region_counted = true;
                            items.next = Some(Err(error));
                            return Ok(());
                        }
                        DecodeErrorKind::Truncated => {
                            if full_input {
                                items.next = Some(Err(error));
                            }
                        }
                        _ => return Err(error),
                    }
                    break;
                }
            }
        }
        self.check_item_limit(offset)
    }

    /// A complete loss waits for both the scan horizon and its first
    /// witness (P1 §6.7). If the failed request decided that wait, report
    /// it alongside the refusal found by the subsequent candidate test.
    pub(super) fn record_scan_failure(&mut self, end: usize, items: &HeldItems<'_>) {
        let Some(request) = self.source_failure else {
            return;
        };
        let short = self.bytes.len() - end < RESYNC_MAX_BYTES;
        let truncated = items.complete.is_empty()
            && matches!(
                &items.next,
                Some(Err(ReadError { failure: ReadFailure::Framing(cause), .. }))
                    if matches!(cause.kind(), DecodeErrorKind::Truncated)
            );
        if (short || truncated)
            && let Some(refusal) = self.graph.item_refusal
        {
            self.graph.failed_source = Some((request, refusal.boundary));
        }
    }
}

/// Limits that P7 §2.1 applies to the targets of hostile marks. The read's
/// capacity and work credits remain independent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MarkLimits {
    /// Per-frame limits and decoded total over frames of the marked scope.
    pub payload: crate::v2::PayloadCapacity,
    /// Walk limit for a targeted fold outside the guaranteed class.
    pub labelling_units: u64,
    /// Maximum number of lines in each targeted fold.
    pub labelled_lines: u64,
    /// Maximum rebuilt length in a marked scope.
    pub rebuilt_bytes: u64,
    /// Maximum formed length in a marked scope.
    pub formed_bytes: u64,
    /// Maximum weight of each targeted fold.
    pub labelled_bytes: u64,
}

/// All fields unbounded. A present value still records the marks input.
impl Default for MarkLimits {
    fn default() -> Self {
        Self {
            payload: crate::v2::PayloadCapacity {
                stored_bytes_per_frame: u64::MAX,
                decoded_bytes_per_frame: u64::MAX,
                decoded_bytes_per_read: u64::MAX,
            },
            labelling_units: u64::MAX,
            labelled_lines: u64::MAX,
            rebuilt_bytes: u64::MAX,
            formed_bytes: u64::MAX,
            labelled_bytes: u64::MAX,
        }
    }
}

// A refusal persists only within this scope. The caller separately charges
// the total of the read at the step defined for each resource.
#[derive(Clone, Copy, Debug)]
pub(in crate::v2) struct ScopeTotal {
    limit: u64,
    charged: u64,
    refused: bool,
}

impl ScopeTotal {
    pub(in crate::v2) const fn new(limit: u64) -> Self {
        Self {
            limit,
            charged: 0,
            refused: false,
        }
    }
    pub(in crate::v2) fn charge(&mut self, amount: u64) -> Result<(), u64> {
        let requested = self.charged.checked_add(amount);
        if !self.refused
            && let Some(total) = requested
            && total <= self.limit
        {
            self.charged = total;
            return Ok(());
        }
        self.refused = true;
        Err(requested.unwrap_or(u64::MAX))
    }
}

// Each start stores the greatest end through that start. A binary search
// tests membership in the union even for many overlapping hostile ranges.
#[derive(Default)]
pub(in crate::v2) struct MarkedFolds {
    spans: Vec<(u64, u64)>,
    scopes: Vec<u64>,
    byte_target: bool,
}

impl MarkedFolds {
    pub(in crate::v2) fn covers(&self, ordinal: u64, has_frames: bool) -> bool {
        if self.scopes.binary_search(&ordinal).is_ok() {
            return true;
        }
        if !has_frames {
            return false;
        }
        let before = self.spans.partition_point(|&(start, _)| start <= ordinal);
        self.spans[..before]
            .last()
            .is_some_and(|&(_, end)| ordinal <= end)
    }

    pub(in crate::v2) const fn any(&self) -> bool {
        self.byte_target || !self.scopes.is_empty()
    }
}

impl super::RdfGraph<'_> {
    pub(in crate::v2) fn marked_folds(&self) -> Result<MarkedFolds, ReadError> {
        use crate::v2::header::{ApplicableMark, MarkTarget, inspect_marks};
        let mut spans = Vec::new();
        let mut scopes = Vec::new();
        let mut byte_target = false;
        for opener in &self.resync_openers {
            let offset = opener.offset;
            let bytes = self
                .state_source
                .input()
                .and_then(|input| input.get(offset..))
                .ok_or(ReadError {
                    offset,
                    failure: ReadFailure::MissingContent,
                })?;
            inspect_marks(
                bytes,
                offset as u64,
                |mark, displacement| -> Result<(), ReadFailure> {
                    let span = match mark {
                        ApplicableMark::Diagnostic(_) => return Ok(()),
                        ApplicableMark::Hostile(MarkTarget::Scope) => {
                            if scopes.last() != Some(&opener.segment) {
                                push(&mut scopes, opener.segment)?;
                            }
                            return Ok(());
                        }
                        ApplicableMark::Hostile(MarkTarget::Bytes { offset, length }) => {
                            byte_target = true;
                            // The declared end precedes the opener, so the translated end fits.
                            let start = offset + displacement;
                            let end = start + length;
                            let frames = &self.frame_wire;
                            let first =
                                frames.partition_point(|f| ((f.offset + f.length) as u64) <= start);
                            let after = frames.partition_point(|f| (f.offset as u64) < end);
                            let covered = &frames[first..after];
                            let (Some(a), Some(b)) = (covered.first(), covered.last()) else {
                                return Ok(());
                            };
                            (a.segment, b.segment)
                        }
                    };
                    push(&mut spans, span)?;
                    Ok(())
                },
            )
            .map_err(|failure| ReadError { offset, failure })?;
        }
        spans.sort_unstable();
        let mut high = 0;
        for (_, end) in &mut spans {
            high = high.max(*end);
            *end = high;
        }
        Ok(MarkedFolds {
            spans,
            scopes,
            byte_target,
        })
    }
}

// A closing parity frame below a hostile opener resumes a file after a
// single undelimitable byte. P5 selects it even when P7 refuses its use.
#[test]
fn a_resuming_parity_frame_spends_the_scope_once_after_the_scan() {
    use super::{
        PayloadOutcome, PayloadUnchecked, ReadGraph, ReadLimits, SignatureInputs, WholeFileRead,
        report_header::ReaderClaim, shallow_file_outcome,
    };
    use crate::v2::{
        ParityFindingKind, PayloadRefusal,
        forward::FrameFold,
        header::{HEADER_CONTEXT, ResyncMarker},
    };
    use purrdf_lex::cbor::head;

    let mut file = ResyncMarker::BYTES.to_vec();
    file.extend([
        3, 1, 0x81, 1, 0x81, 1, 0, 0x81, 1, 0x81, 0x84, 1, 0x81, 1, 1, 0x80,
    ]);
    let mut hash = Hasher::new_derive_key(HEADER_CONTEXT);
    hash.update(&[0x8a]);
    hash.update(&file[1..]);
    let opener = *hash.finalize().as_bytes();
    head::write_bytes(&mut file, &opener).unwrap();
    file.push(0xff);
    let offset = file.len();
    let length = crate::v2::writer::close_test_span(&mut file, &opener);

    let mut limits = ReadLimits::default();
    limits.second_generation.payload.decoded_bytes_per_read = length;
    for (nested, allowance) in [(false, 0), (true, 0), (true, length)] {
        let mut mark = MarkLimits::default();
        mark.payload.decoded_bytes_per_read = allowance;
        let inputs = SignatureInputs::default().with_marks(&mark);
        let WholeFileRead::Opened(read) = shallow_file_outcome(
            &file,
            limits,
            &inputs,
            None,
            None,
            ReaderClaim::Core,
            nested,
        )
        .unwrap() else {
            panic!("marked segment")
        };
        let ReadGraph::Second(graph) = read.graph else {
            panic!("generation 2")
        };
        assert_eq!(graph.parity_recoveries[0].offset, offset);
        assert_eq!(graph.whole_read_charge.decoded, length);
        let frame = &graph.frame_wire[0];
        assert_eq!(frame.fold, FrameFold::NotContent);
        assert_eq!(graph.left_out, 1);
        let refused = allowance < length;
        assert_eq!(
            frame.payload,
            if refused {
                PayloadOutcome::Unchecked(PayloadUnchecked::ExceedsCapacity)
            } else {
                PayloadOutcome::Verified
            }
        );
        assert_eq!(
            graph
                .parity_findings
                .iter()
                .any(|finding| finding.offset == offset
                    && finding.kind
                        == ParityFindingKind::Unchecked(PayloadRefusal::TotalDecoded(length))),
            refused
        );
    }
}
