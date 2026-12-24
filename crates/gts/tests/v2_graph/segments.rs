// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Segment boundaries, registry handling and wire diagnostics.

use super::{
    ContentError, FileEnd, FrameField, FramingDamage, Header, Item, ItemKind, LineageFinding,
    LinkState, MalformedReason, NonZeroU64, ParityFindingKind, PayloadDamage, PayloadOutcome,
    ReadCapacity, ReadFailure, ReadGraph, ReadLimits, ResyncPast, ResyncReach, SegmentWriter,
    SignatureStatus, SignatureUnverified, UnknownFrameType, ValueName, fixture_v2, head, read,
    read_with_limits, registry, relink_frame, second,
};

#[test]
fn unreadable_openers_and_unavailable_hashes_delimit_their_own_segments() {
    use purrdf_gts::v2::forward::OpenerState;

    let malformed = include_bytes!("../fixtures/v2/P1/header-outcome-unreadable-first.bin");
    let unavailable = include_bytes!("../fixtures/v2/P1/lineage-previous-links-unavailable.bin");
    let first = Item::first(unavailable).unwrap().unwrap();
    let opener_end = first.bytes().len();
    let supported = &unavailable[opener_end..];

    let version = NonZeroU64::new(4).unwrap();
    for (opener, unavailable_hash) in [(malformed.as_slice(), false), (first.bytes(), true)] {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_blob(b"skipped blob", None).unwrap();
        let written = writer.into_inner();
        let written_opener = Item::first(&written).unwrap().unwrap();
        let mut bytes = opener.to_vec();
        if unavailable_hash {
            bytes[3] = 4;
        }
        bytes.extend_from_slice(&written[written_opener.bytes().len()..]);
        bytes.push(0);
        let second_opener = bytes.len();
        bytes.extend_from_slice(supported);
        let graph = second(&bytes);
        assert!(
            graph
                .segment_extents()
                .eq([(0, 0..second_opener), (1, second_opener..bytes.len())])
        );
        let segments: Vec<_> = graph.segments_with_extents().collect();
        if unavailable_hash {
            assert!(matches!(
                segments[0].opener,
                Some(OpenerState::LinksUnavailable { registry, hash_algorithm, .. })
                    if registry == version && hash_algorithm.get() == 9
            ));
        } else {
            assert!(matches!(
                segments[0].opener,
                Some(OpenerState::Unreadable(error))
                    if error.reason == MalformedReason::UnregisteredValue
            ));
        }
        assert!(matches!(
            segments[1].opener,
            Some(OpenerState::Readable { identifier, .. }) if Some(identifier) ==
                Header::decode(Item::first(supported).unwrap().unwrap())
                    .unwrap().identifier()
        ));

        let [segment] = graph.skipped_segments.as_slice() else {
            panic!("expected one skipped segment");
        };
        assert_eq!(
            (segment.ordinal, segment.opener.offset, segment.items),
            (0, 0, 3)
        );
        assert_eq!(graph.left_out, 2);
        assert_eq!(graph.segment_authentication[0].segment, 1);
        assert_eq!(graph.blobs.len(), 0);
        assert_eq!(graph.frame_failures.len(), 0);
        assert_eq!(graph.opaque_items.len(), 0);
        assert_eq!(graph.lineage_findings, [] as [(usize, LineageFinding); 0]);
        assert_eq!(graph.end, FileEnd::NoCommit);
        if unavailable_hash {
            assert_eq!(graph.unsupported_registries, [(0, version)]);
        } else {
            assert_eq!(graph.unsupported_registries, [] as [(usize, NonZeroU64); 0]);
        }
        let error = graph.into_complete_rdf().unwrap_err();
        assert_eq!(error.offset, 0);
        if unavailable_hash {
            assert!(matches!(error.failure, ReadFailure::UnavailableHash(code) if code.get() == 9));
        } else {
            assert!(matches!(
                error.failure,
                ReadFailure::Wire(wire) if wire.reason == MalformedReason::UnregisteredValue
            ));
        }
    }

    let graph = second(include_bytes!(
        "../fixtures/v2/P1/links-unavailable-lineage-not-compared.bin"
    ));
    assert_eq!(graph.rdf.lines().count(), 1);
    assert_eq!(graph.skipped_segments[0].ordinal, 1);
    assert_eq!(graph.lineage_findings, [] as [(usize, LineageFinding); 0]);
    assert_eq!(graph.end, FileEnd::NoCommit);

    let mut prefix = malformed.to_vec();
    prefix.push(0xff);
    let mut limits = ReadLimits::default();
    limits.second_generation.items = 2;
    let ReadGraph::Second(graph) = read_with_limits(&prefix, limits).unwrap() else {
        panic!("the unreadable opener still selects generation 2");
    };
    assert_eq!(graph.end, FileEnd::Undelimitable);
    assert!(graph.item_refusal.is_none());
    assert_eq!(graph.left_out, 0);
    assert_eq!(graph.skipped_segments[0].items, 1);
    assert_eq!(
        graph.framing_tail,
        Some(FramingDamage::Undelimitable {
            offset: malformed.len(),
            length: 1
        })
    );

    let valid = include_bytes!("../fixtures/v2/P1/header-minimal.bin");
    let mut bytes = valid.to_vec();
    let mut newer = first.bytes().to_vec();
    newer[3] = 4;
    bytes.extend_from_slice(&newer);
    assert_eq!(
        second(&bytes).lineage_findings,
        [(valid.len(), LineageFinding::Begins)]
    );
}

#[test]
fn skipped_segments_count_only_the_retained_undelimitable_regions() {
    let unavailable = include_bytes!("../fixtures/v2/P1/lineage-previous-links-unavailable.bin");
    let opener = Item::first(unavailable).unwrap().unwrap();
    let clean =
        include_bytes!("../fixtures/v2/P1/resync-isolation-links-unavailable.clean-300.bin");
    let mut prefix = opener.bytes().to_vec();
    prefix.extend([0x82, 6]);
    head::write_bytes(&mut prefix, &[0; 273]).unwrap();
    assert_eq!(prefix.len(), 289);

    let mut clean_item = [0; 11];
    clean_item[..3].copy_from_slice(&[0x82, 6, 0x48]);
    // This string is torn at the join and rejects the array that follows.
    let mut torn = [0x40; 11];
    torn[0] = 0x5f;
    for (region, items, damage) in [
        (clean_item, 3, None),
        (
            [0xff; 11],
            3,
            Some(FramingDamage::Undelimitable {
                offset: 289,
                length: 11,
            }),
        ),
        (
            torn,
            2,
            Some(FramingDamage::TornTail {
                offset: 289,
                length: 11,
            }),
        ),
    ] {
        let mut bytes = prefix.clone();
        bytes.extend(region);
        bytes.extend_from_slice(&clean[300..]);
        let graph = second(&bytes);
        assert_eq!(graph.skipped_segments[0].items, items);
        assert_eq!(graph.rdf.lines().count(), 1);
        assert_eq!(
            graph.resynchronizations.len(),
            usize::from(damage.is_some())
        );
        if let Some(resumed) = graph.resynchronizations.first() {
            assert_eq!(resumed.offset, 300);
            assert_eq!(resumed.damage, damage);
        }
    }
}

#[test]
fn newer_registry_reports_opaque_items_and_checks_unknown_signature_algorithms() {
    let opener = include_bytes!("../fixtures/v2/P1/header-registry-newer.bin");
    let version = NonZeroU64::new(4).unwrap();
    let opener = &registry::future_segment(opener);
    let graph = second(opener);
    assert_eq!(graph.unsupported_registries, [(0, version)]);
    assert!(matches!(
        graph.into_complete_rdf().unwrap_err().failure,
        ReadFailure::Registry(4)
    ));

    let signed = include_bytes!("../fixtures/v2/P2/registry__signature__unknown.bin");
    let signed = registry::future_segment(signed);
    let mut bytes = opener.clone();
    bytes.extend_from_slice(&[0x81, 7]);
    bytes.extend_from_slice(&signed[opener.len()..]);
    let graph = second(&bytes);
    assert_eq!(graph.unsupported_registries, [(0, version)]);
    let [opaque] = graph.opaque_items.as_slice() else {
        panic!("expected one opaque item");
    };
    assert_eq!(opaque.offset, opener.len());
    assert!(matches!(
        opaque.failure,
        ReadFailure::Item(ItemKind::Unknown(7))
    ));
    assert_eq!(graph.blobs.len(), 1);
    assert_eq!(graph.end, FileEnd::AtValidCommit);
    assert_eq!(
        graph.signatures[0].checks[0].status,
        SignatureStatus::Unverified(SignatureUnverified::UnknownAlgorithm)
    );
    let mut record = Vec::new();
    graph.signatures[0].checks[0]
        .write_read_result(&mut record)
        .unwrap();
    // Preserve the unknown algorithm code and the unverified reason independently.
    assert_eq!(&record[..7], &[0x87, 3, 0x82, 2, 0x18, 53, 3]);
    assert!(graph.into_complete_rdf().is_err());

    bytes[opener.len() + 1] = 0;
    let graph = second(&bytes);
    assert!(matches!(
        graph.opaque_items[0].failure,
        ReadFailure::Classification(MalformedReason::UnregisteredValue)
    ));
    assert_eq!(graph.end, FileEnd::AtValidCommit);
}

#[test]
fn unknown_critical_frame_stops_only_its_segment_and_keeps_payload_checks() {
    let blob_file = include_bytes!("../fixtures/v2/P2/registry__signature__unknown.bin");
    let opener = Item::first(blob_file).unwrap().unwrap();
    let blob = Item::first(&blob_file[opener.bytes().len()..])
        .unwrap()
        .unwrap();
    let envelope = blob.frame().unwrap().unwrap();
    let digest = blob.bytes().len() - envelope.field(FrameField::Signatures).len() - 32;
    let mut next = SegmentWriter::new(Vec::new()).unwrap();
    let after_reset = ValueName::of(b"next segment");
    next.add_blob(b"next segment", None).unwrap();
    next.add_commit().unwrap();
    let next = next.into_inner();

    for (source, expected) in [
        (
            include_bytes!("../fixtures/v2/P1/frame-unknown-noncritical.bin").as_slice(),
            UnknownFrameType::Noncritical(99),
        ),
        (
            include_bytes!("../fixtures/v2/P1/frame-unknown-critical.bin").as_slice(),
            UnknownFrameType::Critical(99),
        ),
    ] {
        assert!(second(source).frame_failures.iter().any(|f| matches!(f.failure,ReadFailure::Wire(e) if e.reason==MalformedReason::UnregisteredValue)));
        let source = registry::future_segment(source);
        let fixture = second(&source);
        let [frame] = fixture.frame_failures.as_slice() else {
            panic!("expected one unsupported frame type");
        };
        assert!(matches!(frame.failure, ReadFailure::UnknownFrame(kind) if kind == expected));
        assert_eq!(fixture.frame_wire_findings[0].unknown_type, Some(expected));

        let unknown = Item::first(&source[frame.offset..]).unwrap().unwrap();
        let unknown_envelope = unknown.frame().unwrap().unwrap();
        let predecessor = unknown_envelope.field(FrameField::Identifier)[2..]
            .try_into()
            .unwrap();
        let blob_offset = frame.offset + unknown.bytes().len();
        let mut bytes = source[..blob_offset].to_vec();
        bytes.extend_from_slice(blob.bytes());
        relink_frame(&mut bytes[blob_offset..], predecessor);
        bytes.extend_from_slice(&next);
        let graph = second(&bytes);
        assert_eq!(graph.blobs.last().unwrap().name, after_reset);
        assert_eq!(graph.end, FileEnd::AtValidCommit);
        if matches!(expected, UnknownFrameType::Noncritical(_)) {
            assert_eq!(graph.stopped_frames, [] as [usize; 0]);
            assert_eq!(graph.blobs.len(), 2);
            continue;
        }
        assert_eq!(graph.stopped_frames, [blob_offset]);
        assert_eq!(graph.blobs.len(), 1);
        drop(graph);

        let payload_end = blob_offset + digest - 2;
        bytes[payload_end - 1] ^= 1;
        let graph = second(&bytes);
        assert_eq!(graph.stopped_frames, [blob_offset]);
        assert!(graph.frame_failures.iter().any(|failure| {
            failure.offset == blob_offset
                && matches!(
                    failure.failure,
                    ReadFailure::PayloadDamage(PayloadDamage::PayloadDigest)
                )
        }));
        assert_eq!(graph.blobs.len(), 1);
        assert_eq!(graph.blobs[0].name, after_reset);
    }
}

#[test]
fn a_future_critical_type_stops_the_fold_without_counting_as_unopened() {
    use purrdf_gts::v2::forward::{
        Event, FrameFold, FrameFoldChange, OpaqueReason, PointChange, ResultCursor, Stream,
    };
    use purrdf_gts::v2::{FrameType, Visibility};

    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"opaque contents", None).unwrap();
    writer
        .add_blob(b"after unknown critical frame", None)
        .unwrap();
    let mut bytes = writer.into_inner();
    bytes[3] = 4;
    let opener = Item::first(&bytes).unwrap().unwrap();
    let header = Header::decode(opener).unwrap().identifier().unwrap();
    let start = opener.bytes().len();
    let following = start + Item::first(&bytes[start..]).unwrap().unwrap().bytes().len();
    assert_eq!(&bytes[start..start + 3], &[0x8b, 2, FrameType::Blob as u8]);
    // Type 27 is the first code no registry assigns; it needs a two-byte head.
    bytes.splice(start + 2..start + 3, [0x18, 27]);
    bytes[start + 4] = 0xf5;
    let following = following + 1;
    let previous = relink_frame(&mut bytes[start..], &header);
    relink_frame(&mut bytes[following..], &previous);

    let visibility = Visibility::Complete {
        unauthenticated_suppress: 0,
    };
    let graph = second(&bytes);
    assert_eq!(
        graph.unsupported_registries,
        [(0, NonZeroU64::new(4).unwrap())]
    );
    assert!(
        graph
            .frame_failures
            .iter()
            .any(|error| error.offset == start
                && matches!(
                    error.failure,
                    ReadFailure::UnknownFrame(UnknownFrameType::Critical(27))
                ))
    );
    assert_eq!(graph.stopped_frames, [following]);
    assert_eq!(graph.visibility, visibility);
    assert_eq!(graph.frame_wire.len(), 2);
    assert!(
        graph
            .frame_wire
            .iter()
            .all(|frame| frame.link == LinkState::Linked
                && frame.payload == PayloadOutcome::Verified)
    );

    let mut stream = Stream::new(ReadCapacity::default());
    let mut folds = Vec::new();
    stream
        .feed(&bytes, |event| {
            if let Event::Fold(frame) = event {
                folds.push((frame.position, frame.state));
            }
        })
        .unwrap();
    let mut cursor = ResultCursor::default();
    let point = stream
        .result_delta(true, &mut cursor, |change| {
            if let FrameFoldChange::Set(frame) = change {
                folds.push((frame.position, frame.state));
            }
        })
        .unwrap();
    assert_eq!(
        folds,
        [
            (1, FrameFold::Opaque(OpaqueReason::UnsupportedCritical)),
            (2, FrameFold::Opaque(OpaqueReason::Stopped)),
        ]
    );
    assert!(
        point
            .iter()
            .any(|change| change == PointChange::Visibility(visibility))
    );
}

#[test]
fn invalid_flags_do_not_stop_the_fold_and_stopped_indexes_are_checked() {
    let malformed =
        include_bytes!("../fixtures/v2/P1/frame-unknown-transparent-not-bool.critical-true.bin");
    let malformed = &registry::future_segment(malformed);
    let opener = Item::first(malformed).unwrap().unwrap();
    let frame = Item::first(&malformed[opener.bytes().len()..])
        .unwrap()
        .unwrap();
    let malformed_end = opener.bytes().len() + frame.bytes().len();
    let mut bytes = malformed[..malformed_end].to_vec();
    let predecessor = frame
        .frame()
        .unwrap()
        .unwrap()
        .field(FrameField::Identifier)[2..]
        .try_into()
        .unwrap();
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"still folded", None).unwrap();
    let written = writer.into_inner();
    let written_opener = Item::first(&written).unwrap().unwrap();
    bytes.extend_from_slice(&written[written_opener.bytes().len()..]);
    relink_frame(&mut bytes[malformed_end..], predecessor);
    let graph = second(&bytes);
    assert_eq!(graph.stopped_frames, [] as [usize; 0]);
    assert_eq!(graph.blobs.len(), 1);
    assert!(matches!(
        graph.frame_failures.as_slice(),
        [error] if matches!(error.failure, ReadFailure::Wire(wire) if wire.reason == MalformedReason::WrongType)
    ));

    for (bytes, type_runs_match) in [
        (
            include_bytes!("../fixtures/v2/P5/index-after-stop.exact.bin").as_slice(),
            true,
        ),
        (
            include_bytes!("../fixtures/v2/P5/index-after-stop.wrong-type-runs.bin").as_slice(),
            false,
        ),
    ] {
        let future = registry::future_segment(bytes);
        let graph = second(&future);
        let [index] = graph.index_checks.as_slice() else {
            panic!("expected the stopped segment's index check");
        };
        assert!(graph.stopped_frames.contains(&index.offset));
        let prefix = index.prefix.as_ref().unwrap();
        assert!(prefix.head_matches);
        assert!(prefix.root_matches);
        assert_eq!(prefix.type_runs_match, type_runs_match);
    }
}

#[test]
fn a_stopped_newer_parity_geometry_is_opaque_without_a_geometry_finding() {
    let future = registry::future_segment(include_bytes!(
        "../fixtures/v2/P1/parity-later-version-after-stop.bin"
    ));
    let graph = second(&future);
    assert_eq!(graph.stopped_frames, [289]);
    assert!(!graph.parity_findings.iter().any(|finding| {
        matches!(
            finding.kind,
            ParityFindingKind::UnknownGeometry(_) | ParityFindingKind::Damaged
        )
    }));
}

#[test]
fn newer_enumerations_in_critical_blob_content_stop_the_current_segment() {
    use fixture_v2::{FrameRecordFinding, FrameType};

    let original = include_bytes!("../fixtures/v2/P4/external-ok.bin");
    let original_header = Item::first(original).unwrap().unwrap();
    let external = Item::first(&original[original_header.bytes().len()..])
        .unwrap()
        .unwrap();
    let content = external
        .frame()
        .unwrap()
        .unwrap()
        .field(FrameField::Content);
    let algorithm = content.as_ptr().addr() - external.bytes().as_ptr().addr() + 2;
    assert_eq!(external.bytes()[algorithm], 1);

    let newer = include_bytes!("../fixtures/v2/P1/header-registry-newer.bin");
    let newer = &registry::future_segment(newer);
    let header = Header::decode(Item::first(newer).unwrap().unwrap()).unwrap();
    let predecessor = header.identifier().unwrap();
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"still folded", None).unwrap();
    let written = writer.into_inner();
    let written_opener = Item::first(&written).unwrap().unwrap();
    let blob = &written[written_opener.bytes().len()..];
    let blob_offset = newer.len() + external.bytes().len();
    for code in 0..=2 {
        let mut bytes = newer.clone();
        bytes.extend_from_slice(external.bytes());
        let frame = &mut bytes[newer.len()..];
        frame[algorithm] = code;
        let identifier = relink_frame(frame, &predecessor);
        bytes.extend_from_slice(blob);
        relink_frame(&mut bytes[blob_offset..], &identifier);
        let graph = second(&bytes);
        let operation = graph
            .frame_wire
            .iter()
            .find(|frame| frame.offset == newer.len())
            .unwrap();
        let expected = match code {
            0 => Some(FrameRecordFinding::Malformed(
                MalformedReason::UnregisteredValue,
            )),
            2 => Some(FrameRecordFinding::UnknownType(UnknownFrameType::Critical(
                FrameType::External as u64,
            ))),
            _ => None,
        };
        assert!(
            graph
                .frame_content_findings(operation.segment, operation.position)
                .unwrap()
                .eq(expected),
            "enumeration {code}"
        );
        if code == 0 {
            assert!(graph.external_blobs.is_empty());
            assert_eq!(graph.blobs.len(), 1);
            let error = graph.into_complete_rdf().unwrap_err();
            assert!(matches!(
                error.failure,
                ReadFailure::Wire(wire) if wire.reason == MalformedReason::UnregisteredValue
            ));
        } else if code == 1 {
            assert_eq!(graph.external_blobs.len(), 1);
            assert_eq!(graph.blobs.len(), 1);
            assert!(matches!(
                graph.into_complete_rdf().unwrap_err().failure,
                ReadFailure::Registry(4)
            ));
        } else {
            assert_eq!(graph.external_blobs.len(), 0);
            assert_eq!(graph.blobs.len(), 0);
            assert_eq!(graph.stopped_frames, [blob_offset]);
            assert!(matches!(
                graph.into_complete_rdf().unwrap_err().failure,
                ReadFailure::Content(ContentError::UnknownEnumeration { code: 2, .. })
            ));
        }
    }

    let original = include_bytes!("../fixtures/v2/P2/registry__unknown__member_kind.bin");
    let original_header = Item::first(original).unwrap().unwrap();
    let pack = Item::first(&original[original_header.bytes().len()..])
        .unwrap()
        .unwrap();
    let graph = second(original);
    assert_eq!(graph.end, FileEnd::AtValidCommit);
    assert!(graph.blobs.is_empty());
    let error = graph.into_complete_rdf().unwrap_err();
    assert!(matches!(
        error.failure,
        ReadFailure::Wire(wire) if wire.reason == MalformedReason::UnregisteredValue
    ));
    let mut bytes = newer.clone();
    bytes.extend_from_slice(pack.bytes());
    relink_frame(&mut bytes[newer.len()..], &predecessor);
    assert!(matches!(
        second(&bytes).into_complete_rdf().unwrap_err().failure,
        ReadFailure::Content(ContentError::UnknownEnumeration { code: 5, .. })
    ));
}

#[test]
fn durability_counts_the_last_commit_and_the_following_ordinary_frames() {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_commit().unwrap();
    writer.add_blob(b"covered", None).unwrap();
    writer.add_commit().unwrap();
    writer.add_blob(b"tail", None).unwrap();
    writer.add_blob(b"second", None).unwrap();
    let mut bytes = writer.into_inner();
    let mut uncommitted = SegmentWriter::new(Vec::new()).unwrap();
    uncommitted.add_blob(b"first", None).unwrap();
    bytes.extend_from_slice(&uncommitted.into_inner());

    let graph = second(&bytes);
    let [committed, uncommitted] = graph.segment_durability.as_slice() else {
        panic!("expected durability for two segments");
    };
    assert_eq!((committed.segment, committed.committed_frames), (0, 3));
    let tail = committed.uncommitted_tail.unwrap();
    assert_eq!((tail.position, tail.count), (4, 2));
    assert_eq!((uncommitted.segment, uncommitted.committed_frames), (1, 0));
    let tail = uncommitted.uncommitted_tail.unwrap();
    assert_eq!((tail.position, tail.count), (1, 1));
    assert_eq!(graph.blobs.len(), 4);
}

#[test]
fn passive_resync_diagnostics_follow_the_opener_placement() {
    use fixture_v2::{ResyncDiagnostic, inspect_resync_diagnostics};

    let bytes = include_bytes!("../fixtures/v2/P1/append-check-filler.bin");
    let opener = Item::first(&bytes[500..]).unwrap().unwrap();
    for displacement in [0, 31] {
        let mut marks = Vec::new();
        inspect_resync_diagnostics(opener, 500 + displacement, |mark| marks.push(mark)).unwrap();
        assert_eq!(
            marks,
            [
                ResyncDiagnostic::Filler {
                    offset: 398 + displacement,
                    length: 102
                },
                ResyncDiagnostic::ObservedDefect {
                    offset: 114 + displacement,
                    length: 284,
                    finding: 9,
                    reason: None,
                    count: 1,
                },
            ]
        );
    }
    inspect_resync_diagnostics(opener, 499, |_| panic!("a backward move applies no mark")).unwrap();
    let header = Item::first(bytes).unwrap().unwrap();
    assert!(inspect_resync_diagnostics(header, 0, |_| panic!("not a resync item")).is_err());
}

#[test]
fn observed_defect_advice_does_not_judge_content_or_own_the_scope() {
    let first = second(include_bytes!(
        "../fixtures/v2/P1/marks-observed-judged-by-nothing.count-1.bin"
    ));
    let second_count = second(include_bytes!(
        "../fixtures/v2/P1/marks-observed-judged-by-nothing.count-7.bin"
    ));
    let unscoped = second(include_bytes!(
        "../fixtures/v2/P1/marks-observed-on-scope.bin"
    ));

    for (read, ignored) in [(&first, 0), (&second_count, 0), (&unscoped, 1)] {
        let [opener] = read.resync_openers.as_slice() else {
            panic!("diagnostic advice does not reject the opener");
        };
        assert_eq!(opener.marks_ignored, ignored);
        assert_eq!(read.left_out, 0);
        assert_eq!(read.rdf.lines().count(), 1);
    }
    assert!(first.rdf.lines().eq(second_count.rdf.lines()));
    assert_eq!(first.frame_wire, second_count.frame_wire);
    assert_eq!(first.segment_durability, second_count.segment_durability);
}

// Attach a single hostile mark to a fresh resync and rebind the supplied
// ordinary frames to its computed header identifier.
fn hostile(source: &[u8], declared: u64, target: &[u8]) -> Vec<u8> {
    let marker = purrdf_hash::blake3::derive_key("gts2 header", &[0x81, 5]);
    let mut bytes = vec![0x8b, 5, 2];
    head::write_bytes(&mut bytes, &marker[..16]).unwrap();
    bytes.extend([3, 1, 0x81, 1, 0x81, 1]);
    head::write_head(&mut bytes, 0, declared).unwrap();
    bytes.extend([0x81, 1, 0x81, 0x84, 1]);
    bytes.extend_from_slice(target);
    bytes.extend([1, 0x80]);
    let mut hash = purrdf_hash::blake3::Hasher::new_derive_key("gts2 header");
    hash.update(&[0x8a]);
    hash.update(&bytes[1..]);
    let mut previous = *hash.finalize().as_bytes();
    head::write_bytes(&mut bytes, &previous).unwrap();
    if let Some(opener) = Item::first(source).unwrap() {
        let mut rest = &source[opener.bytes().len()..];
        while let Some(item) = Item::first(rest).unwrap() {
            let start = bytes.len();
            bytes.extend_from_slice(item.bytes());
            previous = relink_frame(&mut bytes[start..], &previous);
            rest = &rest[item.bytes().len()..];
        }
    }
    bytes
}

#[test]
fn a_displaced_hostile_scope_limits_the_walk_only_outside_the_guarantee() {
    use super::{ContentLabellingRefusal, Refusal};
    let mut limits = ReadLimits::default();
    limits.labelling = Some(fixture_v2::ReadLabellingLimits::default());
    let marks = fixture_v2::MarkLimits {
        labelling_units: 0,
        ..fixture_v2::MarkLimits::default()
    };
    for (source, refused) in [
        (
            include_bytes!("../fixtures/v2/P3/labelling-held-fold.bin").as_slice(),
            true,
        ),
        (
            include_bytes!("../fixtures/v2/P3/lowering-shared-nested-term.bin").as_slice(),
            false,
        ),
    ] {
        let bytes = hostile(source, 10, &[0x81, 1]);
        let ReadGraph::Second(graph) = fixture_v2::read_with_limits_and_signature_inputs(
            &bytes,
            limits,
            &fixture_v2::SignatureInputs::default().with_marks(&marks),
        )
        .unwrap() else {
            panic!("generation two")
        };
        let labels = graph.read_labelling().unwrap();
        assert_eq!(
            matches!(
                labels.segments[0].content_digest,
                Err(ContentLabellingRefusal::Engine(Refusal::Limit { .. }))
            ),
            refused
        );
        assert_eq!(
            matches!(
                labels.file,
                Err(ContentLabellingRefusal::Engine(Refusal::Limit { .. }))
            ),
            refused
        );
        if !refused {
            assert!(matches!(labels.file, Ok(Some(_))));
        }
    }
}

#[test]
fn a_hostile_byte_target_covering_only_a_header_limits_only_the_file_fold() {
    use super::{ContentLabellingRefusal, LoweringRefusal};
    let mut file = registry::linked_segment(
        include_bytes!("../fixtures/v2/P3/lowering-shared-nested-term.bin"),
        3,
    );
    let mark = hostile(&[], file.len() as u64, &[0x83, 2, 0, 1]);
    file.extend_from_slice(&mark);
    let mut limits = ReadLimits::default();
    limits.labelling = Some(fixture_v2::ReadLabellingLimits::default());
    for weight in [269, 270] {
        let marks = fixture_v2::MarkLimits {
            labelled_bytes: weight,
            ..fixture_v2::MarkLimits::default()
        };
        let ReadGraph::Second(graph) = fixture_v2::read_with_limits_and_signature_inputs(
            &file,
            limits,
            &fixture_v2::SignatureInputs::default().with_marks(&marks),
        )
        .unwrap() else {
            panic!("generation two")
        };
        assert_eq!(graph.left_out, 0);
        let labels = graph.read_labelling().unwrap();
        assert!(matches!(labels.segments[0].content_digest, Ok(Some(_))));
        assert!(labels.segments[1].content_digest.is_ok());
        if weight == 269 {
            assert!(matches!(
                labels.file,
                Err(ContentLabellingRefusal::Lowering(
                    LoweringRefusal::InputWeight {
                        weight: 270,
                        capacity: 269,
                    }
                ))
            ));
        } else {
            assert!(matches!(labels.file, Ok(Some(_))));
        }
    }
}

#[test]
fn marked_payloads_still_spend_the_total_and_only_scope_limits_reset() {
    use fixture_v2::forward::{Event, FrameFold, OpaqueReason, Stream};
    let blob = |data: &[u8]| {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_blob(data, None).unwrap();
        writer.into_inner()
    };
    let mut file = hostile(&blob(b"one"), 0, &[0x81, 1]);
    file.extend_from_slice(&blob(b"two"));
    let mut marks = fixture_v2::MarkLimits::default();
    marks.payload.decoded_bytes_per_read = 2;
    let mut limits = ReadLimits::default();
    let opaque = FrameFold::Opaque(OpaqueReason::ExceedsCapacity);
    for (total, last) in [(5, opaque), (6, FrameFold::Folded)] {
        limits.second_generation.payload.decoded_bytes_per_read = total;
        let ReadGraph::Second(graph) = fixture_v2::read_with_limits_and_signature_inputs(
            &file,
            limits,
            &fixture_v2::SignatureInputs::default().with_marks(&marks),
        )
        .unwrap() else {
            panic!("generation two")
        };
        assert_eq!(
            graph.frame_wire.iter().map(|f| f.fold).collect::<Vec<_>>(),
            [opaque, last]
        );
        let mut stream = Stream::new(limits.second_generation);
        assert!(stream.honour_marks(marks));
        let mut states = Vec::new();
        stream
            .feed(&file, |e| {
                if let Event::Fold(frame) = e {
                    states.push(frame.state);
                }
            })
            .unwrap();
        assert!(!stream.honour_marks(fixture_v2::MarkLimits::default()));
        assert_eq!(states, [opaque, last]);
    }
}

#[test]
fn walked_resync_past_uses_its_own_decoded_byte_count() {
    let bytes = include_bytes!("../fixtures/v2/P1/resync-past-not-checked-count.bin");
    let offset = 209;
    for (limit, past) in [(208, ResyncPast::NotChecked), (209, ResyncPast::Matches)] {
        let mut capacity = ReadCapacity::default();
        capacity.payload.decoded_bytes_per_read = limit;
        let ReadGraph::Second(graph) = read(bytes, capacity).unwrap() else {
            panic!("expected a generation 2 graph");
        };
        let [opener] = graph.resync_openers.as_slice() else {
            panic!("expected one resync opener");
        };
        assert_eq!(
            (opener.segment, opener.offset, opener.declared_offset),
            (1, offset, offset as u64)
        );
        assert_eq!(opener.reach, ResyncReach::Walked);
        assert_eq!(opener.past, past);
        assert_eq!(graph.left_out, 0);
        assert_eq!(graph.rdf.lines().count(), 1);
    }

    let mut extended = bytes.to_vec();
    // Copy the opener, replacing its two-byte offset and retaining the digest
    // of the original prefix. Walking accepts the computed opener identifier.
    extended.extend_from_slice(&bytes[offset..235]);
    head::write_head(&mut extended, head::UNSIGNED, bytes.len() as u64).unwrap();
    extended.extend_from_slice(&bytes[237..308]);
    let mut capacity = ReadCapacity::default();
    capacity.payload.decoded_bytes_per_read = bytes.len() as u64;
    let ReadGraph::Second(graph) = read(&extended, capacity).unwrap() else {
        panic!("expected a generation 2 graph");
    };
    assert!(
        graph
            .resync_openers
            .iter()
            .map(|opener| opener.past)
            .eq([ResyncPast::Matches, ResyncPast::Differs,])
    );

    let mut empty_past = bytes.to_vec();
    empty_past.extend_from_slice(&bytes[offset..235]);
    head::write_head(&mut empty_past, head::UNSIGNED, 0).unwrap();
    empty_past.extend_from_slice(&bytes[237..308]);
    for (limit, expected) in [
        (208, [ResyncPast::NotChecked, ResyncPast::NotChecked]),
        (209, [ResyncPast::Matches, ResyncPast::Differs]),
    ] {
        capacity.payload.decoded_bytes_per_read = limit;
        let ReadGraph::Second(graph) = read(&empty_past, capacity).unwrap() else {
            panic!("expected a generation 2 graph");
        };
        assert!(
            graph
                .resync_openers
                .iter()
                .map(|opener| opener.past)
                .eq(expected)
        );
    }

    let displaced = second(&bytes[offset..]);
    let opener = &displaced.resync_openers[0];
    assert_eq!((opener.offset, opener.declared_offset), (0, offset as u64));
    assert_eq!(opener.past, ResyncPast::NotChecked);
    assert_eq!(displaced.rdf.lines().count(), 1);
}

#[test]
fn frame_read_record_encodes_the_minimal_commit() {
    use purrdf_gts::v2::FrameRecordParts;
    use purrdf_gts::v2::forward::{Event, Stream};

    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_commit().unwrap();
    let bytes = writer.into_inner();
    let graph = second(&bytes);
    let [frame] = graph.frame_wire.as_slice() else {
        panic!("the minimal segment contains one frame");
    };
    assert_eq!(graph.end, FileEnd::AtValidCommit);
    let mut record = Vec::new();
    frame
        .write_read_result(
            FrameRecordParts {
                signatures: &[],
                rebuilds: &[],
                findings: &[],
            },
            &mut record,
        )
        .unwrap();
    let expected = purrdf_hash::hex::decode("8b010b187282020e01810181018081028080").unwrap();
    assert_eq!(record, expected);

    let mut stream = Stream::new(ReadCapacity::default());
    let mut record = Vec::new();
    stream
        .feed(&bytes, |event| {
            if let Event::Fold(frame) = event {
                frame.write_read_result(None, &[], &mut record).unwrap();
            }
        })
        .unwrap();
    assert_eq!(record, expected);
}
