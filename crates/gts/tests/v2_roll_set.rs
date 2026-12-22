// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Frozen PF-rollset verdicts through the ordinary whole reader.

use purrdf_gts::v2::forward::OpenerState;
use purrdf_gts::v2::roll_set::{
    AuthoredBinding, Bounds, CatalogueBinding, CatalogueError, CatalogueSettings, CatalogueWriter,
    HolderRefusal, MemberAgreement, MemberIdentity, MemberInput, OrderObservation, PageField,
    PageVocabulary, RollSetError, SealedMember, read_catalogue, rebuild_catalogue,
    select_by_events, select_by_receipt, summarize_unit,
};
use purrdf_gts::v2::{
    FileEnd, FrameField, FrameType, Item, LineageFinding, Profile, ProfileCheck, ReadCapacity,
    ReadFailure, ReadGraph, ReadLabellingLimits, ReadLimits, RollSetCheck, SignatureInputs, Term,
    read, write_header,
};

macro_rules! vector {
    ($name:literal) => {
        include_bytes!(concat!("fixtures/v2/PF-rollset/", $name, ".bin"))
    };
}

#[test]
fn the_whole_fold_is_judged_once_at_the_last_declaring_segment() {
    let mut bytes = vector!("rollset-check-1-order-datatype").to_vec();
    write_header(&mut bytes, Some(Profile::RollSet), None, None)
        .expect("the second opener declares the same profile");
    write_header(&mut bytes, None, None, None).expect("the final opener has no profile");
    let ReadGraph::Second(graph) =
        read(&bytes, ReadCapacity::default()).expect("the catalogue has three readable segments")
    else {
        panic!("the catalogue uses generation 2");
    };
    let [finding] = graph.profile_violations.as_slice() else {
        panic!("the whole fold has exactly one failed catalogue check");
    };
    assert_eq!(finding.segment, 1);
    assert_eq!(
        finding.check,
        ProfileCheck::RollSet(RollSetCheck::Catalogue)
    );
    assert_eq!(finding.count, Some(1));
}

#[test]
fn frozen_catalogues_report_only_the_first_failed_check_per_member() {
    let cases: &[(&str, &[u8], Option<RollSetCheck>)] = &[
        ("rollset-pass", vector!("rollset-pass"), None),
        (
            "rollset-check-1-order-datatype",
            vector!("rollset-check-1-order-datatype"),
            Some(RollSetCheck::Catalogue),
        ),
        (
            "rollset-check-2-file-digest",
            vector!("rollset-check-2-file-digest"),
            Some(RollSetCheck::Member),
        ),
        (
            "rollset-check-3-ordinal-gap",
            vector!("rollset-check-3-ordinal-gap"),
            Some(RollSetCheck::Ordinal),
        ),
        (
            "rollset-check-4-predecessor",
            vector!("rollset-check-4-predecessor"),
            Some(RollSetCheck::Predecessor),
        ),
        (
            "rollset-check-5-content-digest",
            vector!("rollset-check-5-content-digest"),
            Some(RollSetCheck::ContentDigest),
        ),
        (
            "rollset-check-6-order-type",
            vector!("rollset-check-6-order-type"),
            Some(RollSetCheck::OrderDatatype),
        ),
        (
            "rollset-hidden-statement.hidden",
            vector!("rollset-hidden-statement.hidden"),
            None,
        ),
        (
            "rollset-hidden-statement.visible",
            vector!("rollset-hidden-statement.visible"),
            Some(RollSetCheck::Member),
        ),
    ];
    for &(name, bytes, expected) in cases {
        let ReadGraph::Second(graph) =
            read(bytes, ReadCapacity::default()).expect("the fixture has valid GTS framing")
        else {
            panic!("{name} must read as generation 2");
        };
        assert!(
            graph.profile_capabilities.iter().any(|capability| {
                capability.profile == Profile::RollSet && capability.checks == 6
            }),
            "{name}"
        );
        assert!(graph.unchecked_profiles.is_empty(), "{name}");
        let mut findings = graph.profile_violations.iter();
        let actual = findings.next().map(|finding| {
            assert_eq!(finding.segment, 0, "{name}");
            assert_eq!(finding.position, None, "{name}");
            assert_eq!(finding.offset, None, "{name}");
            assert_eq!(finding.length, None, "{name}");
            assert_eq!(finding.count, Some(1), "{name}");
            finding.check
        });
        assert_eq!(actual, expected.map(ProfileCheck::RollSet), "{name}");
        assert!(findings.next().is_none(), "{name}");
    }
}

#[test]
fn the_catalogue_writer_resumes_a_committed_prefix_and_projects_its_members() {
    let summary = summarize_unit(
        EVENT_PAGE.as_slice(),
        &page_vocabulary(),
        ReadCapacity::default(),
    )
    .expect("the sealed member has a readable page summary");
    let ReadGraph::Second(graph) = read(EVENT_PAGE.as_slice(), ReadCapacity::default())
        .expect("the member's head is readable")
    else {
        panic!("the sealed member uses generation 2");
    };
    let head = &graph
        .segment_authentication
        .last()
        .expect("the member has a segment")
        .head;
    let first = summary.into_member(
        MemberIdentity::new("https://example.org/sets/one").expect("stable member IRI"),
        1,
    );
    let second = summary.into_member(
        MemberIdentity::new("https://example.org/sets/two").expect("stable member IRI"),
        2,
    );
    let settings = CatalogueSettings::new(CATALOGUE, RECEIPT, Some(EVENTS))
        .expect("the profile mapping names separate application predicates");
    let open = |bytes| {
        read_catalogue(
            bytes,
            ReadLimits::default(),
            &SignatureInputs::default(),
            None,
        )
    };
    let mut writer = CatalogueWriter::new(Vec::new(), settings);
    writer
        .append(&first, head, AuthoredBinding::Head)
        .expect("seal first entry");
    let prefix = writer.into_inner();
    let catalogue = open(&prefix).expect("read the committed prefix");
    let mut resumed = CatalogueWriter::resume(prefix.clone(), settings, &catalogue)
        .expect("resume the same checked prefix");
    assert!(matches!(
        resumed.append(&first, head, AuthoredBinding::Head),
        Err(CatalogueError::MemberIdentity)
    ));
    resumed
        .append(&second, head, AuthoredBinding::Bytes)
        .expect("seal the second entry");
    let bytes = resumed.into_inner();
    assert!(bytes.starts_with(&prefix));
    let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
        panic!("the catalogue uses generation two");
    };
    assert_eq!(graph.lineage_findings, [] as [(usize, LineageFinding); 0]);
    let Some(OpenerState::Readable {
        lineage: Some(link),
        ..
    }) = graph
        .segments_with_extents()
        .nth(1)
        .and_then(|segment| segment.opener)
    else {
        panic!("the resumed segment links to the existing prefix");
    };
    assert_eq!(link.previous_head, graph.segment_authentication[0].head);
    assert_eq!(link.ordinal.get(), 1);
    let catalogue = open(&bytes).expect("check the actual authored PF-rollset catalogue");
    let [first, second] = catalogue.members() else {
        panic!("both unique members must be projected");
    };
    assert_eq!((first.ordinal, second.ordinal), (1, 2));
    assert_eq!(
        (first.binding, second.binding),
        (CatalogueBinding::Head, CatalogueBinding::Bytes)
    );
    assert_eq!(second.predecessor, Some(first.node));
    assert!(matches!(
        catalogue.fold().term(second.node),
        Some(Term::Iri(iri)) if iri == "https://example.org/sets/two"
    ));
    let uncommitted = &bytes[..prefix.len() + before_commit(&bytes[prefix.len()..])];
    let catalogue = open(uncommitted).expect("the second segment contains complete items");
    assert_eq!(catalogue.end(), FileEnd::NoCommit);
    assert!(matches!(
        CatalogueWriter::resume(uncommitted.to_vec(), settings, &catalogue),
        Err(CatalogueError::AppendHistory)
    ));
    assert!(matches!(
        open(&bytes[..bytes.len() - 1]),
        Err(CatalogueError::Read(error)) if matches!(error.failure, ReadFailure::FramingTail { .. })
    ));
}

const CATALOGUE: &str = "https://example.org/sets/catalogue";
const RECEIPT: &str = "https://example.org/events/receipt-time";
const EVENTS: [&str; 2] = [
    "https://example.org/events/event-from",
    "https://example.org/events/event-to",
];
// The supplier pages provide RDF data only. Author each catalogue member
// with its own registry 3 opener, frame chain and commit.
fn member_bytes(source: &[u8]) -> Vec<u8> {
    let ReadGraph::Second(graph) = read(source, ReadCapacity::default()).unwrap() else {
        panic!("expected generation 2 page data");
    };
    assert!(graph.frame_failures.is_empty());
    assert_eq!(graph.left_out, 0);
    purrdf_gts::v2::rdf_segment_bytes(&graph.rdf).unwrap()
}

static RECEIPT_PAGE: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
    member_bytes(include_bytes!("fixtures/v2/roll-set/segment-writer.gts"))
});
static EVENT_PAGE: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| {
    member_bytes(include_bytes!(
        "fixtures/v2/roll-set/segment-event-writer.gts"
    ))
});

fn unit(ordinal: u64, bytes: &[u8]) -> SealedMember<'_> {
    let name = format!("https://example.org/sets/{ordinal}");
    SealedMember {
        identity: MemberIdentity::new(&name).unwrap(),
        ordinal,
        bytes,
    }
}

fn page_vocabulary() -> PageVocabulary {
    PageVocabulary::new(
        "urn:sparrow:vocab:receivedFrom",
        "urn:sparrow:vocab:receivedTo",
        "urn:sparrow:vocab:records",
        1_000_000,
    )
    .unwrap()
    .with_events("urn:sparrow:vocab:eventFrom", "urn:sparrow:vocab:eventTo")
    .unwrap()
}

fn before_commit(bytes: &[u8]) -> usize {
    let mut tail = bytes;
    loop {
        let item = Item::first(tail).unwrap().unwrap();
        if let Some(frame) = item.frame().unwrap()
            && frame.field(FrameField::FrameType) == [FrameType::Commit as u8]
        {
            return bytes.len() - tail.len();
        }
        tail = &tail[item.bytes().len()..];
    }
}

/// Rebuild from the committed pages and retain inclusive
/// receipt and event selection when the supplied ordinals regress in time.
#[test]
fn sealed_pages_rebuild_an_ordered_catalogue_without_losing_overlaps() {
    let settings = CatalogueSettings::new(CATALOGUE, RECEIPT, Some(EVENTS)).unwrap();
    let limits = ReadLimits::default();
    let keys = SignatureInputs::default();
    let rebuilt = rebuild_catalogue(
        [
            unit(2, RECEIPT_PAGE.as_slice()),
            unit(1, EVENT_PAGE.as_slice()),
        ],
        settings,
        &page_vocabulary(),
        CatalogueBinding::Bytes,
        limits,
        &keys,
        None,
    )
    .unwrap();
    let ReadGraph::Second(graph) = read(&rebuilt, ReadCapacity::default()).unwrap() else {
        panic!("the rebuilt catalogue uses generation two");
    };
    assert_eq!(graph.lineage_findings, [] as [(usize, LineageFinding); 0]);
    assert!(matches!(
        rebuild_catalogue(
            [unit(
                1,
                &EVENT_PAGE.as_slice()[..before_commit(EVENT_PAGE.as_slice())]
            )],
            settings,
            &page_vocabulary(),
            CatalogueBinding::Bytes,
            limits,
            &keys,
            None,
        ),
        Err(CatalogueError::UnsealedMember)
    ));
    let catalogue = read_catalogue(&rebuilt, limits, &keys, None).unwrap();
    let times = catalogue.member_times(RECEIPT, Some(EVENTS)).unwrap();
    let [late, early] = times.as_slice() else {
        panic!("both original producer files are in the catalogue");
    };
    assert_eq!([late.member.entry_count, early.member.entry_count], [4, 5]);
    assert_eq!(late.receipt, Bounds::new(7, 9).unwrap());
    assert_eq!(late.events, Some(Bounds::new(5, 9).unwrap()));
    assert_eq!(early.receipt, Bounds::new(1, 2).unwrap());
    assert_eq!(early.events, None);
    assert!(
        select_by_receipt(&times, Bounds::new(2, 7).unwrap())
            .map(|member| member.member.ordinal)
            .eq([1, 2])
    );
    assert!(
        select_by_events(&times, Bounds::new(9, 9).unwrap())
            .map(|member| member.member.ordinal)
            .eq([1])
    );

    let checked = catalogue
        .reconcile(limits, &keys, None, |entry| match entry.ordinal {
            1 => MemberInput::Bytes(EVENT_PAGE.as_slice()),
            _ => MemberInput::Missing,
        })
        .unwrap();
    let [found, absent] = checked.members.as_slice() else {
        panic!("a finding for each ordinal");
    };
    assert!(matches!(found.agreement, MemberAgreement::Complete));
    assert!(matches!(absent.agreement, MemberAgreement::Missing));
    let [order] = checked.order.as_slice() else {
        panic!("the receipt regression is reported once");
    };
    assert_eq!(order.ordinals, [1, 2]);
    assert_eq!(order.observation, OrderObservation::OutOfOrder);
    assert!(matches!(
        catalogue
            .reconcile(limits, &keys, None, |_| MemberInput::Bytes(
                RECEIPT_PAGE.as_slice()
            ))
            .unwrap()
            .members[0]
            .agreement,
        MemberAgreement::Replaced
    ));
    let mut short = limits;
    short.second_generation.items = 1;
    assert!(matches!(
        catalogue
            .reconcile(short, &keys, None, |_| MemberInput::Bytes(
                EVENT_PAGE.as_slice()
            ))
            .unwrap()
            .members[0]
            .agreement,
        MemberAgreement::Inconclusive(_)
    ));
    let unreadable = catalogue
        .reconcile(limits, &keys, None, |entry| match entry.ordinal {
            1 => MemberInput::Bytes(EVENT_PAGE.as_slice()),
            _ => {
                MemberInput::Unavailable(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            }
        })
        .unwrap();
    assert!(matches!(
        unreadable.members[0].agreement,
        MemberAgreement::Complete
    ));
    assert!(matches!(
        &unreadable.members[1].agreement,
        MemberAgreement::Inconclusive(HolderRefusal::Source(error))
            if error.kind() == std::io::ErrorKind::PermissionDenied
    ));
}

/// A caller can lift its detection ceiling, while increasing resources
/// cannot make an opener past the wire depth a valid member.
#[test]
fn the_holder_distinguishes_caller_and_format_depth_refusals() {
    let settings = CatalogueSettings::new(CATALOGUE, RECEIPT, Some(EVENTS)).unwrap();
    let limits = ReadLimits::default();
    let keys = SignatureInputs::default();
    let catalogued = rebuild_catalogue(
        [unit(1, EVENT_PAGE.as_slice())],
        settings,
        &page_vocabulary(),
        CatalogueBinding::Bytes,
        limits,
        &keys,
        None,
    )
    .unwrap();
    let catalogue = read_catalogue(&catalogued, limits, &keys, None).unwrap();
    let reconcile = |limits, bytes| {
        catalogue
            .reconcile(limits, &keys, None, |_| MemberInput::Bytes(bytes))
            .unwrap()
            .members
            .pop()
            .unwrap()
            .agreement
    };
    let mut short = limits;
    short.detection.nesting_depth = 1;
    assert!(matches!(
        reconcile(short, EVENT_PAGE.as_slice()),
        MemberAgreement::Inconclusive(HolderRefusal::Read(CatalogueError::Read(error)))
            if matches!(error.failure, ReadFailure::DetectionDepth { limit: 1, .. })
    ));
    assert!(matches!(
        reconcile(limits, EVENT_PAGE.as_slice()),
        MemberAgreement::Complete
    ));
    let mut too_deep = vec![0x81; 1024];
    too_deep.push(0);
    let interior = include_bytes!("fixtures/v2/P1/nesting-wire.array-1025-refused-with-tail.bin");
    for bytes in [too_deep.as_slice(), interior] {
        assert!(matches!(
            reconcile(limits, bytes),
            MemberAgreement::Replaced
        ));
    }
}

#[test]
fn page_vocabulary_refuses_a_predicate_that_would_hide_an_event_field() {
    let from = "urn:sparrow:vocab:receivedFrom";
    let to = "urn:sparrow:vocab:receivedTo";
    let count = "urn:sparrow:vocab:records";
    assert!(matches!(
        PageVocabulary::new(from, to, count, 1_000_000)
            .unwrap()
            .with_events(from, to),
        Err(RollSetError::ReusedPredicate(PageField::EventFrom))
    ));
    assert!(
        summarize_unit(
            EVENT_PAGE.as_slice(),
            &page_vocabulary(),
            ReadCapacity::default()
        )
        .unwrap()
        .events()
        .is_some()
    );
}

/// The content binding retains a canonical rewrite as the same member. A
/// head binding reports the changed head as a replacement.
#[test]
fn holder_reconciliation_distinguishes_rewrites_from_replacements() {
    use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
    use purrdf_gts::v2::{CompactionOutcome, compact};

    let ReadGraph::Second(source) = read(RECEIPT_PAGE.as_slice(), ReadCapacity::default()).unwrap()
    else {
        panic!("a generation two member");
    };
    let report = compact(
        &source,
        None,
        Limit::new(0),
        &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        Vec::new(),
    )
    .unwrap();
    let CompactionOutcome::Written(rewritten) = report.outcome else {
        panic!("the original seal has a compactable fold");
    };
    assert_ne!(RECEIPT_PAGE.as_slice(), rewritten);
    let limits = ReadLimits::default();
    let keys = SignatureInputs::default();
    let settings = CatalogueSettings::new(CATALOGUE, RECEIPT, Some(EVENTS)).unwrap();
    for binding in [CatalogueBinding::Content, CatalogueBinding::Head] {
        let bytes = rebuild_catalogue(
            [unit(1, RECEIPT_PAGE.as_slice())],
            settings,
            &page_vocabulary(),
            binding,
            limits,
            &keys,
            None,
        )
        .unwrap();
        let catalogue = read_catalogue(&bytes, limits, &keys, None).unwrap();
        let before = catalogue
            .reconcile(limits, &keys, None, |_| {
                MemberInput::Bytes(RECEIPT_PAGE.as_slice())
            })
            .unwrap();
        assert!(matches!(
            before.members[0].agreement,
            MemberAgreement::Complete
        ));
        let after = catalogue
            .reconcile(limits, &keys, None, |_| MemberInput::Bytes(&rewritten))
            .unwrap();
        assert!(match binding {
            CatalogueBinding::Content =>
                matches!(after.members[0].agreement, MemberAgreement::Rewritten),
            CatalogueBinding::Head =>
                matches!(after.members[0].agreement, MemberAgreement::Replaced),
            _ => unreachable!(),
        });
        if binding == CatalogueBinding::Content {
            let mut short = limits;
            short.labelling = Some(ReadLabellingLimits {
                lines_per_fold: 0,
                ..ReadLabellingLimits::default()
            });
            let refused = catalogue
                .reconcile(short, &keys, None, |_| {
                    MemberInput::Bytes(RECEIPT_PAGE.as_slice())
                })
                .unwrap();
            assert!(matches!(
                refused.members[0].agreement,
                MemberAgreement::Inconclusive(_)
            ));
        }
    }
}

/// A write or flush failure leaves recovery to the exclusive holder.
#[test]
fn a_failed_catalogue_append_prevents_every_later_append() {
    use std::io::{self, Write};

    struct FaultySink {
        bytes: Vec<u8>,
        fail_write: bool,
    }

    impl Write for FaultySink {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.fail_write {
                self.bytes.extend_from_slice(&bytes[..1]);
                return Err(io::Error::from(io::ErrorKind::BrokenPipe));
            }
            self.bytes.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }
    }

    let settings = CatalogueSettings::new(CATALOGUE, RECEIPT, Some(EVENTS)).unwrap();
    let vocabulary = page_vocabulary();
    let limits = ReadLimits::default();
    let keys = SignatureInputs::default();
    for fail_write in [true, false] {
        let mut writer = CatalogueWriter::new(
            FaultySink {
                bytes: Vec::new(),
                fail_write,
            },
            settings,
        );
        let first = writer.append_sealed(
            unit(1, RECEIPT_PAGE.as_slice()),
            &vocabulary,
            CatalogueBinding::Bytes,
            limits,
            &keys,
            None,
        );
        assert!(
            matches!(first, Err(CatalogueError::Io(error)) if error.kind() == io::ErrorKind::BrokenPipe)
        );
        let after_failure = writer.append_sealed(
            unit(2, EVENT_PAGE.as_slice()),
            &vocabulary,
            CatalogueBinding::Bytes,
            limits,
            &keys,
            None,
        );
        assert!(matches!(after_failure, Err(CatalogueError::WriterFailed)));
        let bytes = writer.into_inner().bytes;
        if fail_write {
            assert_eq!(bytes.len(), 1);
        } else {
            let checked = read_catalogue(&bytes, limits, &keys, None).unwrap();
            assert_eq!(checked.members().len(), 1);
        }
    }
}
