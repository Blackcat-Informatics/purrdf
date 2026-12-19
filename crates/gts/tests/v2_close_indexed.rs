// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A segment written incrementally is closed in place with its index,
//! `offsets` item and locator.

use std::borrow::Cow;
use std::io;
use std::num::NonZeroUsize;

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_gts::v2::{
    Binding, FrameType, LiveLine, LiveTerm, PackMember, RangeContent, RangeQuery, RangeTarget,
    RdfFold, ReadCapacity, ReadGraph, ReferenceFold, Referent, ResolvedLeaf, SegmentWriteError,
    SegmentWriter, Term, TermTableBound, ValueName, read, read_range,
};

#[derive(Clone, Copy, Debug)]
enum Kind {
    Plain,
    Parity,
    Live,
}

const GRAPH: &str = "https://example.org/g";
const BLOB: &[u8] = b"closing blob bytes";

fn open(kind: Kind) -> SegmentWriter<Vec<u8>> {
    let writer = match kind {
        Kind::Plain => SegmentWriter::new_indexed(Vec::new()),
        Kind::Parity => SegmentWriter::new_indexed_with_parity(Vec::new()),
        Kind::Live => SegmentWriter::new_indexed_live(Vec::new()),
    }
    .unwrap()
    .recording_positions();
    // A three-entry table is emptied repeatedly, so terms are defined again
    // under new identifiers.
    let bound = TermTableBound::new(
        NonZeroUsize::new(3).unwrap(),
        NonZeroUsize::new(1 << 20).unwrap(),
    );
    writer.with_term_table(bound).unwrap()
}

fn append(writer: &mut SegmentWriter<Vec<u8>>) {
    for index in 0..8 {
        let s = writer
            .intern_term(&LiveTerm::Iri(&format!("https://example.org/s{index}")))
            .unwrap();
        let p = writer
            .intern_term(&LiveTerm::Iri("https://example.org/p"))
            .unwrap();
        let o = writer
            .intern_term(&LiveTerm::Language {
                lexical: "object",
                language: "en",
                direction: None,
            })
            .unwrap();
        let b = writer.intern_term(&LiveTerm::Blank(b"node")).unwrap();
        let g = writer.intern_term(&LiveTerm::Iri(GRAPH)).unwrap();
        writer
            .add_lines(&[
                LiveLine::Quad([s, p, o], None),
                LiveLine::Quad([b, p, o], Some(g)),
            ])
            .unwrap();
    }
    writer.add_blob(BLOB, Some("text/plain")).unwrap();
    writer
        .add_external_blob(
            ValueName::of(b"elsewhere"),
            Some("application/octet-stream"),
        )
        .unwrap();
}

fn closed(kind: Kind) -> SegmentWriter<Vec<u8>> {
    let mut writer = open(kind);
    append(&mut writer);
    assert!(writer.term_table_resets() > 0, "the table was emptied");
    writer.add_commit().unwrap();
    assert!(!writer.is_closed());
    writer
        .close_indexed(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();
    assert!(writer.is_closed());
    writer
}

fn serve<'a>(bytes: &[u8], target: RangeTarget<'a>) -> purrdf_gts::v2::RangeAnswer<'a> {
    let end = bytes.len() as u64;
    read_range(
        end,
        RangeQuery {
            segment_end: end,
            target,
            suppression: false,
        },
        ReadCapacity::default(),
        |offset, buffer| {
            let from = usize::try_from(offset).unwrap();
            buffer.copy_from_slice(&bytes[from..from + buffer.len()]);
            Ok::<(), io::Error>(())
        },
    )
    .unwrap()
}

/// Sparse access serves a graph target and a unit target of a closed
/// incremental segment, with and without parity and under the live profile.
#[test]
fn closed_incremental_segment_is_served_by_range_reads() {
    for kind in [Kind::Plain, Kind::Parity, Kind::Live] {
        let bytes = closed(kind).into_inner();
        let RangeContent::Graph(default) = serve(&bytes, RangeTarget::Graph(None)).outcome.unwrap()
        else {
            panic!("a graph target selects rows");
        };
        assert_eq!(default.rows.len(), 8, "{kind:?}");
        let RangeContent::Graph(named) = serve(&bytes, RangeTarget::Graph(Some(GRAPH)))
            .outcome
            .unwrap()
        else {
            panic!("a graph target selects rows");
        };
        assert_eq!(named.rows.len(), 8, "{kind:?}");
        let digest = ValueName::of(BLOB).digest;
        let RangeContent::Units(units) = serve(&bytes, RangeTarget::Unit(&digest)).outcome.unwrap()
        else {
            panic!("a unit target selects units");
        };
        let [unit] = units.as_slice() else {
            panic!("one blob declares the unit ({kind:?})");
        };
        assert_eq!(unit.bytes, BLOB);
    }
}

/// The closing index states the statistics, content digest, type runs and
/// graph directory a whole read observes, including for terms a bounded table
/// defined more than once.
#[test]
fn closing_index_claims_verify_under_a_whole_read() {
    for kind in [Kind::Plain, Kind::Parity, Kind::Live] {
        let bytes = closed(kind).into_inner();
        let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
            panic!("generation 2");
        };
        let [check] = graph.index_checks.as_slice() else {
            panic!("one closing index ({kind:?})");
        };
        let prefix = check.prefix.as_ref().unwrap();
        assert!(prefix.head_matches && prefix.root_matches && prefix.type_runs_match);
        assert_eq!(prefix.graph_directory_matches, Some(true));
        assert_eq!(prefix.pack_members_match, Some(true));
        assert_eq!(graph.index_storage_findings, []);
        assert_eq!(graph.parity_findings, []);
        assert_eq!(graph.profile_violations, []);
        // Eight default-graph lines and one distinct named-graph line.
        assert_eq!(graph.rdf.lines().count(), 9);
        let report = graph
            .label_read(
                Limit::new(0),
                &mut LabellingCapacity::new(u64::MAX, u64::MAX),
            )
            .unwrap();
        let comparison = report.segments[0].closing_index.unwrap();
        assert!(comparison.statistics_match, "{kind:?}");
        assert!(comparison.content_digest_matches, "{kind:?}");
    }
}

/// After the close every append is refused with a typed error and nothing is
/// written; before it the same appends succeed.
#[test]
fn append_after_close_is_refused_and_writes_nothing() {
    for kind in [Kind::Plain, Kind::Live] {
        let expected = closed(kind).into_inner();
        let mut writer = closed(kind);
        let before = writer.position();
        assert!(matches!(
            writer.add_blob(b"late", None),
            Err(SegmentWriteError::Closed)
        ));
        assert!(matches!(
            writer.add_commit(),
            Err(SegmentWriteError::Closed)
        ));
        assert!(matches!(
            writer.add_rdf(&RdfFold::default()),
            Err(SegmentWriteError::Closed)
        ));
        assert!(matches!(
            writer.intern_term(&LiveTerm::Iri("https://example.org/late")),
            Err(SegmentWriteError::Closed)
        ));
        assert!(matches!(
            writer.add_lines(&[]),
            Err(SegmentWriteError::Closed)
        ));
        assert!(matches!(
            writer.close_indexed(
                Limit::new(0),
                &mut LabellingCapacity::new(u64::MAX, u64::MAX)
            ),
            Err(SegmentWriteError::Closed)
        ));
        assert_eq!(writer.position(), before);
        assert_eq!(
            writer.into_inner(),
            expected,
            "{kind:?} bytes are unchanged"
        );
    }
}

/// A closable writer refuses a frame its closing index cannot cover, before
/// writing it, and keeps accepting covered frames.
#[test]
fn closable_writer_refuses_uncovered_content_and_stays_open() {
    let mut writer = SegmentWriter::new_indexed(Vec::new()).unwrap();
    let before = writer.position();
    assert!(matches!(
        writer.add_value(b"declared value"),
        Err(SegmentWriteError::UncoveredContent {
            frame_type: FrameType::Value | FrameType::Chunk | FrameType::Recipe | FrameType::Pack
        })
    ));
    assert_eq!(writer.position(), before);
    writer.add_blob(b"covered", None).unwrap();
    // A plain writer cannot be closed with an index.
    let mut plain = SegmentWriter::new(Vec::new()).unwrap();
    assert!(matches!(
        plain.close_indexed(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX)
        ),
        Err(SegmentWriteError::ClosingIndexAbsent)
    ));
}

/// A structural pack rejects empty chunks without advancing output, then
/// closes and verifies a nonempty chunk and an empty blob.
#[test]
fn structural_pack_refuses_an_empty_chunk_before_writing() {
    let mut writer = SegmentWriter::new_structural_indexed(Vec::new()).unwrap();
    let capacity = NonZeroUsize::new(64).unwrap();
    let start = writer.position();
    assert!(matches!(
        writer.add_pack(
            &[PackMember::Chunk(b"ok"), PackMember::Chunk(b"")],
            capacity
        ),
        Err(SegmentWriteError::EmptyPackChunk { member: 1 })
    ));
    assert_eq!(writer.position(), start);
    writer
        .add_pack(
            &[
                PackMember::Chunk(b"ok"),
                PackMember::Blob {
                    bytes: b"",
                    media_type: None,
                },
            ],
            capacity,
        )
        .unwrap();
    writer
        .close_indexed(Limit::new(0), &mut LabellingCapacity::new(0, 0))
        .unwrap();
    let bytes = writer.into_inner();
    let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
        panic!("a generation 2 file");
    };
    assert_eq!(graph.unreferenced_units.len(), 1);
    assert_eq!(graph.blobs[0].bytes.as_ref(), b"");
    let [closing] = graph.index_checks.as_slice() else {
        panic!("one structural closing index");
    };
    assert_eq!(
        closing.prefix.as_ref().unwrap().pack_members_match,
        Some(true)
    );
}

/// The full-index writer refuses a pack before writing and still closes afterwards.
#[test]
fn closable_writer_refuses_a_pack_before_writing_and_closes() {
    let mut writer = SegmentWriter::new_indexed(Vec::new()).unwrap();
    let before = writer.position();
    assert!(matches!(
        writer.add_pack(
            &[PackMember::Chunk(b"a unit the index does not state")],
            NonZeroUsize::new(64).unwrap()
        ),
        Err(SegmentWriteError::UncoveredContent {
            frame_type: FrameType::Pack
        })
    ));
    assert_eq!(writer.position(), before, "a refused pack writes nothing");
    writer.add_blob(b"covered", None).unwrap();
    writer
        .close_indexed(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();
}

/// A closable writer refuses bindings and suppressions before the RDF frames
/// reach the sink, so it stays closable; the same call with empty references
/// succeeds.
#[test]
fn closable_writer_refuses_references_before_writing_and_stays_closable() {
    let mut fold = RdfFold::default();
    let term = fold
        .intern_term(Term::Iri(Cow::Borrowed("https://example.org/bound")))
        .unwrap();
    let mut references = ReferenceFold::default();
    references.bindings.push(Binding {
        term: ResolvedLeaf::Named(term),
        referent: Referent::Frame([7; 32]),
    });
    let mut writer = SegmentWriter::new_indexed(Vec::new()).unwrap();
    let before = writer.position();
    assert!(matches!(
        writer.add_rdf_with_references(&fold, &references),
        Err(SegmentWriteError::UncoveredContent {
            frame_type: FrameType::Bindings
        })
    ));
    assert_eq!(writer.position(), before, "nothing reached the sink");
    writer
        .add_rdf_with_references(&fold, &ReferenceFold::default())
        .unwrap();
    writer
        .close_indexed(
            Limit::new(0),
            &mut LabellingCapacity::new(u64::MAX, u64::MAX),
        )
        .unwrap();
    assert!(writer.is_closed());
}

/// A blob longer than one chunk can never be a whole-blob frame, so a closable
/// writer refuses it before reading its source.
#[test]
fn closable_writer_refuses_a_chunked_blob_before_reading_the_source() {
    struct Unread;
    impl io::Read for Unread {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("the source must not be read"))
        }
    }
    let mut writer = SegmentWriter::new_indexed(Vec::new()).unwrap();
    assert!(matches!(
        writer.add_chunked_blob_from_reader(Unread, 1 << 20, NonZeroUsize::new(64).unwrap(), None),
        Err(SegmentWriteError::UncoveredContent { .. })
    ));
    let small = vec![9_u8; 1000];
    writer
        .add_chunked_blob_from_reader(small.as_slice(), 1000, NonZeroUsize::new(64).unwrap(), None)
        .unwrap();
}

/// Closing without an explicit commit writes the commit itself: the bytes
/// equal those of a segment that committed explicitly before closing.
#[test]
fn close_commits_unwritten_rows_exactly_as_an_explicit_commit_does() {
    let close = |writer: &mut SegmentWriter<Vec<u8>>| {
        writer
            .close_indexed(
                Limit::new(0),
                &mut LabellingCapacity::new(u64::MAX, u64::MAX),
            )
            .unwrap();
    };
    let rows_only = |writer: &mut SegmentWriter<Vec<u8>>| {
        let s = writer
            .intern_term(&LiveTerm::Iri("https://example.org/s"))
            .unwrap();
        let p = writer
            .intern_term(&LiveTerm::Iri("https://example.org/p"))
            .unwrap();
        let o = writer
            .intern_term(&LiveTerm::Iri("https://example.org/o"))
            .unwrap();
        writer
            .add_lines(&[LiveLine::Quad([s, p, o], None)])
            .unwrap();
    };
    let mut implicit = open(Kind::Plain);
    rows_only(&mut implicit);
    close(&mut implicit);
    let mut explicit = open(Kind::Plain);
    rows_only(&mut explicit);
    explicit.add_commit().unwrap();
    close(&mut explicit);
    let bytes = implicit.into_inner();
    assert_eq!(bytes, explicit.into_inner());
    let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
        panic!("generation 2");
    };
    assert_eq!(graph.rdf.lines().count(), 1);
    assert_eq!(graph.index_storage_findings, []);
}

/// The closing items follow the last frame in the specified order: the index,
/// the final span's parity, `offsets`, then the locator, and the same input
/// closes to the same bytes.
#[test]
fn closing_items_follow_the_specified_order_deterministically() {
    for kind in [Kind::Plain, Kind::Parity] {
        let mut writer = closed(kind);
        let positions = writer.take_frame_positions().unwrap();
        let types: Vec<_> = positions.iter().map(|p| p.frame_type).collect();
        let tail = if matches!(kind, Kind::Parity) {
            &types[types.len() - 3..]
        } else {
            &types[types.len() - 2..]
        };
        let expected: &[FrameType] = if matches!(kind, Kind::Parity) {
            &[FrameType::Commit, FrameType::Index, FrameType::Parity]
        } else {
            &[FrameType::Commit, FrameType::Index]
        };
        assert_eq!(tail, expected, "{kind:?}");
        let last = positions.last().unwrap();
        let bytes = writer.into_inner();
        let rest = &bytes[usize::try_from(last.offset + last.length).unwrap()..];
        // `offsets` is item kind 4 and the locator item kind 3 with a
        // fixed-width distance, last in the segment.
        assert_eq!(&rest[..2], &[0x82, 4], "{kind:?}");
        assert_eq!(&rest[rest.len() - 11..][..3], &[0x82, 3, 0x1b], "{kind:?}");
        assert_eq!(bytes, closed(kind).into_inner(), "{kind:?}");
    }
}
