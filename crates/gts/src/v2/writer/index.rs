// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::io::{self, Write};

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_lex::allocation::try_boxed;
use purrdf_lex::cbor::head;

use crate::v2::canonical::{BlankSource, label_constructed_rdf, label_written_segment};
use crate::v2::fields::{push, write_option};
use crate::v2::index::{IndexContent, TypeRuns};
use crate::v2::item::{LOCATOR_KIND, OFFSETS_KIND};
use crate::v2::parity::{Recorder, RecordingWriter};
use crate::v2::{FrameType, RdfFold};

use super::retained::Retained;
use super::{Buffer, Digest, SegmentWriteError, SegmentWriter, write_parity};

#[derive(Debug, Default)]
pub(super) struct IndexObservations {
    pub(super) runs: TypeRuns,
    pub(super) content: IndexContent,
    lengths: Vec<u64>,
    pub(super) written: u64,
    pub(super) retained: Option<Retained>,
    /// Close with a `structural_index`, which claims no fold.
    pub(super) structural: bool,
}

impl IndexObservations {
    pub(super) const fn observed(
        runs: TypeRuns,
        content: IndexContent,
        lengths: Vec<u64>,
        written: u64,
    ) -> Self {
        Self {
            runs,
            content,
            lengths,
            written,
            retained: None,
            structural: false,
        }
    }

    /// Observations that also mirror the written fold, for a closable writer.
    pub(super) fn retaining() -> Self {
        Self {
            retained: Some(Retained::default()),
            ..Self::default()
        }
    }

    /// As [`Self::retaining`], closing with a structural index.
    pub(super) fn retaining_structural() -> Self {
        Self {
            structural: true,
            ..Self::retaining()
        }
    }

    pub(super) fn record_length(&mut self, length: u64) -> io::Result<()> {
        self.written = self
            .written
            .checked_add(length)
            .ok_or_else(|| io::Error::other("GTS segment exceeds the wire offset range"))?;
        push(&mut self.lengths, length).map_err(io::Error::other)
    }

    pub(super) fn write_accelerators(
        &self,
        sink: &mut impl Write,
        index_offset: u64,
    ) -> io::Result<()> {
        let mut bytes = 0;
        let mut offsets = RecordingWriter {
            sink,
            recorder: None,
            length: Some(&mut bytes),
        };
        head::write_head(&mut offsets, head::ARRAY, 2)?;
        head::write_head(&mut offsets, head::UNSIGNED, OFFSETS_KIND)?;
        head::write_head(&mut offsets, head::ARRAY, self.lengths.len() as u64)?;
        for &length in &self.lengths {
            head::write_head(&mut offsets, head::UNSIGNED, length)?;
        }
        let distance = (self.written - index_offset)
            .checked_add(bytes)
            .ok_or_else(|| io::Error::other("GTS locator exceeds the wire offset range"))?;
        head::write_head(sink, head::ARRAY, 2)?;
        head::write_head(sink, head::UNSIGNED, LOCATOR_KIND)?;
        // The locator distance is a fixed-width unsigned argument.
        sink.write_all(&[0x1b])?;
        sink.write_all(&distance.to_be_bytes())
    }
}

/// Write a committed RDF segment with an index, parity, offsets and a locator.
///
/// Terms and rows retain arrival order. The writer labels the segment's fold
/// under the supplied limits before writing its opener and flushes the sink
/// after the locator.
///
/// # Errors
/// Returns a fold, labelling, allocation, range, or sink failure. A sink can
/// contain a partial segment when writing fails.
pub fn write_indexed_rdf_segment<W: Write>(
    fold: &RdfFold,
    limit: Limit,
    capacity: &mut LabellingCapacity<'_>,
    sink: W,
) -> Result<W, SegmentWriteError> {
    write_indexed(fold, limit, capacity, sink, false)
}

/// Write an indexed RDF segment under the live stream profile.
///
/// Commits are interleaved at the live cadence and close the RDF prefix
/// before the index. Full spans and the final index span receive parity.
///
/// # Errors
/// Returns a fold, labelling, allocation, range, or sink failure. A sink can
/// contain a partial segment when writing fails.
pub fn write_live_indexed_rdf_segment<W: Write>(
    fold: &RdfFold,
    limit: Limit,
    capacity: &mut LabellingCapacity<'_>,
    sink: W,
) -> Result<W, SegmentWriteError> {
    write_indexed(fold, limit, capacity, sink, true)
}

fn write_indexed<W: Write>(
    fold: &RdfFold,
    limit: Limit,
    capacity: &mut LabellingCapacity<'_>,
    sink: W,
    live: bool,
) -> Result<W, SegmentWriteError> {
    if fold.has_held_rows() || fold.annotation_width_exceeded() {
        return Err(SegmentWriteError::IncompleteFold);
    }
    let labelled = label_constructed_rdf(fold, BlankSource::Writer, limit, capacity)
        .map_err(SegmentWriteError::Labelling)?;
    let index = try_boxed(IndexObservations::default()).map_err(io::Error::other)?;
    let parity = try_boxed(Recorder::new_closing()?).map_err(io::Error::other)?;
    let mut writer = if live {
        SegmentWriter::open_live(sink, parity, Some(index))?
    } else {
        SegmentWriter::open(sink, Some(parity), Some(index), None, None)?
    };
    writer.add_rdf(fold)?;
    writer.add_commit()?;
    writer.finish_indexed(labelled.index_counts(), labelled.content_digest.as_ref())
}

impl<W: Write> SegmentWriter<W> {
    pub(super) fn finish_indexed(
        mut self,
        counts: [u64; 3],
        digest: Option<&[u8; 32]>,
    ) -> Result<W, SegmentWriteError> {
        self.write_closing(counts, digest)?;
        Ok(self.sink)
    }

    /// Write the closing items in order: the index, the parity frame of the
    /// final span when the segment carries parity, `offsets`, the locator.
    pub(super) fn write_closing(
        &mut self,
        counts: [u64; 3],
        digest: Option<&[u8; 32]>,
    ) -> Result<(), SegmentWriteError> {
        let index_offset = self
            .index
            .as_ref()
            .expect("the indexed writer observes its prefix")
            .written;
        let anchor = self.append_index(counts, digest)?;
        if let Some(retained) = self
            .index
            .as_mut()
            .and_then(|index| index.retained.as_mut())
        {
            retained.close();
        }
        if let Some(parity) = self.parity.as_mut()
            && let Some(span) = parity.finish_closing()?
        {
            self.positions.reserve()?;
            let written = write_parity(&mut self.sink, self.index.as_deref_mut(), &anchor, &span)?;
            self.positions.note(FrameType::Parity, written)?;
        }
        let index = self
            .index
            .as_ref()
            .expect("an indexed writer measures item lengths");
        index.write_accelerators(&mut self.sink, index_offset)?;
        self.sink.flush()?;
        Ok(())
    }

    /// Close a segment written term by term.
    ///
    /// See [`SegmentWriter::close_indexed`].
    pub(super) fn close_retained(
        &mut self,
        limit: Limit,
        capacity: &mut LabellingCapacity<'_>,
    ) -> Result<(), SegmentWriteError> {
        let Some(retained) = self
            .index
            .as_ref()
            .and_then(|index| index.retained.as_ref())
        else {
            return Err(SegmentWriteError::ClosingIndexAbsent);
        };
        retained.ensure_open()?;
        if self.head.is_none() {
            return Err(SegmentWriteError::IncompleteFrame);
        }
        self.flush_pending_terms()?;
        // A segment closes at a commit: written here unless the last frame
        // is one, including when no frame was written.
        let last = self.index.as_ref().and_then(|index| index.runs.last_code());
        if last != Some(u64::from(FrameType::Commit as u8)) {
            self.add_commit()?;
        }
        if self.index.as_ref().is_some_and(|index| index.structural) {
            // A structural index states no fold claim, so nothing is labelled.
            return self.write_closing([0; 3], None);
        }
        let retained = self
            .index
            .as_ref()
            .and_then(|index| index.retained.as_ref())
            .expect("the retained mirror was present above");
        let fold = retained.fold();
        if fold.has_held_rows() || fold.annotation_width_exceeded() {
            return Err(SegmentWriteError::IncompleteFold);
        }
        let blobs = retained.blob_entries()?;
        let labelled = label_written_segment(fold, &blobs, limit, capacity)
            .map_err(SegmentWriteError::Labelling)?;
        drop(blobs);
        self.write_closing(labelled.index_counts(), labelled.content_digest.as_ref())
    }

    pub(super) fn append_index(
        &mut self,
        counts: [u64; 3],
        digest: Option<&Digest>,
    ) -> Result<Digest, SegmentWriteError> {
        let previous = self.append_head()?;
        let count = self.range.count().get() - 1;
        let root = self.range.root();
        // The indexed writer installed these observations before its first frame.
        let index = self
            .index
            .as_ref()
            .expect("an indexed writer observes the prefix");
        let structural = index.structural;
        let mut payload = Buffer::default();
        head::write_head(&mut payload, head::ARRAY, if structural { 4 } else { 6 })?;
        index.runs.write(&mut payload)?;
        index.content.write_directory(&mut payload)?;
        if !structural {
            index.content.write_statistics(&mut payload, counts)?;
        }
        head::write_bytes(&mut payload, &root)?;
        if !structural {
            write_option(&mut payload, digest, |output, digest| {
                head::write_bytes(output, digest)
            })?;
        }
        index.content.write_pack_members(&mut payload)?;
        let kind = if structural {
            FrameType::StructuralIndex
        } else {
            FrameType::Index
        };
        self.append(kind, &payload.0, |output| {
            head::write_head(output, head::ARRAY, 2)?;
            head::write_head(output, head::UNSIGNED, count)?;
            head::write_bytes(output, &previous)
        })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::v2::forward::{Event, PointChange, ResultCursor, SegmentOpener, Stream};
    use crate::v2::writer::rdf::RdfFrameSink;
    use crate::v2::writer::rdf::{Definition, Form};
    use crate::v2::{
        IndexStorageItem, IndexStorageProblem, Item, MalformedReason, ReadCapacity, ReadGraph, Row,
        RowOrder, Term, TermOrder, read,
    };
    use purrdf_lex::json::Value as Json;

    #[test]
    fn stream_profile_index_names_the_row_frame_before_the_automatic_commit() {
        use crate::v2::{Line, Term};

        let mut fold = RdfFold::default();
        let s = fold
            .intern_term(Term::Iri("https://example.org/s".into()))
            .unwrap();
        let p = fold
            .intern_term(Term::Iri("https://example.org/p".into()))
            .unwrap();
        let o = fold
            .intern_term(Term::Iri("https://example.org/o".into()))
            .unwrap();
        let g = fold
            .intern_term(Term::Iri("https://example.org/g".into()))
            .unwrap();
        fold.add_line(Line::Quad([s, p, o], Some(g))).unwrap();
        let labelled = label_constructed_rdf(
            &fold,
            BlankSource::Writer,
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();
        let mut writer = SegmentWriter::open_live(
            Vec::new(),
            Box::new(Recorder::new_closing().unwrap()),
            Some(Box::default()),
        )
        .unwrap();
        for _ in 0..198 {
            writer.add_blob(b"prefix", None).unwrap();
        }
        writer.add_rdf(&fold).unwrap();
        let bytes = writer
            .finish_indexed(labelled.index_counts(), labelled.content_digest.as_ref())
            .unwrap();
        let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
            panic!("the indexed live writer emits a generation 2 stream");
        };
        assert_eq!(
            graph.frame_wire[199].frame_type,
            Some(FrameType::Quads as u64)
        );
        assert_eq!(
            graph.frame_wire[200].frame_type,
            Some(FrameType::Commit as u64)
        );
        let [index] = graph.index_checks.as_slice() else {
            panic!("the writer emits one closing index");
        };
        assert_eq!(
            index.prefix.as_ref().unwrap().graph_directory_matches,
            Some(true)
        );
        assert_eq!(graph.profile_violations, []);
        assert_eq!(graph.parity_findings, []);
    }

    #[test]
    fn a_later_sealing_envelope_revokes_clear_indexes_and_intervening_named_states() {
        for structural in [false, true] {
            use crate::v2::{
                CanonicalForm, FrameType, ReadFailure, SignatureInputs,
                forward::{FrameFold, SealNotice},
            };
            let mut writer = SegmentWriter::open(
                Vec::new(),
                None,
                Some(Box::default()),
                None,
                Some(CanonicalForm::V1),
            )
            .unwrap();
            writer.index.as_mut().unwrap().structural = structural;
            let opener_end = writer.sink.len();
            let before = writer.add_commit().unwrap();
            let first = writer.sink.len();
            writer.append_index([0; 3], None).unwrap();
            let later = writer.add_commit().unwrap();
            let second = writer.sink.len();
            writer.append_index([0; 3], None).unwrap();
            let cut = writer.sink.len();
            // A keys envelope counts for this rule even when its key table cannot be applied.
            writer
                .append(FrameType::Keys, &[0x82, 0x80, 0x80], |w| {
                    w.write_all(&[0x82, 0, 0])
                })
                .unwrap();
            let bytes = writer.into_inner();
            let capacity = ReadCapacity::default();
            let ReadGraph::Second(prefix) = read(&bytes[..cut], capacity).unwrap() else {
                panic!("v2")
            };
            assert!(prefix.read_state(&later).unwrap().is_some());
            assert_eq!(prefix.index_checks.len(), 2);
            assert_eq!(prefix.sealed_canonical_headers, []);
            let ReadGraph::Second(full) = read(&bytes, capacity).unwrap() else {
                panic!("v2")
            };
            assert!(full.read_state(&before).unwrap().is_some());
            assert!(full.read_state(&later).unwrap().is_none());
            assert_eq!(full.sealed_canonical_headers, [(0, 0)]);
            assert!(full.index_checks.is_empty());
            let invalid:Vec<_> = full.frame_failures.iter().filter_map(|e| matches!(e.failure, ReadFailure::Wire(w) if w.reason==MalformedReason::ForbiddenCombination).then_some(e.offset)).collect();
            assert_eq!(invalid, [first, second]);
            let mut stream = Stream::with_inputs(capacity, SignatureInputs::default(), None);
            let mut notices = Vec::new();
            let mut indexes = Vec::new();
            let mut receive = |e: Event<'_>| match e {
                Event::Sealing(n) => notices.push(n),
                Event::Fold(f) if [2, 4].contains(&f.position) => {
                    indexes.push((f.position, f.state));
                }
                _ => {}
            };
            stream.feed(&bytes[..cut], &mut receive).unwrap();
            let mut cursor = ResultCursor::default();
            let prefix_point = stream.result_delta(true, &mut cursor, |_| {}).unwrap();
            assert!(
                prefix_point
                    .iter()
                    .any(|p| p == PointChange::LeftOut(prefix.left_out))
            );
            for chunk in bytes[cut..].chunks(3) {
                stream.feed(chunk, &mut receive).unwrap();
            }
            assert_eq!(
                indexes,
                [(2, FrameFold::NotContent), (4, FrameFold::NotContent)]
            );
            assert_eq!(
                notices,
                [SealNotice::ClearIndexLayout {
                    segment: 0,
                    canonical_header: Some((0, opener_end as u64)),
                    earlier_indexes: true
                }]
            );
            let end = stream.result_delta(true, &mut cursor, |_| {}).unwrap();
            assert!(end.iter().any(|p| p == PointChange::LeftOut(full.left_out)));
        }
    }

    /// A clear index that the next frame heals still counts as an index before
    /// the first sealed frame: the sealed frame, decided at the same boundary,
    /// reports the layout notice that clears it.
    #[test]
    fn a_healed_index_before_the_first_sealed_frame_keeps_the_layout_notice() {
        use crate::v2::CanonicalForm;
        use crate::v2::forward::{FrameFold, SealNotice};

        let mut writer = SegmentWriter::open(
            Vec::new(),
            None,
            Some(Box::default()),
            None,
            Some(CanonicalForm::V1),
        )
        .unwrap();
        let opener_end = writer.sink.len();
        writer.add_commit().unwrap();
        writer.append_index([0; 3], None).unwrap();
        writer
            .append(FrameType::Sealed, &[0; 32], |w| {
                w.write_all(&[0x83, 0, 0, 0x58, 0x20])?;
                w.write_all(&[0; 32])
            })
            .unwrap();
        let mut bytes = writer.into_inner();
        let read = |bytes: &[u8]| {
            let mut stream = Stream::new(ReadCapacity::default());
            let mut notices = Vec::new();
            let mut folds = Vec::new();
            let mut identifiers = Vec::new();
            stream
                .feed(bytes, |event| match event {
                    Event::Sealing(notice) => notices.push(notice),
                    Event::Fold(fold) => folds.push((fold.position, fold.state)),
                    Event::Identifier(arrival, id) => identifiers.push((arrival.position, id)),
                    _ => {}
                })
                .unwrap();
            (notices, folds, identifiers)
        };
        let (notices, folds, identifiers) = read(&bytes);
        assert_eq!(
            notices,
            [SealNotice::ClearIndexLayout {
                segment: 0,
                canonical_header: Some((0, opener_end as u64)),
                earlier_indexes: true,
            }]
        );
        assert!(folds.contains(&(2, FrameFold::NotContent)));
        let (_, identifier) = identifiers
            .iter()
            .find(|(position, _)| *position == 2)
            .expect("the index frame has an identifier");
        let at = bytes
            .windows(identifier.len())
            .position(|window| window == identifier)
            .expect("the frame stores its identifier");
        bytes[at] ^= 1;
        let (healed_notices, healed_folds, _) = read(&bytes);
        assert_eq!(healed_notices, notices);
        assert_eq!(healed_folds, folds);
    }

    /// A structural index with a fold claim or a truncated payload fails its
    /// own grammar beside a valid registry 3 closing index.
    #[test]
    fn a_structural_index_needs_registry_three_and_its_own_grammar() {
        use crate::v2::secure::{Code, Policy, SecureStream, observe_whole};
        use crate::v2::{ContentError, FrameField, ReadFailure, ReadLimits};
        let build = |payload: Option<&[u8]>| {
            let mut writer =
                SegmentWriter::open(Vec::new(), None, Some(Box::default()), None, None).unwrap();
            writer.add_commit().unwrap();
            writer.index.as_mut().unwrap().structural = true;
            if let Some(payload) = payload {
                let previous = writer.append_head().unwrap();
                let count = writer.range.count().get() - 1;
                writer
                    .append(FrameType::StructuralIndex, payload, |output| {
                        head::write_head(output, head::ARRAY, 2)?;
                        head::write_head(output, head::UNSIGNED, count)?;
                        head::write_bytes(output, &previous)
                    })
                    .unwrap();
            } else {
                writer.append_index([0; 3], None).unwrap();
            }
            writer.into_inner()
        };
        let read_checks = |bytes: &[u8]| {
            let ReadGraph::Second(graph) = read(bytes, ReadCapacity::default()).unwrap() else {
                panic!("generation two");
            };
            (graph.index_checks, graph.frame_wire)
        };
        let (checks, _) = read_checks(&build(None));
        assert!(checks.iter().all(|check| check.prefix.is_ok()));
        assert_eq!(checks.len(), 1);
        let current = build(None);
        let mut stream = Stream::new(ReadCapacity::default());
        stream.feed(&current, |_| {}).unwrap();
        let changes = stream
            .result_delta(true, &mut ResultCursor::default(), |_| {})
            .unwrap();
        assert!(
            !changes
                .iter()
                .any(|change| matches!(change, PointChange::UncommittedTail { tail: Some(_), .. }))
        );
        let policy = Policy::strict(&[[7; 32]], &[2]);
        let checkpoint = policy.issue_checkpoint(&current).unwrap();
        let inputs = crate::v2::SignatureInputs::default;
        let mut secure = SecureStream::new(ReadCapacity::default(), inputs(), None, policy);
        secure.feed(&current).unwrap();
        let whole = observe_whole(&current, ReadLimits::default(), &inputs(), None, policy)
            .unwrap()
            .judge(None, &checkpoint)
            .unwrap();
        let forward = secure
            .observe(true)
            .unwrap()
            .judge(None, &checkpoint)
            .unwrap();
        assert_eq!(whole.findings, forward.findings);
        assert!(
            !whole
                .findings
                .iter()
                .any(|finding| finding.code == Code::UncommittedTail)
        );
        // A complete full index payload, with its statistics and content
        // digest, states a fold claim; a payload cut short does not parse.
        // Each is one closing index whose check fails its grammar.
        let full = {
            let mut writer =
                SegmentWriter::open(Vec::new(), None, Some(Box::default()), None, None).unwrap();
            writer.add_commit().unwrap();
            writer.append_index([0; 3], None).unwrap();
            let bytes = writer.into_inner();
            let mut rest = bytes.as_slice();
            let mut last = None;
            while let Some(item) = Item::first(rest).unwrap() {
                rest = &rest[item.bytes().len()..];
                last = Some(item);
            }
            let frame = last.unwrap().frame().unwrap().unwrap();
            assert_eq!(
                frame.read_field(FrameField::FrameType).uint().unwrap(),
                FrameType::Index as u64
            );
            frame
                .read_field(FrameField::Payload)
                .bytes()
                .unwrap()
                .to_vec()
        };
        assert_eq!(full[0], 0x86);
        // A one-element content record breaks the structural index grammar
        // that registry three resolves for code 21, beside the valid
        // count-and-digest record.
        let one_element = {
            let mut writer =
                SegmentWriter::open(Vec::new(), None, Some(Box::default()), None, None).unwrap();
            writer.add_commit().unwrap();
            writer
                .append(FrameType::StructuralIndex, &[0x80], |output| {
                    head::write_head(output, head::ARRAY, 1)?;
                    head::write_head(output, head::UNSIGNED, 0)
                })
                .unwrap();
            writer.into_inner()
        };
        for (bytes, malformed) in [(one_element, true), (build(None), false)] {
            let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
                panic!("generation two");
            };
            let last = graph.frame_wire.last().unwrap();
            assert_eq!(last.frame_type, Some(21));
            let envelope = graph
                .frame_envelope_findings(last.segment, last.position)
                .unwrap()
                .any(|finding| matches!(finding, crate::v2::FrameRecordFinding::Malformed(_)));
            assert_eq!(envelope, malformed);
        }
        for payload in [full.as_slice(), &[0x86, 0x80][..], &[0x84, 0x80][..]] {
            let (checks, _) = read_checks(&build(Some(payload)));
            let [check] = checks.as_slice() else {
                panic!("one closing index");
            };
            assert!(
                matches!(
                    check.prefix,
                    Err(ReadFailure::Content(ContentError::Malformed(_)))
                ),
                "{:?}",
                check.prefix
            );
        }
    }

    /// A sparse read through the locator of a segment holding keys answers
    /// unknown with the sealed reason, for either index, and never answers
    /// from the clear index; the frozen `sparse` case adds a seal after the
    /// keys at registry three.
    #[test]
    fn sparse_read_reports_sealing_after_index_grammar_and_intrinsic_claims() {
        use crate::v2::{RangeQuery, RangeReason, RangeTarget, read_range};
        let case = admission("sparse");
        assert_eq!(case["range_status"].as_str(), Some("unknown"));
        assert_eq!(case["reason"].as_str(), Some("sealed"));
        let runs: Vec<Vec<u64>> = case["type_runs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|run| {
                run.as_array()
                    .unwrap()
                    .iter()
                    .map(|n| n.as_u64().unwrap())
                    .collect()
            })
            .collect();
        assert_eq!(
            runs,
            [
                vec![FrameType::Keys as u64, 1],
                vec![FrameType::Sealed as u64, 1]
            ]
        );
        for (structural, sealed) in [(false, false), (true, false), (false, true), (true, true)] {
            let expected = RangeReason::Sealed;
            let mut writer =
                SegmentWriter::open(Vec::new(), None, Some(Box::default()), None, None).unwrap();
            seal_envelope(&mut writer, FrameType::Keys);
            if sealed {
                seal_envelope(&mut writer, FrameType::Sealed);
            }
            let at = writer.sink.len() as u64;
            writer.index.as_mut().unwrap().structural = structural;
            writer.append_index([0; 3], None).unwrap();
            writer
                .index
                .as_ref()
                .unwrap()
                .write_accelerators(&mut writer.sink, at)
                .unwrap();
            let bytes = writer.into_inner();
            let end = bytes.len() as u64;
            let answer = read_range(
                end,
                RangeQuery {
                    segment_end: end,
                    target: RangeTarget::Graph(None),
                    suppression: false,
                },
                ReadCapacity::default(),
                |offset, buffer| {
                    buffer.copy_from_slice(&bytes[offset as usize..][..buffer.len()]);
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(answer.outcome.unwrap_err(), expected);
            assert_eq!(
                answer.scope.and_then(|scope| scope.frame_count),
                (expected == RangeReason::Sealed).then_some(1 + u64::from(sealed))
            );
        }
    }

    /// One case of the frozen admission vector by its label.
    fn admission(label: &str) -> purrdf_lex::json::Value {
        let cases =
            purrdf_lex::json::read(include_str!("../../../tests/fixtures/v2/P7/admission.json"))
                .unwrap();
        cases["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["label"].as_str() == Some(label))
            .unwrap()
            .clone()
    }

    type Fields = Vec<(&'static str, Json)>;

    fn numbers(values: impl IntoIterator<Item = u64>) -> Json {
        Json::array(values.into_iter().map(Json::from))
    }

    fn compare(case: &Json, fields: Fields) {
        for (key, value) in fields {
            assert_eq!(value, case[key], "{key}");
        }
    }

    /// Run the same index probes for local fixtures and the pinned P7 schedule.
    pub(in crate::v2) fn index_admission(label: &str) -> Fields {
        match label {
            "profile-tail" => evidence_tail(true, None),
            "secure-positions" => secure_positions(),
            "both-prohibited" => both_prohibited(),
            "keyless" => keyless(),
            "late" => late(),
            _ => panic!("unknown index layout {label}"),
        }
    }

    /// The frozen `profile-tail` case under both closing indexes: an
    /// evidence segment whose signed commit is followed by the closing
    /// index, `offsets` and the locator has no uncommitted tail and no
    /// tail check. The index needs no signature: secure acceptance passes
    /// with the commit's signature alone. The forward reader finds the
    /// locator at the end, and a checked append after it opens a readable
    /// second segment without disturbing the first one's index.
    #[test]
    fn a_signed_evidence_segment_closes_with_either_index_and_appends_after_its_locator() {
        let case = admission("profile-tail");
        assert_eq!(case["profile"].as_str(), Some("evidence"));
        for structural in [false, true] {
            compare(&case, evidence_tail(structural, Some(b"custody record")));
        }
    }

    fn evidence_tail(structural: bool, blob: Option<&[u8]>) -> Fields {
        use crate::cose::SigningKeyRef;
        use crate::v2::secure::{Decision, Policy, SecureStream, observe_whole};
        use crate::v2::writer::{AppendOutcome, CheckedAppend, append_checked};
        use crate::v2::{
            EvidenceCheck, HeldKey, Profile, ProfileCheck, ReadLimits, SignatureInputs,
            read_with_signature_inputs,
        };
        let key = crate::cose::composite::SigningKey::from_bytes(&[17; 64]).unwrap();
        let public = key.verifying_key().to_bytes();
        let observations = if structural {
            SegmentWriter::<Vec<u8>>::structural_observations()
        } else {
            SegmentWriter::<Vec<u8>>::observations()
        }
        .unwrap();
        let mut writer = SegmentWriter::open(
            Vec::new(),
            None,
            Some(observations),
            Some(Profile::Evidence),
            None,
        )
        .unwrap();
        if let Some(blob) = blob {
            writer.add_blob(blob, None).unwrap();
        }
        writer
            .add_signed_commit_with_mode(
                &[SigningKeyRef::Composite(&key)],
                crate::v2::CompositeSigning::Deterministic,
            )
            .unwrap();
        writer
            .close_indexed(
                Limit::new(0),
                &mut LabellingCapacity::new(u64::MAX, u64::MAX),
            )
            .unwrap();
        let bytes = writer.into_inner();
        let ReadGraph::Second(unsigned) = read(&bytes, ReadCapacity::default()).unwrap() else {
            panic!("generation two");
        };
        let key_id = unsigned.signatures[0].checks[0].key_id;
        let inputs = || {
            SignatureInputs::new(
                vec![key_id],
                vec![HeldKey {
                    key_id,
                    algorithm: 2,
                    public_key: &public,
                }],
            )
        };
        let ReadGraph::Second(graph) =
            read_with_signature_inputs(&bytes, ReadCapacity::default(), &inputs()).unwrap()
        else {
            panic!("generation two");
        };
        let context = format!("structural {structural}");
        let tail_checks = graph
            .profile_violations
            .iter()
            .filter(|violation| {
                violation.check == ProfileCheck::Evidence(EvidenceCheck::UncommittedTail)
            })
            .count() as u64;
        graph.require_current_registry().unwrap();
        assert_eq!(graph.profile_violations, [], "{context}");
        let tail = graph.segment_durability[0]
            .uncommitted_tail
            .map_or(0, |tail| tail.count);

        let [index] = graph.index_checks.as_slice() else {
            panic!("{context}: one closing index");
        };
        assert!(
            index
                .prefix
                .as_ref()
                .is_ok_and(|prefix| prefix.root_matches)
        );
        let required = [key_id];
        let algorithms = [2];
        let policy = Policy::strict(&required, &algorithms);
        let checkpoint = policy.issue_checkpoint(&bytes).unwrap();
        let whole = observe_whole(&bytes, ReadLimits::default(), &inputs(), None, policy)
            .unwrap()
            .judge(None, &checkpoint)
            .unwrap();
        let mut secure = SecureStream::new(ReadCapacity::default(), inputs(), None, policy);
        for fragment in bytes.chunks(19) {
            secure.feed(fragment).unwrap();
        }
        let forward = secure
            .observe(true)
            .unwrap()
            .judge(None, &checkpoint)
            .unwrap();
        for result in [whole, forward] {
            assert_eq!(result.decision, Decision::Accepted, "{context}");
            assert_eq!(result.findings, [], "{context}");
        }
        let mut stream = Stream::new(ReadCapacity::default());
        stream.feed(&bytes, |_| {}).unwrap();
        assert_eq!(stream.sealed_end(), Some(bytes.len() as u64), "{context}");

        let CheckedAppend::Opened {
            outcome,
            mut writer,
        } = append_checked(
            bytes.clone(),
            bytes.clone(),
            None,
            ReadLimits::default(),
            &inputs(),
            None,
            core::num::NonZeroUsize::MIN,
            |file, written| {
                file.write_all(written)?;
                Ok(file.len() as u64)
            },
        )
        .unwrap()
        else {
            panic!("{context}: a closed segment can be appended to");
        };
        assert_eq!(outcome, AppendOutcome::Appended, "{context}");
        writer.add_blob(b"appended record", None).unwrap();
        writer.add_commit().unwrap();
        let appended = writer.into_inner();
        let ReadGraph::Second(both) =
            read_with_signature_inputs(&appended, ReadCapacity::default(), &inputs()).unwrap()
        else {
            panic!("generation two");
        };
        assert_eq!(both.segment_durability.len(), 2, "{context}");
        assert!(both.frame_failures.is_empty(), "{context}");
        let [index] = both.index_checks.as_slice() else {
            panic!("{context}: the first segment keeps its index");
        };
        assert!(
            index
                .prefix
                .as_ref()
                .is_ok_and(|prefix| prefix.root_matches)
        );
        vec![
            ("uncommitted_tail", Json::from(tail)),
            ("check_3_count", Json::from(tail_checks)),
        ]
    }

    /// The frozen `secure-positions` case: in the ordinary sequence blob,
    /// structural index, commit, index, the commit covers three frames and
    /// only the blob and the commit are counted positions, in the whole and
    /// forward readers alike; the closing index after the commit leaves no
    /// tail.
    #[test]
    fn closing_indexes_are_committed_frames_but_not_counted_positions() {
        let case = admission("secure-positions");
        let ordinary: Vec<_> = case["ordinary"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item.as_str().unwrap().to_owned())
            .collect();
        assert_eq!(ordinary, ["blob", "structural_index", "commit", "index"]);
        compare(&case, secure_positions());
    }

    fn secure_positions() -> Fields {
        use crate::v2::forward::FrameFoldResult;
        use crate::v2::link::FrameClass;
        let mut writer =
            SegmentWriter::open(Vec::new(), None, Some(Box::default()), None, None).unwrap();
        writer.add_blob(b"counted payload", None).unwrap();
        writer.index.as_mut().unwrap().structural = true;
        writer.append_index([0; 3], None).unwrap();
        writer.add_commit().unwrap();
        writer.index.as_mut().unwrap().structural = false;
        writer.append_index([0; 3], None).unwrap();
        let bytes = writer.into_inner();
        let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
            panic!("generation two");
        };
        let durability = graph.segment_durability[0];
        graph.require_current_registry().unwrap();
        assert_eq!(durability.uncommitted_tail, None);
        let committed = usize::try_from(durability.committed_frames).unwrap();
        let counted = |classes: &[FrameClass]| -> Vec<u64> {
            classes[..committed]
                .iter()
                .enumerate()
                .filter(|(_, class)| **class == FrameClass::Counted)
                .map(|(ordinal, _)| ordinal as u64)
                .collect()
        };
        let whole: Vec<_> = graph.frame_wire.iter().map(|frame| frame.class).collect();
        let mut stream = Stream::new(ReadCapacity::default());
        let mut forward = Vec::new();
        stream
            .feed(&bytes, |event| {
                if let Event::Fold(FrameFoldResult { class, .. }) = event {
                    forward.push(class);
                }
            })
            .unwrap();
        assert_eq!(forward, whole);
        vec![
            ("committed_frames", Json::from(durability.committed_frames)),
            ("committed_counted_positions", numbers(counted(&whole))),
        ]
    }

    /// Write a raw keys or sealed envelope whose kind alone makes the
    /// segment sealed under P8-28.
    fn seal_envelope(writer: &mut SegmentWriter<Vec<u8>>, kind: FrameType) {
        let content: &[u8] = if kind == FrameType::Keys {
            &[0x82, 0, 0]
        } else {
            &[0x80]
        };
        writer
            .append(kind, &[0x82, 0x80, 0x80], |w| w.write_all(content))
            .unwrap();
    }

    /// Whether the frame's sealing wire finding is a forbidden combination.
    fn forbidden_combination(frame: &crate::v2::forward::FrameFoldResult) -> bool {
        frame
            .findings
            .sealing_wire
            .is_some_and(|(_, error)| error.reason == MalformedReason::ForbiddenCombination)
    }

    type ForwardView = (
        Vec<(u64, bool, crate::v2::forward::FrameFold)>,
        Vec<(u64, u8, crate::v2::forward::ArrivalStatus, usize)>,
        Vec<crate::v2::forward::SealNotice>,
    );

    /// The forward fold of each frame at a position, whether its sealing wire
    /// finding is a forbidden combination, and the index claims delivered
    /// with their arrival status and the number of bytes fed at delivery.
    fn forward_view(bytes: &[u8]) -> ForwardView {
        let mut stream = Stream::new(ReadCapacity::default());
        let mut folds = Vec::new();
        let mut claims = Vec::new();
        let mut notices = Vec::new();
        for (at, byte) in bytes.chunks(1).enumerate() {
            stream
                .feed(byte, |event| match event {
                    Event::Fold(frame) => {
                        folds.push((frame.position, forbidden_combination(&frame), frame.state));
                    }
                    Event::IndexClaim(arrival, claim, _) => {
                        claims.push((arrival.position, claim as u8, arrival.status, at + 1));
                    }
                    Event::Sealing(notice) => notices.push(notice),
                    _ => {}
                })
                .unwrap();
        }
        // Frames held behind a sealed envelope settle at the end.
        let mut cursor = ResultCursor::default();
        stream
            .result_delta(true, &mut cursor, |change| {
                if let crate::v2::forward::FrameFoldChange::Set(frame) = change {
                    folds.push((frame.position, forbidden_combination(frame), frame.state));
                }
            })
            .unwrap();
        (folds, claims, notices)
    }

    /// The frozen P8-28 cases for both closing indexes. `both-prohibited`,
    /// a whole-read case: a canonical header, keys, a seal, an index and a
    /// structural index give one forbidden-combination finding for the
    /// header and one for each index, both indexes opaque and neither
    /// checked. `keyless`:
    /// keys first and no key held still forbid the later index and deliver
    /// no claim. `late`: an index before the keys delivers its claims
    /// unverified, retracts none, and is then forbidden and checked by
    /// neither reader.
    #[test]
    fn sealed_segments_forbid_both_closing_indexes_in_either_order() {
        for label in ["both-prohibited", "keyless", "late"] {
            compare(&admission(label), index_admission(label));
        }
    }

    fn forbidden_positions(graph: &crate::v2::RdfGraph<'_>) -> Vec<u64> {
        use crate::v2::ReadFailure;
        graph
            .frame_failures
            .iter()
            .filter(|failure| {
                matches!(failure.failure, ReadFailure::Wire(error)
                        if error.reason == MalformedReason::ForbiddenCombination)
            })
            .map(|failure| position(graph, failure.offset))
            .collect()
    }

    fn position(graph: &crate::v2::RdfGraph<'_>, offset: usize) -> u64 {
        graph
            .frame_wire
            .iter()
            .find(|frame| frame.offset == offset)
            .unwrap()
            .position as u64
    }

    fn read_whole(bytes: &[u8]) -> crate::v2::RdfGraph<'_> {
        let ReadGraph::Second(graph) = read(bytes, ReadCapacity::default()).unwrap() else {
            panic!("generation two");
        };
        graph.require_current_registry().unwrap();
        graph
    }

    fn both_prohibited() -> Fields {
        use crate::v2::CanonicalForm;
        use crate::v2::forward::{FrameFold, OpaqueReason};
        let mut writer = SegmentWriter::open(
            Vec::new(),
            None,
            Some(Box::default()),
            None,
            Some(CanonicalForm::V1),
        )
        .unwrap();
        seal_envelope(&mut writer, FrameType::Keys);
        seal_envelope(&mut writer, FrameType::Sealed);
        for structural in [false, true] {
            writer.index.as_mut().unwrap().structural = structural;
            writer.append_index([0; 3], None).unwrap();
        }
        let bytes = writer.into_inner();
        let graph = read_whole(&bytes);
        let header = graph
            .sealed_canonical_headers
            .iter()
            .map(|&(_, offset)| offset as u64);
        let positions = header.chain(forbidden_positions(&graph));
        let opaque: Vec<u64> = graph
            .frame_wire
            .iter()
            .filter(|frame| {
                frame.closing_index && frame.fold == FrameFold::Opaque(OpaqueReason::Malformed)
            })
            .map(|frame| frame.position as u64)
            .collect();
        let checked = graph
            .index_checks
            .iter()
            .map(|check| position(&graph, check.offset));
        vec![
            (
                "reason",
                Json::from(MalformedReason::ForbiddenCombination.code()),
            ),
            ("positions", numbers(positions)),
            ("opaque_indexes", numbers(opaque)),
            ("r19_indexes", numbers(checked)),
        ]
    }

    fn keyless() -> Fields {
        let mut writer =
            SegmentWriter::open(Vec::new(), None, Some(Box::default()), None, None).unwrap();
        seal_envelope(&mut writer, FrameType::Keys);
        seal_envelope(&mut writer, FrameType::Sealed);
        writer.index.as_mut().unwrap().structural = true;
        writer.append_index([0; 3], None).unwrap();
        let bytes = writer.into_inner();
        let (folds, claims, _) = forward_view(&bytes);
        let forbidden: Vec<u64> = folds
            .iter()
            .filter(|(_, forbidden, _)| *forbidden)
            .map(|(position, _, _)| *position)
            .collect();
        assert!(read_whole(&bytes).index_checks.is_empty());
        vec![
            (
                "claims",
                numbers(claims.into_iter().map(|(_, claim, _, _)| u64::from(claim))),
            ),
            (
                "reason",
                Json::from(MalformedReason::ForbiddenCombination.code()),
            ),
            ("positions", numbers(forbidden)),
        ]
    }

    fn late() -> Fields {
        use crate::v2::forward::{ArrivalStatus, SealNotice};
        let mut writer =
            SegmentWriter::open(Vec::new(), None, Some(Box::default()), None, None).unwrap();
        writer.index.as_mut().unwrap().structural = true;
        let index_offset = writer.sink.len();
        writer.append_index([0; 3], None).unwrap();
        let keys_offset = writer.sink.len();
        seal_envelope(&mut writer, FrameType::Keys);
        seal_envelope(&mut writer, FrameType::Sealed);
        let bytes = writer.into_inner();
        let (_, claims, notices) = forward_view(&bytes);
        let delivered: Vec<u64> = claims
            .iter()
            .take_while(|&&(_, _, _, fed)| fed <= keys_offset)
            .map(|&(_, claim, _, _)| u64::from(claim))
            .collect();
        assert_eq!(delivered.len(), claims.len(), "every claim precedes keys");
        assert!(
            claims
                .iter()
                .all(|&(position, _, status, _)| position == 1
                    && status == ArrivalStatus::Unverified)
        );
        assert_eq!(
            notices,
            [SealNotice::ClearIndexLayout {
                segment: 0,
                canonical_header: None,
                earlier_indexes: true
            }]
        );
        let graph = read_whole(&bytes);
        let positions = forbidden_positions(&graph);
        assert_eq!(positions, [position(&graph, index_offset)]);
        // The layout notice invalidates the index for exclusion. Arrivals
        // stay in the stream and there is no withdrawal event.
        vec![
            (
                "reason",
                Json::from(MalformedReason::ForbiddenCombination.code()),
            ),
            ("positions", numbers(positions)),
            ("claims_before_keys", numbers(delivered)),
            ("claims_retracted", numbers([])),
            (
                "usable_for_exclusion",
                Json::Bool(!graph.index_checks.is_empty()),
            ),
        ]
    }

    fn indexed_blobs(frame_count: usize) -> (Vec<u8>, usize) {
        let observations = Box::new(IndexObservations::default());
        let mut writer =
            SegmentWriter::open(Vec::new(), None, Some(observations), None, None).unwrap();
        for _ in 0..frame_count {
            writer.add_blob(b"x", None).unwrap();
        }
        writer.add_commit().unwrap();
        let index_at = writer.index.as_ref().unwrap().written;
        writer.append_index([0; 3], None).unwrap();
        let index = writer.index.as_ref().unwrap();
        let offsets_at = usize::try_from(index.written).unwrap();
        index
            .write_accelerators(&mut writer.sink, index_at)
            .unwrap();
        (writer.into_inner(), offsets_at)
    }

    #[test]
    fn a_late_malformed_offset_holds_successors_until_the_recovery_boundary() {
        let (mut bytes, offsets_at) = indexed_blobs(2_300);
        let locator_at = bytes.len() - 11;
        let late_head = locator_at - 2;
        assert_eq!(bytes[late_head], 0x18);
        bytes[late_head] = 0x38;
        let mut next = SegmentWriter::new(Vec::new()).unwrap();
        for _ in 0..64 {
            next.add_blob(b"after bad offsets", None).unwrap();
        }
        let early_end = bytes.len() + 300;
        bytes.extend_from_slice(&next.into_inner());
        let mut limits = ReadCapacity::default();
        limits.payload.stored_bytes_per_frame = 128;
        for width in [1, bytes.len()] {
            let mut stream = Stream::new(limits);
            for chunk in bytes[..early_end].chunks(width) {
                stream
                    .feed(chunk, |event| {
                        assert!(!matches!(
                            event,
                            Event::Opener(SegmentOpener { segment: 1, .. })
                        ));
                    })
                    .unwrap();
            }
            let mut opened_next = false;
            let mut late_error = None;
            for chunk in bytes[early_end..].chunks(width) {
                stream
                    .feed(chunk, |event| match event {
                        Event::Opener(SegmentOpener { segment: 1, .. }) => opened_next = true,
                        Event::Storage { finding, .. }
                            if finding.item == IndexStorageItem::Offsets =>
                        {
                            if let IndexStorageProblem::Malformed(error) = finding.problem {
                                late_error = Some((finding.offset, error.reason, error.offset));
                            }
                        }
                        _ => {}
                    })
                    .unwrap();
            }
            assert!(opened_next);
            assert_eq!(
                late_error,
                Some((
                    offsets_at as u64,
                    MalformedReason::WrongType,
                    late_head - offsets_at,
                ))
            );
        }
    }

    #[test]
    fn a_misplaced_offsets_item_does_not_also_report_a_failed_claim() {
        let mut limits = ReadCapacity::default();
        limits.payload.stored_bytes_per_frame = 128;
        for frame_count in [8, 2_300] {
            let (mut bytes, offsets_at) = indexed_blobs(frame_count);
            let next = bytes.len() - 11;
            bytes[next - 1] ^= 1;
            bytes.truncate(next);
            // A second offsets item disqualifies both items.
            bytes.extend_from_slice(&[0x82, 4, 0x80]);
            for width in [1, bytes.len()] {
                let mut stream = Stream::new(limits);
                let mut findings = Vec::new();
                for chunk in bytes.chunks(width) {
                    stream
                        .feed(chunk, |event| {
                            if let Event::Storage { finding, .. } = event
                                && finding.item == IndexStorageItem::Offsets
                            {
                                findings.push((finding.offset, finding.problem));
                            }
                        })
                        .unwrap();
                }
                assert_eq!(
                    findings,
                    [
                        (offsets_at as u64, IndexStorageProblem::Misplaced),
                        (next as u64, IndexStorageProblem::Misplaced),
                    ]
                );
            }
        }
    }

    #[test]
    fn a_pending_frame_supersedes_the_closing_claim_in_the_live_prefix() {
        let (mut bytes, offsets_at) = indexed_blobs(8);
        let locator_at = bytes.len() - 11;
        bytes[locator_at - 1] ^= 1;
        bytes.truncate(locator_at);
        let mut next = SegmentWriter::new(Vec::new()).unwrap();
        next.add_blob(b"not linked to the preceding index", None)
            .unwrap();
        let next = next.into_inner();
        let frame_at = Item::first(&next).unwrap().unwrap().bytes().len();
        let mut stream = Stream::new(ReadCapacity::default());
        let mut cursor = ResultCursor::default();
        stream.feed(&bytes, |_| {}).unwrap();
        let placement = |changes: &crate::v2::forward::PointChanges| {
            changes.iter().find_map(|change| match change {
                PointChange::Storage([Some(finding), None]) => {
                    Some((finding.offset, finding.problem))
                }
                _ => None,
            })
        };
        assert_eq!(
            placement(&stream.result_delta(false, &mut cursor, |_| {}).unwrap()),
            Some((offsets_at as u64, IndexStorageProblem::ClaimMismatch))
        );
        let mut pending = false;
        stream
            .feed(&next[frame_at..], |event| {
                pending |= matches!(event, Event::Provisional { .. });
                assert!(!matches!(event, Event::Storage { .. }));
            })
            .unwrap();
        assert!(pending);
        assert_eq!(
            placement(&stream.result_delta(false, &mut cursor, |_| {}).unwrap()),
            Some((offsets_at as u64, IndexStorageProblem::Misplaced))
        );
    }

    #[test]
    fn forward_checks_offsets_beyond_the_recovery_prefix() {
        let stored = 128;
        let mut limits = ReadCapacity::default();
        limits.payload.stored_bytes_per_frame = stored;
        for frame_count in [8, 2_300] {
            let (mut bytes, offsets_at) = indexed_blobs(frame_count);
            let locator_at = bytes.len() - 11;
            let beyond_prefix =
                locator_at - offsets_at > stored as usize + crate::v2::RESYNC_MAX_BYTES;
            assert_eq!(beyond_prefix, frame_count == 2_300);
            for damaged_index in [false, true]
                .into_iter()
                .take(if beyond_prefix { 2 } else { 1 })
            {
                if damaged_index {
                    // Invalid signature grammar makes the offsets list a held
                    // witness, but the covered index extent still counts.
                    assert_eq!(bytes[offsets_at - 1], 0x80);
                    bytes[offsets_at - 1] = 0;
                }
                for last_length_matches in [true, false] {
                    let expected = (!last_length_matches)
                        .then_some((offsets_at as u64, IndexStorageProblem::ClaimMismatch));
                    for width in [1, bytes.len()] {
                        let mut stream = Stream::new(limits);
                        let mut findings = Vec::new();
                        for chunk in bytes.chunks(width) {
                            stream
                                .feed(chunk, |event| {
                                    if let Event::Storage { finding, .. } = event
                                        && finding.item == IndexStorageItem::Offsets
                                    {
                                        findings.push((finding.offset, finding.problem));
                                    }
                                })
                                .unwrap();
                        }
                        let changes = stream
                            .result_delta(true, &mut ResultCursor::default(), |_| {})
                            .unwrap();
                        for change in changes.iter() {
                            if let PointChange::Storage(storage) = change {
                                findings.extend(storage.into_iter().flatten().filter_map(
                                    |finding| {
                                        (finding.item == IndexStorageItem::Offsets)
                                            .then_some((finding.offset, finding.problem))
                                    },
                                ));
                            }
                        }
                        assert_eq!(findings.as_slice(), expected.as_slice());
                    }
                    // Change only the last claimed length, retaining its width.
                    bytes[locator_at - 1] ^= 1;
                }
            }
        }
    }

    #[test]
    fn closing_index_counts_only_rows_resolved_in_the_own_segment() {
        let mut source = SegmentWriter::new(Vec::new()).unwrap();
        let name = source
            .add_value(b"lexical form from the preceding segment")
            .unwrap();
        source.add_commit().unwrap();

        let observations = Box::new(IndexObservations::default());
        let mut writer =
            SegmentWriter::open(source.into_inner(), None, Some(observations), None, None).unwrap();
        writer
            .write_term_batch(
                &[
                    Definition::Iri("https://example.org/s"),
                    Definition::Iri("https://example.org/p"),
                    Definition::Iri("https://example.org/datatype"),
                    Definition::LiteralRef(name, Form::Typed(2)),
                ],
                0,
                TermOrder::Arrival,
                1,
            )
            .unwrap();
        writer
            .write_row_batch(
                FrameType::Quads,
                &[Row::Quad([0, 1, 3], None)],
                RowOrder::Unordered,
            )
            .unwrap();
        writer.add_commit().unwrap();
        writer.index.as_mut().unwrap().content.predicates.clear();
        writer.append_index([0; 3], None).unwrap();

        let bytes = writer.into_inner();
        let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
            panic!("the file has a generation 2 opener");
        };
        assert_eq!(
            graph.rdf.lines().count(),
            1,
            "the file fold resolves the value"
        );
        let report = graph
            .label_read(
                Limit::new(0),
                &mut LabellingCapacity::new(u64::MAX, u64::MAX),
            )
            .unwrap();
        let segment = &report.segments[1];
        assert_eq!(*segment.content_digest.as_ref().unwrap(), None);
        let comparison = segment.closing_index.unwrap();
        assert!(comparison.statistics_match && comparison.content_digest_matches);
    }

    #[test]
    fn closing_index_counts_repeated_accepted_rows_but_not_dropped_rows() {
        let mut dictionary = RdfFold::default();
        for iri in [
            "https://example.org/s",
            "https://example.org/p",
            "https://example.org/o",
        ] {
            dictionary.intern_term(Term::Iri(iri.into())).unwrap();
        }
        for claimed in [1, 2, 3] {
            let observations = Box::new(IndexObservations::default());
            let mut writer =
                SegmentWriter::open(Vec::new(), None, Some(observations), None, None).unwrap();
            writer.add_rdf(&dictionary).unwrap();
            let valid = Row::Quad([0, 1, 2], None);
            writer
                .write_row_batch(
                    FrameType::Quads,
                    &[valid, Row::Quad([3, 1, 2], None), valid],
                    RowOrder::Unordered,
                )
                .unwrap();
            writer.add_commit().unwrap();
            // Compare independent wire claims on the same written rows.
            let counts = &mut writer.index.as_mut().unwrap().content.predicates;
            counts.clear();
            for _ in 0..claimed {
                counts.record(1).unwrap();
            }
            writer.append_index([1, 0, 0], None).unwrap();

            let bytes = writer.into_inner();
            let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
                panic!("the indexed segment has a generation 2 opener");
            };
            assert_eq!(graph.rdf.lines().count(), 1);
            assert_eq!(
                graph.index_checks[0]
                    .prefix
                    .as_ref()
                    .unwrap()
                    .graph_directory_matches,
                Some(true)
            );
            let report = graph
                .label_read(
                    Limit::new(0),
                    &mut LabellingCapacity::new(u64::MAX, u64::MAX),
                )
                .unwrap();
            assert_eq!(
                report.segments[0].closing_index.unwrap().statistics_match,
                claimed == 2
            );
        }
    }
}
