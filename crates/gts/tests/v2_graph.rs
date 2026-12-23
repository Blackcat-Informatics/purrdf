// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Generation dispatch and the GTS v2 RDF graph entry points.

use core::num::NonZeroU64;

use purrdf_core::canonical_labelling::{
    LabellingCapacity, Limit, LoweringRefusal, Quantity, Refusal, ViewError,
};
use purrdf_gts::reader::GtsReadResource;
use purrdf_gts::v2::{
    ContentError, ContentLabellingRefusal, DetectionCapacity, DistributionCheck, FileEnd,
    FrameField, FramingDamage, Header, IndexStorageItem, IndexStorageProblem, Item, ItemKind, Line,
    Lineage, LineageFinding, LinkState, MalformedReason, ParityFindingKind, ParityRepairFailure,
    PayloadDamage, PayloadOutcome, PayloadRefusal, PayloadUnchecked, ProfileCheck, RdfFold,
    RdfGraph, ReadCapacity, ReadFailure, ReadGraph, ReadLimits, RebuildState, ResyncPast,
    ResyncReach, SegmentWriteError, SegmentWriter, SignatureStatus, SignatureUnverified, Term,
    UnknownFrameType, ValueName, read, read_with_limits, write_header, write_indexed_rdf_segment,
};
use purrdf_lex::cbor::{DecodeErrorKind, StructuralError, head};

use purrdf_gts::v2 as fixture_v2;
#[path = "v2_graph/canonical.rs"]
mod canonical;
#[path = "support/log_records.rs"]
mod log_records;
#[path = "support/registry.rs"]
mod registry;
#[path = "v2_graph/segments.rs"]
mod segments;
use log_records::log_records;

const REGISTRY: NonZeroU64 = NonZeroU64::MIN.saturating_add(2);

fn second(bytes: &[u8]) -> RdfGraph<'_> {
    second_at_capacity(bytes, ReadCapacity::default())
}

fn second_at_capacity(bytes: &[u8], capacity: ReadCapacity) -> RdfGraph<'_> {
    let ReadGraph::Second(graph) = read(bytes, capacity).unwrap() else {
        panic!("the fixture opens a generation 2 file");
    };
    graph
}

fn relink_frame(bytes: &mut [u8], predecessor: &[u8; 32]) -> [u8; 32] {
    let item = Item::first(bytes).unwrap().unwrap();
    let frame = item.frame().unwrap().unwrap();
    let identifier = frame
        .check_link(predecessor, None, REGISTRY)
        .computed_identifier
        .unwrap();
    let end = item.bytes().len() - frame.field(FrameField::Signatures).len();
    bytes[end - identifier.len()..end].copy_from_slice(&identifier);
    identifier
}

#[test]
fn long_form_envelope_stays_opaque_and_preserves_the_opener_link() {
    let fixture = include_bytes!("fixtures/v2/P1/frame-test-array-long-form.bin");
    let opener = Item::first(fixture).unwrap().unwrap();
    let identifier = Header::decode(opener).unwrap().identifier().unwrap();
    let graph = second(fixture);
    let [opaque] = graph.opaque_items.as_slice() else {
        panic!("the long-form envelope is the only opaque item");
    };
    assert_eq!(opaque.offset, opener.bytes().len());
    assert!(matches!(
        opaque.failure,
        ReadFailure::Classification(MalformedReason::NotDeterministic)
    ));
    assert!(graph.frame_failures.is_empty());
    assert!(graph.segment_durability[0].uncommitted_tail.is_none());

    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"after opaque item", None).unwrap();
    let written = writer.into_inner();
    let written_opener = Item::first(&written).unwrap().unwrap();
    let mut frame = written[written_opener.bytes().len()..].to_vec();
    relink_frame(&mut frame, &identifier);
    let mut extended = fixture.to_vec();
    extended.extend_from_slice(&frame);
    let graph = second(&extended);
    assert!(graph.frame_failures.is_empty());
    assert_eq!(graph.blobs.len(), 1);
}

#[test]
fn implemented_profiles_are_checked_and_unknown_profiles_remain_unchecked() {
    let dist = include_bytes!("fixtures/v2/P7/profile__not-checked.profile-dist.bin");
    let unknown = include_bytes!("fixtures/v2/P7/profile__not-checked.profile-99.bin");
    let plain = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    let bytes = [dist.as_slice(), &plain, unknown.as_slice()].concat();
    let graph = second(&bytes);
    let [unchecked] = graph.unchecked_profiles.as_slice() else {
        panic!("only the unknown profile remains unchecked");
    };
    assert_eq!(
        (unchecked.segment, unchecked.offset, unchecked.profile.get()),
        (2, dist.len() + plain.len(), 99),
    );
    let not_alone = graph
        .profile_violations
        .iter()
        .find(|finding| {
            finding.segment == 0
                && finding.check == ProfileCheck::Distribution(DistributionCheck::NotAlone)
        })
        .unwrap_or_else(|| {
            panic!(
                "the distribution segment reports the other file segments: {:?}",
                graph.profile_violations
            )
        });
    assert_eq!(not_alone.count, Some(3));
    assert_eq!(graph.unsupported_registries, [] as [(usize, NonZeroU64); 0]);
    assert!(graph.rdf.lines().count() > 0);
    assert!(matches!(
        graph.into_complete_rdf().unwrap_err().failure,
        ReadFailure::Registry(_)
    ));
}

#[test]
fn stream_profile_live_writer_places_cadence_commit_after_due_parity() {
    use purrdf_gts::v2::{FrameType, Profile};

    let mut writer = SegmentWriter::new_live(Vec::new()).unwrap();
    writer.add_blob(b"committed by the caller", None).unwrap();
    writer.add_commit().unwrap();
    for _ in 0..199 {
        writer.add_blob(b"cadence frame", None).unwrap();
    }
    // This item crosses a full span and reaches the 200-frame commit cadence.
    let crossing = writer.add_blob(&vec![7; 4 * 1024 * 1024], None).unwrap();
    writer.add_blob(b"the next interval", None).unwrap();
    let bytes = writer.into_inner();
    let header = Header::decode(Item::first(&bytes).unwrap().unwrap()).unwrap();
    assert_eq!(header.profile().unwrap().get(), Profile::Stream as u64);
    assert_eq!(header.registry_version().get(), 3);

    let graph = second(&bytes);
    assert_eq!(graph.invalid_commits, []);
    assert_eq!(graph.unchecked_profiles, []);
    assert_eq!(graph.profile_violations, []);
    let frames = &graph.frame_wire;
    let kind = |index: usize| frames[index].frame_type.unwrap();
    assert_eq!(kind(1), FrameType::Commit as u64);
    assert_eq!(kind(202), FrameType::Parity as u64);
    assert_eq!(kind(203), FrameType::Commit as u64);
    assert_eq!(kind(204), FrameType::Blob as u64);
    assert!(frames[201].length > 4 * 1024 * 1024);
    assert!(graph.blobs.iter().any(|blob| blob.name.digest == crossing));
    assert!(
        graph
            .parity_findings
            .iter()
            .all(|finding| matches!(finding.kind, ParityFindingKind::UnprotectedTail(_)))
    );
    assert_eq!(
        graph.segment_durability[0].uncommitted_tail.unwrap().count,
        1
    );
}

#[test]
fn stream_profile_retracts_the_overlong_projection_when_a_commit_heals() {
    use purrdf_gts::v2::forward::{Event, PointChange, ResultCursor, Stream};
    use purrdf_gts::v2::{FrameType, ProfileCheck, StreamCheck};

    let mut writer = SegmentWriter::new_live(Vec::new()).unwrap();
    for _ in 0..200 {
        writer.add_blob(b"live", None).unwrap();
    }
    writer.add_blob(b"witness", None).unwrap();
    let mut bytes = writer.into_inner();
    let commit = second(&bytes).frame_wire[200];
    assert_eq!(commit.frame_type, Some(FrameType::Commit as u64));
    let cut = commit.offset + commit.length;
    let item = Item::first(&bytes[commit.offset..cut]).unwrap().unwrap();
    let signature_bytes = item
        .frame()
        .unwrap()
        .unwrap()
        .field(FrameField::Signatures)
        .len();
    bytes[cut - signature_bytes - 32..cut - signature_bytes].fill(0);
    assert_eq!(second(&bytes[..commit.offset]).profile_violations, []);
    let graph = second(&bytes[..cut]);
    let [expected] = graph.profile_violations.as_slice() else {
        panic!("the unhealed commit must be counted in the interval");
    };
    assert_eq!(
        expected.check,
        ProfileCheck::Stream(StreamCheck::CommitInterval)
    );
    assert_eq!(expected.position, Some(201));
    assert_eq!(expected.count, Some(201));

    for (end, overlong) in [(commit.offset, false), (cut, true)] {
        let prefix = &bytes[..end];
        let signatures = fixture_v2::SignatureInputs::default();
        let result =
            fixture_v2::read_with_file_outcome(prefix, ReadLimits::default(), &signatures, None)
                .unwrap();
        let mut whole = Vec::new();
        result
            .write_read_result(&mut whole, |_| panic!("expected a generation 2 report"))
            .unwrap();
        assert_stream_profile_wire(&whole, 1, overlong);
        assert_stream_profile_wire(&stream_profile_prefix_report(prefix), 2, overlong);
    }

    let mut stream = Stream::new(ReadCapacity::default());
    let mut cursor = ResultCursor::default();
    let no_settled_finding = |event: Event<'_>| assert!(!matches!(event, Event::Profile(_)));
    stream.feed(&bytes[..cut], no_settled_finding).unwrap();
    let initial = stream.result_delta(true, &mut cursor, |_| {}).unwrap();
    assert!(initial.iter().any(|change| change
        == PointChange::Profile {
            finding: *expected,
            present: true,
        }));
    stream.feed(&bytes[cut..], no_settled_finding).unwrap();
    let extended = stream.result_delta(true, &mut cursor, |_| {}).unwrap();
    assert!(extended.iter().any(|change| change
        == PointChange::Profile {
            finding: *expected,
            present: false,
        }));
    assert_eq!(second(&bytes).profile_violations, []);

    let mut failed = Stream::new(ReadCapacity::default());
    let mut cursor = ResultCursor::default();
    failed.feed(&bytes[..cut], no_settled_finding).unwrap();
    failed.read_failed(7);
    let result = failed.result_delta(true, &mut cursor, |_| {}).unwrap();
    assert!(
        result
            .iter()
            .any(|change| change == PointChange::FileEnd(FileEnd::NotRead))
    );
    assert!(result.iter().any(|change| change
        == PointChange::Profile {
            finding: *expected,
            present: true,
        }));
}

fn stream_profile_prefix_report(prefix: &[u8]) -> Vec<u8> {
    use fixture_v2::ReadLabellingLimits;
    use fixture_v2::forward::{
        Event, ForwardSegmentReport, FrameFoldChange, PointChange, ResultCursor,
        SegmentProgressChange, Stream,
    };

    let mut stream = Stream::new(ReadCapacity::default());
    let mut opener = None;
    let mut frames = Vec::new();
    stream
        .feed(prefix, |event| match event {
            Event::Opener(value) => opener = Some(value),
            Event::Fold(frame) => frames.push(frame),
            _ => {}
        })
        .unwrap();
    let mut cursor = ResultCursor::default();
    let changes = stream
        .result_delta(true, &mut cursor, |change| {
            if let FrameFoldChange::Set(frame) = change {
                frames.push(frame.try_clone().unwrap());
            }
        })
        .unwrap();
    let [SegmentProgressChange::Set(progress)] = changes.segments().collect::<Vec<_>>()[..] else {
        panic!("expected one readable segment");
    };
    let mut report =
        ForwardSegmentReport::new(opener.unwrap(), prefix.len() as u64, Some(progress));
    report.frames = &frames;
    let mut profiles = Vec::new();
    for change in changes.iter() {
        match change {
            PointChange::Profile {
                finding,
                present: true,
            } => profiles.push(finding),
            PointChange::UncommittedTail { segment: 0, tail } => report.uncommitted = tail,
            _ => {}
        }
    }
    report.profiles = &profiles;
    let mut wire = Vec::new();
    stream
        .write_segmented_read_result(
            &cursor,
            &[report],
            ReadLabellingLimits::default(),
            &mut wire,
        )
        .unwrap();
    wire
}

fn assert_stream_profile_wire(wire: &[u8], access: u64, overlong: bool) {
    use purrdf_lex::cbor::{Limits, Value, decode_deterministic};

    let decoded = decode_deterministic(wire, Limits::default()).unwrap();
    let record = decoded.as_array().unwrap();
    let file = record[6].as_array().unwrap();
    let [segment] = file[1].as_array().unwrap().as_slice() else {
        panic!("expected one segment");
    };
    let segment = segment.as_array().unwrap();
    assert_eq!(record[1], Value::from(3_u64));
    assert_eq!(segment[5], Value::Array(vec![2_u64.into(), 3_u64.into()]));
    assert_eq!(segment[7], Value::Array(vec![2_u64.into(), 3_u64.into()]));
    assert_eq!(record[3].as_array().unwrap()[10], Value::from(access));
    let capability = Value::Array(vec![3_u64.into(), 2_u64.into()]);
    assert!(
        record[2]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| entry.as_array().unwrap()[0] == Value::from(3_u64))
            .eq([&capability])
    );

    let is_profile = |finding: &Value| finding.as_array().unwrap()[0] == Value::from(46_u64);
    assert!(!file[2].as_array().unwrap().iter().any(is_profile));
    assert!(!segment[17].as_array().unwrap().iter().any(is_profile));
    let findings: Vec<_> = segment[16]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|frame| {
            let fields = frame.as_array().unwrap();
            fields[10]
                .as_array()
                .unwrap()
                .iter()
                .filter(|finding| is_profile(finding))
                .map(|finding| (&fields[0], finding))
        })
        .collect();
    if overlong {
        // The P7 finding records its code, profile and check, item position,
        // and count. Its reason and byte extent are absent.
        let expected =
            purrdf_hash::hex::decode("87182e81018202830403820201820218c981018101820218c9").unwrap();
        let expected = decode_deterministic(&expected, Limits::default()).unwrap();
        assert_eq!(findings, [(&Value::from(201_u64), &expected)]);
    } else {
        assert_eq!(findings, [] as [(&Value, &Value); 0]);
    }
}

#[test]
fn stream_profile_requires_full_span_parity_only_after_the_next_ordinary_frame() {
    use purrdf_gts::v2::forward::{Event, PointChange, ResultCursor, Stream};
    use purrdf_gts::v2::{FrameType, ProfileCheck, StreamCheck};

    let mut writer = SegmentWriter::new_live(Vec::new()).unwrap();
    writer.add_blob(&vec![3; 4 * 1024 * 1024], None).unwrap();
    writer
        .add_blob(b"make the preceding span due", None)
        .unwrap();
    let intact = writer.into_inner();
    let graph = second(&intact);
    assert_eq!(graph.profile_violations, []);
    let [reaching, parity, _later] = graph.frame_wire.as_slice() else {
        panic!("the first blob reaches one full span");
    };
    assert_eq!(parity.frame_type, Some(FrameType::Parity as u64));
    assert_eq!(second(&intact[..parity.offset]).profile_violations, []);

    let parity_end = parity.offset + parity.length;
    let item = Item::first(&intact[parity.offset..parity_end])
        .unwrap()
        .unwrap();
    let frame = item.frame().unwrap().unwrap();
    let payload_end = parity_end
        - frame.field(FrameField::Identifier).len()
        - frame.field(FrameField::Signatures).len();
    let mut damaged = intact.clone();
    damaged[payload_end - 1] ^= 1;
    let removed = [&intact[..parity.offset], &intact[parity_end..]].concat();
    for (bytes, damaged) in [(&removed, false), (&damaged, true)] {
        let graph = second(bytes);
        assert_eq!(
            graph
                .parity_findings
                .iter()
                .any(|finding| finding.kind == ParityFindingKind::Damaged),
            damaged,
        );
        let [expected] = graph.profile_violations.as_slice() else {
            panic!("the later blob makes exactly one full span due");
        };
        assert_eq!(
            expected.check,
            ProfileCheck::Stream(StreamCheck::ParityMissing)
        );
        assert_eq!(expected.position, Some(reaching.position as u64));
        assert_eq!(expected.count, Some(1));

        let mut reports = Vec::new();
        let mut stream = Stream::new(ReadCapacity::default());
        for chunk in bytes.chunks(65_521) {
            stream
                .feed(chunk, |event| {
                    if let Event::Profile(finding) = event {
                        reports.push(finding);
                    }
                })
                .unwrap();
        }
        let mut cursor = ResultCursor::default();
        let end = stream.result_delta(true, &mut cursor, |_| {}).unwrap();
        reports.extend(end.iter().filter_map(|change| match change {
            PointChange::Profile {
                finding,
                present: true,
            } => Some(finding),
            _ => None,
        }));
        assert_eq!(reports, [*expected]);
    }
}

#[test]
fn stream_profile_keeps_distinct_reaching_opaque_items_until_parity_is_due() {
    use purrdf_gts::v2::forward::{Event, PointChange, ResultCursor, Stream};

    let mut writer = SegmentWriter::new_live(Vec::new()).unwrap();
    writer
        .add_blob(b"make both preceding spans due", None)
        .unwrap();
    let written = writer.into_inner();
    let opener = Item::first(&written).unwrap().unwrap().bytes();
    let mut bytes = opener.to_vec();
    let opaque_payload = vec![5; 4 * 1024 * 1024];
    head::write_bytes(&mut bytes, &opaque_payload).unwrap();
    head::write_bytes(&mut bytes, &opaque_payload).unwrap();
    let cut = bytes.len();
    assert_eq!(second(&bytes).profile_violations, []);
    bytes.extend_from_slice(&written[opener.len()..]);
    // Force the last ordinary frame through the provisional observation.
    let item = Item::first(&bytes[cut..]).unwrap().unwrap();
    let frame = item.frame().unwrap().unwrap();
    let identifier_end = bytes.len() - frame.field(FrameField::Signatures).len();
    bytes[identifier_end - 32..identifier_end].fill(0);
    let graph = second(&bytes);
    let want = &graph.profile_violations;
    assert_eq!(
        want.iter()
            .map(|f| (f.position, f.count))
            .collect::<Vec<_>>(),
        [(Some(1), Some(1)), (Some(2), Some(1)),]
    );

    let mut stream = Stream::new(ReadCapacity::default());
    let mut cursor = ResultCursor::default();
    let no_settled_finding = |event: Event<'_>| assert!(!matches!(event, Event::Profile(_)));
    for chunk in bytes[..cut].chunks(65_521) {
        stream.feed(chunk, no_settled_finding).unwrap();
    }
    let before = stream.result_delta(false, &mut cursor, |_| {}).unwrap();
    assert!(
        !before
            .iter()
            .any(|change| matches!(change, PointChange::Profile { .. }))
    );
    stream.feed(&bytes[cut..], no_settled_finding).unwrap();
    let end = stream.result_delta(true, &mut cursor, |_| {}).unwrap();
    let found: Vec<_> = end
        .iter()
        .filter_map(|change| match change {
            PointChange::Profile {
                finding,
                present: true,
            } => Some(finding),
            _ => None,
        })
        .collect();
    assert_eq!(&found, want);
}

const P7_CANONICAL_OPENER: [u8; 12] = [0x87, 1, 2, 3, 1, 0x81, 1, 0x82, 2, 1, 0x81, 1];

fn encode_whole_file(outcome: &fixture_v2::WholeFileRead<'_, '_>) -> purrdf_lex::cbor::Value {
    let mut bytes = Vec::new();
    outcome
        .write_read_result(&mut bytes, |_| panic!("not the legacy read path"))
        .unwrap();
    purrdf_lex::cbor::decode_deterministic(&bytes, purrdf_lex::cbor::Limits::default()).unwrap()
}

#[test]
fn whole_source_failure_preserves_the_extent_and_unchecks_all_canonical_levels() {
    use fixture_v2::{
        CanonicalLabellingCheck, CanonicalLabellingUnchecked, CanonicalStorageCheck,
        CanonicalStructureCheck, FileFinding, OpenedFile, SignatureInputs, SourceReadFailure,
        WholeFileRead, read_v2_with_failed_source, read_with_file_outcome,
    };

    let signatures = SignatureInputs::default();
    let failure = SourceReadFailure {
        offset: 12,
        length: 64,
    };
    let prefix = &P7_CANONICAL_OPENER;
    let clean = read_with_file_outcome(prefix, ReadLimits::default(), &signatures, None).unwrap();
    let failed =
        read_v2_with_failed_source(prefix, failure, ReadLimits::default(), &signatures, None)
            .unwrap();
    let WholeFileRead::Opened(OpenedFile {
        graph: ReadGraph::Second(graph),
        ..
    }) = &failed
    else {
        panic!("the complete canonical opener is observed");
    };
    assert_eq!(graph.source_read_failure(), Some(failure));
    assert_eq!(
        graph.framing_findings().unwrap(),
        [FileFinding::ReadFailed(failure)]
    );
    assert_eq!(graph.segment_extents().collect::<Vec<_>>(), [(0, 0..12)]);
    assert_eq!((graph.end, graph.left_out), (FileEnd::NotRead, 0));
    let report = graph.read_labelling().unwrap();
    assert!(report.file.as_ref().unwrap().is_none());
    let [segment] = report.segments.as_slice() else {
        panic!("only one segment opened");
    };
    assert_eq!(
        segment.canonical.structure,
        CanonicalStructureCheck::ReadFailed
    );
    assert_eq!(
        segment.canonical.labelling,
        CanonicalLabellingCheck::Unchecked(CanonicalLabellingUnchecked::ReadFailed)
    );
    assert_eq!(segment.canonical.storage, CanonicalStorageCheck::ReadFailed);
    assert_eq!(segment.canonical.first_difference, None);
    assert!(segment.content_digest.as_ref().unwrap().is_none());

    let read = encode_whole_file(&failed);
    let file = read.as_array().unwrap()[6].as_array().unwrap();
    let segment = file[1].as_array().unwrap()[0].as_array().unwrap();
    let value = |hex| {
        purrdf_lex::cbor::decode_deterministic(
            &purrdf_hash::hex::decode(hex).unwrap(),
            purrdf_lex::cbor::Limits::default(),
        )
        .unwrap()
    };
    assert_eq!(file[2], value("81870a81018101810182020c820218408101"));
    assert_eq!(segment[14], value("85f58202078202078202078101"));
    assert_eq!(segment[15..], [value("8101"), value("80"), value("80")]);
    let read = encode_whole_file(&clean);
    let file = read.as_array().unwrap()[6].as_array().unwrap();
    let segment = file[1].as_array().unwrap()[0].as_array().unwrap();
    assert_eq!(file[5], 4_u64.into());
    assert_eq!(segment[14].as_array().unwrap()[1], value("8103"));
}

#[test]
fn whole_source_failure_is_not_a_legacy_dispatch_a_tear_or_the_item_ceiling() {
    use fixture_v2::{
        FileFinding, SignatureInputs, SourceReadFailure, WholeFileRead, read_v2_with_failed_source,
        read_with_file_outcome,
    };

    let signatures = SignatureInputs::default();
    for prefix in [&[][..], &P7_CANONICAL_OPENER[..6], &[0xff, 0][..]] {
        let failure = SourceReadFailure {
            offset: prefix.len() as u64,
            length: 64,
        };
        let WholeFileRead::Unopened(failed) =
            read_v2_with_failed_source(prefix, failure, ReadLimits::default(), &signatures, None)
                .unwrap()
        else {
            panic!("none of the prefixes opens a segment");
        };
        assert_eq!(failed.finding(), FileFinding::ReadFailed(failure));
        assert_eq!(failed.end(), FileEnd::NotRead);
        assert_eq!(
            failed.framing_before_failure(),
            prefix
                .starts_with(&[0xff])
                .then_some(FramingDamage::Undelimitable {
                    offset: 0,
                    length: prefix.len(),
                }),
        );
        let WholeFileRead::Unopened(clean) =
            read_with_file_outcome(prefix, ReadLimits::default(), &signatures, None).unwrap()
        else {
            panic!("none of the complete slices opens a segment");
        };
        assert_eq!(
            clean.end(),
            match prefix {
                [] => FileEnd::NoCommit,
                [0xff, ..] => FileEnd::Undelimitable,
                _ => FileEnd::Torn,
            },
        );
    }

    let mut prefix = P7_CANONICAL_OPENER.to_vec();
    prefix.extend_from_slice(&P7_CANONICAL_OPENER);
    let mut limits = ReadLimits::default();
    limits.second_generation.items = 1;
    let exact = SourceReadFailure {
        offset: 12,
        length: 64,
    };
    let WholeFileRead::Opened(file) =
        read_v2_with_failed_source(&P7_CANONICAL_OPENER, exact, limits, &signatures, None).unwrap()
    else {
        panic!("the only delivered opener was admitted");
    };
    let ReadGraph::Second(graph) = file.graph else {
        panic!("the file is generation 2");
    };
    assert_eq!(
        graph.framing_findings().unwrap(),
        [FileFinding::ReadFailed(exact)]
    );
    assert!(matches!(
        read_v2_with_failed_source(&prefix, exact, limits, &signatures, None).unwrap_err().failure,
        ReadFailure::InvalidSourceReadExtent { failure, .. } if failure == exact,
    ));
    let failure = SourceReadFailure {
        offset: prefix.len() as u64,
        length: 64,
    };
    let WholeFileRead::Opened(file) =
        read_v2_with_failed_source(&prefix, failure, limits, &signatures, None).unwrap()
    else {
        panic!("the first opener was admitted");
    };
    let ReadGraph::Second(graph) = file.graph else {
        panic!("the file is generation 2");
    };
    assert!(matches!(
        graph.framing_findings().unwrap().as_slice(),
        [FileFinding::ItemCount(_)]
    ));
    assert_eq!(graph.source_read_failure(), None);

    let legacy = purrdf_gts::writer::Writer::new("generic").into_bytes();
    let failure = SourceReadFailure {
        offset: legacy.len() as u64,
        length: 64,
    };
    assert!(matches!(
        read_v2_with_failed_source(&legacy, failure, ReadLimits::default(), &signatures, None)
            .unwrap_err()
            .failure,
        ReadFailure::Generation(fixture_v2::Generation::First),
    ));
    assert!(matches!(
        read_with_file_outcome(&legacy, ReadLimits::default(), &signatures, None).unwrap(),
        WholeFileRead::Opened(fixture_v2::OpenedFile {
            graph: ReadGraph::First(_),
            ..
        }),
    ));
}

#[test]
fn whole_source_failure_keeps_prefix_wire_and_structural_index_evidence_without_content() {
    use fixture_v2::{
        CanonicalStructureCheck, SignatureInputs, SourceReadFailure, WholeFileRead,
        read_v2_with_failed_source,
    };
    let first = include_bytes!("fixtures/v2/P7/canonical__labels-automorphic.bin");
    let mut second_segment = SegmentWriter::new(Vec::new()).unwrap();
    second_segment
        .add_blob(b"verified but not published", None)
        .unwrap();
    second_segment.add_blob(b"wire evidence", None).unwrap();
    let mut second_segment = second_segment.into_inner();
    let identifier_end = second_segment.len() - 1;
    second_segment[identifier_end - 1] ^= 1;
    let mut prefix = [first.as_slice(), second_segment.as_slice()].concat();
    let wire = {
        let complete = second(&prefix);
        assert_eq!(complete.frame_wire.last().unwrap().link, LinkState::Broken);
        assert_ne!(complete.rdf.lines().count(), 0);
        assert!(!complete.blobs.is_empty());
        assert!(complete.index_checks[0].prefix.is_ok());
        complete.frame_wire
    };
    let admitted_end = prefix.len();
    prefix.push(0x82);
    let signatures = SignatureInputs::default();
    let failure = SourceReadFailure {
        offset: prefix.len() as u64,
        length: 64,
    };
    let WholeFileRead::Opened(file) =
        read_v2_with_failed_source(&prefix, failure, ReadLimits::default(), &signatures, None)
            .unwrap()
    else {
        panic!("both openers were admitted");
    };
    let ReadGraph::Second(graph) = file.graph else {
        panic!("this is generation 2");
    };
    assert_eq!(graph.frame_wire, wire);
    assert_eq!(
        graph.segment_extents().collect::<Vec<_>>(),
        [(0, 0..first.len()), (1, first.len()..admitted_end)]
    );
    assert_eq!(graph.framing_tail, None);
    assert!(graph.index_checks[0].prefix.is_ok());
    assert_eq!(graph.rdf.terms().count(), 0);
    assert_eq!(graph.rdf.lines().count(), 0);
    assert!(graph.blobs.is_empty() && graph.blob_set.is_empty());
    assert_eq!(graph.references.bindings.as_slice(), &[]);
    let report = graph.read_labelling().unwrap();
    assert_eq!(
        report.segments[0].canonical.structure,
        CanonicalStructureCheck::ReadFailed
    );
    assert_eq!(
        report.segments[1].canonical.structure,
        CanonicalStructureCheck::NotClaimed
    );
    assert!(
        report
            .segments
            .iter()
            .all(|segment| segment.closing_index.is_none())
    );
    assert!(
        matches!(graph.into_complete_rdf().unwrap_err().failure, ReadFailure::SourceRead(actual) if actual == failure)
    );
}

#[test]
fn whole_file_result_body_matches_the_minimal_committed_segment() {
    use fixture_v2::{OpenedFile, SignatureInputs, WholeFileRead, read_with_file_outcome};

    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_commit().unwrap();
    let bytes = writer.into_inner();
    let signatures = SignatureInputs::default();
    let outcome = read_with_file_outcome(&bytes, ReadLimits::default(), &signatures, None).unwrap();
    let WholeFileRead::Opened(OpenedFile {
        graph: ReadGraph::Second(graph),
        ..
    }) = &outcome
    else {
        panic!("the fixture uses generation 2");
    };
    let mut record = Vec::new();
    graph.write_file_read_result(&mut record).unwrap();
    let expected = concat!(
        "870281920000187d8101820258205c2216fae2b497ee150b791298d8f05a44da828ce01bbef50ef0de41e730068d",
        "820203820201810101030101008085f4820205820205820205810182025820bf4b40a613c1cc97ababeccefc1c1c",
        "810dde52818d8928603f2180376f06fb5e818b010b187282020e01810181018081028080808082025820bf4b40a6",
        "13c1cc97ababeccefc1c1c810dde52818d8928603f2180376f06fb5e8201000200"
    );
    assert_eq!(record, purrdf_hash::hex::decode(expected).unwrap());
    let mut envelope = Vec::new();
    outcome
        .write_read_result(&mut envelope, |_| {
            panic!("generation 2 cannot call the legacy encoder")
        })
        .unwrap();
    let prefix = concat!(
        "8702038782010582020882030282040582050b8206118207068b1a040000001a040000001b0000010000000000",
        "1b00000100000000001a040000001b0000001000000000",
        "1a040000001b00000020000000001b00000020000000001b0000002000000000018101828080"
    );
    let mut expected_envelope = purrdf_hash::hex::decode(prefix).unwrap();
    expected_envelope.extend_from_slice(&purrdf_hash::hex::decode(expected).unwrap());
    assert_eq!(envelope, expected_envelope);
}

#[test]
fn file_result_rejects_opaque_items_that_no_longer_match_retained_locations() {
    use fixture_v2::{OpenedFile, SignatureInputs, WholeFileRead, read_with_file_outcome};

    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_commit().unwrap();
    let mut bytes = writer.into_inner();
    bytes.extend_from_slice(&[0, 0]);
    let signatures = SignatureInputs::default();
    let WholeFileRead::Opened(OpenedFile {
        graph: ReadGraph::Second(mut graph),
        ..
    }) = read_with_file_outcome(&bytes, ReadLimits::default(), &signatures, None).unwrap()
    else {
        panic!("the segment opens before both unclassifiable items");
    };
    assert_eq!(graph.opaque_items.len(), 2);
    graph.write_file_read_result(&mut Vec::new()).unwrap();

    let mut report = Vec::new();
    graph.opaque_items.swap(0, 1);
    assert_eq!(
        graph
            .write_file_read_result(&mut report)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidData
    );
    assert_eq!(report, [0_u8; 0]);

    graph.opaque_items.swap(0, 1);
    graph.opaque_items.truncate(1);
    assert_eq!(
        graph
            .write_file_read_result(&mut report)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidData
    );
    assert_eq!(report, [0_u8; 0]);
}

#[test]
fn file_end_uses_the_last_valid_commit_and_retained_item_classes() {
    for (input, expected_end, expected_left_out) in [
        (
            include_bytes!("fixtures/v2/P7/file-end-no-commit.bin").as_slice(),
            FileEnd::NoCommit,
            0,
        ),
        (
            include_bytes!("fixtures/v2/P7/file-end-at-valid-commit.bin").as_slice(),
            FileEnd::AtValidCommit,
            0,
        ),
        (
            include_bytes!("fixtures/v2/P7/file-end-opaque-after-commit.bin").as_slice(),
            FileEnd::NoCommit,
            4,
        ),
        (
            include_bytes!("fixtures/v2/P7/composite/file-end-opaque-after-commit.bin").as_slice(),
            FileEnd::AfterCommit,
            3,
        ),
        (
            include_bytes!("fixtures/v2/P7/file-end-region-after-commit.bin").as_slice(),
            FileEnd::AfterCommit,
            1,
        ),
        (
            include_bytes!("fixtures/v2/P7/end-locator-own-grammar.bin").as_slice(),
            FileEnd::AtValidCommit,
            0,
        ),
        (
            include_bytes!("fixtures/v2/P7/end-frame-no-effective-identifier.bin").as_slice(),
            FileEnd::AfterCommit,
            1,
        ),
    ] {
        let graph = second(input);
        assert_eq!(
            (graph.end, graph.left_out),
            (expected_end, expected_left_out)
        );
    }

    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_commit().unwrap();
    let mut bytes = writer.into_inner();
    bytes.extend_from_slice(&[0x98, 0x02, 0x03, 0x01]);
    let graph = second(&bytes);
    assert_eq!(graph.opaque_items.len(), 1);
    assert_eq!(graph.end, FileEnd::AtValidCommit);
    assert_eq!(graph.left_out, 1);
    graph.into_complete_rdf().unwrap();

    let no_identifier = second(include_bytes!(
        "fixtures/v2/P7/end-frame-no-effective-identifier.bin"
    ));
    assert_eq!(no_identifier.segment_durability[0].uncommitted_tail, None);

    let source = include_bytes!("fixtures/v2/P7/file-end-at-valid-commit.bin");
    let mut malformed_commit = registry::linked_segment(source, 3);
    assert_eq!(malformed_commit.pop(), Some(0x80));
    malformed_commit.extend_from_slice(&[0x81, 0x00]);
    let graph = second(&malformed_commit);
    assert!(
        matches!(graph.frame_failures.as_slice(), [error] if matches!(error.failure, ReadFailure::Wire(_)))
    );
    assert_eq!(
        graph
            .into_complete_rdf()
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        second(source).rdf.lines().collect::<Vec<_>>()
    );
}

#[test]
fn a_broken_link_reports_chain_break_only_without_a_malformed_envelope() {
    use purrdf_gts::v2::FrameRecordFinding::{ChainBreak, Malformed};

    let input = include_bytes!("fixtures/v2/P7/read__frame-type-ill-typed.bin");
    let graph = second(input);
    assert_eq!(graph.frame_wire[0].link, LinkState::Broken);
    let findings: Vec<_> = graph.frame_envelope_findings(0, 1).unwrap().collect();
    assert_eq!(findings, [Malformed(MalformedReason::WrongType)]);

    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"well-typed link control", None).unwrap();
    let mut bytes = writer.into_inner();
    let opener = Item::first(&bytes).unwrap().unwrap();
    let item = Item::first(&bytes[opener.bytes().len()..])
        .unwrap()
        .unwrap();
    let frame = item.frame().unwrap().unwrap();
    let identifier_end = frame
        .field(FrameField::Identifier)
        .as_ptr_range()
        .end
        .addr();
    let last = identifier_end - bytes.as_ptr().addr() - 1;
    bytes[last] ^= 1;

    let graph = second(&bytes);
    assert_eq!(graph.frame_wire[0].link, LinkState::Broken);
    let findings: Vec<_> = graph.frame_envelope_findings(0, 1).unwrap().collect();
    assert_eq!(findings, [ChainBreak]);
}

#[test]
fn a_broken_transparent_link_is_reported_without_changing_its_successor() {
    use fixture_v2::FrameRecordFinding::{ChainBreak, UnknownType};
    use fixture_v2::forward::{
        Event, FrameFold, FrameFoldChange, FrameFoldResult, OpaqueReason, ResultCursor, Stream,
    };
    use purrdf_lex::cbor::{self, Value};

    let mut bytes = registry::future_segment(include_bytes!(
        "fixtures/v2/P1/frame-unknown-transparent.bin"
    ));
    let opener = Item::first(&bytes).unwrap().unwrap();
    let first_offset = opener.bytes().len();
    let first = Item::first(&bytes[first_offset..]).unwrap().unwrap();
    let transparent = Item::first(&bytes[first_offset + first.bytes().len()..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let identifier_end = transparent
        .field(FrameField::Identifier)
        .as_ptr_range()
        .end
        .addr();
    let last = identifier_end - bytes.as_ptr().addr() - 1;
    let unknown = UnknownType(UnknownFrameType::Noncritical(99));

    for (link, expected, codes) in [
        (LinkState::Linked, &[unknown][..], &[5_u64][..]),
        (
            LinkState::Broken,
            &[unknown, ChainBreak][..],
            &[5_u64, 11][..],
        ),
    ] {
        if link == LinkState::Broken {
            bytes[last] ^= 1;
        }
        let graph = second(&bytes);
        assert_eq!(graph.frame_wire[1].link, link);
        assert_eq!(graph.frame_wire[2].link, LinkState::Linked);
        assert_eq!(
            graph
                .frame_envelope_findings(0, 2)
                .unwrap()
                .collect::<Vec<_>>(),
            expected,
        );

        let mut stream = Stream::new(ReadCapacity::default());
        let mut wire = Vec::new();
        let mut write_frame = |frame: &FrameFoldResult| {
            if frame.position == 2 {
                assert_eq!(frame.checks.link, link);
                assert_eq!(
                    frame.state,
                    FrameFold::Opaque(OpaqueReason::UnknownFrameType)
                );
                wire.clear();
                frame.write_read_result(None, &[], &mut wire).unwrap();
            }
        };
        stream
            .feed(&bytes, |event| {
                if let Event::Fold(frame) = event {
                    write_frame(&frame);
                }
            })
            .unwrap();
        stream
            .result_delta(true, &mut ResultCursor::default(), |change| {
                if let FrameFoldChange::Set(frame) = change {
                    write_frame(frame);
                }
            })
            .unwrap();
        let Value::Array(ref record) = cbor::decode(&wire, cbor::Limits::default()).unwrap() else {
            panic!("expected a frame result");
        };
        let Value::Array(findings) = &record[10] else {
            panic!("expected the frame findings");
        };
        assert!(findings.iter().zip(codes).all(|(finding, &code)| {
            matches!(finding, Value::Array(fields) if fields[0] == Value::from(code))
        }));
        assert_eq!(findings.len(), codes.len());
    }
}

#[test]
fn a_malformed_envelope_keeps_an_independent_payload_failure() {
    use purrdf_lex::cbor::{self, Value};

    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"verified blob", None).unwrap();
    let mut bytes = writer.into_inner();
    let graph = second(&bytes);
    assert_eq!(graph.blobs.len(), 1);
    assert_eq!(graph.frame_wire[0].link, LinkState::Linked);
    assert_eq!(graph.frame_wire[0].payload, PayloadOutcome::Verified);
    drop(graph);

    let header = Item::first(&bytes).unwrap().unwrap();
    let frame_offset = header.bytes().len();
    let item = Item::first(&bytes[frame_offset..]).unwrap().unwrap();
    let payload = item.frame().unwrap().unwrap().field(FrameField::Payload);
    let payload_end = payload.as_ptr_range().end.addr() - bytes.as_ptr().addr();
    bytes[payload_end - 1] ^= 1;
    let graph = second(&bytes);
    assert!(matches!(
        graph.frame_failures.as_slice(),
        [error] if matches!(error.failure, ReadFailure::PayloadDamage(PayloadDamage::PayloadDigest))
    ));
    drop(graph);

    assert_eq!(bytes.pop(), Some(0x80));
    bytes.extend_from_slice(&[0x81, 0]);
    let graph = second(&bytes);
    let [envelope, payload] = graph.frame_failures.as_slice() else {
        panic!("expected independent envelope and payload findings");
    };
    let [wire] = graph.frame_wire.as_slice() else {
        panic!("expected the retained damaged frame");
    };
    assert_eq!(
        (wire.segment, wire.position, wire.offset),
        (0, 1, frame_offset)
    );
    assert_eq!(wire.length, bytes.len() - frame_offset);
    assert_eq!(
        wire.frame_type,
        Some(purrdf_gts::v2::FrameType::Blob as u64)
    );
    assert_eq!(wire.link, LinkState::Linked);
    assert_eq!(wire.payload, PayloadOutcome::Damaged);
    assert_eq!(wire.stored, None);
    let [findings] = graph.frame_wire_findings.as_slice() else {
        panic!("both verdicts belong to the same retained frame");
    };
    assert_eq!((findings.segment, findings.position), (0, 1));
    assert_eq!(
        findings.malformed.unwrap().reason,
        MalformedReason::WrongType
    );
    assert_eq!(
        findings.payload,
        Some(purrdf_gts::v2::forward::PayloadVerdict::PayloadDigest)
    );
    let projected: Vec<_> = graph.frame_envelope_findings(0, 1).unwrap().collect();
    let mut encoded = Vec::new();
    wire.write_read_result(
        fixture_v2::FrameRecordParts {
            signatures: &[],
            rebuilds: &[],
            findings: &projected,
        },
        &mut encoded,
    )
    .unwrap();
    let record = cbor::decode_deterministic(&encoded, cbor::Limits::default()).unwrap();
    assert_eq!(
        record.as_array().unwrap()[8],
        Value::Array(vec![3_u64.into(), 2_u64.into()])
    );
    let some = |value| Value::Array(vec![2_u64.into(), Value::from(value)]);
    let absent = || Value::Array(vec![1_u64.into()]);
    let expected = [(7_u64, 4_u64), (13, 12)].map(|(code, reason)| {
        Value::Array(vec![
            code.into(),
            some(reason),
            absent(),
            some(1),
            some(frame_offset as u64),
            some((bytes.len() - frame_offset) as u64),
            absent(),
        ])
    });
    assert_eq!(
        record.as_array().unwrap()[10],
        Value::Array(expected.into())
    );
    assert_eq!(
        (envelope.offset, payload.offset),
        (frame_offset, frame_offset)
    );
    assert!(matches!(
        envelope.failure,
        ReadFailure::Wire(wire) if wire.reason == MalformedReason::WrongType
    ));
    assert!(matches!(
        payload.failure,
        ReadFailure::PayloadDamage(PayloadDamage::PayloadDigest)
    ));
    assert!(matches!(
        graph.into_complete_rdf().unwrap_err().failure,
        ReadFailure::Wire(_)
    ));
}

#[test]
fn offsets_and_locators_compare_against_the_walked_sequence() {
    use purrdf_lex::cbor::Value;

    fn fields(value: &Value) -> &[Value] {
        value.as_array().unwrap()
    }

    let intact = include_bytes!("fixtures/v2/P5/index-intact.bin");
    let graph = second(intact);
    assert_eq!(graph.index_storage_findings, []);
    assert_eq!(graph.index_checks.len(), 1);

    let mut wrong_length = intact.to_vec();
    assert_eq!(wrong_length[703], 11);
    wrong_length[703] = 12;
    let mut wrong_locator = intact.to_vec();
    *wrong_locator.last_mut().unwrap() ^= 1;
    for (bytes, offset, kind) in [
        (wrong_length.as_slice(), 700, IndexStorageItem::Offsets),
        (wrong_locator.as_slice(), 714, IndexStorageItem::Locator),
    ] {
        let graph = second(bytes);
        let [finding] = graph.index_storage_findings.as_slice() else {
            panic!(
                "expected one storage claim mismatch: {:?}",
                graph.index_storage_findings
            );
        };
        assert_eq!(
            (finding.offset, finding.item, finding.problem),
            (offset, kind, IndexStorageProblem::ClaimMismatch)
        );
    }

    // An offsets claim is compared while placed. A following opaque item
    // changes that same offsets item to a placement finding, not a failed claim.
    let mut prefix = wrong_length[..714].to_vec();
    for (code, reason) in [(18_u64, 19_u64), (7, 8)] {
        if code == 7 {
            prefix.push(0);
        }
        let graph = second(&prefix);
        let [hint] = graph.index_storage_findings.as_slice() else {
            panic!("expected one offsets finding");
        };
        let signatures = fixture_v2::SignatureInputs::default();
        let outcome =
            fixture_v2::read_with_file_outcome(&prefix, ReadLimits::default(), &signatures, None)
                .unwrap();
        let record = encode_whole_file(&outcome);
        let file = fields(&fields(&record)[6]);
        let segment = fields(&fields(&file[1])[0]);
        let place = Value::Array(vec![2_u64.into(), hint.position.into()]);
        let at_hint = |finding: &&Value| fields(finding)[3] == place;
        let matches: Vec<_> = fields(&segment[17]).iter().filter(at_hint).collect();
        let [finding] = matches.as_slice() else {
            panic!("expected one encoded finding at the offsets item: {matches:?}");
        };
        assert_eq!(fields(finding)[0], code.into());
        assert_eq!(fields(&fields(finding)[1]), [2_u64.into(), reason.into()]);
    }
}

#[test]
fn index_content_claims_compare_against_their_covered_rows_and_members() {
    let intact = include_bytes!("fixtures/v2/P5/index-intact.bin");
    let pack = include_bytes!("fixtures/v2/P7/idx-unit-pack.bin");
    for (bytes, directory, members) in [
        (intact.as_slice(), true, true),
        (
            include_bytes!("fixtures/v2/P5/index-each-claim.graph_directory.bin").as_slice(),
            false,
            true,
        ),
        (
            include_bytes!("fixtures/v2/P5/index-each-claim.pack_members.bin").as_slice(),
            true,
            false,
        ),
        (pack.as_slice(), true, true),
    ] {
        let graph = second(bytes);
        let prefix = graph.index_checks[0].prefix.as_ref().unwrap();
        assert_eq!(
            (prefix.graph_directory_matches, prefix.pack_members_match),
            (Some(directory), Some(members))
        );
    }

    let (_, damaged_pack) = damage_first_payload(pack);
    let graph = second(&damaged_pack);
    let prefix = graph.index_checks[0].prefix.as_ref().unwrap();
    assert_eq!(
        (prefix.graph_directory_matches, prefix.pack_members_match),
        (Some(true), None)
    );

    let damaged_rows = damage_payload_at(intact, 152);
    let graph = second(&damaged_rows);
    let prefix = graph.index_checks[0].prefix.as_ref().unwrap();
    assert_eq!(
        (prefix.graph_directory_matches, prefix.pack_members_match),
        (None, Some(true))
    );
    let refusal = graph.into_complete_rdf().unwrap_err();
    assert_eq!(refusal.offset, 152);
    assert!(matches!(refusal.failure, ReadFailure::PayloadDamage(_)));

    let rows = Item::first(&intact[152..]).unwrap().unwrap();
    let mut excluded = rows.bytes().to_vec();
    assert_eq!(excluded[4], 0xf4);
    excluded[4] = 0xf5;
    let index = second(intact).index_checks[0].offset;
    let extended = [&intact[..index], &excluded, &intact[index..]].concat();
    let graph = second(&extended);
    let prefix = graph.index_checks[0].prefix.as_ref().unwrap();
    assert_eq!(prefix.graph_directory_matches, Some(true));
    assert_eq!(prefix.pack_members_match, Some(true));
    assert!(
        graph
            .frame_failures
            .iter()
            .any(|finding| finding.offset == index)
    );
}

#[test]
fn a_locator_names_the_closing_index_even_if_it_does_not_verify() {
    let bytes = registry::linked_segment(include_bytes!("fixtures/v2/P5/index-intact.bin"), 3);
    let index_offset = 468;
    let item = Item::first(&bytes[index_offset..]).unwrap().unwrap();
    let frame = item.frame().unwrap().unwrap();
    let signatures_start =
        index_offset + item.bytes().len() - frame.field(FrameField::Signatures).len();
    let identifier_start = signatures_start - frame.field(FrameField::Identifier).len();
    for position in [identifier_start - 1, signatures_start - 1] {
        let mut changed = bytes.clone();
        changed[position] ^= 1;
        let graph = second(&changed);
        assert_eq!(graph.index_storage_findings, []);
        let [index] = graph.index_checks.as_slice() else {
            panic!("expected one index verification failure");
        };
        assert_eq!(index.offset, index_offset);
        if position < identifier_start {
            assert!(matches!(
                index.prefix,
                Err(ReadFailure::PayloadDamage(PayloadDamage::PayloadDigest))
            ));
        } else {
            assert!(matches!(index.prefix, Err(ReadFailure::BrokenLink)));
            let mut capacity = ReadCapacity::default();
            capacity.payload.decoded_bytes_per_read = 90;
            let ReadGraph::Second(graph) = read(&changed, capacity).unwrap() else {
                panic!("expected both checks of the broken index");
            };
            assert!(matches!(
                graph.index_checks[0].prefix,
                Err(ReadFailure::BrokenLink)
            ));
            assert!(graph.frame_failures.iter().any(|error| {
                error.offset == index_offset
                    && matches!(
                        error.failure,
                        ReadFailure::PayloadRefusal(PayloadRefusal::TotalDecoded(206))
                    )
            }));
            assert_eq!(graph.index_storage_findings, []);
            graph.into_complete_rdf().unwrap();
        }
    }
}

#[test]
fn a_later_commit_or_repeated_locator_invalidates_the_hints() {
    let bytes = include_bytes!("fixtures/v2/P1/resync-cosigned-not-scanned.bin");
    let prefix = &bytes[..666];
    let graph = second(prefix);
    assert_eq!(graph.index_storage_findings, []);
    assert_eq!(
        graph.parity_findings,
        second(&prefix[..643]).parity_findings
    );

    let mut repeated_locator = prefix.to_vec();
    repeated_locator.extend_from_slice(&prefix[655..]);
    let graph = second(&repeated_locator);
    assert!(
        graph
            .index_storage_findings
            .iter()
            .map(|finding| (finding.offset, finding.item, finding.problem))
            .eq([
                (
                    643,
                    IndexStorageItem::Offsets,
                    IndexStorageProblem::Misplaced
                ),
                (
                    655,
                    IndexStorageItem::Locator,
                    IndexStorageProblem::Misplaced
                ),
                (
                    666,
                    IndexStorageItem::Locator,
                    IndexStorageProblem::Misplaced
                ),
            ])
    );

    let graph = second(bytes);
    assert!(
        graph
            .index_storage_findings
            .iter()
            .map(|finding| (finding.offset, finding.item, finding.problem))
            .eq([
                (
                    643,
                    IndexStorageItem::Offsets,
                    IndexStorageProblem::Misplaced
                ),
                (
                    655,
                    IndexStorageItem::Locator,
                    IndexStorageProblem::Misplaced
                ),
            ])
    );
    assert_eq!(graph.resynchronizations, []);
}

#[test]
fn a_resync_opener_that_displaces_an_index_witness_leaves_a_broken_index() {
    let source = include_bytes!("fixtures/v2/P1/resync-cosigned-not-scanned.bin");
    // Move the embedded opener into the parity witness's final field, so
    // the witness is a complete item whose signature grammar fails.
    let offset = 642_u16;
    let opener = resync_opener_at(offset);

    let mut changed = source[..usize::from(offset)].to_vec();
    changed[420] ^= 1;
    changed[546] ^= 1;
    changed.extend_from_slice(&opener);

    let graph = second(&changed);
    let [index] = graph.index_checks.as_slice() else {
        panic!("expected the index retained before the scanned opener");
    };
    assert_eq!(index.offset, 209);
    assert!(matches!(index.prefix, Err(ReadFailure::BrokenLink)));
    let [resync] = graph.resynchronizations.as_slice() else {
        panic!("expected the opener inside the discarded witness");
    };
    assert_eq!(resync.offset, usize::from(offset));
}

fn resync_opener_at(offset: u16) -> Vec<u8> {
    let source = include_bytes!("fixtures/v2/P1/resync-cosigned-not-scanned.bin");
    let mut opener = source[542..608].to_vec();
    assert_eq!(opener[26..29], [0x19, 0x02, 0x1e]);
    opener[20] = 3;
    opener[27..29].copy_from_slice(&offset.to_be_bytes());
    let identifier = opener.len() - 32;
    let mut hash = purrdf_hash::blake3::Hasher::new_derive_key("gts2 header");
    hash.update(&[0x8a]);
    hash.update(&opener[1..identifier - 2]);
    opener[identifier..].copy_from_slice(hash.finalize().as_bytes());
    opener
}

#[test]
fn a_recovered_closing_index_reports_a_disagreement_without_admitting_its_claim() {
    use std::io::Read;

    use purrdf_lex::cbor::{Limits, Value, decode_deterministic};
    use purrdf_zstd::decoding::FrameSequence;

    let packed = include_bytes!("fixtures/v2/P7/read__three-accesses-after-region.bin.zst");
    let mut recovered = Vec::new();
    FrameSequence::new(packed.as_slice(), None)
        .unwrap()
        .read_to_end(&mut recovered)
        .unwrap();
    let clean = include_bytes!("fixtures/v2/P5/parity-base.bin");
    let signatures = fixture_v2::SignatureInputs::default();
    for (bytes, recovered, failed) in [
        (recovered.as_slice(), true, false),
        (recovered.as_slice(), true, true),
        (clean.as_slice(), false, false),
    ] {
        let outcome = if failed {
            fixture_v2::read_v2_with_failed_source(
                bytes,
                fixture_v2::SourceReadFailure {
                    offset: bytes.len() as u64,
                    length: 64,
                },
                ReadLimits::default(),
                &signatures,
                None,
            )
        } else {
            fixture_v2::read_with_file_outcome(bytes, ReadLimits::default(), &signatures, None)
        }
        .unwrap();
        let fixture_v2::WholeFileRead::Opened(file) = outcome else {
            panic!("the fixture opens a file");
        };
        let ReadGraph::Second(graph) = file.graph else {
            panic!("the fixture opens a generation 2 file");
        };
        let index = graph
            .frame_wire
            .iter()
            .find(|wire| wire.frame_type == Some(fixture_v2::FrameType::Index as u64))
            .unwrap();
        let label = &graph.read_labelling().unwrap().segments[0];
        assert_eq!(label.closing_index.is_none(), recovered);
        let mut encoded = Vec::new();
        graph
            .write_frame_read_result(index.segment, index.position, &mut encoded)
            .unwrap();
        let record = decode_deterministic(&encoded, Limits::DEFAULT).unwrap();
        let digest_finding = Value::Array(vec![2_u64.into(), 20_u64.into()]);
        let count = record.as_array().unwrap()[10]
            .as_array()
            .unwrap()
            .iter()
            .filter(|finding| {
                let fields = finding.as_array().unwrap();
                fields[0] == Value::from(18_u64) && fields[1] == digest_finding
            })
            .count();
        assert_eq!(count, usize::from(recovered && !failed));
        if recovered {
            assert_eq!(index.position, 6);
        }
    }
}

#[test]
fn the_graph_reader_admits_a_closing_index_before_parity() {
    let intact = include_bytes!("fixtures/v2/P5/parity-base.bin");
    let graph = second(intact);
    assert_eq!(graph.blobs.len(), 1);
    let [index] = graph.index_checks.as_slice() else {
        panic!("expected one closing index");
    };
    let prefix = index.prefix.as_ref().unwrap();
    assert_eq!(
        (
            prefix.head_matches,
            prefix.root_matches,
            prefix.type_runs_match
        ),
        (true, true, true)
    );
    assert_eq!(graph.parity_findings, []);

    let damaged = include_bytes!("fixtures/v2/P5/parity-damaged-shard.bin");
    let mut capacity = ReadCapacity::default();
    capacity.payload.decoded_bytes_per_read = 589;
    let ReadGraph::Second(graph) = read(damaged, capacity).unwrap() else {
        panic!("the fixture opens a generation 2 file");
    };
    assert_eq!(graph.blobs.len(), 1);
    let [damage, mismatch, repair] = graph.parity_findings.as_slice() else {
        panic!(
            "expected parity damage and a parity shard mismatch: {:?}",
            graph.parity_findings
        );
    };
    assert_eq!(
        (damage.offset, damage.kind),
        (481, ParityFindingKind::Damaged)
    );
    assert_eq!(
        (mismatch.offset, mismatch.kind),
        (481, ParityFindingKind::ParityMismatch(1))
    );
    assert_eq!(
        (repair.offset, repair.kind),
        (481, ParityFindingKind::Repaired(1))
    );
    assert_eq!(graph.repaired.as_deref(), Some(intact.as_slice()));
}

#[test]
fn an_unrecoverable_tail_preserves_the_checked_prefix_and_its_repairs() {
    let damaged = include_bytes!("fixtures/v2/P5/parity-damaged-shard.bin");
    let intact = include_bytes!("fixtures/v2/P5/parity-base.bin");
    let offset = damaged.len();
    for (tail, expected, end) in [
        (
            [0x8b, 0x02],
            FramingDamage::TornTail { offset, length: 2 },
            FileEnd::Torn,
        ),
        (
            [0xff, 0x00],
            FramingDamage::Undelimitable { offset, length: 2 },
            FileEnd::Undelimitable,
        ),
    ] {
        let input = [damaged.as_slice(), tail.as_slice()].concat();
        let graph = second(&input);
        assert_eq!(graph.framing_tail, Some(expected));
        assert_eq!(graph.end, end);
        assert_eq!(graph.blobs.len(), 1);
        assert_eq!(graph.parity_recoveries, []);
        let repaired = [intact.as_slice(), tail.as_slice()].concat();
        assert_eq!(graph.repaired.as_deref(), Some(repaired.as_slice()));
    }
}

#[test]
fn a_tail_can_overlap_a_preceding_segments_retained_parity_frame() {
    let intact = include_bytes!("fixtures/v2/P5/parity-base.bin");
    let opener_offset = 970_u16;
    let opener = resync_opener_at(opener_offset);
    let start = usize::from(opener_offset);
    let end = start + opener.len();
    let mut input = intact.to_vec();
    input[start..end].copy_from_slice(&opener);
    input[end] = 0xff;
    input.push(0);

    let graph = second(&input);
    let [resync] = graph.resynchronizations.as_slice() else {
        panic!("expected the opener embedded in the retained parity frame");
    };
    assert_eq!(resync.offset, start);
    assert_eq!(
        graph.framing_tail,
        Some(FramingDamage::Undelimitable {
            offset: end,
            length: input.len() - end,
        })
    );
    let mut expected = intact.to_vec();
    expected.push(0);
    assert_eq!(graph.repaired.as_deref(), Some(expected.as_slice()));
    drop(graph);

    let mut capacity = ReadCapacity::default();
    capacity.payload.decoded_bytes_per_read = 589;
    for suffix in [&[0][..], &[0x82, 0x03, 0x01]] {
        input.truncate(intact.len());
        input.extend_from_slice(suffix);
        let ReadGraph::Second(graph) = read(&input, capacity).unwrap() else {
            panic!("expected the retained parity item after the opener was refused");
        };
        let refusal = graph.recovery_refusal.unwrap();
        assert_eq!(
            (
                refusal.segment,
                refusal.position,
                refusal.offset,
                refusal.length,
                refusal.requested_total,
            ),
            (0, 4, start, 4096, 4685)
        );
        assert_eq!(graph.resynchronizations, []);
        if suffix.len() == 3 {
            let [finding] = graph.index_storage_findings.as_slice() else {
                panic!("expected the complete malformed locator to retain its class");
            };
            assert_eq!(finding.offset, intact.len());
            assert_eq!(finding.item, IndexStorageItem::Locator);
            assert!(matches!(finding.problem, IndexStorageProblem::Malformed(_)));
            assert_eq!(graph.opaque_items.len(), 0);
        }
    }
}

#[test]
fn repaired_data_requires_rechecking_its_frame_with_the_shared_budget() {
    use purrdf_lex::cbor::{self, Value};

    let intact = include_bytes!("fixtures/v2/P5/parity-base.bin");
    let mut damaged = intact.to_vec();
    damaged[479] ^= 1;
    let mut capacity = ReadCapacity::default();
    for budget in [673, 674] {
        capacity.payload.decoded_bytes_per_read = budget;
        let ReadGraph::Second(graph) = read(&damaged, capacity).unwrap() else {
            panic!("the fixture opens a generation 2 file");
        };
        let [mismatch, repair] = graph.parity_findings.as_slice() else {
            panic!(
                "expected a data mismatch and a repair outcome: {:?}",
                graph.parity_findings
            );
        };
        assert_eq!(
            (mismatch.offset, mismatch.kind),
            (481, ParityFindingKind::DataMismatch(1))
        );
        let wire = graph
            .frame_wire
            .iter()
            .find(|wire| wire.offset == mismatch.offset)
            .unwrap();
        let findings: Vec<_> = graph
            .frame_parity_findings(wire.segment, wire.position)
            .unwrap()
            .collect();
        let mut encoded = Vec::new();
        wire.write_read_result(
            fixture_v2::FrameRecordParts {
                signatures: &[],
                rebuilds: &[],
                findings: &findings,
            },
            &mut encoded,
        )
        .unwrap();
        let record = cbor::decode_deterministic(&encoded, cbor::Limits::default()).unwrap();
        let some = |n: u64| Value::Array(vec![2_u64.into(), n.into()]);
        let absent = || Value::Array(vec![1_u64.into()]);
        let finding = |code: u64, reason: Option<u64>, count: Option<u64>| {
            Value::Array(vec![
                code.into(),
                reason.map_or_else(absent, some),
                absent(),
                some(wire.position as u64),
                absent(),
                absent(),
                count.map_or_else(absent, some),
            ])
        };
        let expected = Value::Array(vec![
            finding(31, Some(40), Some(1)),
            if budget == 674 {
                finding(35, None, Some(1))
            } else {
                finding(34, Some(43), None)
            },
        ]);
        assert_eq!(record.as_array().unwrap().last(), Some(&expected));
        if budget == 674 {
            assert_eq!(repair.kind, ParityFindingKind::Repaired(1));
            assert_eq!(graph.repaired.as_deref(), Some(intact.as_slice()));
        } else {
            assert_eq!(
                repair.kind,
                ParityFindingKind::RepairFailed(ParityRepairFailure::VerifyFailed)
            );
            assert_eq!(graph.repaired, None);
        }
    }
}

#[test]
fn a_damaged_ordinary_payload_remains_opaque_through_parity_repair() {
    let intact = include_bytes!("fixtures/v2/P5/parity-base.bin");
    let (blob_offset, damaged) = damage_first_payload(intact);

    let graph = second(&damaged);
    let [failure] = graph.frame_failures.as_slice() else {
        panic!("expected the original blob payload failure");
    };
    assert_eq!(failure.offset, blob_offset);
    assert!(matches!(
        failure.failure,
        ReadFailure::PayloadDamage(PayloadDamage::PayloadDigest)
    ));
    assert!(graph.blobs.is_empty());
    assert_eq!(graph.repaired.as_deref(), Some(intact.as_slice()));
    let repaired = second(graph.repaired.as_deref().unwrap());
    assert_eq!(repaired.blobs.len(), 1);
    assert_eq!(repaired.frame_failures.len(), 0);
}

#[test]
fn a_formed_capacity_refusal_reserves_unreadable_terms_for_later_rows() {
    use fixture_v2::forward::{FrameFold, OpaqueReason};
    use fixture_v2::{FrameRecordParts, FrameType};
    use purrdf_lex::cbor::{self, Value};

    let bytes = &registry::linked_segment(
        include_bytes!("fixtures/v2/P7/canonical__compaction__formed-refused.bin"),
        3,
    );
    let accepted = second(bytes);
    let fold_at = |graph: &RdfGraph<'_>, kind| {
        graph
            .frame_wire
            .iter()
            .find(|frame| frame.frame_type == Some(kind))
            .unwrap()
            .fold
    };
    assert_eq!(
        fold_at(&accepted, FrameType::Terms as u64),
        FrameFold::Folded
    );
    assert_eq!(accepted.into_complete_rdf().unwrap().lines().count(), 1);

    let capacity = ReadCapacity {
        formed_bytes: 8,
        ..ReadCapacity::default()
    };
    let ReadGraph::Second(graph) = read(bytes, capacity).unwrap() else {
        panic!("expected a generation 2 graph with held rows");
    };
    assert!(graph.rdf.has_held_rows());
    assert_eq!(graph.rdf.lines().count(), 0);
    assert!(matches!(
        graph.frame_failures.as_slice(),
        [terms, row]
            if matches!(terms.failure, ReadFailure::Content(ContentError::FormedCapacity(9)))
                && matches!(row.failure, ReadFailure::Rows(findings) if findings.opaque_term)
    ));
    assert_eq!(graph.left_out, 1);
    assert_eq!(
        fold_at(&graph, FrameType::Terms as u64),
        FrameFold::Opaque(OpaqueReason::ExceedsCapacity)
    );
    assert_eq!(fold_at(&graph, FrameType::Quads as u64), FrameFold::Folded);
    let terms = graph
        .frame_wire
        .iter()
        .find(|frame| frame.frame_type == Some(FrameType::Terms as u64))
        .unwrap();
    let mut record = Vec::new();
    let findings: Vec<_> = graph
        .frame_content_findings(terms.segment, terms.position)
        .unwrap()
        .collect();
    terms
        .write_read_result(
            FrameRecordParts {
                signatures: &[],
                rebuilds: &[],
                findings: &findings,
            },
            &mut record,
        )
        .unwrap();
    let record = cbor::decode_deterministic(&record, cbor::Limits::default()).unwrap();
    let absent = Value::Array(vec![1_u64.into()]);
    let present = |value: u64| Value::Array(vec![2_u64.into(), value.into()]);
    let expected = Value::Array(vec![
        20_u64.into(),
        present(90),
        absent,
        present(terms.position as u64),
        present(terms.offset as u64),
        present(terms.length as u64),
        present(9),
    ]);
    assert_eq!(
        record.as_array().unwrap()[10]
            .as_array()
            .unwrap()
            .as_slice(),
        &[expected]
    );
    assert!(matches!(
        graph.into_complete_rdf().unwrap_err().failure,
        ReadFailure::Content(ContentError::FormedCapacity(9))
    ));
}

#[test]
fn a_malformed_terms_frame_leaves_formed_capacity_for_later_definitions() {
    let bytes = include_bytes!("fixtures/v2/P3/terms-formed-malformed-first.bin");
    let capacity = ReadCapacity {
        formed_bytes: 5,
        ..ReadCapacity::default()
    };
    let ReadGraph::Second(graph) = read(bytes, capacity).unwrap() else {
        panic!("expected a generation 2 graph with later readable terms");
    };
    assert!(graph.rdf.terms().next().is_some());
    assert!(matches!(
        graph.frame_failures.as_slice(),
        [error]
            if matches!(
                error.failure,
                ReadFailure::Content(ContentError::Malformed(wire))
                    if wire.reason == MalformedReason::InconsistentCounts
            )
    ));
}

#[test]
fn a_damaged_terms_payload_reserves_the_ids_named_by_later_rows() {
    let source =
        include_bytes!("fixtures/v2/P5/recovery-parity-in-resync-segment.undelimitable.bin");
    let intact = &source[..209];
    assert_eq!(second(intact).rdf.lines().count(), 1);
    let (terms_offset, damaged) = damage_first_payload(intact);
    let graph = second(&damaged);
    assert!(graph.rdf.has_held_rows());
    assert_eq!(graph.rdf.lines().count(), 0);
    let [terms, rows] = graph.frame_failures.as_slice() else {
        panic!("expected the terms digest failure and the held row");
    };
    assert_eq!(terms.offset, terms_offset);
    assert_eq!(rows.offset, 114);
    assert!(matches!(
        terms.failure,
        ReadFailure::PayloadDamage(PayloadDamage::PayloadDigest)
    ));
    assert!(matches!(&rows.failure, ReadFailure::Rows(finding)
        if finding.opaque_term && !finding.forward_reference));
    drop(graph);

    let mut longer = damaged;
    longer.push(0);
    let stopped = second_at_capacity(
        &longer,
        ReadCapacity {
            items: 3,
            ..ReadCapacity::default()
        },
    );
    assert_eq!(stopped.end, FileEnd::NotRead);
    assert_eq!(stopped.left_out, 1);
    assert!(matches!(
        stopped.frame_failures.as_slice(),
        [error] if matches!(error.failure, ReadFailure::PayloadDamage(PayloadDamage::PayloadDigest))
    ));
}

#[test]
fn a_complete_opaque_item_puts_the_dictionary_in_doubt_after_the_scan() {
    let source =
        include_bytes!("fixtures/v2/P5/recovery-parity-in-resync-segment.undelimitable.bin");
    let intact = &source[..209];
    let row_offset = 114;
    let mut damaged = intact[..row_offset].to_vec();
    damaged.push(0);
    damaged.extend_from_slice(&intact[row_offset..]);

    let mut capacity = ReadCapacity {
        items: 4,
        ..ReadCapacity::default()
    };
    let ReadGraph::Second(graph) = read(&damaged, capacity).unwrap() else {
        panic!("expected the opaque item to count once");
    };
    let [item] = graph.opaque_items.as_slice() else {
        panic!("expected the unclassified complete item to be retained");
    };
    assert_eq!(item.offset, row_offset);
    assert!(matches!(
        item.failure,
        ReadFailure::Classification(MalformedReason::WrongType)
    ));
    assert!(graph.rdf.has_held_rows());
    assert_eq!(graph.rdf.lines().count(), 0);
    let [rows] = graph.frame_failures.as_slice() else {
        panic!("expected the later quad frame to hold its rows");
    };
    assert_eq!(rows.offset, row_offset + 1);
    assert!(matches!(&rows.failure, ReadFailure::Rows(finding)
        if finding.opaque_term && !finding.forward_reference));

    capacity.items -= 1;
    let graph = second_at_capacity(&damaged, capacity);
    assert_eq!(graph.end, FileEnd::NotRead);
    assert_eq!(graph.opaque_items[0].offset, row_offset);
    assert_eq!(graph.rdf.terms().len(), 0);
    let item_refusal = graph.item_refusal.unwrap();
    assert_eq!(
        (item_refusal.offset, item_refusal.limit),
        (row_offset + 1, 3)
    );
    assert_eq!(item_refusal.length, damaged.len() - item_refusal.offset);
    let refusal = graph.into_complete_rdf().unwrap_err();
    assert_eq!(refusal.offset, row_offset + 1);
    let fields = purrdf_testkit::error_capture::Capture::read(&refusal).child("failure");
    use purrdf_hash::error::ErrorValue;
    assert_eq!(fields.code, "gts-v2-read-item-capacity");
    assert!(matches!(fields.field("limit"), ErrorValue::Unsigned(3)));
    assert!(
        matches!(fields.field("boundary"), ErrorValue::ByteCount(value) if value==item_refusal.boundary as u128)
    );
    assert!(
        matches!(fields.field("length"), ErrorValue::ByteCount(value) if value==item_refusal.length as u128)
    );
}

fn damage_first_payload(intact: &[u8]) -> (usize, Vec<u8>) {
    let offset = Item::first(intact).unwrap().unwrap().bytes().len();
    (offset, damage_payload_at(intact, offset))
}

fn damage_payload_at(intact: &[u8], offset: usize) -> Vec<u8> {
    let frame = Item::first(&intact[offset..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let payload = frame.field(FrameField::Payload);
    let last_payload_byte = payload.as_ptr().addr() - intact.as_ptr().addr() + payload.len() - 1;
    let mut damaged = intact.to_vec();
    damaged[last_payload_byte] ^= 1;
    damaged
}

#[test]
fn a_parity_candidate_resumes_across_a_lost_item_and_repairs_its_bytes() {
    let intact = include_bytes!("fixtures/v2/P5/parity-base.bin");
    let intact_graph = second(intact);
    let index_offset = intact_graph.index_checks[0].offset;
    let parity_offset = 481;
    let mut damaged = intact.to_vec();
    damaged[index_offset] = 0xff;
    let graph = second(&damaged);
    let [recovery] = graph.parity_recoveries.as_slice() else {
        panic!("expected the parity frame to resume its own segment");
    };
    assert_eq!(recovery.offset, parity_offset);
    assert!(recovery.detached);
    let ordinary = intact_graph
        .frame_wire
        .iter()
        .find(|wire| wire.offset == parity_offset)
        .unwrap();
    let rescanned = graph
        .frame_wire
        .iter()
        .find(|wire| wire.offset == parity_offset)
        .unwrap();
    assert_eq!(rescanned, ordinary);
    assert_eq!(rescanned.link, LinkState::Linked);
    assert_eq!(rescanned.payload, PayloadOutcome::Verified);
    assert_eq!(
        recovery.damage,
        FramingDamage::Undelimitable {
            offset: index_offset,
            length: parity_offset - index_offset,
        }
    );
    assert_eq!(
        graph.framing_findings().unwrap(),
        [purrdf_gts::v2::FileFinding::Damage(recovery.damage)]
    );
    assert_eq!(graph.blobs.len(), 1);
    assert!(graph.index_checks.is_empty());
    assert_eq!(graph.repaired.as_deref(), Some(intact.as_slice()));

    let mut limits = ReadLimits::default();
    limits.second_generation_nesting_depth = 4;
    let ReadGraph::Second(graph) = read_with_limits(&damaged, limits).unwrap() else {
        panic!("the bounded reader admits the parity candidate at its structural depth");
    };
    assert_eq!(graph.parity_recoveries.len(), 1);
    limits.second_generation_nesting_depth -= 1;
    let error = read_with_limits(&damaged, limits).unwrap_err();
    assert!(matches!(
        error.failure,
        ReadFailure::ItemDepth {
            required: 4,
            limit: 3,
            ..
        }
    ));

    let decoy_depth = 8;
    let mut decoy = vec![0x8b];
    decoy.extend(std::iter::repeat_n(0x81, decoy_depth));
    decoy.push(0);
    let mut with_decoy = damaged[..=index_offset].to_vec();
    with_decoy.extend_from_slice(&decoy);
    with_decoy.extend_from_slice(&damaged[index_offset + 1..]);
    limits.second_generation_nesting_depth = 4;
    let ReadGraph::Second(graph) = read_with_limits(&with_decoy, limits).unwrap() else {
        panic!("a non-parity decoy must not preempt the later parity candidate");
    };
    assert_eq!(
        graph.parity_recoveries[0].offset,
        parity_offset + decoy.len()
    );

    let mut capacity = ReadCapacity::default();
    for limit in [588, 589] {
        capacity.payload.decoded_bytes_per_read = limit;
        let ReadGraph::Second(graph) = read(&damaged, capacity).unwrap() else {
            panic!("expected the parity candidate to continue the segment");
        };
        assert_eq!(graph.parity_recoveries.len(), 1);
        let expected = (limit == 589).then_some(intact.as_slice());
        assert_eq!(graph.repaired.as_deref(), expected);
    }

    let index = Item::first(&intact[index_offset..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let mut claim = index.field(FrameField::Content);
    assert_eq!(head::read_argument(&mut claim, head::ARRAY), Some(2));
    assert!(head::read_argument(&mut claim, head::UNSIGNED).is_some());
    let retained_head = head::read_bytes(&mut claim).unwrap().try_into().unwrap();
    let parity_anchor = index
        .field(FrameField::Identifier)
        .strip_prefix(&[0x58, 32])
        .unwrap()
        .try_into()
        .unwrap();
    for (previous_head, valid) in [(retained_head, true), (parity_anchor, false)] {
        let mut next_segment = damaged.clone();
        write_header(
            &mut next_segment,
            None,
            None,
            Some(Lineage {
                previous_head,
                ordinal: NonZeroU64::MIN,
            }),
        )
        .unwrap();
        let graph = second(&next_segment);
        let finding = graph
            .lineage_findings
            .iter()
            .find(|(offset, _)| *offset == damaged.len())
            .map(|(_, finding)| *finding);
        assert_eq!(finding, (!valid).then_some(LineageFinding::HeadMismatch));
    }
}

#[test]
fn parity_recovery_uses_the_resync_opener_and_counts_each_region_as_one_item() {
    let incomplete =
        include_bytes!("fixtures/v2/P5/recovery-parity-in-resync-segment.incomplete-item.bin");
    let undelimitable =
        include_bytes!("fixtures/v2/P5/recovery-parity-in-resync-segment.undelimitable.bin");
    let mut repaired = None;
    for (bytes, torn) in [
        (incomplete.as_slice(), true),
        (undelimitable.as_slice(), false),
    ] {
        let mut capacity = ReadCapacity {
            items: 6,
            ..ReadCapacity::default()
        };
        let ReadGraph::Second(graph) = read(bytes, capacity).unwrap() else {
            panic!("expected a recovered generation 2 segment");
        };
        assert_eq!(graph.resynchronizations, []);
        let [recovery] = graph.parity_recoveries.as_slice() else {
            panic!("expected one accepted parity candidate");
        };
        assert_eq!(recovery.offset, 586);
        assert!(recovery.detached);
        assert_eq!(
            recovery.damage,
            FramingDamage::Undelimitable {
                offset: 274,
                length: 312,
            }
        );
        assert!(graph.parity_findings.iter().any(|finding| {
            finding.offset == 586 && finding.kind == ParityFindingKind::Repaired(1)
        }));
        let output = graph.repaired.unwrap();
        assert_eq!(second(&output).parity_recoveries, []);
        assert_eq!(repaired.get_or_insert_with(|| output.clone()), &output);

        capacity.items -= 1;
        let ReadGraph::Second(graph) = read(bytes, capacity).unwrap() else {
            panic!("expected the checked prefix at the item limit");
        };
        let offset = 274;
        let length = bytes.len() - offset;
        let tail = if torn {
            FramingDamage::TornTail { offset, length }
        } else {
            FramingDamage::Undelimitable { offset, length }
        };
        assert_eq!(graph.framing_tail, Some(tail));
        assert_eq!(graph.parity_recoveries, []);
    }

    let mut capacity = ReadCapacity::default();
    capacity.payload.decoded_bytes_per_read = 462;
    let ReadGraph::Second(graph) = read(incomplete, capacity).unwrap() else {
        panic!("expected the checked prefix after the parity candidate was refused");
    };
    let refusal = graph.recovery_refusal.unwrap();
    let length = Item::first(&incomplete[586..])
        .unwrap()
        .unwrap()
        .bytes()
        .len();
    assert_eq!(
        (
            refusal.segment,
            refusal.position,
            refusal.offset,
            refusal.length,
            refusal.requested_total
        ),
        (1, 1, 586, length, 463)
    );
    assert_eq!(
        graph.framing_tail,
        Some(FramingDamage::TornTail {
            offset: 274,
            length: incomplete.len() - 274,
        })
    );
    assert_eq!(graph.parity_recoveries, []);
    capacity.payload.decoded_bytes_per_read = 463;
    let ReadGraph::Second(graph) = read(incomplete, capacity).unwrap() else {
        panic!("expected the candidate to pass at the budget boundary");
    };
    assert!(graph.recovery_refusal.is_none());
    assert_eq!(graph.parity_recoveries.len(), 1);
}

#[test]
fn recovery_accepts_whichever_valid_candidate_is_earlier() {
    let intact = include_bytes!("fixtures/v2/P5/parity-base.bin");
    let index = second(intact).index_checks[0].offset;
    let parity = 481;
    let mut damaged = intact.to_vec();
    damaged[index] = 0xff;
    let mut resync_first = damaged[..=index].to_vec();
    resync_first.extend(resync_opener_at(u16::try_from(index + 1).unwrap()));
    resync_first.extend_from_slice(&intact[parity..]);
    let graph = second(&resync_first);
    assert_eq!(graph.parity_recoveries, []);
    let [opener] = graph.resynchronizations.as_slice() else {
        panic!("expected the earlier resync opener to end the lost region");
    };
    assert_eq!(opener.offset, index + 1);

    let mut limits = ReadLimits::default();
    limits.second_generation_nesting_depth = 4;
    let ReadGraph::Second(graph) = read_with_limits(&resync_first, limits).unwrap() else {
        panic!("the bounded reader admits the later resync opener at its structural depth");
    };
    assert_eq!(graph.resynchronizations[0].offset, index + 1);
    limits.second_generation_nesting_depth -= 1;
    let error = read_with_limits(&resync_first, limits).unwrap_err();
    assert!(matches!(
        error.failure,
        ReadFailure::ItemDepth {
            required: 4,
            limit: 3,
            ..
        }
    ));

    damaged.extend(resync_opener_at(u16::try_from(intact.len()).unwrap()));
    let graph = second(&damaged);
    assert_eq!(graph.resynchronizations, []);
    let [recovery] = graph.parity_recoveries.as_slice() else {
        panic!("expected the earlier parity frame to end the lost region");
    };
    assert_eq!(recovery.offset, parity);
}

#[test]
fn a_broken_transparent_copy_does_not_hide_the_placed_parity_or_spend_an_extra_item() {
    let bytes = include_bytes!("fixtures/v2/P5/parity-broken-copy-no-first.bin");
    let capacity = ReadCapacity {
        items: 5,
        ..ReadCapacity::default()
    };
    let ReadGraph::Second(graph) = read(bytes, capacity).unwrap() else {
        panic!("the fixture opens a generation 2 file");
    };
    assert!(matches!(graph.rdf.lines().next(), Some(Line::Quad(..))));
    let [finding] = graph.parity_findings.as_slice() else {
        panic!(
            "expected damage to the first parity frame: {:?}",
            graph.parity_findings
        );
    };
    assert_eq!(finding.offset, 209);
    assert_eq!(finding.kind, ParityFindingKind::Damaged);

    let first_parity = Item::first(&bytes[209..]).unwrap().unwrap();
    let mut without_broken_copy = bytes[..209].to_vec();
    without_broken_copy.extend_from_slice(&bytes[209 + first_parity.bytes().len()..]);
    assert_eq!(second(&without_broken_copy).parity_findings, []);

    let mut two_broken_copies = bytes[..209].to_vec();
    two_broken_copies.extend_from_slice(first_parity.bytes());
    two_broken_copies.extend_from_slice(&bytes[209..]);
    let capacity = ReadCapacity {
        items: 6,
        ..capacity
    };
    let ReadGraph::Second(graph) = read(&two_broken_copies, capacity).unwrap() else {
        panic!("the input opens a generation 2 file");
    };
    assert_eq!(graph.parity_findings.len(), 2);
    assert!(
        graph
            .parity_findings
            .iter()
            .all(|finding| finding.kind == ParityFindingKind::Damaged)
    );
}

#[test]
fn changing_ordinary_storage_makes_short_parity_stale_before_the_shard_check() {
    let bytes = include_bytes!("fixtures/v2/P5/parity-broken-copy-no-first.bin");
    let signed = include_bytes!("fixtures/v2/P1/parity-signature.bin");
    let mut tail = signed.as_slice();
    let signatures = loop {
        let item = Item::first(tail).unwrap().expect("a signed frame");
        tail = &tail[item.bytes().len()..];
        if let Some(frame) = item.frame().unwrap() {
            let signatures = frame.field(FrameField::Signatures);
            if signatures != [0x80] {
                break signatures;
            }
        }
    };
    // The last ordinary frame ends in an empty signature list. Changing it
    // preserves the ordinary identifier and parity anchor but extends S.
    assert_eq!(bytes[208], 0x80);
    let first_parity = Item::first(&bytes[209..]).unwrap().unwrap();
    let mut rewritten = bytes[..208].to_vec();
    rewritten.extend_from_slice(signatures);
    let parity_start = rewritten.len();
    rewritten.extend_from_slice(&bytes[209 + first_parity.bytes().len()..]);

    let graph = second(&rewritten);
    let [stale, tail] = graph.parity_findings.as_slice() else {
        panic!(
            "expected stale parity and an unprotected tail: {:?}",
            graph.parity_findings
        );
    };
    assert_eq!(
        (stale.offset, stale.kind),
        (parity_start, ParityFindingKind::Stale)
    );
    assert_eq!(
        (tail.offset, tail.kind),
        (11, ParityFindingKind::UnprotectedTail(parity_start - 11))
    );
}

#[test]
fn damaged_parity_leaves_a_logical_tail_after_the_opener() {
    use purrdf_lex::cbor;

    let bytes = include_bytes!(
        "fixtures/v2/P5/parity-condition-six-first-by-case.own-version-geometry-zero.bin"
    );
    let mut limits = ReadLimits::default();
    limits.labelling = Some(fixture_v2::ReadLabellingLimits::default());
    let ReadGraph::Second(graph) = read_with_limits(bytes, limits).unwrap() else {
        panic!("the fixture is a generation 2 segment");
    };
    let [first, second, tail] = graph.parity_findings.as_slice() else {
        panic!(
            "expected damage to both parity frames and an unprotected tail: {:?}",
            graph.parity_findings
        );
    };
    assert_eq!(
        (first.offset, first.kind),
        (209, ParityFindingKind::Damaged)
    );
    assert_eq!(
        (second.offset, second.kind),
        (762, ParityFindingKind::Damaged)
    );
    assert_eq!(
        (tail.offset, tail.kind),
        (11, ParityFindingKind::UnprotectedTail(198))
    );
    let segment = graph.segments_with_extents().next().unwrap();
    let tail = graph.unprotected_tail(&segment).unwrap();
    let mut record = Vec::new();
    tail.write(&mut record).unwrap();
    // Code 36, no reason, subject or position, physical offset 11,
    // logical length 198, and no count.
    assert_eq!(
        record,
        [
            0x87, 0x18, 36, 0x81, 1, 0x81, 1, 0x81, 1, 0x82, 2, 11, 0x82, 2, 0x18, 198, 0x81, 1
        ]
    );

    let mut report = Vec::new();
    graph.write_file_read_result(&mut report).unwrap();
    let report = cbor::decode_deterministic(&report, cbor::Limits::DEFAULT).unwrap();
    let segment = report.as_array().unwrap()[1].as_array().unwrap()[0]
        .as_array()
        .unwrap();
    let damaged_offsets: Vec<_> = segment[16]
        .as_array()
        .unwrap()
        .iter()
        .map(|frame| frame.as_array().unwrap())
        .filter(|frame| {
            frame[10]
                .as_array()
                .unwrap()
                .iter()
                .any(|finding| finding.as_array().unwrap()[0] == 30_u64.into())
        })
        .map(|frame| frame[1].clone())
        .collect();
    assert_eq!(damaged_offsets, [209_u64.into(), 762_u64.into()]);
}

#[test]
fn legacy_opener_delegates_the_entire_input() {
    let bytes = include_bytes!("fixtures/v2/P9/reader__first-and-second.bin");
    let expected = purrdf_gts::reader::read(bytes, true, None);
    let ReadGraph::First(actual) = read(bytes, ReadCapacity::default()).unwrap() else {
        panic!("the fixture opens a generation 1 file");
    };
    assert_eq!(actual.terms, expected.terms);
    assert_eq!(actual.quads, expected.quads);
    assert_eq!(actual.segment_heads, expected.segment_heads);
    assert_eq!(
        format!("{:?}", actual.diagnostics),
        format!("{:?}", expected.diagnostics)
    );

    let mut limits = ReadLimits::default();
    limits.second_generation.items = 0;
    limits.first_generation.encoded_input_bytes = bytes.len();
    assert!(matches!(
        read_with_limits(bytes, limits).unwrap(),
        ReadGraph::First(_)
    ));
    limits.first_generation.encoded_input_bytes -= 1;
    let error = read_with_limits(bytes, limits).unwrap_err();
    let ReadFailure::FirstGenerationCapacity(refusal) = error.failure else {
        panic!("expected the generation 1 input-byte capacity refusal");
    };
    assert_eq!(
        (
            refusal.resource,
            refusal.required,
            refusal.limit,
            refusal.usage.encoded_input_bytes,
        ),
        (
            GtsReadResource::EncodedInputBytes,
            bytes.len(),
            bytes.len() - 1,
            bytes.len(),
        )
    );
}

#[test]
fn the_whole_envelope_passes_through_the_original_legacy_result() {
    use fixture_v2::{SignatureInputs, read_core_with_dispatch};
    use purrdf_lex::cbor::{self, Value};

    let bytes = include_bytes!("fixtures/v2/P9/reader__first-and-second.bin");
    let direct = purrdf_gts::reader::read(bytes, true, None);
    let signatures = SignatureInputs::default();
    let result = read_core_with_dispatch(bytes, ReadLimits::default(), &signatures, None).unwrap();
    let encoded_legacy = vec![0, 0xff, 0x42];
    let mut record = Vec::new();
    result
        .write_read_result(&mut record, |graph| {
            assert_eq!(format!("{graph:?}"), format!("{direct:?}"));
            Ok(encoded_legacy.clone())
        })
        .unwrap();
    let record = cbor::decode_deterministic(&record, cbor::Limits::default()).unwrap();
    let fields = record.as_array().unwrap();
    assert_eq!(fields[0], 2_u64.into());
    assert_eq!(fields[2], Value::Array(Vec::new()));
    assert_eq!(
        fields[6],
        Value::Array(vec![1_u64.into(), Value::Bytes(encoded_legacy)])
    );
}

#[test]
fn second_only_whole_dispatch_stops_at_the_first_legacy_item() {
    use fixture_v2::{
        FileFinding, SignatureInputs, WholeFileRead, read_second_only_with_file_outcome,
        read_with_file_outcome,
    };
    use purrdf_lex::cbor;

    // This is the same frozen input used for both P9 reader claims.
    let legacy = include_bytes!("fixtures/v2/P9/reader__first-and-second.bin");
    let signatures = SignatureInputs::default();
    let limits = ReadLimits::default();
    let result = read_second_only_with_file_outcome(legacy, limits, &signatures, None).unwrap();
    let WholeFileRead::Unopened(unopened) = &result else {
        panic!("a second-only reader must not open a generation 1 file");
    };
    assert_eq!(
        unopened.finding(),
        FileFinding::UnsupportedGeneration { length: 162 }
    );
    let report = encode_whole_file(&result);
    let fields = report.as_array().unwrap();
    assert_eq!(fields[0], 1_u64.into());
    let expected =
        purrdf_hash::hex::decode("870280818703810181018101820200820218a2810181018201000400")
            .unwrap();
    // The body is the frozen result. The reader still advertises its own
    // registry version and profile capabilities in the envelope.
    assert_eq!(
        fields[6],
        cbor::decode_deterministic(&expected, cbor::Limits::DEFAULT).unwrap()
    );

    let v2 = include_bytes!("fixtures/v2/P7/file-end-at-valid-commit.bin");
    let only = encode_whole_file(
        &read_second_only_with_file_outcome(v2, limits, &signatures, None).unwrap(),
    );
    let both = encode_whole_file(&read_with_file_outcome(v2, limits, &signatures, None).unwrap());
    assert_eq!(only.as_array().unwrap()[0], 1_u64.into());
    assert_eq!(both.as_array().unwrap()[0], 2_u64.into());
    assert_eq!(
        &only.as_array().unwrap()[1..],
        &both.as_array().unwrap()[1..]
    );
}

#[test]
fn generation_detection_bounds_opener_bytes_work_and_depth() {
    let bytes = include_bytes!("fixtures/v2/P9/reader__first-and-second.bin");
    let opener_bytes = Item::first(bytes).unwrap().unwrap().bytes().len();
    let mut limits = ReadLimits::default();
    limits.detection.encoded_opener_bytes = opener_bytes;
    limits.detection.work = usize::MAX;
    assert!(matches!(
        read_with_limits(bytes, limits).unwrap(),
        ReadGraph::First(_)
    ));

    limits.detection.encoded_opener_bytes -= 1;
    let error = read_with_limits(bytes, limits).unwrap_err();
    assert!(matches!(
        error.failure,
        ReadFailure::DetectionBytes { required, limit, .. }
            if required == opener_bytes && limit == opener_bytes - 1
    ));
    limits.detection.encoded_opener_bytes = 0;
    let error = read_with_limits(bytes, limits).unwrap_err();
    assert!(matches!(
        error.failure,
        ReadFailure::DetectionBytes {
            required: 1,
            limit: 0,
            ..
        }
    ));

    let mut tagged_opener = vec![0xd9, 0xd9, 0xf7, 0xa2, 0x61, b'a', 0x58, 0x40];
    tagged_opener.extend(std::iter::repeat_n(0, 64));
    tagged_opener.extend_from_slice(&[0x61, b'v', 0x01]);
    let tagged_work = tagged_opener.len() * DetectionCapacity::OPENER_WORK_PER_BYTE;
    limits.detection.encoded_opener_bytes = usize::MAX;
    limits.detection.work = tagged_work;
    assert!(matches!(
        read_with_limits(&tagged_opener, limits).unwrap(),
        ReadGraph::First(_)
    ));
    limits.detection.work -= 1;
    let error = read_with_limits(&tagged_opener, limits).unwrap_err();
    assert!(matches!(
        error.failure,
        ReadFailure::DetectionWork { required, limit, .. }
            if required == tagged_work && limit == tagged_work - 1
    ));
    limits.detection.work = 0;
    let error = read_with_limits(&tagged_opener, limits).unwrap_err();
    assert!(matches!(
        error.failure,
        ReadFailure::DetectionWork {
            required: 1,
            limit: 0,
            ..
        }
    ));

    let nested_arrays = 4;
    let exact_depth = nested_arrays + 2;
    let mut deep_opener = vec![0xa2, 0x61, b'a'];
    deep_opener.extend(std::iter::repeat_n(0x81, nested_arrays));
    deep_opener.extend_from_slice(&[0x00, 0x61, b'v', 0x01]);
    limits.detection.encoded_opener_bytes = usize::MAX;
    limits.detection.work = usize::MAX;
    limits.detection.nesting_depth = exact_depth;
    assert!(matches!(
        read_with_limits(&deep_opener, limits).unwrap(),
        ReadGraph::First(_)
    ));
    limits.detection.nesting_depth -= 1;
    let error = read_with_limits(&deep_opener, limits).unwrap_err();
    assert!(matches!(
        &error.failure,
        ReadFailure::DetectionDepth { required, limit, .. }
            if *required == exact_depth && *limit == exact_depth - 1
    ));
    let cause = std::error::Error::source(&error)
        .and_then(|source| source.downcast_ref::<StructuralError>())
        .expect("the native structural depth refusal remains inspectable");
    assert_eq!(
        cause.kind(),
        DecodeErrorKind::Depth {
            limit: exact_depth - 1
        }
    );
    limits.detection.nesting_depth = 0;
    let error = read_with_limits(&deep_opener, limits).unwrap_err();
    assert!(matches!(
        error.failure,
        ReadFailure::DetectionDepth {
            required: 1,
            limit: 0,
            ..
        }
    ));

    let recovered = include_bytes!("fixtures/v2/P1/resync-first-byte-foreign.whole.bin");
    limits.detection.nesting_depth = 3;
    assert!(matches!(
        read_with_limits(recovered, limits).unwrap(),
        ReadGraph::Second(_)
    ));
    limits.detection.nesting_depth = 2;
    let error = read_with_limits(recovered, limits).unwrap_err();
    assert!(matches!(
        error.failure,
        ReadFailure::DetectionDepth {
            required: 3,
            limit: 2,
            ..
        }
    ));

    limits.detection.nesting_depth = 3;
    limits.second_generation_nesting_depth = 2;
    let error = read_with_limits(recovered, limits).unwrap_err();
    assert!(matches!(
        error.failure,
        ReadFailure::ItemDepth {
            required: 3,
            limit: 2,
            ..
        }
    ));
}

#[test]
fn bounded_recovery_and_body_framing_apply_their_nesting_limits() {
    let source = include_bytes!("fixtures/v2/P1/resync-first-item-torn.whole.bin");
    let opener_len = Item::first(source).unwrap().unwrap().bytes().len();
    let held_len = Item::first(&source[opener_len..])
        .unwrap()
        .unwrap()
        .bytes()
        .len();
    let held_depth = held_len - 1;
    let mut deep_held = vec![0x81; held_depth];
    deep_held.push(0);
    let mut damaged = source.to_vec();
    damaged[opener_len..opener_len + held_len].copy_from_slice(&deep_held);

    let mut limits = ReadLimits::default();
    limits.detection.nesting_depth = held_depth + 1;
    assert!(matches!(
        read_with_limits(source, limits).unwrap(),
        ReadGraph::Second(_)
    ));
    let ReadGraph::Second(graph) = read_with_limits(&damaged, limits).unwrap() else {
        panic!("the bounded reader recognizes generation 2");
    };
    assert!(
        graph
            .frame_failures
            .iter()
            .any(|error| matches!(error.failure, ReadFailure::BrokenLink))
    );
    limits.detection.nesting_depth -= 1;
    let error = read_with_limits(&damaged, limits).unwrap_err();
    assert!(matches!(
        &error.failure,
        ReadFailure::DetectionDepth { required, limit, .. }
            if *required == held_depth + 1 && *limit == held_depth
    ));

    let mut body = include_bytes!("fixtures/v2/P1/header-minimal.bin").to_vec();
    let body_depth = 8;
    body.extend(std::iter::repeat_n(0x81, body_depth));
    body.push(0);
    limits = ReadLimits::default();
    limits.second_generation_nesting_depth = body_depth + 1;
    assert!(matches!(
        read_with_limits(&body, limits).unwrap(),
        ReadGraph::Second(_)
    ));
    limits.second_generation_nesting_depth -= 1;
    let error = read_with_limits(&body, limits).unwrap_err();
    assert!(matches!(
        &error.failure,
        ReadFailure::ItemDepth { required, limit, .. }
            if *required == body_depth + 1 && *limit == body_depth
    ));
    let cause = std::error::Error::source(&error)
        .and_then(|source| source.downcast_ref::<StructuralError>())
        .expect("the native item depth refusal remains inspectable");
    assert_eq!(cause.kind(), DecodeErrorKind::Depth { limit: body_depth });

    let opener = include_bytes!("fixtures/v2/P1/header-minimal.bin");
    limits = ReadLimits::default();
    limits.second_generation_nesting_depth = 3;
    assert!(matches!(
        read_with_limits(opener, limits).unwrap(),
        ReadGraph::Second(_)
    ));
    limits.second_generation_nesting_depth -= 1;
    let error = read_with_limits(opener, limits).unwrap_err();
    assert!(matches!(
        error.failure,
        ReadFailure::ItemDepth {
            required: 3,
            limit: 2,
            ..
        }
    ));
}

#[test]
fn bounded_framing_reports_the_item_start_and_retains_the_native_offset() {
    let opener = include_bytes!("fixtures/v2/P1/header-minimal.bin");
    let mut valid = opener.to_vec();
    valid.extend_from_slice(&[0x82, 0x00, 0x00]);
    assert!(matches!(
        read_with_limits(&valid, ReadLimits::default()).unwrap(),
        ReadGraph::Second(_)
    ));

    let mut malformed = opener.to_vec();
    malformed.extend_from_slice(&[0x82, 0x00, 0xff]);
    let ReadGraph::Second(graph) = read_with_limits(&malformed, ReadLimits::default()).unwrap()
    else {
        panic!("the bounded reader recognizes generation 2");
    };
    let error = graph.into_complete_rdf().unwrap_err();
    assert_eq!(error.offset, opener.len());
    let cause = std::error::Error::source(&error)
        .and_then(|source| source.downcast_ref::<StructuralError>())
        .expect("the malformed body item retains its native framing refusal");
    assert_eq!(cause.offset(), 2);
}

#[test]
fn unopened_file_results_keep_the_first_item_extent() {
    use purrdf_gts::v2::{SignatureInputs, WholeFileRead, read_with_file_outcome};

    let signatures = SignatureInputs::default();
    let opener = include_bytes!("fixtures/v2/P1/header-minimal.bin");
    let mut future = opener.to_vec();
    future[2] = 3;
    future.push(0);
    for (input, expected) in [
        (
            [].as_slice(),
            "87028081870181018101810181018101810181018201000400",
        ),
        (
            &[0x18, 0x18, 0],
            "870280818702810181018101820200820202810181018201000400",
        ),
        (
            future.as_slice(),
            "87028081870381018101810182020082020c810181018201000400",
        ),
        (
            &[0x82, 0x01],
            "870280818709810181018101820200820202810181018201000501",
        ),
        (
            &[0xff, 0],
            "870280818708810181018101820200820202810181018201000600",
        ),
    ] {
        let WholeFileRead::Unopened(result) =
            read_with_file_outcome(input, ReadLimits::default(), &signatures, None).unwrap()
        else {
            panic!("the input must not open a segment");
        };
        let mut record = Vec::new();
        result.write(&mut record).unwrap();
        assert_eq!(record, purrdf_hash::hex::decode(expected).unwrap());
    }

    let recovered = include_bytes!("fixtures/v2/P1/resync-first-item-torn.whole.bin");
    let WholeFileRead::Opened(fixture_v2::OpenedFile {
        graph: ReadGraph::Second(graph),
        ..
    }) = read_with_file_outcome(recovered, ReadLimits::default(), &signatures, None).unwrap()
    else {
        panic!("the initial framing loss must not conceal an accepted resync opener");
    };
    assert!(matches!(graph.rdf.lines().next(), Some(Line::Quad(..))));

    let mut limited = ReadLimits::default();
    limited.second_generation.items = 1;
    for input in [[0, 0], [0, 0xff]] {
        let WholeFileRead::Unopened(result) =
            read_with_file_outcome(&input, limited, &signatures, None).unwrap()
        else {
            panic!("the first item is foreign regardless of the suffix");
        };
        assert_eq!(
            result.finding(),
            purrdf_gts::v2::FileFinding::NotThisFormat { length: 1 }
        );
    }
}

#[test]
fn unopened_read_result_records_the_used_capabilities_and_inputs() {
    use purrdf_gts::v2::{
        HeldKey, ReadLabellingLimits, SignatureInputs, WholeFileRead, read_with_file_outcome,
    };

    let mut limits = ReadLimits::default();
    limits.second_generation.payload.stored_bytes_per_frame = 1;
    limits.second_generation.payload.decoded_bytes_per_frame = 2;
    limits.work.labelling_units = 3;
    limits.work.cryptographic_units = 1000;
    limits.labelling = Some(ReadLabellingLimits {
        lines_per_fold: 4,
        bytes_per_read: 9,
    });
    limits.second_generation.payload.decoded_bytes_per_read = 5;
    limits.second_generation.items = 6;
    limits.second_generation.rebuilt_bytes = 7;
    limits.second_generation.formed_bytes = 8;
    let held = HeldKey {
        key_id: [0x20; 32],
        algorithm: 1,
        public_key: &[1, 2],
    };
    let inputs = SignatureInputs::new(vec![[0x10; 32]; 2], vec![held; 2]);

    let WholeFileRead::Unopened(result) =
        read_with_file_outcome(&[], limits, &inputs, None).unwrap()
    else {
        panic!("an empty input has no segments");
    };
    let mut bytes = Vec::new();
    result.write_read_result(&mut bytes).unwrap();
    let expected = concat!(
        "8702038782010582020882030282040582050b8206118207068b0102031903e8040506070809",
        "01810182815820",
        "1010101010101010101010101010101010101010101010101010101010101010",
        "81835820",
        "2020202020202020202020202020202020202020202020202020202020202020",
        "01420102",
        "87028081870181018101810181018101810181018201000400"
    );
    assert_eq!(bytes, purrdf_hash::hex::decode(expected).unwrap());
}

#[test]
fn a_partial_recovery_scan_does_not_exhaust_the_larger_detection_window() {
    let bytes = [0x00, 0x00, 0x00];
    let mut limits = ReadLimits::default();
    limits.detection.encoded_opener_bytes = 2;
    limits.detection.work = usize::MAX;
    let error = read_with_limits(&bytes, limits).unwrap_err();
    assert!(matches!(
        error.failure,
        ReadFailure::Generation(purrdf_gts::v2::Generation::Unrecognized)
    ));

    limits.detection.encoded_opener_bytes = 1;
    let error = read_with_limits(&bytes, limits).unwrap_err();
    assert!(matches!(
        error.failure,
        ReadFailure::DetectionBytes {
            required: 2,
            limit: 1,
            ..
        }
    ));
}

#[test]
fn undelimitable_remainder_is_outside_the_last_segment() {
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_commit().unwrap();
    let mut bytes = writer.into_inner();
    let boundary = bytes.len();
    bytes.extend([0xff, 0]);

    let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
        panic!("the intact prefix opens a second-generation segment");
    };
    assert_eq!(graph.end, FileEnd::Undelimitable);
    assert_eq!(
        graph.framing_tail,
        Some(FramingDamage::Undelimitable {
            offset: boundary,
            length: 2,
        })
    );
    assert_eq!(graph.left_out, 0);
    assert_eq!(
        graph.segments_with_extents().next().unwrap().bytes,
        0..boundary
    );
}

#[test]
fn scanned_openers_preserve_the_difference_between_torn_and_undelimitable_prefixes() {
    let foreign = include_bytes!("fixtures/v2/P1/resync-first-byte-foreign.whole.bin");
    let torn = include_bytes!("fixtures/v2/P1/resync-first-item-torn.whole.bin");
    for (bytes, opener_offset, prefix, items) in [
        (
            foreign.as_slice(),
            2,
            FramingDamage::Undelimitable {
                offset: 0,
                length: 2,
            },
            4,
        ),
        (
            torn.as_slice(),
            10,
            FramingDamage::TornTail {
                offset: 0,
                length: 10,
            },
            6,
        ),
    ] {
        let capacity = ReadCapacity {
            items,
            ..ReadCapacity::default()
        };
        let ReadGraph::Second(graph) = read(bytes, capacity).unwrap() else {
            panic!("the scanned opener identifies a generation 2 file");
        };
        let [resumed] = graph.resynchronizations.as_slice() else {
            panic!("the input contains one scanned opener");
        };
        assert_eq!(resumed.offset, opener_offset);
        assert_eq!(resumed.damage, Some(prefix));
        assert_eq!(
            graph
                .segments_with_extents()
                .map(|segment| (segment.ordinal, segment.bytes))
                .collect::<Vec<_>>(),
            [(0, opener_offset..bytes.len())]
        );
        assert_eq!(graph.left_out, 1);
        assert!(matches!(graph.rdf.lines().next(), Some(Line::Quad(..))));
        let capacity = ReadCapacity {
            items: items - 1,
            ..capacity
        };
        let graph = second_at_capacity(bytes, capacity);
        assert_eq!(graph.end, FileEnd::NotRead);
        assert_eq!(graph.item_refusal.unwrap().limit, items - 1);
        assert!(matches!(
            graph.into_complete_rdf().unwrap_err().failure,
            ReadFailure::ItemCapacity { .. }
        ));
    }
}

#[test]
fn resync_charges_a_true_place_before_reading_a_truncated_candidate_tail() {
    use purrdf_gts::v2::{FileFinding, SignatureInputs, WholeFileRead, read_with_file_outcome};

    let bytes = include_bytes!("fixtures/v2/P1/resync-first-byte-foreign.whole.bin");
    let start = 2;
    let end = start + Item::first(&bytes[start..]).unwrap().unwrap().bytes().len();
    let truncated = &bytes[..end - 1];
    let mut capacity = ReadCapacity::default();
    capacity.payload.decoded_bytes_per_read = 4_095;
    let refusal = read(truncated, capacity).unwrap_err();
    assert_eq!(refusal.offset, start);
    assert!(matches!(
        refusal.failure,
        ReadFailure::PayloadRefusal(PayloadRefusal::TotalDecoded(4_096))
    ));
    let signatures = SignatureInputs::default();
    let mut limits = ReadLimits::default();
    limits.second_generation = capacity;
    let WholeFileRead::Unopened(report) =
        read_with_file_outcome(truncated, limits, &signatures, None).unwrap()
    else {
        panic!("a refused candidate must not open a segment");
    };
    assert_eq!(
        report.finding(),
        FileFinding::Damage(FramingDamage::Undelimitable {
            offset: 0,
            length: truncated.len(),
        })
    );
    let mut record = Vec::new();
    report
        .recovery_finding()
        .unwrap()
        .write(&mut record)
        .unwrap();
    assert_eq!(
        record,
        purrdf_hash::hex::decode("871482021856810182020082020282021910008202191000").unwrap()
    );

    capacity.payload.decoded_bytes_per_read = 4_096;
    let error = read(truncated, capacity).unwrap_err();
    assert!(matches!(error.failure, ReadFailure::Framing(_)));
    let graph = second_at_capacity(&bytes[..end], capacity);
    assert_eq!(graph.resynchronizations.len(), 1);
    assert_eq!(graph.resynchronizations[0].offset, start);
    assert!(graph.recovery_refusal.is_none());
    limits.second_generation = capacity;
    assert!(matches!(
        read_with_file_outcome(&bytes[..end], limits, &signatures, None).unwrap(),
        WholeFileRead::Opened(fixture_v2::OpenedFile { graph: ReadGraph::Second(graph), .. })
            if graph.resynchronizations.len() == 1
    ));
}

#[test]
fn a_resync_opener_in_a_damaged_prefix_respects_the_read_limits() {
    let bytes = include_bytes!("fixtures/v2/P1/resync-first-byte-foreign.whole.bin");
    let mut limits = ReadLimits::default();
    limits.second_generation.items = 1;
    let error = read_with_limits(bytes, limits).unwrap_err();
    assert_eq!(error.offset, 0);
    assert!(matches!(error.failure, ReadFailure::Framing(_)));

    // Detection consumed its whole work budget, but the item limit prevents
    // the bounded scanner from running, so the original refusal still wins.
    limits.detection.work = 1;
    let error = read_with_limits(bytes, limits).unwrap_err();
    assert!(matches!(error.failure, ReadFailure::Framing(_)));

    // Once scanning is admitted, the same empty recovery window is genuinely
    // exhausted and reports its typed work refusal with the framing cause.
    limits.second_generation.items = 2;
    let error = read_with_limits(bytes, limits).unwrap_err();
    assert!(matches!(
        &error.failure,
        ReadFailure::DetectionWork {
            required,
            limit: 1,
            ..
        } if *required == 1 + DetectionCapacity::RECOVERY_WORK_PER_BYTE
    ));
    let cause = std::error::Error::source(&error)
        .and_then(|source| source.downcast_ref::<StructuralError>())
        .expect("the exhausted empty window retains its malformed framing cause");
    assert!(matches!(cause.kind(), DecodeErrorKind::Malformed(_)));

    limits = ReadLimits::default();
    limits.second_generation.items = 4;
    limits.second_generation.payload.decoded_bytes_per_read = 4095;
    let error = read_with_limits(bytes, limits).unwrap_err();
    assert_eq!(error.offset, 2);
    assert!(matches!(
        error.failure,
        ReadFailure::PayloadRefusal(PayloadRefusal::TotalDecoded(4096))
    ));

    limits.second_generation.payload = ReadCapacity::default().payload;
    let opener_end = 2 + Item::first(&bytes[2..]).unwrap().unwrap().bytes().len();
    limits.detection.encoded_opener_bytes = opener_end;
    limits.detection.work = usize::MAX;
    assert!(matches!(
        read_with_limits(bytes, limits).unwrap(),
        ReadGraph::Second(_)
    ));
    limits.detection.encoded_opener_bytes -= 1;
    let error = read_with_limits(bytes, limits).unwrap_err();
    assert!(matches!(
        &error.failure,
        ReadFailure::DetectionBytes { required, limit, .. }
            if *required == opener_end && *limit == opener_end - 1
    ));
    let cause = std::error::Error::source(&error)
        .and_then(|source| source.downcast_ref::<StructuralError>())
        .expect("the malformed opener remains the recovery refusal's source");
    assert!(matches!(cause.kind(), DecodeErrorKind::Malformed(_)));

    let recovery_work = 1 + DetectionCapacity::recovery_work(opener_end);
    limits.detection.encoded_opener_bytes = usize::MAX;
    limits.detection.work = recovery_work;
    assert!(matches!(
        read_with_limits(bytes, limits).unwrap(),
        ReadGraph::Second(_)
    ));
    limits.detection.work -= 1;
    let error = read_with_limits(bytes, limits).unwrap_err();
    assert!(matches!(
        error.failure,
        ReadFailure::DetectionWork { required, limit, .. }
            if required == recovery_work && limit == recovery_work - 1
    ));
    limits.detection = ReadLimits::default().detection;

    // The complete failing opener plus its two held frames reach capacity
    // before the candidate can be tested or charged.
    let complete = include_bytes!("fixtures/v2/P1/resync-first-item-torn.whole.bin");
    let complete_opener = Item::first(complete).unwrap().unwrap();
    let candidate_end = 10 + Item::first(&complete[10..]).unwrap().unwrap().bytes().len();
    let complete_work = complete_opener.bytes().len() * DetectionCapacity::OPENER_WORK_PER_BYTE
        + DetectionCapacity::recovery_work(candidate_end);
    limits.second_generation.items = 6;
    limits.detection.encoded_opener_bytes = usize::MAX;
    limits.detection.work = complete_work;
    assert!(matches!(
        read_with_limits(complete, limits).unwrap(),
        ReadGraph::Second(_)
    ));
    limits.detection.work -= 1;
    let error = read_with_limits(complete, limits).unwrap_err();
    assert!(matches!(
        error.failure,
        ReadFailure::DetectionWork { required, limit, .. }
            if required == complete_work && limit == complete_work - 1
    ));
    limits.detection = ReadLimits::default().detection;

    limits.second_generation.items = 4;
    limits.second_generation.payload.decoded_bytes_per_read = 4095;
    let ReadGraph::Second(graph) = read_with_limits(complete, limits).unwrap() else {
        panic!("expected the first malformed opener to survive the refusal");
    };
    assert_eq!(graph.skipped_segments[0].items, 3);
    let refusal = graph.recovery_refusal.unwrap();
    assert_eq!(
        (
            refusal.segment,
            refusal.position,
            refusal.offset,
            refusal.requested_total
        ),
        (0, 0, 10, 4096)
    );
    assert!(matches!(
        graph.into_complete_rdf().unwrap_err().failure,
        ReadFailure::Wire(_)
    ));

    limits.second_generation.items = 3;
    let ReadGraph::Second(graph) = read_with_limits(complete, limits).unwrap() else {
        panic!("expected a skipped generation 2 segment");
    };
    assert_eq!(graph.skipped_segments[0].items, 3);
    let error = graph.into_complete_rdf().unwrap_err();
    assert_eq!(error.offset, 0);
    assert!(matches!(error.failure, ReadFailure::Wire(_)));

    limits.second_generation.items = 2;
    let ReadGraph::Second(graph) = read_with_limits(complete, limits).unwrap() else {
        panic!("the bounded reader retains the checked prefix");
    };
    assert_eq!(graph.end, FileEnd::NotRead);
    assert_eq!(graph.skipped_segments[0].items, 2);
    let error = graph.into_complete_rdf().unwrap_err();
    assert_eq!(error.offset, 177);
    assert!(matches!(
        error.failure,
        ReadFailure::ItemCapacity { limit: 2, .. }
    ));

    // An incomplete first item occupies no slot. The accepted opener
    // fills the one available slot, so the first following item is unread.
    let incomplete = include_bytes!(
        "fixtures/v2/P1/resync-incomplete-item-not-counted.first-item-incomplete.bin"
    );
    limits.second_generation.payload = ReadCapacity::default().payload;
    limits.second_generation.items = 1;
    let ReadGraph::Second(graph) = read_with_limits(incomplete, limits).unwrap() else {
        panic!("the bounded reader retains the checked prefix");
    };
    assert_eq!(graph.end, FileEnd::NotRead);
    assert_eq!(graph.resynchronizations.len(), 1);
    let error = graph.into_complete_rdf().unwrap_err();
    assert_eq!(error.offset, 264);
    assert!(matches!(
        error.failure,
        ReadFailure::ItemCapacity { limit: 1, .. }
    ));
}

#[test]
fn a_later_undelimitable_region_consumes_one_item_before_recovery() {
    let bytes = include_bytes!("fixtures/v2/P1/resync-item-limit-region.whole.bin");
    let opener_bytes = Item::first(bytes).unwrap().unwrap().bytes().len();
    let mut limits = ReadLimits::default();
    limits.detection.encoded_opener_bytes = opener_bytes;
    limits.detection.work = opener_bytes * DetectionCapacity::OPENER_WORK_PER_BYTE;
    assert!(matches!(
        read_with_limits(bytes, limits).unwrap(),
        ReadGraph::Second(_)
    ));

    let mut capacity = ReadCapacity {
        items: 3,
        ..ReadCapacity::default()
    };
    capacity.payload.decoded_bytes_per_read = 17;
    let ReadGraph::Second(graph) = read(bytes, capacity).unwrap() else {
        panic!("expected the checked prefix at the item limit");
    };
    assert_eq!(graph.resynchronizations, []);
    assert_eq!(graph.left_out, 0);
    assert_eq!(
        graph.framing_tail,
        Some(FramingDamage::Undelimitable {
            offset: 114,
            length: bytes.len() - 114
        })
    );

    // The segment before the damage spends 17 bytes. The scan adds
    // another 4,096 and the resumed terms and row frames add 31.
    capacity.items = 6;
    capacity.payload.decoded_bytes_per_read = 4144;
    let ReadGraph::Second(graph) = read(bytes, capacity).unwrap() else {
        panic!("the input opens a generation 2 file");
    };
    let [resumed] = graph.resynchronizations.as_slice() else {
        panic!("the input contains one scanned opener");
    };
    assert_eq!(resumed.offset, 115);
    assert_eq!(graph.left_out, 1);
    assert_eq!(
        resumed.damage,
        Some(FramingDamage::Undelimitable {
            offset: 114,
            length: 1
        })
    );
    assert!(matches!(graph.rdf.lines().next(), Some(Line::Quad(..))));

    capacity.payload.decoded_bytes_per_read = 4143;
    let ReadGraph::Second(graph) = read(bytes, capacity).unwrap() else {
        panic!("expected the result with a refused row payload");
    };
    assert!(graph.recovery_refusal.is_none());
    assert_eq!(graph.resynchronizations.len(), 1);
    let [refused] = graph.frame_failures.as_slice() else {
        panic!("expected one payload refusal");
    };
    assert!(matches!(
        refused.failure,
        ReadFailure::PayloadRefusal(PayloadRefusal::TotalDecoded(4144))
    ));

    let offset = refused.offset;
    let item = Item::first(&bytes[offset..]).unwrap().unwrap();
    let frame = item.frame().unwrap().unwrap();
    let signature_start = offset + item.bytes().len() - frame.field(FrameField::Signatures).len();
    let mut broken = bytes.to_vec();
    broken[signature_start - 1] ^= 1;
    let ReadGraph::Second(graph) = read(&broken, capacity).unwrap() else {
        panic!("expected both checks of the broken row frame");
    };
    let [link, payload] = graph.frame_failures.as_slice() else {
        panic!("expected independent link and payload findings");
    };
    let wire = graph
        .frame_wire
        .iter()
        .find(|frame| frame.offset == offset)
        .unwrap();
    assert_eq!(wire.link, LinkState::Broken);
    assert_eq!(
        wire.payload,
        PayloadOutcome::Unchecked(PayloadUnchecked::ExceedsCapacity)
    );
    assert_eq!((link.offset, payload.offset), (offset, offset));
    assert!(matches!(link.failure, ReadFailure::BrokenLink));
    assert!(matches!(
        payload.failure,
        ReadFailure::PayloadRefusal(PayloadRefusal::TotalDecoded(4144))
    ));
}

#[test]
fn a_later_torn_item_leaves_the_last_slot_for_the_resync_opener() {
    let bytes =
        include_bytes!("fixtures/v2/P1/resync-incomplete-item-not-counted.ends-at-candidate.bin");
    let capacity = ReadCapacity {
        items: 3,
        ..ReadCapacity::default()
    };
    let ReadGraph::Second(graph) = read(bytes, capacity).unwrap() else {
        panic!("the input opens a generation 2 file");
    };
    let [resumed] = graph.resynchronizations.as_slice() else {
        panic!("the input contains one scanned opener");
    };
    assert_eq!(resumed.offset, 199);
    assert!(
        graph
            .segment_extents()
            .eq([(0, 0..114), (1, 199..bytes.len())])
    );
    assert_eq!(
        resumed.damage,
        Some(FramingDamage::TornTail {
            offset: 114,
            length: 85
        })
    );
    let findings = graph.framing_findings().unwrap();
    let mut record = Vec::new();
    assert_eq!(findings.len(), 1);
    findings[0].write(&mut record).unwrap();
    assert_eq!(
        record,
        purrdf_hash::hex::decode("870981018101810182021872820218558101").unwrap()
    );
}

#[test]
fn a_resync_opener_inside_a_complete_failed_frame_restores_later_rows() {
    let bytes = include_bytes!("fixtures/v2/P1/resync-after-torn-swallowed-failing.whole.bin");
    let graph = second(bytes);
    let [resumed] = graph.resynchronizations.as_slice() else {
        panic!("the input contains one scanned opener");
    };
    assert_eq!(resumed.offset, 206);
    assert_eq!(
        resumed.damage,
        Some(FramingDamage::TornTail {
            offset: 114,
            length: 92
        })
    );
    assert!(matches!(graph.rdf.lines().next(), Some(Line::Quad(..))));
}

#[test]
fn a_complete_failed_frame_charges_its_payload_before_scanning() {
    let bytes = include_bytes!("fixtures/v2/P1/resync-order-held-after-g.whole.bin");
    let mut capacity = ReadCapacity {
        items: 6,
        ..ReadCapacity::default()
    };
    // Terms charge 17 bytes and the rejected frame charges one. The held
    // frames after it are discarded without using the decoded-byte budget.
    capacity.payload.decoded_bytes_per_read = 4114;
    let ReadGraph::Second(graph) = read(bytes, capacity).unwrap() else {
        panic!("the input opens a generation 2 file");
    };
    let [resumed] = graph.resynchronizations.as_slice() else {
        panic!("the input contains one scanned opener");
    };
    assert_eq!(resumed.offset, 370);

    capacity.payload.decoded_bytes_per_read = 4113;
    let ReadGraph::Second(graph) = read(bytes, capacity).unwrap() else {
        panic!("expected the complete items after the refused candidate");
    };
    let refused = graph.recovery_refusal.unwrap();
    assert_eq!(
        (
            refused.segment,
            refused.position,
            refused.offset,
            refused.length,
            refused.requested_total
        ),
        (0, 2, 370, 4096, 4114)
    );
    assert_eq!(graph.resynchronizations, []);
    assert!(
        graph
            .frame_failures
            .iter()
            .any(|error| { error.offset == 114 && matches!(error.failure, ReadFailure::Wire(_)) })
    );
    assert!(graph.frame_failures.iter().any(|error| matches!(
        error.failure,
        ReadFailure::PayloadRefusal(PayloadRefusal::TotalDecoded(_))
    )));

    // The failed frame and both held items reach the item limit at EOF.
    // The candidate is never charged and the original failure survives.
    capacity.items = 5;
    let ReadGraph::Second(graph) = read(bytes, capacity).unwrap() else {
        panic!("expected the complete items at the exact item limit");
    };
    assert!(graph.recovery_refusal.is_none());
    assert!(
        graph
            .frame_failures
            .iter()
            .any(|error| { error.offset == 114 && matches!(error.failure, ReadFailure::Wire(_)) })
    );
}

#[test]
fn a_replaced_healing_witness_leaves_the_previous_frame_broken() {
    let bytes = include_bytes!("fixtures/v2/P1/resync-heal-witness-removed.ample-whole.bin");
    let mut capacity = ReadCapacity::default();
    let graph = second(bytes);
    let [broken] = graph.frame_failures.as_slice() else {
        panic!("expected the replaced witness to leave one broken frame");
    };
    assert_eq!(broken.offset, 114);
    assert!(matches!(broken.failure, ReadFailure::BrokenLink));
    assert_eq!(graph.resynchronizations.len(), 1);

    // When the scan cannot admit the new opener, the witness remains.
    capacity.payload.decoded_bytes_per_read = 4114;
    let ReadGraph::Second(graph) = read(bytes, capacity).unwrap() else {
        panic!("expected the retained healing witness after the refusal");
    };
    let refused = graph.recovery_refusal.unwrap();
    assert_eq!(
        (
            refused.segment,
            refused.position,
            refused.offset,
            refused.length,
            refused.requested_total
        ),
        (0, 3, 316, 4096, 4184)
    );
    assert!(
        graph
            .frame_failures
            .iter()
            .all(|failure| failure.offset != 114)
    );
    let [healed] = graph.blobs.as_slice() else {
        panic!(
            "expected the healed blob to fold, failures: {:?}",
            graph.frame_failures
        );
    };
    assert_eq!(healed.bytes.as_ref(), b"xx");
    let [witness] = graph.frame_failures.as_slice() else {
        panic!("expected the witness's signature grammar finding");
    };
    assert_eq!(witness.offset, 231);
    assert!(
        matches!(
            witness.failure,
            ReadFailure::Wire(error)
                if error.reason == MalformedReason::WrongType && error.offset == 186
        ),
        "{witness:?}"
    );
}

#[test]
fn a_later_commit_exempts_rows_from_the_broken_link_rule() {
    let intact = include_bytes!("fixtures/v2/P3/broken-link-commit-ends.whole.bin");
    let committed = second(intact);
    let no_commit = second(include_bytes!(
        "fixtures/v2/P3/broken-link-commit-ends.no-commit.bin"
    ));
    let doubt_stays = second(include_bytes!(
        "fixtures/v2/P3/broken-link-commit-doubt-stays.whole.bin"
    ));
    assert!(!committed.rdf.has_held_rows());
    assert_eq!(committed.rdf.lines().count(), 3);
    assert!(no_commit.rdf.has_held_rows());
    assert_eq!(no_commit.rdf.lines().count(), 1);
    assert!(doubt_stays.rdf.has_held_rows());
    assert_eq!(doubt_stays.rdf.lines().count(), 2);
    assert!(doubt_stays.frame_failures.iter().any(|failure| {
        failure.offset == 402
            && matches!(&failure.failure, ReadFailure::Rows(findings) if findings.opaque_term)
    }));
    for graph in [&committed, &no_commit, &doubt_stays] {
        assert!(
            graph
                .frame_failures
                .iter()
                .any(|failure| matches!(failure.failure, ReadFailure::BrokenLink))
        );
    }

    // A commit's count and range root can hold even if its empty payload's
    // digest is wrong. Recompute its link after changing the payload digest.
    let last_quad_offset = 399;
    let last_quad = Item::first(&intact[last_quad_offset..]).unwrap().unwrap();
    let commit_offset = last_quad_offset + last_quad.bytes().len();
    let quad = last_quad.frame().unwrap().unwrap();
    let mut identifier = quad.field(FrameField::Identifier);
    let predecessor = head::read_bytes(&mut identifier)
        .unwrap()
        .try_into()
        .unwrap();
    let commit = Item::first(&intact[commit_offset..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let digest = commit.field(FrameField::PayloadDigest);
    let digest_end = digest.as_ptr().addr() - intact.as_ptr().addr() + digest.len();
    let mut wrong_payload = intact.to_vec();
    wrong_payload[digest_end - 1] ^= 1;
    let changed = Item::first(&wrong_payload[commit_offset..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let identifier = changed
        .check_link(predecessor, None, REGISTRY)
        .computed_identifier
        .unwrap();
    let identifier_end = wrong_payload.len() - 1;
    wrong_payload[identifier_end - identifier.len()..identifier_end].copy_from_slice(&identifier);
    let graph = second(&wrong_payload);
    assert!(!graph.rdf.has_held_rows());
    assert_eq!(graph.rdf.lines().count(), 3);
    assert!(graph.frame_failures.iter().any(|failure| {
        failure.offset == commit_offset
            && matches!(
                &failure.failure,
                ReadFailure::PayloadDamage(PayloadDamage::PayloadDigest)
            )
    }));
}

#[test]
fn value_rebuild_precedes_term_resolution_across_segments() {
    for bytes in [
        include_bytes!("fixtures/v2/P3/terms-literal-ref-value-after.value-before.bin").as_slice(),
        include_bytes!("fixtures/v2/P3/content-digest-own-fold-value-elsewhere.bin").as_slice(),
    ] {
        let graph = second(bytes);
        let [Line::Quad([_, _, object], None)] = graph.rdf.lines().collect::<Vec<_>>()[..] else {
            panic!("the fixture contains one resolved quad");
        };
        assert!(matches!(graph.rdf.term(object), Some(Term::Typed { .. })));
    }
    for bytes in [
        include_bytes!("fixtures/v2/P3/terms-literal-ref-value-after.same-segment-after.bin")
            .as_slice(),
        include_bytes!("fixtures/v2/P3/terms-literal-ref-length-cross-segment.bin").as_slice(),
    ] {
        let graph = second(bytes);
        let at = graph
            .frame_failures
            .iter()
            .find(|error| matches!(error.failure, ReadFailure::Definitions(_)))
            .unwrap()
            .offset;
        let frame = graph
            .frame_wire
            .iter()
            .find(|frame| frame.offset == at)
            .unwrap();
        assert!(
            graph
                .frame_fold_findings(frame.segment, frame.position)
                .unwrap()
                .eq([fixture_v2::FrameRecordFinding::MissingValue])
        );
        let error = graph.into_complete_rdf().unwrap_err();
        assert!(matches!(
            error.failure,
            ReadFailure::Definitions(findings) if findings.missing_values.len() == 1
        ));
    }
}

#[test]
fn a_forward_reference_drops_its_row_and_retains_the_readable_rows() {
    let graph = second(include_bytes!("fixtures/v2/P3/rows-forward-reference.bin"));
    assert_eq!(graph.rdf.lines().count(), 2);
    assert!(!graph.rdf.has_held_rows());
    assert!(matches!(
        graph.frame_failures.as_slice(),
        [error] if matches!(
            error.failure,
            ReadFailure::Rows(findings) if findings.forward_reference && !findings.opaque_term
        )
    ));
    assert!(matches!(
        graph.into_complete_rdf().unwrap_err().failure,
        ReadFailure::Rows(findings) if findings.forward_reference
    ));
}

#[test]
fn refused_value_remains_a_candidate_for_later_terms() {
    let bytes = include_bytes!("fixtures/v2/P4/rebuild-charge-value-term.bin");
    let admitted = second(bytes);
    assert_eq!(admitted.rdf.lines().count(), 1);
    assert!(!admitted.rdf.has_held_rows());
    assert_eq!(admitted.rebuilds[0].state, RebuildState::Verified);

    let capacity = ReadCapacity {
        rebuilt_bytes: 2,
        ..ReadCapacity::default()
    };
    let ReadGraph::Second(refused) = read(bytes, capacity).unwrap() else {
        panic!("the fixture is generation 2");
    };
    assert!(refused.rdf.has_held_rows());
    let [declaration, row] = refused.frame_failures.as_slice() else {
        panic!("expected the value refusal and the held row");
    };
    assert!(matches!(
        declaration.failure,
        ReadFailure::RebuildCapacity(name) if name.length > 2
    ));
    assert!(matches!(&row.failure, ReadFailure::Rows(findings) if findings.opaque_term));
    assert!(declaration.offset < row.offset);
    let result = refused.rebuilds[0];
    assert_eq!(result.offset, declaration.offset);
    assert_eq!(result.member, None);
    assert_eq!(
        result.state,
        RebuildState::Refused {
            count: result.name.length
        }
    );
    let mut record = Vec::new();
    result.write_read_result(&mut record).unwrap();
    assert_eq!(record, [0x82, 0x81, 1, 0x81, 3]);

    let recipe = include_bytes!("fixtures/v2/P4/rebuild-unit-after-recipe.units-first.bin");
    let mut writer = SegmentWriter::new(recipe.to_vec()).unwrap();
    let later = writer.add_value(b"d").unwrap();
    writer.add_commit().unwrap();
    let bytes = writer.into_inner();
    assert!(second(&bytes).frame_failures.is_empty());
    let ReadGraph::Second(refused) = read(&bytes, capacity).unwrap() else {
        panic!("the writer emits generation 2");
    };
    let [first_refusal, later_refusal] = refused.frame_failures.as_slice() else {
        panic!("both declarations are refused after the budget stops");
    };
    assert!(matches!(
        first_refusal.failure,
        ReadFailure::RebuildCapacity(name) if name.length > 2
    ));
    assert!(matches!(
        later_refusal.failure,
        ReadFailure::RebuildCapacity(name) if name == later
    ));
    assert_eq!(
        refused.rebuilds[1].state,
        RebuildState::Refused { count: 1 }
    );

    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    for value in [b"abcdef".as_slice(), b"vwxyz", b"g"] {
        writer.add_value(value).unwrap();
    }
    let bytes = writer.into_inner();
    let graph = second_at_capacity(
        &bytes,
        ReadCapacity {
            rebuilt_bytes: 10,
            ..capacity
        },
    );
    let [admitted, refused, latched] = graph.rebuilds.as_slice() else {
        panic!("expected one outcome for each declaration");
    };
    assert_eq!(admitted.state, RebuildState::Verified);
    for (rebuild, count) in [(refused, 11), (latched, 7)] {
        let state = purrdf_testkit::error_capture::Capture::read(rebuild).child("state");
        assert!(
            matches!(state.field("count"), purrdf_hash::error::ErrorValue::ByteCount(actual) if actual == count)
        );
    }
}

#[test]
fn rdf_writer_preserves_resolved_rows_and_typed_values() {
    let annotations = second(include_bytes!("fixtures/v2/P3/annotations-counts-add.bin"));
    let values = second(include_bytes!("fixtures/v2/P3/terms-forms-and-values.bin"));
    let quads = second(include_bytes!(
        "fixtures/v2/P3/rows-order-canonical-two-runs.bin"
    ));
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    for graph in [&annotations, &values, &quads] {
        writer.add_rdf(&graph.rdf).unwrap();
    }
    writer.add_commit().unwrap();
    let bytes = writer.into_inner();
    let decoded = second(&bytes);
    assert_eq!(
        decoded
            .rdf
            .lines()
            .filter(|line| matches!(line, Line::Quad(..)))
            .count(),
        quads.rdf.lines().count() + values.rdf.lines().count()
    );
    assert_eq!(decoded.rdf.values().len(), values.rdf.values().len());
    assert!(decoded.rdf.lines().any(|line| matches!(
        line, Line::Annotation(_, count, None) if count.get() == 3
    )));
}

#[test]
fn annotation_width_refusal_keeps_the_fold_and_its_saturated_count() {
    let bytes = &registry::linked_segment(
        include_bytes!("fixtures/v2/P3/annotations-count-overflow.bin"),
        3,
    );
    let overflowing_frame = 273;
    let exact = second(&bytes[..overflowing_frame]);
    assert!(!exact.rdf.annotation_width_exceeded());
    let exact = exact.into_complete_rdf().unwrap();
    assert!(exact.lines().any(|line| matches!(
        line, Line::Annotation(_, count, _) if count.get() == u64::MAX
    )));

    let refused = second(bytes);
    assert!(refused.rdf.annotation_width_exceeded());
    assert_eq!(refused.end, FileEnd::AtValidCommit);
    assert_eq!(refused.left_out, 0);
    assert_eq!(
        refused.rdf.lines().collect::<Vec<_>>(),
        exact.lines().collect::<Vec<_>>()
    );
    let error = refused.into_complete_rdf().unwrap_err();
    assert_eq!(error.offset, overflowing_frame);
    assert!(matches!(error.failure, ReadFailure::AnnotationWidth));
}

#[test]
fn one_annotation_frame_rejects_repeated_written_definitions() {
    for bytes in [
        include_bytes!("fixtures/v2/P3/annotations-repeat.bin").as_slice(),
        include_bytes!("fixtures/v2/P3/annotations-repeat-after-resolution.bin").as_slice(),
        include_bytes!("fixtures/v2/P3/annotations-triple-components-written-alike.components-written-alike.bin").as_slice(),
    ] {
        let graph = second(bytes);
        assert!(!graph.rdf.lines().any(|line| matches!(line, Line::Annotation(..))));
        let error = graph.into_complete_rdf().unwrap_err();
        assert!(matches!(
            error.failure,
            ReadFailure::Content(ContentError::Malformed(wire))
                if wire.reason == MalformedReason::UnorderedOrRepeated
        ), "{error:?}");
    }
    let graph = second(include_bytes!(
        "fixtures/v2/P3/annotations-triple-components-written-alike.components-differ.bin"
    ));
    assert!(
        graph
            .rdf
            .lines()
            .any(|line| matches!(line, Line::Annotation(..)))
    );
}

#[test]
fn canonical_term_order_matches_the_frozen_dictionary_cases() {
    use purrdf_gts::v2::FrameType;

    macro_rules! case {
        ($name:literal, $violation:literal) => {
            (
                $name,
                include_bytes!(concat!("fixtures/v2/P3/", $name, ".bin")).as_slice(),
                $violation,
            )
        };
    }

    for (name, bytes, expected) in [
        case!("terms-canonical-order-ties.ascending", false),
        case!("terms-canonical-order-ties.swap-2", true),
        case!("terms-canonical-triple-depth.ascending", false),
        case!("terms-canonical-triple-depth.swapped", true),
        case!("terms-canonical-across-frames.arrival-between", false),
        case!("terms-canonical-across-frames.descending-junction", true),
        case!("terms-canonical-follows-opaque", false),
        case!(
            "terms-canonical-skipped-term.skipped-at-the-end-of-the-earlier-frame",
            false
        ),
        case!(
            "terms-canonical-skipped-term.skipped-at-the-end-descending-junction",
            true
        ),
        case!("terms-canonical-literal-value-ref-order.swapped", true),
        case!("terms-canonical-value-order.swap-0", true),
        case!("terms-duplicate-canonical-kinds.arrival", false),
        case!("terms-duplicate-canonical-kinds.canonical", true),
    ] {
        let graph = second(bytes);
        if expected {
            let frame = graph
                .frame_wire
                .iter()
                .rfind(|frame| frame.frame_type == Some(FrameType::Terms as u64))
                .unwrap();
            assert_eq!(graph.term_order_violations, [frame.offset], "{name}");
            assert_eq!(frame.payload, PayloadOutcome::Verified, "{name}");
        } else {
            assert_eq!(graph.term_order_violations, [], "{name}");
        }
    }

    let (_, arrival, _) = case!("terms-duplicate-canonical-kinds.arrival", false);
    let (_, canonical, _) = case!("terms-duplicate-canonical-kinds.canonical", true);
    let arrival = second(arrival);
    let canonical = second(canonical);
    assert!(canonical.rdf.terms().eq(arrival.rdf.terms()));
    assert!(canonical.rdf.lines().eq(arrival.rdf.lines()));
}

#[test]
fn a_broken_order_claim_is_reported_and_the_rows_still_fold() {
    let graph = second(include_bytes!(
        "fixtures/v2/P3/rows-order-canonical-across-frames.bin"
    ));
    assert_eq!(graph.row_order_violations.len(), 1);
    assert_eq!(graph.rdf.lines().count(), 2);
    let frame = graph
        .frame_wire
        .iter()
        .find(|frame| frame.offset == graph.row_order_violations[0])
        .unwrap();
    assert_eq!(frame.fold, fixture_v2::forward::FrameFold::Folded);
    assert!(
        graph
            .frame_content_findings(frame.segment, frame.position)
            .unwrap()
            .eq([fixture_v2::FrameRecordFinding::DeclaredOrder])
    );
}

#[test]
fn a_stored_mismatch_does_not_refuse_verified_payload() {
    let source = include_bytes!("fixtures/v2/P1/zstd-ok.bin");
    let opener_len = Item::first(source).unwrap().unwrap().bytes().len();
    let item = Item::first(&source[opener_len..]).unwrap().unwrap();
    let frame = item.frame().unwrap().unwrap();
    let storage = frame.field(FrameField::Storage);
    let storage_end = storage.as_ptr().addr() - source.as_ptr().addr() + storage.len();
    let mut damaged_check = source.to_vec();
    damaged_check[storage_end - 1] ^= 1;
    let graph = second(&damaged_check);
    assert_eq!(graph.stored_digest_mismatches.len(), 1);
    assert_eq!(
        graph.frame_wire_findings,
        [] as [purrdf_gts::v2::FrameWireFindings; 0]
    );
    assert_eq!(graph.blobs[0].bytes, second(source).blobs[0].bytes);

    let damaged_payload = include_bytes!("fixtures/v2/P1/stored-mismatch.bin");
    let damaged = second(damaged_payload);
    assert_eq!(damaged.stored_digest_mismatches, [opener_len]);
    let [failure] = damaged.frame_failures.as_slice() else {
        panic!("expected one damaged compressed payload");
    };
    assert_eq!(failure.offset, opener_len);
    assert!(matches!(failure.failure, ReadFailure::PayloadDamage(_)));

    let mut raw_payload = frame.field(FrameField::Payload);
    let body = head::read_bytes(&mut raw_payload).unwrap();
    let payload_start = body.as_ptr().addr() - source.as_ptr().addr();
    let mut bad_header = source.to_vec();
    bad_header[payload_start] ^= 1;
    let damaged = second(&bad_header);
    assert_eq!(damaged.stored_digest_mismatches, [opener_len]);
    let [failure] = damaged.frame_failures.as_slice() else {
        panic!("expected one malformed compression header");
    };
    assert_eq!(failure.offset, opener_len);
    assert!(matches!(
        failure.failure,
        ReadFailure::Wire(error) if error.reason == MalformedReason::CodecConstraint
    ));
}

#[test]
fn the_item_limit_applies_before_framing_an_opener() {
    let capacity = ReadCapacity {
        items: 0,
        ..ReadCapacity::default()
    };
    let error = read(&[0x87], capacity).unwrap_err();
    assert!(matches!(
        error.failure,
        ReadFailure::ItemCapacity { limit: 0, .. }
    ));

    let capacity = ReadCapacity {
        items: 1,
        ..capacity
    };
    let bytes = include_bytes!("fixtures/v2/P1/header-minimal.bin");
    assert_eq!(
        second_at_capacity(bytes, capacity)
            .framing_findings()
            .unwrap(),
        [] as [purrdf_gts::v2::FileFinding; 0]
    );
    let mut with_suffix = bytes.to_vec();
    with_suffix.push(0);
    let findings = second_at_capacity(&with_suffix, capacity)
        .framing_findings()
        .unwrap();
    let mut record = Vec::new();
    assert_eq!(findings.len(), 1);
    findings[0].write(&mut record).unwrap();
    assert_eq!(
        record,
        purrdf_hash::hex::decode("8714820218578101810182020c820201820202").unwrap()
    );

    let mut limits = ReadLimits::default();
    limits.second_generation.items = 0;
    let error = read_with_limits(bytes, limits).unwrap_err();
    assert!(matches!(
        error.failure,
        ReadFailure::ItemCapacity { limit: 0, .. }
    ));

    let mut invalid = bytes.to_vec();
    invalid[0] = 0x88;
    invalid.push(0xf6);
    let ReadGraph::Second(graph) = read_with_limits(&invalid, ReadLimits::default()).unwrap()
    else {
        panic!("the invalid opener still declares generation 2");
    };
    let error = graph.into_complete_rdf().unwrap_err();
    assert!(matches!(error.failure, ReadFailure::Wire(_)));
    let error = read_with_limits(&invalid, limits).unwrap_err();
    assert!(matches!(
        error.failure,
        ReadFailure::ItemCapacity { limit: 0, .. }
    ));

    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_blob(b"checked prefix", None).unwrap();
    writer.add_commit().unwrap();
    let bytes = writer.into_inner();
    let stopped = second_at_capacity(
        &bytes,
        ReadCapacity {
            items: 2,
            ..capacity
        },
    );
    assert_eq!(stopped.end, FileEnd::NotRead);
    assert!(stopped.blobs.is_empty());
    assert_eq!(stopped.labelling_size(), None);
    assert!(
        stopped
            .label_content(Limit::new(0), &mut LabellingCapacity::new(0, 0))
            .unwrap()
            .is_none()
    );
    assert_eq!(second(&bytes).blobs[0].bytes.as_ref(), b"checked prefix");
}

#[test]
fn recipes_use_prior_frames_and_every_unit_in_their_own_pack() {
    use purrdf_gts::v2::UnreferencedUnit;

    let compressed = second(include_bytes!(
        "fixtures/v2/P4/pack-compressed.one-frame.bin"
    ));
    assert!(compressed.blobs.is_empty());

    let earlier = second(include_bytes!(
        "fixtures/v2/P4/rebuild-unit-after-recipe.units-first.bin"
    ));
    assert_eq!(earlier.blobs.len(), 1);
    assert_eq!(earlier.unreferenced_units, [] as [UnreferencedUnit; 0]);
    for (bytes, member) in [
        (
            include_bytes!("fixtures/v2/P4/rebuild-unit-after-recipe.pack-recipe-first.bin")
                .as_slice(),
            0,
        ),
        (
            include_bytes!("fixtures/v2/P4/rebuild-unit-after-recipe.pack-recipe-last.bin")
                .as_slice(),
            2,
        ),
    ] {
        let packed = second(bytes);
        assert_eq!(packed.blobs.len(), 1);
        assert_eq!(packed.unreferenced_units, [] as [UnreferencedUnit; 0]);
        let [result] = packed.rebuilds.as_slice() else {
            panic!("expected one rebuild from the pack");
        };
        assert_eq!(
            (result.member, result.state),
            (Some(member), RebuildState::Verified)
        );
        let mut record = Vec::new();
        result.write_read_result(&mut record).unwrap();
        assert_eq!(
            record,
            [0x82, 0x82, 2, u8::try_from(member).unwrap(), 0x81, 1]
        );
        assert_eq!(packed.blobs[0].name, earlier.blobs[0].name);
        assert_eq!(packed.blobs[0].bytes, earlier.blobs[0].bytes);
    }
    let later = include_bytes!("fixtures/v2/P4/rebuild-unit-after-recipe.recipe-first.bin");
    let graph = second(later);
    assert!(graph.blobs.is_empty());
    assert_eq!(graph.unreferenced_units, [] as [UnreferencedUnit; 0]);
    let [error] = graph.frame_failures.as_slice() else {
        panic!("expected one unavailable unit finding");
    };
    assert!(matches!(error.failure, ReadFailure::MissingUnit(_)));
    assert_eq!(graph.rebuilds[0].state, RebuildState::MissingUnit);
    let frame = graph
        .frame_wire
        .iter()
        .find(|frame| frame.offset == error.offset)
        .unwrap();
    assert_eq!(
        graph
            .frame_rebuild_findings(frame.segment, frame.position)
            .unwrap()
            .unwrap(),
        [fixture_v2::FrameRecordFinding::MissingChunk]
    );
    assert_eq!(
        graph.frame_rebuilds(frame.segment, frame.position).unwrap(),
        graph.rebuilds
    );
    let mut record = Vec::new();
    graph.rebuilds[0].write_read_result(&mut record).unwrap();
    assert_eq!(record, [0x82, 0x81, 1, 0x82, 2, 0x18, 24]);

    let malformed = include_bytes!("fixtures/v2/P4/pack-recipe-trailing-count.bin");
    let graph = second(malformed);
    assert!(graph.blobs.is_empty());
    assert!(graph.blob_set.is_empty());
    assert_eq!(graph.end, FileEnd::AtValidCommit);
    let error = graph.into_complete_rdf().unwrap_err();
    assert!(matches!(
        error.failure,
        ReadFailure::Wire(wire) if wire.reason == MalformedReason::WrongLength
    ));
}

#[test]
fn forward_rebuild_records_keep_the_declaration_member_index() {
    use purrdf_gts::v2::forward::{Event, FrameFoldChange, ResultCursor, Stream};

    for (bytes, expected) in [
        (
            include_bytes!("fixtures/v2/P4/rebuild-unit-after-recipe.units-first.bin").as_slice(),
            [0x81, 0x82, 0x81, 1, 0x81, 4].as_slice(),
        ),
        (
            include_bytes!("fixtures/v2/P4/rebuild-unit-after-recipe.pack-recipe-last.bin")
                .as_slice(),
            [0x81, 0x82, 0x82, 2, 2, 0x81, 4].as_slice(),
        ),
    ] {
        let mut stream = Stream::new(ReadCapacity::default());
        let mut records = Vec::new();
        let mut collect = |frame: &purrdf_gts::v2::forward::FrameFoldResult| {
            if !frame.skipped_rebuilds().is_empty() {
                let mut record = Vec::new();
                frame.write_rebuild_results(&mut record).unwrap();
                records.push(record);
            }
        };
        stream
            .feed(bytes, |event| {
                if let Event::Fold(frame) = event {
                    collect(&frame);
                }
            })
            .unwrap();
        stream
            .result_delta(true, &mut ResultCursor::default(), |change| {
                if let FrameFoldChange::Set(frame) = change {
                    collect(frame);
                }
            })
            .unwrap();
        assert_eq!(records, [expected]);
    }
}

#[test]
fn failed_pack_unit_digests_leave_other_declarations_and_the_commit_readable() {
    let one = include_bytes!("fixtures/v2/P4/pack-member-digest.one-failing.bin");
    let named_blob = second(one).blobs[0].name;
    for (bytes, failed, verified) in [
        (one.as_slice(), 1, 1),
        (
            include_bytes!("fixtures/v2/P4/pack-member-digest.two-failing.bin").as_slice(),
            2,
            0,
        ),
    ] {
        let graph = second(bytes);
        assert_eq!(graph.frame_failures.len(), failed);
        let pack = graph
            .frame_wire
            .iter()
            .find(|frame| frame.offset == graph.frame_failures[0].offset)
            .unwrap();
        let mut expected = vec![fixture_v2::FrameRecordFinding::UnitDigestMismatch; failed];
        expected.push(fixture_v2::FrameRecordFinding::UnreferencedUnit);
        assert_eq!(
            graph
                .frame_rebuild_findings(pack.segment, pack.position)
                .unwrap()
                .unwrap(),
            expected
        );
        assert!(graph.frame_failures.iter().all(|finding| {
            finding.offset == graph.frame_failures[0].offset
                && matches!(finding.failure, ReadFailure::BlobDigest)
        }));
        assert_eq!(graph.blobs.len(), verified);
        assert_eq!(graph.left_out, 0);
        assert!(
            graph
                .blob_set
                .iter()
                .any(|entry| entry.name == named_blob && entry.present)
        );
        assert_eq!(graph.end, FileEnd::AtValidCommit);
        assert!(matches!(
            graph.into_complete_rdf().unwrap_err().failure,
            ReadFailure::BlobDigest
        ));
    }
}

#[test]
fn separate_missing_referents_encode_equal_findings_in_the_same_frame() {
    use fixture_v2::{
        Binding, FrameRecordFinding, FrameRecordParts, FrameType, MissingReferent, ReferenceFold,
        Referent, ResolvedLeaf,
    };
    use purrdf_lex::cbor::{self, Value};
    use std::borrow::Cow;

    let known = ValueName::of(b"known");
    let mut fold = RdfFold::default();
    let term = fold
        .intern_term(Term::Iri(Cow::Borrowed("urn:bound")))
        .unwrap();
    let mut references = ReferenceFold::default();
    for digest in [[1; 32], known.digest, [2; 32]] {
        references.bindings.push(Binding {
            term: ResolvedLeaf::Named(term),
            referent: Referent::Blob(digest),
        });
    }
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_external_blob(known, None).unwrap();
    writer.add_rdf_with_references(&fold, &references).unwrap();
    let bytes = writer.into_inner();
    let graph = second(&bytes);
    let wire = graph
        .frame_wire
        .iter()
        .find(|frame| frame.frame_type == Some(FrameType::Bindings as u64))
        .unwrap();
    let findings = graph
        .frame_resolution_findings(wire.segment, wire.position)
        .unwrap()
        .unwrap();
    assert_eq!(
        findings,
        [FrameRecordFinding::UnresolvedReferent(MissingReferent::Blob); 2]
    );
    let mut encoded = Vec::new();
    wire.write_read_result(
        FrameRecordParts {
            signatures: &[],
            rebuilds: &[],
            findings: &findings,
        },
        &mut encoded,
    )
    .unwrap();
    let record = cbor::decode_deterministic(&encoded, cbor::Limits::default()).unwrap();
    let findings = record.as_array().unwrap()[10].as_array().unwrap();
    let absent = || Value::Array(vec![1_u64.into()]);
    let present = |n: u64| Value::Array(vec![2_u64.into(), n.into()]);
    let finding = Value::Array(vec![
        19_u64.into(),
        present(27),
        absent(),
        present(wire.position as u64),
        absent(),
        absent(),
        absent(),
    ]);
    assert_eq!(findings.as_slice(), &[finding.clone(), finding]);
}

#[test]
fn external_blobs_round_trip_as_declarations() {
    let source = second(include_bytes!("fixtures/v2/P4/external-ok.bin"));
    let [expected] = source.external_blobs.as_slice() else {
        panic!("the fixture contains one external declaration");
    };
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer
        .add_external_blob(expected.name, expected.media_type.as_deref())
        .unwrap();
    writer.add_commit().unwrap();
    let bytes = writer.into_inner();
    let decoded = second(&bytes);
    assert!(decoded.blobs.is_empty());
    let [actual] = decoded.external_blobs.as_slice() else {
        panic!("the writer emits one external declaration");
    };
    assert_eq!(actual.name, expected.name);
    assert_eq!(actual.media_type, expected.media_type);
    assert_eq!(decoded.blob_set[0].name, expected.name);
    assert!(!decoded.blob_set[0].present);
}

#[test]
fn blob_declarations_union_by_digest_and_keep_the_smallest_length() {
    let body = b"named blob";
    let name = ValueName::of(body);
    let conflicting = ValueName {
        length: name.length + 1,
        ..name
    };
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer
        .add_external_blob(conflicting, Some("a/long"))
        .unwrap();
    writer.add_blob(body, Some("z/b")).unwrap();
    writer.add_external_blob(name, Some("a/a")).unwrap();
    writer.add_external_blob(name, Some("a/a")).unwrap();
    writer.add_commit().unwrap();
    let bytes = writer.into_inner();
    let graph = second(&bytes);
    let [entry] = graph.blob_set.as_slice() else {
        panic!("expected declarations of the same digest to form one entry");
    };
    assert_eq!(entry.name, name);
    assert!(entry.present);
    assert_eq!(graph.labelling_size(), Some(4));
    assert_eq!(entry.media_types, ["a/a", "z/b", "a/long"]);
    assert_eq!(
        graph.blob_length_conflicts,
        [Item::first(&bytes).unwrap().unwrap().bytes().len()]
    );
    assert!(
        graph
            .frame_fold_findings(0, 1)
            .unwrap()
            .eq([fixture_v2::FrameRecordFinding::ConflictingDeclaration])
    );
    assert_eq!(graph.frame_fold_findings(0, 2).unwrap().count(), 0);
}

#[test]
fn authored_blob_recipes_use_the_specification_cut_points() {
    use std::io::{self, Read};

    struct BrokenSourceEnd;

    impl Read for BrokenSourceEnd {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::UnexpectedEof.into())
        }
    }

    let source = include_bytes!("fixtures/v2/P4/chunker-cut-loose.bin");
    let media_type = Some("application/octet-stream");
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    let expected = writer.add_chunked_blob(source, media_type).unwrap();
    let mut streamed = SegmentWriter::new(Vec::new()).unwrap();
    let limit = std::num::NonZeroUsize::new(64).unwrap();
    let actual = streamed
        .add_chunked_blob_from_reader(source.as_slice(), source.len() as u64, limit, media_type)
        .unwrap();
    assert_eq!(actual, expected);
    assert_eq!(streamed.head(), writer.head());
    let mut refused = SegmentWriter::new(Vec::new()).unwrap();
    assert!(matches!(
        refused.add_chunked_blob_from_reader(
            source.as_slice(),
            source.len() as u64 - 1,
            limit,
            media_type,
        ),
        Err(SegmentWriteError::BlobSource(_))
    ));
    assert!(matches!(
        refused.add_commit(),
        Err(SegmentWriteError::IncompleteFrame)
    ));
    let mut source_failed = SegmentWriter::new(Vec::new()).unwrap();
    assert!(matches!(
        source_failed.add_chunked_blob_from_reader(
            source.as_slice().chain(BrokenSourceEnd),
            source.len() as u64,
            limit,
            media_type,
        ),
        Err(SegmentWriteError::BlobSource(error)) if error.kind() == io::ErrorKind::UnexpectedEof
    ));
    assert!(matches!(
        source_failed.add_commit(),
        Err(SegmentWriteError::IncompleteFrame)
    ));
    let before = writer.head().copied();
    assert!(matches!(
        writer.add_value(&[]),
        Err(SegmentWriteError::EmptyValue)
    ));
    assert_eq!(writer.head().copied(), before);
    let value = writer.add_value(b"lexical value").unwrap();
    assert_eq!(value, ValueName::of(b"lexical value"));
    writer.add_commit().unwrap();
    let bytes = writer.into_inner();
    assert!(bytes.starts_with(&streamed.into_inner()));
    let mut items = bytes.as_slice();
    let mut lengths = Vec::new();
    while let Some(item) = Item::first(items).unwrap() {
        items = &items[item.bytes().len()..];
        if let Some(frame) = item.frame().unwrap()
            && frame.field(FrameField::FrameType) == [8]
        {
            let mut length = frame.field(FrameField::DecodedLength);
            lengths.push(head::read_argument(&mut length, head::UNSIGNED).unwrap());
        }
    }
    assert_eq!(
        lengths,
        [81_019, 71_750, 18_295, 69_586, 77_918, 68_321, 13_111, 13]
    );
    let graph = second(&bytes);
    let [blob] = graph.blobs.as_slice() else {
        panic!("the recipe declares one blob");
    };
    assert_eq!(blob.name, expected);
    assert_eq!(blob.media_type.as_deref(), Some("application/octet-stream"));
    assert_eq!(&*blob.bytes, source);
}

#[test]
fn a_decided_chunk_reaches_the_sink_before_the_next_source_read() {
    let source = include_bytes!("fixtures/v2/P4/chunker-cut-loose.bin");
    // The upstream P4 fixture puts its first cut at byte 81,019.
    for (received, complete) in [(81_018, false), (81_019, true)] {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        let error = writer
            .add_chunked_blob_from_reader(
                &source[..received],
                source.len() as u64,
                std::num::NonZeroUsize::new(8).unwrap(),
                None,
            )
            .unwrap_err();
        assert!(matches!(error, SegmentWriteError::BlobSource(e)
            if e.kind() == std::io::ErrorKind::UnexpectedEof));
        assert_eq!(writer.head().is_none(), complete);
        let bytes = writer.into_inner();
        let opener = Item::first(&bytes).unwrap().unwrap();
        let suffix = &bytes[opener.bytes().len()..];
        if complete {
            let item = Item::first(suffix).unwrap().unwrap();
            let frame = item.frame().unwrap().unwrap();
            assert_eq!(
                frame.field(FrameField::FrameType),
                [purrdf_gts::v2::FrameType::Chunk as u8]
            );
            assert_eq!(item.bytes().len(), suffix.len());
        } else {
            assert_eq!(suffix, []);
        }
    }
}

#[test]
fn an_impossible_recipe_stops_at_the_cut_that_exhausts_its_capacity() {
    use std::{io::Read, num::NonZeroUsize};

    let first_cut = 81_019;
    let mut source = include_bytes!("fixtures/v2/P4/chunker-cut-loose.bin")[..first_cut].to_vec();
    // The zero-byte run in the upstream maximum-cut vector reaches 256 KiB.
    source.resize(first_cut + 262_145, 0);
    for (tail, limit, fits) in [(1, 1, false), (262_145, 2, false), (262_144, 2, true)] {
        let input = &source[..first_cut + tail];
        let (first, mut unread) = input.split_at(first_cut);
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        let result = writer.add_chunked_blob_from_reader(
            first.chain(&mut unread),
            input.len() as u64,
            NonZeroUsize::new(limit).unwrap(),
            None,
        );
        if fits {
            assert_eq!(result.unwrap(), ValueName::of(input));
            writer.add_commit().unwrap();
        } else {
            assert!(matches!(result, Err(SegmentWriteError::BlobChunkLimit(n)) if n == limit));
            assert_eq!(unread.len(), tail);
            assert!(matches!(
                writer.add_commit(),
                Err(SegmentWriteError::IncompleteFrame)
            ));
        }
    }
}

/// The streaming writer can consume an oversized blob through bounded reads.
#[test]
fn oversized_blob_authoring_uses_bounded_source_reads() {
    use std::io::{self, Read};

    struct Source(u64);

    impl Read for Source {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            assert!(output.len() <= 256 * 1024);
            let count = self.0.min(output.len() as u64) as usize;
            output[..count].fill(0xa5);
            self.0 -= count as u64;
            Ok(count)
        }
    }

    let length = 128 * 1024 * 1024 + 1;
    let mut source = Source(length);
    let mut writer = SegmentWriter::new(io::sink()).unwrap();
    let name = writer
        .add_chunked_blob_from_reader(
            &mut source,
            length,
            std::num::NonZeroUsize::new(8193).unwrap(),
            None,
        )
        .unwrap();
    assert_eq!(source.0, 0);
    assert_eq!(name.length, length);
    writer.add_commit().unwrap();
}

#[test]
fn walked_resync_uses_the_computed_identifier_for_frame_links() {
    let source = include_bytes!("fixtures/v2/P1/resync-chain.with-frames.bin");
    let mut offset = 0;
    let resync_len = loop {
        let item = Item::first(&source[offset..]).unwrap().unwrap();
        if item.classify(NonZeroU64::MIN) == Ok(ItemKind::Resync) {
            break item.bytes().len();
        }
        offset += item.bytes().len();
    };
    let rows = second(source).rdf.lines().count();
    assert!(rows > 0);

    let mut changed = source.to_vec();
    changed[offset + resync_len - 1] ^= 1;
    assert_eq!(second(&changed).rdf.lines().count(), rows);

    changed[offset + 4] ^= 1;
    let error = second(&changed).into_complete_rdf().unwrap_err();
    assert!(matches!(
        error.failure,
        ReadFailure::Wire(wire) if wire.reason == MalformedReason::OutOfRange
    ));
}

#[test]
fn walked_resync_checks_mark_order_and_grammar_before_the_byte_limit() {
    for (bytes, reason) in [
        (
            include_bytes!("fixtures/v2/P1/marks-cut-inside-mark.at-4094.bin").as_slice(),
            MalformedReason::NotDeterministic,
        ),
        (
            include_bytes!("fixtures/v2/P1/marks-cut-inside-mark.at-4097.bin").as_slice(),
            MalformedReason::OutOfRange,
        ),
        (
            include_bytes!("fixtures/v2/P1/marks-order-at-one-byte.order-before-deeper-head.bin")
                .as_slice(),
            MalformedReason::UnorderedOrRepeated,
        ),
        (
            include_bytes!("fixtures/v2/P1/marks-order-at-one-byte.head-before-order.bin")
                .as_slice(),
            MalformedReason::NotDeterministic,
        ),
    ] {
        let error = second(bytes).into_complete_rdf().unwrap_err();
        assert!(
            matches!(error.failure, ReadFailure::Wire(wire) if wire.reason == reason),
            "{error:?}"
        );
    }
}

#[test]
fn a_duplicate_resync_mark_is_reported_at_its_start() {
    let marker = purrdf_hash::blake3::derive_key("gts2 header", &[0x81, 5]);
    let mut opener = vec![0x8b, 5, 2];
    head::write_bytes(&mut opener, &marker[..16]).unwrap();
    opener.extend([1, 1, 0x81, 1, 0x81, 1, 0, 0x81, 1]);
    let mut mark = vec![0x82, 9];
    head::write_bytes(&mut mark, &[0; 2060]).unwrap();

    let build = |count| {
        let mut bytes = opener.clone();
        head::write_head(&mut bytes, head::ARRAY, count).unwrap();
        for _ in 0..count {
            bytes.extend(&mark);
        }
        head::write_bytes(&mut bytes, &[0; 32]).unwrap();
        bytes
    };
    assert!(matches!(
        read(&build(1), ReadCapacity::default()),
        Ok(ReadGraph::Second(_))
    ));

    let mark_offset = opener.len() + 1 + mark.len();
    let cap = 4_096;
    for (last, reason, offset) in [
        (0, MalformedReason::UnorderedOrRepeated, mark_offset),
        (1, MalformedReason::OutOfRange, cap),
    ] {
        let mut bytes = build(2);
        bytes[mark_offset + mark.len() - 1] = last;
        assert_walked_resync_finding(bytes, reason, offset);
    }

    for mark_at in [cap - 2, cap - 1] {
        let mut long_first = opener.clone();
        long_first.extend([0x82, 0x82, 0x18, 25]);
        let first_body = mark_at - long_first.len() - 3;
        head::write_bytes(&mut long_first, &vec![0; first_body]).unwrap();
        assert_eq!(long_first.len(), mark_at);
        for (mark, reason, offset) in [
            (
                &[0x82, 0x18, 24, 0x40][..],
                MalformedReason::UnorderedOrRepeated,
                mark_at,
            ),
            (
                &[0x82, 0x18, 26, 0x40][..],
                MalformedReason::OutOfRange,
                cap,
            ),
            (&[0x82, 0x20, 0x40][..], MalformedReason::WrongType, mark_at),
            (
                &[0x98, 2, 0x18, 26, 0x40][..],
                MalformedReason::NotDeterministic,
                mark_at,
            ),
        ] {
            let mut bytes = long_first.clone();
            bytes.extend(mark);
            head::write_bytes(&mut bytes, &[0; 32]).unwrap();
            assert_walked_resync_finding(bytes, reason, offset);
        }
    }
}

#[test]
fn whole_resync_report_counts_only_inapplicable_advice() {
    use purrdf_lex::cbor::{self, Value};

    let marker = purrdf_hash::blake3::derive_key("gts2 header", &[0x81, 5]);
    let mut opener = vec![0x8b, 5, 2];
    head::write_bytes(&mut opener, &marker[..16]).unwrap();
    // This opener was moved below its declared offset. Applicability of a
    // byte target still uses the declared offset, not its physical place.
    opener.extend([1, 1, 0x81, 1, 0x81, 1, 10, 0x81, 1]);
    let mut marks: [&[u8]; 10] = [
        &[0x84, 1, 0x81, 1, 1, 0x80],
        &[0x84, 1, 0x81, 1, 1, 0x82, 0x82, 2, 0, 0x82, 1, 0],
        &[0x85, 2, 0x83, 2, 2, 3, 0x18, 50, 0x82, 2, 0x18, 98, 0],
        &[0x85, 2, 0x83, 2, 2, 3, 0x18, 54, 0x81, 1, 0],
        &[0x85, 2, 0x83, 2, 2, 3, 0x18, 50, 0x81, 0, 0],
        &[0x82, 3, 0x83, 2, 4, 6],
        &[0x82, 3, 0x83, 2, 4, 7],
        &[0x82, 3, 0x83, 2, 4, 0],
        &[0x82, 3, 0x81, 1],
        &[0x81, 4],
    ];
    marks.sort_unstable();
    head::write_head(&mut opener, head::ARRAY, marks.len() as u64).unwrap();
    for mark in marks {
        opener.extend_from_slice(mark);
    }
    head::write_bytes(&mut opener, &[0; 32]).unwrap();
    let mut limits = ReadLimits::default();
    limits.labelling = Some(fixture_v2::ReadLabellingLimits::default());
    let ReadGraph::Second(graph) = read_with_limits(&opener, limits).unwrap() else {
        panic!("the marked opener uses generation 2");
    };
    let [resync] = graph.resync_openers.as_slice() else {
        panic!("expected one readable resync opener");
    };
    assert_eq!(resync.marks_ignored, 7);
    let mut encoded = Vec::new();
    graph.write_file_read_result(&mut encoded).unwrap();
    let result = cbor::decode_deterministic(&encoded, cbor::Limits::default()).unwrap();
    let segment = result.as_array().unwrap()[1].as_array().unwrap()[0]
        .as_array()
        .unwrap();
    assert_eq!(
        segment[3],
        Value::Array(vec![
            2_u64.into(),
            1_u64.into(),
            Value::Bool(true),
            1_u64.into(),
            7_u64.into()
        ])
    );
    assert_eq!(segment[17], Value::Array(Vec::new()));
}

fn assert_walked_resync_finding(mut bytes: Vec<u8>, reason: MalformedReason, offset: usize) {
    use purrdf_gts::v2::forward::{Event, OpenerState, SegmentOpener, Stream};
    let mut limits = ReadCapacity::default();
    limits.payload.stored_bytes_per_frame = 0;
    let err = second(&bytes).into_complete_rdf().unwrap_err();
    let ReadFailure::Wire(wire) = err.failure else {
        panic!("expected a wire finding: {err:?}")
    };
    assert_eq!((wire.reason, wire.offset), (reason, offset));

    bytes.extend(SegmentWriter::new(Vec::new()).unwrap().into_inner());
    head::write_bytes(&mut bytes, &[0; 4_096]).unwrap();
    for width in [1, bytes.len()] {
        let mut stream = Stream::new(limits);
        let mut finding = None;
        let mut resumed = false;
        for chunk in bytes.chunks(width) {
            stream
                .feed(chunk, |event| match event {
                    Event::Opener(SegmentOpener {
                        segment: 0,
                        state: OpenerState::Unreadable(cause),
                        ..
                    }) => finding = Some(cause),
                    Event::Opener(SegmentOpener {
                        segment: 1,
                        state: OpenerState::Readable { .. },
                        ..
                    }) => resumed = true,
                    _ => {}
                })
                .unwrap();
        }
        assert_eq!(finding, Some(wire), "width={width}");
        assert!(resumed);
    }
}

/// Stored form of every frame in a segment, as `(frame type, compressed)`.
fn storage_forms(bytes: &[u8]) -> Vec<(u64, bool)> {
    second(bytes)
        .frame_wire
        .iter()
        .map(|wire| {
            let item = Item::first(&bytes[wire.offset..wire.offset + wire.length])
                .unwrap()
                .unwrap();
            let storage = item.frame().unwrap().unwrap().field(FrameField::Storage);
            // A plain payload is the array `[1, bytes]`; a compressed one
            // names a codec and the stored check: `[2, codec, check, bytes]`.
            let compressed = storage.first() == Some(&0x83);
            assert!(compressed || storage.first() == Some(&0x81));
            (wire.frame_type.unwrap(), compressed)
        })
        .collect()
}

/// Pseudo-random bytes that no compressor can shrink.
fn incompressible(length: usize, mut state: u64) -> Vec<u8> {
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[3]
        })
        .collect()
}

fn live_log(compression: Option<purrdf_gts::v2::FrameCompression>) -> Vec<u8> {
    let mut writer = SegmentWriter::new_live(Vec::new()).unwrap();
    if let Some(compression) = compression {
        writer = writer.compressed(compression);
    }
    // Enough frames to cross the commit cadence twice, and incompressible
    // blobs that complete a parity span, interleaved with compressible ones.
    for (index, record) in log_records(450).iter().enumerate() {
        writer.add_blob(record, None).unwrap();
        if index % 150 == 0 {
            writer
                .add_blob(&incompressible(1_500_000, index as u64 + 1), None)
                .unwrap();
        }
    }
    writer.add_commit().unwrap();
    writer.into_inner()
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn a_compressed_writer_continues_on_another_thread() {
    use purrdf_gts::v2::{FrameCompression, FrameType};

    let begin = || {
        let mut writer = SegmentWriter::new_live(Vec::new())
            .unwrap()
            .compressed(FrameCompression::level(1).unwrap());
        let payload = b"first frame payload\n".repeat(512);
        writer.add_blob(&payload, None).unwrap();
        writer
    };
    let finish = |mut writer: SegmentWriter<Vec<u8>>| {
        let payload = b"second frame payload\n".repeat(512);
        writer.add_blob(&payload, None).unwrap();
        writer.add_commit().unwrap();
        writer.into_inner()
    };
    // The first input has already dropped when the initialized compressor
    // moves. The receiving thread provides and compresses a different input.
    let writer = begin();
    let moved = std::thread::spawn(move || finish(writer)).join().unwrap();
    assert_eq!(moved, finish(begin()));
    let blob_forms: Vec<_> = storage_forms(&moved)
        .into_iter()
        .filter_map(|(kind, packed)| (kind == FrameType::Blob as u64).then_some(packed))
        .collect();
    assert_eq!(blob_forms, [true, true]);
    let graph = second(&moved);
    assert!(graph.frame_failures.is_empty());
    assert_eq!(graph.blobs.len(), 2);
}

#[test]
fn compressed_live_segment_folds_like_its_plain_equivalent_and_passes_the_stream_profile() {
    use purrdf_gts::v2::FrameCompression;
    use purrdf_gts::v2::FrameType;
    use purrdf_gts::v2::forward::{Event, PointChange, ResultCursor, Stream};

    let plain = live_log(None);
    let compressed = live_log(Some(FrameCompression::level(3).unwrap()));
    assert_eq!(
        compressed,
        live_log(Some(FrameCompression::level(3).unwrap()))
    );
    assert!(plain.len() - compressed.len() > 20_000);

    let forms = storage_forms(&compressed);
    assert!(forms.iter().all(|&(kind, packed)| {
        // Parity frames and commits (empty payloads) are never compressed.
        !packed || kind == FrameType::Blob as u64
    }));
    assert!(
        forms
            .iter()
            .any(|&(kind, _)| kind == FrameType::Parity as u64)
    );
    assert!(forms.iter().any(|&(_, packed)| packed));
    assert!(storage_forms(&plain).iter().all(|&(_, packed)| !packed));

    let identifiers = |bytes: &[u8]| {
        let mut stream = Stream::new(ReadCapacity::default());
        let mut identifiers = Vec::new();
        let mut profile_events = 0;
        let mut item_findings = 0;
        let mut frames = 0;
        let mut unverified_payloads = 0;
        for chunk in bytes.chunks(65_521) {
            stream
                .feed(chunk, |event| match event {
                    Event::Identifier(_, digest) => identifiers.push(digest),
                    Event::Profile(_) => profile_events += 1,
                    Event::ItemFinding(_) => item_findings += 1,
                    Event::Frame { payload, .. } => {
                        frames += 1;
                        if payload != PayloadOutcome::Verified {
                            unverified_payloads += 1;
                        }
                    }
                    _ => {}
                })
                .unwrap();
        }
        assert!(frames > 0, "the stream must report frames");
        assert_eq!(unverified_payloads, 0, "every stream payload must verify");
        let delta = stream
            .result_delta(true, &mut ResultCursor::default(), |_| {})
            .unwrap();
        let present = delta
            .iter()
            .filter(|change| matches!(change, PointChange::Profile { present: true, .. }))
            .count();
        assert_eq!((profile_events, present, item_findings), (0, 0, 0));
        identifiers
    };
    // A frame identifier covers the decoded payload, so the stored form must
    // not change the chain.
    assert_eq!(identifiers(&compressed), identifiers(&plain));

    let (plain_graph, graph) = (second(&plain), second(&compressed));
    for graph in [&plain_graph, &graph] {
        assert_eq!(graph.invalid_commits, []);
        assert_eq!(graph.unchecked_profiles, []);
        assert_eq!(graph.profile_violations, []);
        assert_eq!(graph.stored_digest_mismatches, Vec::<usize>::new());
        assert!(graph.frame_failures.is_empty() && graph.opaque_items.is_empty());
        assert!(
            graph
                .parity_findings
                .iter()
                .all(|finding| { finding.kind != ParityFindingKind::Damaged })
        );
    }
    assert_eq!(
        format!("{:?}", plain_graph.segment_durability),
        format!("{:?}", graph.segment_durability)
    );
    let bytes_of = |graph: &RdfGraph<'_>| {
        graph
            .blobs
            .iter()
            .map(|blob| (blob.name, blob.bytes.to_vec()))
            .collect::<Vec<_>>()
    };
    assert_eq!(bytes_of(&plain_graph), bytes_of(&graph));
    assert!(graph.blobs.len() > 450);
}

#[test]
fn compression_stores_a_payload_only_from_64_bytes_and_when_it_saves_more_than_16() {
    use purrdf_gts::v2::FrameCompression;
    use purrdf_zstd::encoding::{
        CompressionLevel, CompressionParameters, compress_with_parameters,
    };

    let parameters = CompressionParameters::builder(CompressionLevel::Level(3))
        .window_log(26)
        .build()
        .unwrap();
    let saving = |payload: &[u8]| {
        payload.len() as i64 - compress_with_parameters(payload, &parameters).len() as i64
    };
    // Random head plus a run: the run costs a fixed few bytes, so the head
    // length walks the saving across the threshold.
    let shaped = |head: usize, run: usize| {
        let mut payload = incompressible(head, 7);
        payload.resize(head + run, b'a');
        payload
    };
    let find = |target: i64| {
        (1..=60)
            .flat_map(|head| (4..=120).map(move |run| (head, run)))
            .map(|(head, run)| shaped(head, run))
            .find(|payload| payload.len() >= 64 && saving(payload) == target)
            .unwrap_or_else(|| panic!("no payload saves exactly {target} bytes"))
    };
    let exactly_sixteen = find(16);
    let seventeen = find(17);

    let stored = |payload: &[u8]| {
        let mut writer = SegmentWriter::new_live(Vec::new())
            .unwrap()
            .compressed(FrameCompression::level(3).unwrap());
        writer.add_blob(payload, None).unwrap();
        let forms = storage_forms(&writer.into_inner());
        forms[0].1
    };
    // A reused compressor emits the bytes a fresh one would: each stored
    // payload is an independent frame, whatever preceded it.
    let mut writer = SegmentWriter::new_live(Vec::new())
        .unwrap()
        .compressed(FrameCompression::level(3).unwrap());
    writer.add_blob(&seventeen, None).unwrap();
    writer.add_blob(&[b'a'; 300], None).unwrap();
    let bytes = writer.into_inner();
    let wire = second(&bytes).frame_wire[1];
    let item = Item::first(&bytes[wire.offset..wire.offset + wire.length])
        .unwrap()
        .unwrap();
    let payload = item.frame().unwrap().unwrap().field(FrameField::Payload);
    assert!(payload.ends_with(&compress_with_parameters(&[b'a'; 300], &parameters)));
    // Boundary pairs: one byte either side of each threshold.
    assert!(
        !stored(&[b'a'; 63]),
        "63 bytes stay plain though compressible"
    );
    assert!(stored(&[b'a'; 64]), "64 compressible bytes compress");
    assert!(
        !stored(&exactly_sixteen),
        "a saving of exactly 16 stays plain"
    );
    assert!(stored(&seventeen), "a saving of 17 compresses");
    assert!(!stored(&incompressible(4096, 3)), "no saving stays plain");
    assert!(!stored(&[]), "an empty payload stays plain");
}

#[test]
fn compression_level_outside_the_zstd_range_is_refused_beside_the_valid_extremes() {
    use purrdf_gts::v2::FrameCompression;

    for level in [-131_072, 0, 1, 22] {
        assert!(FrameCompression::level(level).is_ok(), "level {level}");
    }
    for level in [-131_073, 23, i32::MAX] {
        let error = FrameCompression::level(level).unwrap_err();
        assert_eq!(error.requested(), level);
    }
}
