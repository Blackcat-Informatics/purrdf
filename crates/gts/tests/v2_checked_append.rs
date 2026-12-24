// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Checked append at the public segment writer boundary.

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_gts::v2::{
    AppendOutcome, CheckedAppend, DisplacedAppend, FrameField, FramingDamage, Item, Line,
    LinkState, OrphanClose, PayloadBudget, RdfFold, ReadGraph, ReadLimits, ResyncScan,
    SegmentWriteError, SegmentWriter, SignatureInputs, SourceReadFailure, Term, WholeFileRead,
    append_checked, append_checked_with, close_orphan, read_second_only_with_file_outcome,
};
use std::borrow::Cow;
use std::io::Write;
use std::num::NonZeroUsize;

fn indexed_orphan() -> (Vec<u8>, Vec<u8>) {
    let mut fold = RdfFold::default();
    let graph = fold
        .intern_term(Term::Iri(Cow::Borrowed("https://example.org/g")))
        .unwrap();
    fold.add_line(Line::EmptyGraph(graph)).unwrap();
    let mut writer = SegmentWriter::new_indexed(Vec::new()).unwrap();
    writer.add_rdf(&fold).unwrap();
    writer.add_commit().unwrap();
    let end = usize::try_from(writer.position()).unwrap();
    writer
        .close_indexed(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();
    let closed = writer.into_inner();
    (closed[..end].to_vec(), closed)
}

#[test]
fn restart_closes_the_current_orphan_at_its_observed_end() {
    let (orphan, closed) = indexed_orphan();
    let mut file = orphan.clone();
    let mut appends = 0;
    let limits = ReadLimits::default();
    let mut close_limits = limits;
    // The opener, graph term, row and commit each cost one item.
    close_limits.second_generation.items = 4;
    let signatures = SignatureInputs::default();
    let result = close_orphan(
        &mut file,
        &orphan,
        close_limits,
        &signatures,
        None,
        |file, at, suffix| {
            appends += 1;
            assert_eq!(at, file.len() as u64);
            file.write_all(suffix)?;
            Ok(true)
        },
    )
    .unwrap();
    assert_eq!(result, OrphanClose::Closed);
    assert_eq!(appends, 1);
    assert_eq!(file, closed);
    let WholeFileRead::Opened(read) =
        read_second_only_with_file_outcome(&file, limits, &signatures, None).unwrap()
    else {
        panic!("expected the completed file");
    };
    let ReadGraph::Second(graph) = read.graph else {
        panic!("expected generation 2");
    };
    assert_eq!(graph.framing_findings().unwrap(), []);
    assert_eq!(graph.frame_wire_findings, []);
    assert!(graph.frame_failures.is_empty());
    assert_eq!(graph.index_storage_findings, []);
    assert_eq!(graph.parity_findings, []);
    let [index] = graph.index_checks.as_slice() else {
        panic!("expected one closing index");
    };
    let prefix = index.prefix.as_ref().unwrap();
    assert!(prefix.head_matches && prefix.root_matches && prefix.type_runs_match);
    assert_eq!(prefix.graph_directory_matches, Some(true));
    assert_eq!(prefix.pack_members_match, Some(true));
    let claims = graph.read_labelling().unwrap().segments[0]
        .closing_index
        .unwrap();
    assert!(claims.statistics_match && claims.content_digest_matches);
}

/// The labelling that prepares the closing index debits the caller's
/// whole-read labelling credit. The smallest credit that closes is the exact
/// cost of that labelling: one unit less, and a zero credit, end the closure
/// with the read's typed labelling budget stop before the append callback
/// runs, and the exact credit closes to the same bytes as the default.
#[test]
fn orphan_closure_debits_the_whole_read_labelling_credit() {
    use purrdf_gts::v2::{BudgetResource, OrphanCloseError, ReadFailure, ReadStopped};

    let (orphan, closed_bytes) = indexed_orphan();
    let signatures = SignatureInputs::default();
    let close = |labelling_units| {
        let mut limits = ReadLimits::default();
        limits.second_generation.items = 4;
        limits.work.labelling_units = labelling_units;
        let mut file = orphan.clone();
        let mut appends = 0;
        let result = close_orphan(
            &mut file,
            &orphan,
            limits,
            &signatures,
            None,
            |file, _, suffix| {
                appends += 1;
                file.write_all(suffix)?;
                Ok(true)
            },
        );
        (result, file, appends)
    };
    let (mut low, mut high) = (0, 1_u64 << 20);
    assert!(close(high).0.is_ok(), "a generous credit closes");
    while low < high {
        let middle = low + (high - low) / 2;
        if close(middle).0.is_ok() {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    let exact = high;
    assert!(exact > 0, "the closing index labels the segment's fold");
    let (closed, file, appends) = close(exact);
    assert_eq!(closed.unwrap(), OrphanClose::Closed);
    assert_eq!((file.as_slice(), appends), (closed_bytes.as_slice(), 1));
    for short in [0, exact - 1] {
        let (refused, file, appends) = close(short);
        let Err(OrphanCloseError::Read(error)) = refused else {
            panic!("a short credit stops the closure in its read");
        };
        assert!(matches!(
            error.failure,
            ReadFailure::Stopped(stop) if matches!(
                stop.stopped,
                ReadStopped::Budget {
                    resource: BudgetResource::Labelling,
                    ..
                }
            )
        ));
        assert_eq!((file.as_slice(), appends), (orphan.as_slice(), 0));
    }
}

#[test]
fn orphan_closure_does_not_write_after_length_changes() {
    let (orphan, closed) = indexed_orphan();
    let mut file = closed.clone();
    let result = close_orphan(
        &mut file,
        &orphan,
        ReadLimits::default(),
        &SignatureInputs::default(),
        None,
        |file, at, suffix| {
            if file.len() as u64 != at {
                return Ok(false);
            }
            file.write_all(suffix)?;
            Ok(true)
        },
    )
    .unwrap();
    assert_eq!(result, OrphanClose::LengthChanged);
    assert_eq!(file, closed);
}

#[test]
fn orphan_closure_refuses_torn_closed_or_capacity_limited_reads() {
    let limits = ReadLimits::default();
    let mut limited = limits;
    limited.second_generation.items = 3;
    let (orphan, closed) = indexed_orphan();
    let mut unreadable = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    unreadable.extend([0x82, 1, 2]);
    unreadable.extend_from_slice(&orphan);
    for (bytes, limits) in [
        (unreadable.as_slice(), limits),
        (&orphan[..orphan.len() - 1], limits),
        (closed.as_slice(), limits),
        (orphan.as_slice(), limited),
    ] {
        let mut file = bytes.to_vec();
        let result = close_orphan(
            &mut file,
            bytes,
            limits,
            &SignatureInputs::default(),
            None,
            |_, _, _| panic!("an ineligible tail must never reach the append boundary"),
        )
        .unwrap();
        assert_eq!(result, OrphanClose::NotEligible);
        assert_eq!(file, bytes);
    }
}

#[test]
fn orphan_closure_keeps_prior_parity_without_protecting_an_unread_span() {
    use purrdf_gts::v2::FrameType;

    let mut writer = SegmentWriter::new_with_parity(Vec::new()).unwrap();
    // The first blob completes a full span and causes its parity to be
    // written. The second blob leaves another span and no commit.
    writer.add_blob(&vec![0x2a; 4 << 20], None).unwrap();
    writer.add_blob(b"open span", None).unwrap();
    let orphan = writer.into_inner();
    let mut file = orphan.clone();
    let limits = ReadLimits::default();
    let signatures = SignatureInputs::default();
    let outcome = close_orphan(
        &mut file,
        &orphan,
        limits,
        &signatures,
        None,
        |file, at, suffix| {
            assert_eq!(at, file.len() as u64);
            file.write_all(suffix)?;
            Ok(true)
        },
    )
    .unwrap();
    assert_eq!(outcome, OrphanClose::Closed);
    assert!(file.starts_with(&orphan));
    let WholeFileRead::Opened(read) =
        read_second_only_with_file_outcome(&file, limits, &signatures, None).unwrap()
    else {
        panic!("expected the completed file");
    };
    let ReadGraph::Second(graph) = read.graph else {
        panic!("expected generation 2");
    };
    let types: Vec<_> = graph
        .frame_wire
        .iter()
        .map(|frame| frame.frame_type)
        .collect();
    assert_eq!(
        types,
        [
            FrameType::Blob,
            FrameType::Parity,
            FrameType::Blob,
            FrameType::Index
        ]
        .map(|kind| Some(kind as u64))
    );
    assert_eq!(graph.index_storage_findings, []);
    let claims = graph.read_labelling().unwrap().segments[0]
        .closing_index
        .unwrap();
    assert!(claims.statistics_match && claims.content_digest_matches);
}

#[test]
fn checked_append_defines_row_terms_inside_the_new_scope() {
    const FIRST: &str = "https://example.org/first";
    const SECOND: &str = "https://example.org/second";
    const PREDICATE: &str = "https://example.org/p";
    const OBJECT: &str = "https://example.org/o";
    let quad = |subject: &'static str| {
        let mut fold = RdfFold::default();
        let terms = [subject, PREDICATE, OBJECT]
            .map(|iri| fold.intern_term(Term::Iri(Cow::Borrowed(iri))).unwrap());
        fold.add_line(Line::Quad(terms, None)).unwrap();
        fold
    };
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_rdf(&quad(FIRST)).unwrap();
    writer.add_commit().unwrap();
    let prefix = writer.into_inner();
    let limits = ReadLimits::default();
    let keys = SignatureInputs::default();
    let CheckedAppend::Opened { outcome, writer } = append_checked_with(
        prefix.clone(),
        prefix,
        None,
        limits,
        &keys,
        None,
        NonZeroUsize::MIN,
        &mut [0; 2048],
        |staged| {
            staged.add_rdf(&quad(SECOND))?;
            staged.add_commit()?;
            Ok(())
        },
        |file, bytes| {
            file.write_all(bytes)?;
            Ok(file.len() as u64)
        },
    )
    .unwrap() else {
        panic!("the complete RDF segment must allow a checked append");
    };
    assert_eq!(outcome, AppendOutcome::Appended);
    let file = writer.into_inner();
    let WholeFileRead::Opened(read) =
        read_second_only_with_file_outcome(&file, limits, &keys, None).unwrap()
    else {
        panic!("both self-contained dictionaries must be readable");
    };
    let ReadGraph::Second(graph) = read.graph else {
        panic!("expected the generation 2 graph");
    };
    assert_eq!(
        graph.invalid_commits,
        [] as [(usize, purrdf_gts::v2::CommitCheck); 0]
    );
    let fold = graph.into_complete_rdf().unwrap();
    let mut quads: Vec<_> = fold
        .lines()
        .map(|line| {
            let Line::Quad(terms, None) = line else {
                panic!("expected an RDF quad in the default graph");
            };
            terms.map(|id| match fold.term(id).unwrap() {
                Term::Iri(iri) => iri.as_ref(),
                _ => panic!("expected a locally defined IRI"),
            })
        })
        .collect();
    quads.sort_unstable();
    assert_eq!(
        quads,
        [[FIRST, PREDICATE, OBJECT], [SECOND, PREDICATE, OBJECT]]
    );
}

/// Build a damaged registry 3 prefix that resumes at a placed opener.
fn recovered_writer() -> SegmentWriter<Vec<u8>> {
    let mut file = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    file.push(0xff);
    let offset = file.len() as u64;
    SegmentWriter::append_resync(file, offset, NonZeroUsize::MIN, |sink, item| {
        sink.write_all(item)?;
        Ok(sink.len() as u64)
    })
    .unwrap()
}

/// Truncate in the payload. The two remaining frame fields need one
/// filler byte each. The complete identifier and empty signature list
/// would have occupied 35 bytes.
fn tear_blob(mut writer: SegmentWriter<Vec<u8>>, missing: usize) -> (Vec<u8>, [u8; 32]) {
    writer.add_blob(&[0; 5000], None).unwrap();
    // The tear leaves the identity fields intact. P1 assigns the completed
    // frame its computed identifier even though its stored identifier is ill typed.
    let head = *writer.head().unwrap();
    let mut bytes = writer.into_inner();
    bytes.truncate(bytes.len() - 35 - missing);
    (bytes, head)
}

/// Check the resync placement, past digest, filler mark and header identifier.
fn check_resync(actual: &[u8], before: &[u8], filler: usize) {
    use purrdf_lex::cbor::{self, Value};
    let mut fields = cbor::decode_deterministic(actual, cbor::Limits::default())
        .unwrap()
        .into_array()
        .unwrap();
    assert_eq!(fields.len(), 11);
    assert_eq!(fields[3], Value::from(3));
    assert_eq!(fields[7], Value::from(before.len() as u64));
    if filler == 0 {
        for index in [6, 8] {
            assert_eq!(
                fields[index].as_array().unwrap().as_slice(),
                [Value::from(1_u64)]
            );
        }
        assert_eq!(fields[9].as_array().unwrap().len(), 0);
    } else {
        let past = purrdf_gts::v2::ValueName::of(before).digest;
        assert_eq!(
            fields[8].as_array().unwrap().as_slice(),
            [Value::from(2_u64), Value::Bytes(past.to_vec())]
        );
        let marks = fields[9].as_array().unwrap();
        assert_eq!(marks.len(), 2);
        let extent = |offset, len| {
            Value::Array(vec![
                Value::from(2_u64),
                Value::from(offset as u64),
                Value::from(len as u64),
            ])
        };
        let start = before.len() - filler;
        assert_eq!(
            marks[0].as_array().unwrap().as_slice(),
            [Value::from(3_u64), extent(start, filler)]
        );
        let torn = marks[1].as_array().unwrap();
        assert_eq!(torn[0], Value::from(2_u64));
        assert_eq!(torn[1], extent(MINIMAL.len(), start - MINIMAL.len()));
        assert_eq!(torn[2], Value::from(9_u64));
    }
    let identifier = fields.pop().unwrap();
    let digest =
        purrdf_hash::blake3::derive_key("gts2 header", &cbor::encode(&Value::Array(fields)));
    assert_eq!(identifier.as_bytes(), Some(digest.as_slice()));
}

#[test]
fn length_only_resync_opens_a_writable_registry_three_segment() {
    let mut prefix = MINIMAL.to_vec();
    prefix.push(0x1c);
    let offset = prefix.len();
    let mut writer =
        SegmentWriter::append_resync(prefix, offset as u64, NonZeroUsize::MIN, |file, bytes| {
            check_resync(bytes, file, 0);
            file.write_all(bytes)?;
            Ok(file.len() as u64)
        })
        .unwrap();
    writer.add_blob(b"content after restart", None).unwrap();
    let bytes = writer.into_inner();
    let limits = ReadLimits::default();
    let keys = SignatureInputs::default();
    let WholeFileRead::Opened(result) =
        read_second_only_with_file_outcome(&bytes, limits, &keys, None).unwrap()
    else {
        panic!("reader must find the placed opener");
    };
    let ReadGraph::Second(graph) = result.graph else {
        panic!("expected the generation 2 graph");
    };
    graph.require_current_registry().unwrap();
    assert_eq!(
        graph.blobs.last().unwrap().bytes.as_ref(),
        b"content after restart"
    );
}

#[test]
fn length_only_resync_retains_the_displaced_opener_and_chains_from_the_fresh_one() {
    let mut source = SegmentWriter::new(Vec::new()).unwrap();
    source.add_blob(&[1; 92], None).unwrap();
    let prefix = source.into_inner();
    let original_end = prefix.len();
    let displaced_at = original_end + 5;
    let mut fresh_at = None;
    let mut writes = 0;
    let writer = SegmentWriter::append_resync(
        prefix.clone(),
        original_end as u64,
        NonZeroUsize::MIN,
        |file, item| {
            check_resync(item, file, 0);
            if writes == 0 {
                file.write_all(&[0; 5])?;
                fresh_at = Some(file.len() + item.len());
            }
            file.write_all(item)?;
            writes += 1;
            Ok(file.len() as u64)
        },
    )
    .unwrap();
    let head = *writer.head().unwrap();
    let file = writer.into_inner();
    assert_eq!(writes, 2);
    let fresh_at = fresh_at.unwrap();
    assert_eq!(file[..original_end], prefix);
    assert_eq!(file[original_end..displaced_at], [0; 5]);
    let mut budget = PayloadBudget::new(ReadLimits::default().second_generation.payload);
    let recovered = ResyncScan::new(&file)
        .scan(displaced_at..file.len(), &mut budget)
        .unwrap()
        .unwrap();
    assert_eq!(recovered.offset, fresh_at);
    assert_eq!(recovered.header.identifier(), Some(head));
}

#[test]
fn resync_and_initial_frames_share_the_append_and_rebind_after_displacement() {
    let prefix = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    let length = prefix.len() as u64;
    let initial = |writer: &mut SegmentWriter<std::io::Cursor<&mut [u8]>>| {
        writer.add_blob(b"initial content", None)?;
        Ok(())
    };
    let mut too_short = [0; 96];
    let error = SegmentWriter::append_resync_with(
        prefix.clone(),
        length,
        NonZeroUsize::MIN,
        &mut too_short,
        initial,
        |_, _| panic!("staging a partial frame must not append"),
    )
    .unwrap_err();
    assert!(matches!(
        error,
        SegmentWriteError::Io(cause)
            if cause.kind() == std::io::ErrorKind::WriteZero
    ));

    let mut scratch = [0; 1024];
    let mut placements = Vec::new();
    let mut writer = SegmentWriter::append_resync_with(
        prefix,
        length,
        NonZeroUsize::MIN,
        &mut scratch,
        initial,
        |file, bytes| {
            if placements.is_empty() {
                // A different writer advances the file before our first write.
                file.push(0);
            }
            let opener = Item::first(bytes).unwrap().unwrap();
            let frame = Item::first(&bytes[opener.bytes().len()..])
                .unwrap()
                .unwrap();
            assert!(frame.frame().unwrap().is_some());
            assert_eq!(opener.bytes().len() + frame.bytes().len(), bytes.len());
            placements.push(file.len());
            file.write_all(bytes)?;
            Ok(file.len() as u64)
        },
    )
    .unwrap();
    assert_eq!(placements.len(), 2);
    writer.add_blob(b"following content", None).unwrap();
    writer.add_commit().unwrap();
    let bytes = writer.into_inner();
    let limits = ReadLimits::default();
    let mut budget = PayloadBudget::new(limits.second_generation.payload);
    let recovered = ResyncScan::new(&bytes)
        .scan(placements[0]..bytes.len(), &mut budget)
        .unwrap()
        .unwrap();
    let fresh = placements[1];
    assert_eq!(recovered.offset, fresh);
    let keys = SignatureInputs::default();
    let WholeFileRead::Opened(read) =
        read_second_only_with_file_outcome(&bytes, limits, &keys, None).unwrap()
    else {
        panic!("the corrected initial frames and their commit must be readable");
    };
    let ReadGraph::Second(graph) = read.graph else {
        panic!("expected a generation 2 graph");
    };
    assert_eq!(
        graph.blobs.last().unwrap().bytes.as_ref(),
        b"following content"
    );
    assert!(
        graph
            .blobs
            .iter()
            .any(|blob| blob.bytes.as_ref() == b"initial content")
    );
    assert_eq!(
        graph.invalid_commits,
        [] as [(usize, purrdf_gts::v2::CommitCheck); 0]
    );
    let committed = graph.segment_durability.last().unwrap();
    assert_eq!(committed.committed_frames, 3);
    assert!(committed.uncommitted_tail.is_none());
}

#[test]
fn checked_append_matches_the_filled_opener_and_uses_it_for_new_frames() {
    let (prefix, head) = tear_blob(SegmentWriter::new(Vec::new()).unwrap(), 100);
    let prefix_end = prefix.len();
    let filler = 102;
    let keys = SignatureInputs::default();
    let mut calls = 0;
    let CheckedAppend::Opened {
        outcome,
        mut writer,
    } = append_checked(
        prefix.clone(),
        prefix,
        None,
        ReadLimits::default(),
        &keys,
        None,
        NonZeroUsize::MIN,
        |file, bytes| {
            calls += 1;
            assert_eq!(bytes[..filler], [0; 102]);
            file.write_all(bytes)?;
            check_resync(&bytes[filler..], &file[..prefix_end + filler], filler);
            assert_eq!(
                placed_head_lineage(file, prefix_end + filler)
                    .unwrap()
                    .previous_head,
                head
            );
            Ok(file.len() as u64)
        },
    )
    .unwrap()
    else {
        panic!("valid torn segment can be appended to");
    };
    assert_eq!(outcome, AppendOutcome::AppendedResync);
    assert_eq!(calls, 1);
    writer.add_blob(b"new segment content", None).unwrap();
    let bytes = writer.into_inner();
    let WholeFileRead::Opened(result) =
        read_second_only_with_file_outcome(&bytes, ReadLimits::default(), &keys, None).unwrap()
    else {
        panic!("expected the appended file");
    };
    let ReadGraph::Second(graph) = result.graph else {
        panic!("expected a generation 2 read");
    };
    assert_eq!(
        graph.lineage_findings,
        [] as [(usize, purrdf_gts::v2::LineageFinding); 0]
    );
    assert_eq!(
        graph.blobs.last().unwrap().bytes.as_ref(),
        b"new segment content"
    );
}

#[test]
fn checked_append_stages_filler_and_read_derived_opener_with_initial_frames() {
    let (prefix, head) = tear_blob(SegmentWriter::new(Vec::new()).unwrap(), 100);
    let prefix_end = prefix.len();
    let filler = 102;
    let keys = SignatureInputs::default();
    let limits = ReadLimits::default();
    let mut scratch = [0; 1024];
    let mut writes = 0;
    let CheckedAppend::Opened {
        outcome,
        mut writer,
    } = append_checked_with(
        prefix.clone(),
        prefix,
        None,
        limits,
        &keys,
        None,
        NonZeroUsize::MIN,
        &mut scratch,
        |initial| {
            initial.add_blob(b"first content after filler", None)?;
            Ok(())
        },
        |file, bytes| {
            writes += 1;
            let opener = Item::first(&bytes[filler..]).unwrap().unwrap();
            let opener_len = filler + opener.bytes().len();
            assert_eq!(bytes[..filler], [0; 102]);
            let frame = Item::first(&bytes[opener_len..]).unwrap().unwrap();
            assert!(frame.frame().unwrap().is_some());
            assert_eq!(bytes.len(), opener_len + frame.bytes().len());
            file.write_all(bytes)?;
            check_resync(opener.bytes(), &file[..prefix_end + filler], filler);
            assert_eq!(
                placed_head_lineage(file, prefix_end + filler)
                    .unwrap()
                    .previous_head,
                head
            );
            Ok(file.len() as u64)
        },
    )
    .unwrap()
    else {
        panic!("valid torn segment can be appended to");
    };
    assert_eq!(outcome, AppendOutcome::AppendedResync);
    assert_eq!(writes, 1);
    writer.add_commit().unwrap();
    let file = writer.into_inner();
    let WholeFileRead::Opened(read) =
        read_second_only_with_file_outcome(&file, limits, &keys, None).unwrap()
    else {
        panic!("the staged segment must be readable");
    };
    let ReadGraph::Second(graph) = read.graph else {
        panic!("expected a generation 2 graph");
    };
    assert_eq!(
        graph.blobs.last().unwrap().bytes.as_ref(),
        b"first content after filler"
    );
    assert_eq!(
        graph.lineage_findings,
        [] as [(usize, purrdf_gts::v2::LineageFinding); 0]
    );
    assert_eq!(graph.segment_durability.last().unwrap().committed_frames, 2);
}

#[test]
fn an_item_refusal_does_not_bind_a_head_from_the_observed_prefix() {
    let first = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    let second = SegmentWriter::new(first).unwrap();
    let expected_head = *second.head().unwrap();
    let prefix = second.into_inner();
    let placement = prefix.len();
    let keys = SignatureInputs::default();
    for (items, expected) in [(0, None), (1, None), (3, Some(expected_head))] {
        let mut limits = ReadLimits::default();
        limits.second_generation.items = items;
        let CheckedAppend::Opened { outcome, writer } = append_checked(
            prefix.clone(),
            prefix.clone(),
            None,
            limits,
            &keys,
            None,
            NonZeroUsize::MIN,
            |file, bytes| {
                file.write_all(bytes)?;
                Ok(file.len() as u64)
            },
        )
        .unwrap() else {
            panic!("both inputs are structurally appendable");
        };
        assert_eq!(outcome, AppendOutcome::Appended);
        let file = writer.into_inner();
        let mut budget = PayloadBudget::new(ReadLimits::default().second_generation.payload);
        let candidate = ResyncScan::new(&file)
            .scan(placement..placement + 1, &mut budget)
            .unwrap()
            .unwrap();
        assert_eq!(
            candidate.header.lineage().map(|link| link.previous_head),
            expected.as_ref().map(<[u8; 32]>::as_slice),
        );
    }
}

#[test]
fn recovery_total_refusal_cannot_author_filler_for_a_later_tear() {
    let mut recovered = recovered_writer();
    recovered.add_blob(&[3; 4096], None).unwrap();
    let (prefix, _) = tear_blob(recovered, 100);
    let keys = SignatureInputs::default();
    for (decoded, filler) in [(4095, 0), (1 << 36, 102)] {
        let mut limits = ReadLimits::default();
        limits.second_generation.payload.decoded_bytes_per_read = decoded;
        let CheckedAppend::Opened { writer, .. } = append_checked(
            prefix.clone(),
            prefix.clone(),
            None,
            limits,
            &keys,
            None,
            NonZeroUsize::MIN,
            |file, bytes| {
                assert!(bytes[..filler].iter().all(|&byte| byte == 0));
                assert_eq!(bytes[filler], 0x8b);
                file.write_all(bytes)?;
                Ok(file.len() as u64)
            },
        )
        .unwrap() else {
            panic!("the outcome is decided independently of the whole-read budget");
        };
        let file = writer.into_inner();
        assert_eq!(&file[..prefix.len()], prefix);
    }
}

#[test]
fn checked_append_admits_the_exact_filler_cap_but_not_one_more_byte() {
    let (filled, _) = tear_blob(SegmentWriter::new(Vec::new()).unwrap(), 4094);
    let limits = ReadLimits::default();
    let keys = SignatureInputs::default();
    // Removing one more byte from the same torn payload would make the
    // necessary completion one byte longer than the cap.
    for (prefix_end, filler) in [(filled.len(), 4096), (filled.len() - 1, 0)] {
        let prefix = &filled[..prefix_end];
        let CheckedAppend::Opened { outcome, writer } = append_checked(
            prefix.to_vec(),
            prefix.to_vec(),
            None,
            limits,
            &keys,
            None,
            NonZeroUsize::MIN,
            |file, bytes| {
                assert!(bytes[..filler].iter().all(|&byte| byte == 0));
                assert_eq!(bytes[filler], 0x8b);
                file.write_all(bytes)?;
                Ok(file.len() as u64)
            },
        )
        .unwrap() else {
            panic!("the torn file admits a resync append");
        };
        assert_eq!(outcome, AppendOutcome::AppendedResync);
        let file = writer.into_inner();
        assert_eq!(&file[..prefix_end], prefix);
        assert!(placed_head_lineage(&file, prefix_end + filler).is_some());
    }
}

#[test]
fn earlier_damage_does_not_decide_whether_the_terminal_item_needs_filler() {
    let mut writer = recovered_writer();
    writer.add_blob(b"after damage", None).unwrap();
    let (filled, head) = tear_blob(writer, 100);
    let recovered = recovered_writer().into_inner();
    let keys = SignatureInputs::default();
    let limits = ReadLimits::default();
    for (prefix, filler, expected_lineage) in [
        (filled.as_slice(), 102, Some(head)),
        (recovered.as_slice(), 0, None),
    ] {
        let CheckedAppend::Opened { outcome, writer } = append_checked(
            prefix.to_vec(),
            prefix.to_vec(),
            None,
            limits,
            &keys,
            None,
            NonZeroUsize::MIN,
            |file, bytes| {
                assert!(bytes[..filler].iter().all(|&byte| byte == 0));
                assert_eq!(bytes[filler], 0x8b);
                file.write_all(bytes)?;
                Ok(file.len() as u64)
            },
        )
        .unwrap() else {
            panic!("the structural decision remains appendable");
        };
        assert_eq!(outcome, AppendOutcome::AppendedResync);
        let file = writer.into_inner();
        let actual = placed_head_lineage(&file, prefix.len() + filler);
        assert!(actual.is_some());
        if let Some(expected) = expected_lineage {
            assert_eq!(actual.unwrap().previous_head, expected);
        }
    }
}

#[test]
fn boundary_outcome_still_requires_filler_when_the_whole_read_ends_torn() {
    let mut prefix = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    // The structural walk skips one complete byte string. Recovery
    // finds a placed opener in it and reads the bytes that follow it as
    // a different item sequence.
    let recovery_offset = prefix.len() + 2;
    let opener = SegmentWriter::append_resync(
        Vec::new(),
        recovery_offset as u64,
        NonZeroUsize::MIN,
        |out, item| {
            out.write_all(item)?;
            Ok(recovery_offset as u64 + out.len() as u64)
        },
    )
    .unwrap()
    .into_inner();
    let torn = [0x42, 0x00];
    purrdf_lex::cbor::head::write_bytes(
        &mut prefix,
        &[opener.as_slice(), torn.as_slice()].concat(),
    )
    .unwrap();
    let end = prefix.len();
    let limits = ReadLimits::default();
    let keys = SignatureInputs::default();
    let framing_tail = |bytes: &[u8]| {
        let WholeFileRead::Opened(read) =
            read_second_only_with_file_outcome(bytes, limits, &keys, None).unwrap()
        else {
            panic!("expected a generation 2 file");
        };
        let ReadGraph::Second(graph) = read.graph else {
            panic!("expected a generation 2 graph");
        };
        graph.framing_tail
    };
    assert!(matches!(
        framing_tail(&prefix),
        Some(FramingDamage::TornTail { offset, length }) if offset == end - torn.len()
            && length == torn.len()
    ));
    let CheckedAppend::Opened { outcome, writer } = append_checked(
        prefix.clone(),
        prefix,
        None,
        limits,
        &keys,
        None,
        NonZeroUsize::MIN,
        |file, bytes| {
            assert_eq!(&bytes[..2], &[0, 0x8b]);
            file.write_all(bytes)?;
            Ok(file.len() as u64)
        },
    )
    .unwrap() else {
        panic!("the structural boundary admits an append");
    };
    assert_eq!(outcome, AppendOutcome::Appended);
    assert!(framing_tail(&writer.into_inner()).is_none());
}

fn placed_head_lineage(bytes: &[u8], offset: usize) -> Option<purrdf_gts::v2::Lineage<&[u8]>> {
    placed_header(bytes, offset).lineage()
}

fn placed_header(bytes: &[u8], offset: usize) -> purrdf_gts::v2::Header<'_> {
    let mut budget = PayloadBudget::new(ReadLimits::default().second_generation.payload);
    ResyncScan::new(bytes)
        .scan(offset..offset + 1, &mut budget)
        .unwrap()
        .unwrap()
        .header
}

#[test]
fn the_completed_item_can_heal_its_predecessor_before_append_lineage_is_chosen() {
    let mut source = include_bytes!("fixtures/v2/P5/source-index.all.bin").as_slice();
    let signatures = loop {
        let item = Item::first(source)
            .unwrap()
            .expect("fixture carries a signature array");
        if let Some(frame) = item.frame().unwrap() {
            let signatures = frame.field(FrameField::Signatures);
            if signatures != [0x80] {
                break signatures;
            }
        }
        source = &source[item.bytes().len()..];
    };
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"predecessor", None).unwrap();
    writer.add_blob(b"witness", None).unwrap();
    let expected_head = *writer.head().unwrap();
    let mut prefix = writer.into_inner();
    let first = Item::first(&prefix).unwrap().unwrap().bytes().len();
    let predecessor = Item::first(&prefix[first..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let id = predecessor.field(FrameField::Identifier);
    let corrupted = id.as_ptr().addr() - prefix.as_ptr().addr() + id.len() - 1;
    prefix[corrupted] ^= 1;
    assert_eq!(prefix.pop(), Some(0x80));
    prefix.extend_from_slice(&signatures[..signatures.len() - 1]);

    let keys = SignatureInputs::default();
    let limits = ReadLimits::default();
    let read_prefix = |bytes: &[u8]| {
        let WholeFileRead::Opened(result) =
            read_second_only_with_file_outcome(bytes, limits, &keys, None).unwrap()
        else {
            panic!("expected the generation 2 file");
        };
        let ReadGraph::Second(graph) = result.graph else {
            panic!("expected the generation 2 graph");
        };
        (graph.frame_wire[0].link, graph.lineage_findings)
    };
    assert_eq!(read_prefix(&prefix).0, LinkState::Broken);
    let CheckedAppend::Opened { writer, .. } = append_checked(
        prefix.clone(),
        prefix.clone(),
        None,
        limits,
        &keys,
        None,
        NonZeroUsize::MIN,
        |file, bytes| {
            assert_eq!(&bytes[..2], &[0, 0x8b]);
            file.write_all(bytes)?;
            Ok(file.len() as u64)
        },
    )
    .unwrap() else {
        panic!("the torn witness can be completed");
    };
    let file = writer.into_inner();
    let placement = prefix.len() + 1;
    let mut budget = PayloadBudget::new(limits.second_generation.payload);
    let candidate = ResyncScan::new(&file)
        .scan(placement..placement + 1, &mut budget)
        .unwrap()
        .unwrap();
    assert_eq!(
        candidate.header.lineage().unwrap().previous_head,
        expected_head
    );
    let (link, findings) = read_prefix(&file);
    assert_eq!(link, LinkState::Healed);
    assert_eq!(findings, [] as [(usize, purrdf_gts::v2::LineageFinding); 0]);
}

#[test]
fn unreadable_segment_still_gets_filler_but_cannot_supply_lineage() {
    let (mut prefix, _) = tear_blob(SegmentWriter::new(Vec::new()).unwrap(), 165);
    prefix[4] = 7;
    let filler = 167;
    let opener_at = prefix.len() + filler;
    let limits = ReadLimits::default();
    let keys = SignatureInputs::default();
    let CheckedAppend::Opened { outcome, writer } = append_checked(
        prefix.clone(),
        prefix.clone(),
        None,
        limits,
        &keys,
        None,
        NonZeroUsize::MIN,
        |file, bytes| {
            assert_eq!(bytes[..filler], [0; 167]);
            assert_eq!(bytes[filler], 0x8b);
            file.write_all(bytes)?;
            Ok(file.len() as u64)
        },
    )
    .unwrap() else {
        panic!("an unreadable opener need not prevent filling a later torn item");
    };
    assert_eq!(outcome, AppendOutcome::AppendedResync);
    let file = writer.into_inner();
    assert!(placed_head_lineage(&file, opener_at).is_none());
    let WholeFileRead::Opened(read) =
        read_second_only_with_file_outcome(&file, limits, &keys, None).unwrap()
    else {
        panic!("the new opener must be readable");
    };
    let ReadGraph::Second(graph) = read.graph else {
        panic!("expected a generation 2 graph");
    };
    assert_eq!(graph.resync_openers[0].offset, opener_at);
    assert_eq!(
        graph.resync_openers[0].reach,
        purrdf_gts::v2::ResyncReach::Walked
    );
}

#[test]
fn checked_append_distinguishes_a_readable_end_from_empty_torn_and_unreadable_ends() {
    let opener = Item::first(&MINIMAL).unwrap().unwrap();
    let readable = opener.bytes();
    let readable_head = purrdf_gts::v2::Header::decode(opener)
        .unwrap()
        .identifier()
        .unwrap();
    let torn = &MINIMAL[..10];
    let mut unreadable = MINIMAL;
    unreadable[4] = 2;
    let later_unreadable = [readable, unreadable.as_slice()].concat();
    let keys = SignatureInputs::default();
    for (prefix, expected, expected_head) in [
        (&[][..], AppendOutcome::Appended, None),
        (readable, AppendOutcome::Appended, Some(readable_head)),
        (&[0x87, 1, 2], AppendOutcome::AppendedResync, None),
        (&[0x8b, 5, 0x1a], AppendOutcome::AppendedResync, None),
        (torn, AppendOutcome::AppendedResync, None),
        (later_unreadable.as_slice(), AppendOutcome::Appended, None),
    ] {
        let CheckedAppend::Opened { outcome, writer } = append_checked(
            prefix.to_vec(),
            prefix.to_vec(),
            None,
            ReadLimits::default(),
            &keys,
            None,
            NonZeroUsize::MIN,
            |file, bytes| {
                assert_eq!(bytes[0], 0x8b, "these cases do not admit filler");
                file.write_all(bytes)?;
                Ok(file.len() as u64)
            },
        )
        .unwrap() else {
            panic!("this prefix permits an append");
        };
        assert_eq!(outcome, expected);
        let file = writer.into_inner();
        assert_eq!(&file[..prefix.len()], prefix);
        let header = placed_header(&file, prefix.len());
        assert_eq!(header.registry_version().get(), 3);
        let lineage = header.lineage();
        assert_eq!(
            lineage.map(|link| (link.previous_head, link.ordinal.get())),
            expected_head.as_ref().map(|head| (head.as_slice(), 1))
        );
    }
}

/// P1-100 exposes embedded candidates only inside a loss window. An
/// item-limited read must retain this distinction at the append boundary.
#[test]
fn checked_append_scans_the_preceding_blob_only_after_framing_loss() {
    use purrdf_gts::v2::{CheckedAppendError, ReadFailure};
    let source = include_bytes!("fixtures/v2/P1/resync-cosigned-not-scanned.bin");
    let mut candidate = source[542..608].to_vec();
    candidate[20] = 2;
    let mut hash = purrdf_hash::blake3::Hasher::new_derive_key("gts2 header");
    hash.update(&[0x8a]);
    hash.update(&candidate[1..32]);
    candidate[34..].copy_from_slice(hash.finalize().as_bytes());

    let blob = |data: &[u8]| {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_blob(data, None).unwrap();
        writer.into_inner()
    };
    let mut payload = [0x42; 640];
    let template = blob(&payload);
    let start = template
        .windows(payload.len())
        .position(|w| w == payload)
        .unwrap();
    payload[542 - start..608 - start].copy_from_slice(&candidate);
    let mut file = blob(&payload);
    assert_eq!(placed_header(&file, 542).registry_version().get(), 2);
    let mut limits = ReadLimits::default();
    limits.second_generation.items = 1;
    let append = |prefix: Vec<u8>| {
        append_checked(
            prefix.clone(),
            prefix,
            None,
            limits,
            &SignatureInputs::default(),
            None,
            NonZeroUsize::MIN,
            |sink, item| {
                sink.write_all(item)?;
                Ok(sink.len() as u64)
            },
        )
        .map_err(Box::new)
    };
    assert!(matches!(
        append(file.clone()).unwrap(),
        CheckedAppend::Opened { .. }
    ));
    file.push(0xff);
    let CheckedAppendError::Read(error) = *append(file).unwrap_err() else {
        panic!("the lost item exposes the previous blob")
    };
    assert_eq!(error.offset, 542);
    assert!(matches!(error.failure, ReadFailure::Registry(2)));
}

/// A readable later opener cannot restore publication authority after
/// an unreadable or noncurrent registry declaration, including across a recovery.
#[test]
fn checked_appends_refuse_noncurrent_prefixes_before_writing() {
    use purrdf_gts::v2::{CheckedAppendError, ReadFailure, append_dedicated_checked};
    let keys = SignatureInputs::default();
    let limits = ReadLimits::default();
    let (file, offset) = publication();
    let mut damaged = MINIMAL;
    damaged[3] = 0;
    let mut previous = MINIMAL;
    previous[3] = 2;
    let mut recovered = recovered_writer().into_inner();
    recovered[3] = 1;
    for (prefix, at, registry, items) in [
        ([MINIMAL, damaged].concat(), MINIMAL.len(), None, 3),
        ([MINIMAL, previous].concat(), MINIMAL.len(), Some(2), 1),
        (previous.to_vec(), 0, Some(2), 0),
        (
            [MINIMAL, previous, MINIMAL].concat(),
            MINIMAL.len(),
            Some(2),
            3,
        ),
        (recovered, 0, Some(1), 3),
    ] {
        let mut limits = limits;
        limits.second_generation.items = items;
        let refuse = |_: &mut Vec<u8>, _: &[u8]| -> std::io::Result<u64> {
            panic!("must refuse before publication")
        };
        let ordinary = append_checked(
            Vec::new(),
            prefix.clone(),
            None,
            limits,
            &keys,
            None,
            NonZeroUsize::MIN,
            refuse,
        )
        .unwrap_err();
        let dedicated = append_dedicated_checked(
            Vec::new(),
            prefix,
            None,
            limits,
            &keys,
            None,
            &file[offset..],
            refuse,
        )
        .unwrap_err();
        for error in [ordinary, dedicated] {
            let CheckedAppendError::Read(error) = error else {
                panic!("expected typed read failure")
            };
            assert_eq!(error.offset, at);
            match registry {
                Some(version) => {
                    assert!(matches!(error.failure, ReadFailure::Registry(v) if v == version));
                }
                None => assert!(matches!(error.failure, ReadFailure::Wire(_))),
            }
        }
    }
}

#[test]
fn a_failed_resync_correction_reports_the_last_confirmed_write() {
    for refuse_staging in [false, true] {
        let mut staged = 0;
        let mut written = 0;
        let error = SegmentWriter::append_resync_with(
            Vec::new(),
            0,
            NonZeroUsize::MIN,
            &mut [0; 1024],
            |writer| {
                staged += 1;
                if refuse_staging && staged == 2 {
                    return Err(SegmentWriteError::IncompleteFrame);
                }
                writer.add_blob(b"initial content", None)?;
                Ok(())
            },
            |sink, bytes| {
                // A concurrent writer lands an opaque item before this write.
                sink.push(0);
                sink.write_all(bytes)?;
                written = sink.len() as u64;
                Ok(written)
            },
        )
        .unwrap_err();
        let SegmentWriteError::Io(error) = error else {
            panic!("a confirmed displacement must be reported with the write error");
        };
        let progress = error
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<DisplacedAppend<SegmentWriteError>>())
            .unwrap();
        assert_eq!(staged, 2);
        assert_eq!(progress.confirmed_end, written);
        if refuse_staging {
            assert!(matches!(progress.cause, SegmentWriteError::IncompleteFrame));
        } else {
            assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
            assert!(matches!(
                &progress.cause,
                SegmentWriteError::Io(cause) if cause.kind() == std::io::ErrorKind::WouldBlock
            ));
        }
    }
}

#[test]
fn checked_append_writes_nothing_after_a_source_or_generation_refusal() {
    let keys = SignatureInputs::default();
    for (prefix, source_failure, expected) in [
        (vec![1], None, AppendOutcome::RefusedGeneration),
        (vec![0x8b, 5, 0x5a], None, AppendOutcome::RefusedGeneration),
        (
            include_bytes!("fixtures/v2/P1/append-generation.header-generation-3.bin").to_vec(),
            None,
            AppendOutcome::RefusedGeneration,
        ),
        (
            vec![],
            Some(SourceReadFailure {
                offset: 0,
                length: 11,
            }),
            AppendOutcome::RefusedRead,
        ),
        (
            MINIMAL.to_vec(),
            Some(SourceReadFailure {
                offset: 11,
                length: 11,
            }),
            AppendOutcome::RefusedRead,
        ),
    ] {
        let CheckedAppend::Refused { outcome, sink } = append_checked(
            Vec::<u8>::new(),
            prefix,
            source_failure,
            ReadLimits::default(),
            &keys,
            None,
            NonZeroUsize::MIN,
            |_, _| panic!("the refusal must precede any append"),
        )
        .unwrap() else {
            panic!("expected the append refusal");
        };
        assert_eq!(outcome, expected);
        assert_eq!(sink.as_slice(), &[] as &[u8]);
    }
}

const MINIMAL: [u8; 11] = [0x87, 1, 2, 3, 1, 0x81, 1, 0x81, 1, 0x81, 1];

/// Split a registry 3 publication at the dedicated opener named by its locator.
fn publication() -> (Vec<u8>, usize) {
    let writer = purrdf_gts::v2::snapshot::SnapshotWriter::new(Vec::new(), 0, 65_536).unwrap();
    let (file, _) = writer.publish(&[]).unwrap();
    let distance = u64::from_be_bytes(file[file.len() - 8..].try_into().unwrap());
    let offset = file.len() - 11 - usize::try_from(distance).unwrap();
    assert!(file[offset..].starts_with(&MINIMAL));
    (file, offset)
}

/// The dedicated opener is byte-exact. Subsequent ordinary segments resume
/// the run at its committing frame, including when a locator follows it.
fn check_dedicated_run(archive: &[u8], offset: usize) {
    use purrdf_gts::v2::{DedicatedAppend, append_dedicated_checked};

    let (prefix, carrier) = archive.split_at(offset);
    let keys = SignatureInputs::default();
    let limits = ReadLimits::default();
    let write = |file: &mut Vec<u8>, bytes: &[u8]| {
        file.write_all(bytes)?;
        Ok(file.len() as u64)
    };
    let DedicatedAppend::Appended { outcome, end, sink } = append_dedicated_checked(
        prefix.to_vec(),
        prefix.to_vec(),
        None,
        limits,
        &keys,
        None,
        carrier,
        write,
    )
    .unwrap() else {
        panic!("a prefix at an item boundary admits a dedicated segment");
    };
    assert_eq!(outcome, AppendOutcome::Appended);
    assert_eq!((end, sink.as_slice()), (archive.len() as u64, archive));
    let WholeFileRead::Opened(read) =
        read_second_only_with_file_outcome(&sink, limits, &keys, None).unwrap()
    else {
        panic!("the archive is readable");
    };
    let ReadGraph::Second(graph) = &read.graph else {
        panic!("expected a generation 2 graph");
    };
    graph.require_current_registry().unwrap();
    assert_eq!(graph.frame_wire_findings, []);
    assert_eq!(
        graph.lineage_findings,
        [(offset, purrdf_gts::v2::LineageFinding::Begins)]
    );
    drop(read);

    let commit = Item::first(&carrier[MINIMAL.len()..]).unwrap().unwrap();
    let commit = &carrier[MINIMAL.len() + commit.bytes().len()..];
    let identifier = Item::first(commit)
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap()
        .field(FrameField::Identifier);
    let mut file = sink;
    for (ordinal, head) in [(1, identifier[2..].to_vec()), (2, Vec::new())] {
        let start = file.len();
        let CheckedAppend::Opened { writer, .. } = append_checked(
            file.clone(),
            file.clone(),
            None,
            limits,
            &keys,
            None,
            NonZeroUsize::MIN,
            write,
        )
        .unwrap() else {
            panic!("an ordinary append continues the run");
        };
        file = writer.into_inner();
        let lineage = placed_head_lineage(&file, start).unwrap();
        assert_eq!(lineage.ordinal.get(), ordinal);
        if !head.is_empty() {
            assert_eq!(lineage.previous_head, head.as_slice());
        }
    }
}

/// P1 section 2.1a applies to the QD-3 publication and the complete,
/// independently signed QSA-1 assertion segment.
#[test]
fn a_dedicated_segment_starts_a_fresh_run_that_ordinary_appends_continue() {
    use purrdf_gts::v2::{CheckedAppendError, DedicatedAppend, append_dedicated_checked};

    let (archive, offset) = publication();
    check_dedicated_run(&archive, offset);
    let (prefix, carrier) = archive.split_at(offset);
    let material = purrdf_lex::json::read(include_str!(
        "fixtures/v2/snapshot-authority/materials.json"
    ))
    .unwrap();
    let assertion = purrdf_hash::hex::decode(
        material["envelopes"]["base"]["signed_segment"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let mut asserted = prefix.to_vec();
    asserted.extend_from_slice(&assertion);
    check_dedicated_run(&asserted, offset);

    let keys = SignatureInputs::default();
    let limits = ReadLimits::default();
    let write = |file: &mut Vec<u8>, bytes: &[u8]| {
        file.write_all(bytes)?;
        Ok(file.len() as u64)
    };
    // A prefix that needs recovery, and a segment without the minimal opener.
    let torn = &archive[..offset + 5];
    let DedicatedAppend::Refused { outcome, sink } = append_dedicated_checked(
        torn.to_vec(),
        torn.to_vec(),
        None,
        limits,
        &keys,
        None,
        carrier,
        write,
    )
    .unwrap() else {
        panic!("a torn prefix needs a separate recovery");
    };
    assert_eq!(outcome, AppendOutcome::AppendedResync);
    assert_eq!(sink, torn);
    assert!(matches!(
        append_dedicated_checked(
            prefix.to_vec(),
            prefix.to_vec(),
            None,
            limits,
            &keys,
            None,
            &carrier[MINIMAL.len()..],
            write,
        ),
        Err(CheckedAppendError::DedicatedOpener)
    ));
}

/// A dedicated segment is delimited before it is written: the minimal
/// header followed by an incomplete or a malformed item is refused without a
/// write, while the complete carrier lands byte for byte.
#[test]
fn a_dedicated_segment_that_does_not_end_at_an_item_boundary_is_not_written() {
    use purrdf_gts::v2::{CheckedAppendError, DedicatedAppend, append_dedicated_checked};
    let (archive, offset) = publication();
    let (prefix, carrier) = archive.split_at(offset);
    let keys = SignatureInputs::default();
    let limits = ReadLimits::default();
    let mut torn = MINIMAL.to_vec();
    torn.push(0x81);
    let mut malformed = carrier.to_vec();
    malformed.push(0xff);
    for segment in [torn, carrier[..carrier.len() - 1].to_vec(), malformed] {
        assert!(matches!(
            append_dedicated_checked(
                prefix.to_vec(),
                prefix.to_vec(),
                None,
                limits,
                &keys,
                None,
                &segment,
                |_: &mut Vec<u8>, _: &[u8]| -> std::io::Result<u64> {
                    unreachable!("a segment that is not delimited is not written")
                },
            ),
            Err(CheckedAppendError::DedicatedIncomplete)
        ));
    }
    let DedicatedAppend::Appended { sink, .. } = append_dedicated_checked(
        prefix.to_vec(),
        prefix.to_vec(),
        None,
        limits,
        &keys,
        None,
        carrier,
        |file: &mut Vec<u8>, bytes: &[u8]| {
            file.write_all(bytes)?;
            Ok(file.len() as u64)
        },
    )
    .unwrap() else {
        panic!("a complete carrier is appended");
    };
    assert_eq!(sink, archive);
}

/// A dedicated input is one segment: a later header or resync opener after
/// its items is refused without a write, while the one-segment carrier beside
/// it lands.
#[test]
fn a_dedicated_input_with_a_second_segment_is_not_written() {
    use purrdf_gts::v2::{CheckedAppendError, append_dedicated_checked};
    let (archive, offset) = publication();
    let (prefix, carrier) = archive.split_at(offset);
    let mut doubled = carrier.to_vec();
    doubled.extend_from_slice(&MINIMAL);
    assert!(matches!(
        append_dedicated_checked(
            prefix.to_vec(),
            prefix.to_vec(),
            None,
            ReadLimits::default(),
            &SignatureInputs::default(),
            None,
            &doubled,
            |_: &mut Vec<u8>, _: &[u8]| -> std::io::Result<u64> {
                unreachable!("two segments are not written")
            },
        ),
        Err(CheckedAppendError::DedicatedSegments)
    ));
}

/// A whole read that stops at its item limit has not verified the physical
/// end of the prefix, so nothing is written; the smallest limit that reaches
/// the end lets the same segment land.
#[test]
fn a_dedicated_segment_needs_the_whole_read_to_reach_the_prefix_end() {
    use purrdf_gts::v2::{DedicatedAppend, append_dedicated_checked};
    let (archive, offset) = publication();
    let (prefix, carrier) = archive.split_at(offset);
    let keys = SignatureInputs::default();
    let attempt = |items: u64| {
        let mut limits = ReadLimits::default();
        limits.second_generation.items = items;
        append_dedicated_checked(
            prefix.to_vec(),
            prefix.to_vec(),
            None,
            limits,
            &keys,
            None,
            carrier,
            |file: &mut Vec<u8>, bytes: &[u8]| {
                file.write_all(bytes)?;
                Ok(file.len() as u64)
            },
        )
        .unwrap()
    };
    assert!(matches!(
        attempt(0),
        DedicatedAppend::Refused {
            outcome: AppendOutcome::RefusedRead,
            ..
        }
    ));
    let reaching = (1..256)
        .find(|&items| matches!(attempt(items), DedicatedAppend::Appended { .. }))
        .expect("some limit reaches the end of the prefix");
    assert!(reaching > 1);
    let DedicatedAppend::Refused { outcome, .. } = attempt(reaching - 1) else {
        panic!("a read that stops at its limit is refused");
    };
    assert_eq!(outcome, AppendOutcome::RefusedRead);
}

/// Earlier damage that stops the no-recovery walk does not refuse a
/// dedicated segment once the whole read recovers past it to a clean end,
/// whether the file already resumes after the damage or `append_checked`
/// has just appended its recovery opener. An undelimitable tail the whole
/// read cannot recover past is still refused without a write.
#[test]
fn a_dedicated_segment_follows_a_verified_recovery_but_not_an_unresolved_tail() {
    use purrdf_gts::v2::{DedicatedAppend, append_dedicated_checked};
    let (archive, offset) = publication();
    let carrier = &archive[offset..];
    let recovered = recovered_writer().into_inner();
    let keys = SignatureInputs::default();
    let limits = ReadLimits::default();
    let write = |file: &mut Vec<u8>, bytes: &[u8]| {
        file.write_all(bytes)?;
        Ok(file.len() as u64)
    };
    let CheckedAppend::Opened { writer, .. } = append_checked(
        recovered.clone(),
        recovered.clone(),
        None,
        limits,
        &keys,
        None,
        NonZeroUsize::MIN,
        write,
    )
    .unwrap() else {
        panic!("the recovery append is made");
    };
    let reopened = writer.into_inner();
    for prefix in [recovered.clone(), reopened] {
        let DedicatedAppend::Appended { outcome, end, sink } = append_dedicated_checked(
            prefix.clone(),
            prefix.clone(),
            None,
            limits,
            &keys,
            None,
            carrier,
            write,
        )
        .unwrap() else {
            panic!("a recovered prefix admits a dedicated segment");
        };
        assert_eq!(outcome, AppendOutcome::AppendedResync);
        assert_eq!(end, (prefix.len() + carrier.len()) as u64);
        assert_eq!(&sink[..prefix.len()], prefix.as_slice());
        assert_eq!(&sink[prefix.len()..], carrier);
        let ReadGraph::Second(graph) =
            purrdf_gts::v2::read(&sink, purrdf_gts::v2::ReadCapacity::default()).unwrap()
        else {
            panic!("generation 2")
        };
        graph.require_current_registry().unwrap();
    }

    // A failed source read refuses even when the bytes that arrived recover to
    // a clean end: the recovered prefix above is admitted only without a failure.
    let failure = SourceReadFailure {
        offset: recovered.len() as u64,
        length: 11,
    };
    let DedicatedAppend::Refused { outcome, sink } = append_dedicated_checked(
        recovered.clone(),
        recovered.clone(),
        Some(failure),
        limits,
        &keys,
        None,
        carrier,
        |_: &mut Vec<u8>, _: &[u8]| -> std::io::Result<u64> {
            unreachable!("a failed source read is not appended to")
        },
    )
    .unwrap() else {
        panic!("a failed source read refuses the dedicated append");
    };
    assert_eq!(outcome, AppendOutcome::RefusedRead);
    assert_eq!(sink, recovered);

    let mut unresolved = archive[..offset].to_vec();
    unresolved.push(0xff);
    let DedicatedAppend::Refused { outcome, sink } = append_dedicated_checked(
        unresolved.clone(),
        unresolved.clone(),
        None,
        limits,
        &keys,
        None,
        carrier,
        |_: &mut Vec<u8>, _: &[u8]| -> std::io::Result<u64> {
            unreachable!("an unresolved tail is not appended to")
        },
    )
    .unwrap() else {
        panic!("an undelimitable tail needs a separate recovery");
    };
    assert_eq!(outcome, AppendOutcome::AppendedResync);
    assert_eq!(sink, unresolved);
}

/// The frozen `ordinary-append` and `embedded-authority` lineage rows of P1
/// §2.1a: a checked append after a readable segment without lineage writes
/// lineage `present` with ordinal 1, and each later append names the
/// previous ordinal plus one, so the append after ordinal 5 writes ordinal 6.
/// Every lineage of the grown file is checked by the whole reader. The
/// embedded authority uses ordinary lineage. The independent assertion
/// segment uses a dedicated opener.
#[test]
fn checked_append_continues_the_lineage_ordinal_from_the_frozen_rows() {
    use purrdf_gts::cose::{SigningKeyRef, composite};
    use purrdf_gts::v2::snapshot::{
        AuthorityFrame, AuthorityRejection, PublicCheckpoint, SnapshotAssertion,
    };
    use purrdf_gts::v2::{CompositeSigning, HeldKey};

    let cases = purrdf_lex::json::read(include_str!("fixtures/v2/P7/admission.json")).unwrap();
    let row = |label: &str| {
        cases["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["label"].as_str() == Some(label))
            .unwrap()
            .clone()
    };
    let ordinary = row("ordinary-append");
    let embedded = row("embedded-authority");
    for case in [&ordinary, &embedded] {
        assert_eq!(case["lineage"].as_str(), Some("present"));
    }
    assert_eq!(
        embedded["predecessor"].as_str(),
        Some("readable with lineage ordinal 5")
    );
    let first = ordinary["ordinal"].as_u64().unwrap();
    let last = embedded["ordinal"].as_u64().unwrap();
    assert_eq!((first, last), (1, 6));

    let limits = ReadLimits::default();
    let signatures = SignatureInputs::default();
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"first segment", None).unwrap();
    let state = writer.add_commit().unwrap();
    let mut file = writer.into_inner();
    let signer = composite::SigningKey::from_bytes(&[42; 64]).unwrap();
    let mut assertion = None;
    for ordinal in first..=last {
        let start = file.len();
        let CheckedAppend::Opened {
            outcome,
            mut writer,
        } = append_checked(
            file.clone(),
            file.clone(),
            None,
            limits,
            &signatures,
            None,
            NonZeroUsize::MIN,
            |sink, bytes| {
                sink.write_all(bytes)?;
                Ok(sink.len() as u64)
            },
        )
        .unwrap()
        else {
            panic!("a readable prefix is appended to");
        };
        assert_eq!(outcome, AppendOutcome::Appended);
        let opener = *writer.head().unwrap();
        writer.add_blob(b"appended segment", None).unwrap();
        if ordinal == last {
            let predecessor = *writer.head().unwrap();
            let location = writer
                .add_snapshot_assertion(
                    SnapshotAssertion::Checkpoint(PublicCheckpoint {
                        history: [17; 32],
                        release: ordinal,
                        state,
                    }),
                    SigningKeyRef::Composite(&signer),
                    CompositeSigning::Deterministic,
                )
                .unwrap();
            assertion = Some((start, opener, predecessor, location));
        }
        writer.add_commit().unwrap();
        file = writer.into_inner();
        let lineage = placed_head_lineage(&file, start).unwrap();
        assert_eq!(lineage.ordinal.get(), ordinal);
    }
    let WholeFileRead::Opened(read) =
        read_second_only_with_file_outcome(&file, limits, &signatures, None).unwrap()
    else {
        panic!("the grown file is readable");
    };
    let ReadGraph::Second(graph) = read.graph else {
        panic!("generation two");
    };
    assert_eq!(graph.segment_durability.len(), 7);
    graph.require_current_registry().unwrap();
    assert_eq!(graph.invalid_commits, []);
    assert_eq!(
        graph.lineage_findings,
        [] as [(usize, purrdf_gts::v2::LineageFinding); 0]
    );
    let (start, opener, predecessor, location) = assertion.unwrap();
    let header = placed_header(&file, start);
    assert_eq!(header.identifier().unwrap(), opener);
    let at = usize::try_from(location.start).unwrap();
    let frame = AuthorityFrame {
        bytes: &file[at..at + usize::try_from(location.encoded).unwrap()],
        registry: header.registry_version(),
        opener,
        predecessor,
    };
    let key_id = graph.signatures[0].checks[0].key_id;
    let public = signer.verifying_key().to_bytes();
    let keys = SignatureInputs::new(
        vec![key_id],
        vec![HeldKey {
            algorithm: 2,
            key_id,
            public_key: &public,
        }],
    );
    assert_eq!(frame.verify(&keys).unwrap().unwrap().signer(), &key_id);
    let moved = AuthorityFrame {
        opener: state,
        ..frame
    };
    assert!(matches!(
        moved.verify(&keys).unwrap(),
        Err(AuthorityRejection::Signature(_))
    ));
    let first_frame = AuthorityFrame {
        predecessor: opener,
        ..frame
    };
    assert!(matches!(
        first_frame.verify(&keys).unwrap(),
        Err(AuthorityRejection::Link)
    ));
}

/// Protects P1 section 6.3a at the writer: a supplied dedicated segment with an
/// item deeper than the format admits is refused before any byte is written,
/// and the archive's own segment, which is within the bound, is admitted.
#[test]
fn a_dedicated_segment_deeper_than_the_format_admits_is_refused_before_writing() {
    use purrdf_gts::v2::{CheckedAppendError, DedicatedAppend, append_dedicated_checked};
    let (archive, offset) = publication();
    let (prefix, carrier) = archive.split_at(offset);
    let keys = SignatureInputs::default();
    let limits = ReadLimits::default();
    let mut deep = MINIMAL.to_vec();
    deep.extend(std::iter::repeat_n(0x81, 1024));
    deep.push(0);
    let refused = append_dedicated_checked(
        prefix.to_vec(),
        prefix.to_vec(),
        None,
        limits,
        &keys,
        None,
        &deep,
        |_: &mut Vec<u8>, _: &[u8]| panic!("a refused segment writes no byte"),
    );
    assert!(matches!(refused, Err(CheckedAppendError::Structural(_))));
    let write = |file: &mut Vec<u8>, bytes: &[u8]| {
        file.write_all(bytes)?;
        Ok(file.len() as u64)
    };
    assert!(matches!(
        append_dedicated_checked(
            prefix.to_vec(),
            prefix.to_vec(),
            None,
            limits,
            &keys,
            None,
            carrier,
            write,
        ),
        Ok(DedicatedAppend::Appended { .. })
    ));
}
