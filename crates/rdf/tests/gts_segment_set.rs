// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A set of GTS v2 segment files queried as one lazily materialized dataset.
//!
//! The behavior under test is the equality of the set's answers with the answers of
//! the union of the same segments loaded resident, and the laziness that justifies
//! the set: opening reads no segment, and a query decodes only the segments whose
//! summaries admit its patterns.

use std::error::Error;
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use purrdf_core::{PageId, PagedQueryLimits, SparqlRequest, SparqlResult};
use purrdf_gts::v2::{
    Line, LiteralDirection, RdfFold, ReadCapacity, SegmentWriter, SignatureInputs, Term,
    TermId as WireId,
};
use purrdf_rdf::gts::{
    GtsV2DatasetError, PersistedSegmentSet, SegmentMismatch, SegmentSetError, SegmentSetIndex,
    SegmentSource, read_gts_dataset, read_gts_v2_rdf_dataset,
};
use purrdf_sparql_eval::{FallibleSparqlError, NativeSparqlEngine, QueryOptions};

const SEGMENTS: usize = 6;
const PREFIXES: &str = "PREFIX ex: <https://example.org/>\n\
    PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>\n";

fn iri(fold: &mut RdfFold, local: &str) -> WireId {
    fold.intern_term(Term::Iri(format!("https://example.org/{local}").into()))
        .unwrap()
}

/// One closed segment of a time-partitioned set. Every segment holds its own
/// subject, a link to the next segment's subject (so a join crosses segments), a
/// quad in one of two named graphs, a blank node whose wire label is the same in
/// every segment, and a language-tagged literal. Segment two also holds an RDF 1.2
/// reifier binding and annotation, and segment four a declared empty graph.
fn segment(index: usize) -> Vec<u8> {
    let mut fold = RdfFold::default();
    let subject = iri(&mut fold, &format!("s{index}"));
    let next = iri(&mut fold, &format!("s{}", index + 1));
    let p = iri(&mut fold, "p");
    let link = iri(&mut fold, "next");
    let in_graph = iri(&mut fold, "inG");
    let blank_p = iri(&mut fold, "blank");
    let val = iri(&mut fold, "val");
    let label = iri(&mut fold, "label");
    let graph = iri(&mut fold, &format!("g{}", index % 2));
    let object = iri(&mut fold, &format!("o{index}"));
    let integer = fold
        .intern_term(Term::Iri("http://www.w3.org/2001/XMLSchema#integer".into()))
        .unwrap();
    let number = fold
        .intern_term(Term::Typed {
            lexical: format!("{index}").into(),
            datatype: integer,
        })
        .unwrap();
    let blank = fold
        .intern_term(Term::Blank {
            segment: 0,
            label: b"same".as_slice().into(),
        })
        .unwrap();
    let chat = fold
        .intern_term(Term::Language {
            lexical: format!("chat{index}").into(),
            language: "fr".into(),
            direction: Some(LiteralDirection::RightToLeft),
        })
        .unwrap();
    fold.add_line(Line::Quad([subject, p, number], None))
        .unwrap();
    fold.add_line(Line::Quad([subject, link, next], None))
        .unwrap();
    fold.add_line(Line::Quad([subject, in_graph, object], Some(graph)))
        .unwrap();
    fold.add_line(Line::Quad([subject, blank_p, blank], None))
        .unwrap();
    fold.add_line(Line::Quad([blank, val, number], None))
        .unwrap();
    fold.add_line(Line::Quad([subject, label, chat], None))
        .unwrap();
    if index == 2 {
        let says = iri(&mut fold, "says");
        let certainty = iri(&mut fold, "certainty");
        let reifier = iri(&mut fold, "r2");
        let triple = fold
            .intern_term(Term::Triple([subject, says, object]))
            .unwrap();
        fold.add_line(Line::Quad([subject, says, object], None))
            .unwrap();
        fold.add_line(Line::ReifierBinding([reifier, triple], None))
            .unwrap();
        fold.add_line(Line::Annotation(
            [reifier, certainty, number],
            NonZeroU64::new(1).unwrap(),
            None,
        ))
        .unwrap();
    }
    if index == 4 {
        let empty = iri(&mut fold, "empty4");
        fold.add_line(Line::EmptyGraph(empty)).unwrap();
    }
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_rdf(&fold).unwrap();
    writer.add_commit().unwrap();
    writer.into_inner()
}

/// Segment bytes that record which ordinals were fetched.
struct Recording {
    segments: Vec<Vec<u8>>,
    fetched: Mutex<Vec<u64>>,
}

impl SegmentSource for Recording {
    fn segment(
        &self,
        ordinal: u64,
    ) -> Result<std::borrow::Cow<'_, [u8]>, Box<dyn Error + Send + Sync>> {
        self.fetched.lock().unwrap().push(ordinal);
        self.segments.segment(ordinal)
    }
}

fn request(query: &str) -> String {
    format!("{PREFIXES}{query}")
}

fn normalized(
    variables: &impl std::fmt::Debug,
    rows: &[impl std::fmt::Debug],
) -> (String, Vec<String>) {
    let mut rows: Vec<String> = rows.iter().map(|row| format!("{row:?}")).collect();
    rows.sort();
    (format!("{variables:?}"), rows)
}

const QUERIES: &[&str] = &[
    "SELECT ?s ?o WHERE { ?s ex:p ?o }",
    "SELECT ?a ?c WHERE { ?a ex:next ?b . ?b ex:next ?c }",
    "SELECT ?g ?s WHERE { GRAPH ?g { ?s ex:inG ?o } }",
    "SELECT ?s ?b ?v WHERE { ?s ex:blank ?b . ?b ex:val ?v }",
    "SELECT ?s ?l WHERE { ?s ex:label ?l }",
    "SELECT ?g WHERE { GRAPH ?g {} }",
    "SELECT ?r ?s WHERE { ?r rdf:reifies <<( ?s ex:says ?o )>> }",
    "SELECT ?s ?v WHERE { ?s ex:says ?o {| ex:certainty ?v |} }",
    "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }",
    "SELECT ?o WHERE { ex:s3 ex:p ?o }",
];

fn persist(segments: &[Vec<u8>]) -> Vec<u8> {
    let mut index = SegmentSetIndex::new();
    for bytes in segments {
        index.push_segment(bytes, ReadCapacity::default()).unwrap();
    }
    // Persist and reopen, so the dataset under test is built only from the stored
    // index and never from the in-memory build state.
    index.encode().unwrap()
}

#[test]
fn the_fold_free_reader_honors_its_item_capacity() {
    let bytes = segment(0);
    let inputs = SignatureInputs::default();
    let capacity = ReadCapacity {
        items: 0,
        ..ReadCapacity::default()
    };
    assert!(matches!(
        read_gts_v2_rdf_dataset(&bytes, capacity, &inputs),
        Err(GtsV2DatasetError::Read(_))
    ));
    let dataset = read_gts_v2_rdf_dataset(&bytes, ReadCapacity::default(), &inputs).unwrap();
    assert!(dataset.quad_count() > 0);
}

fn open(
    source: Arc<dyn SegmentSource>,
    segments: &[Vec<u8>],
) -> PersistedSegmentSet<Cursor<Vec<u8>>> {
    SegmentSetIndex::open_persisted(
        Cursor::new(persist(segments)),
        source,
        ReadCapacity::default(),
    )
    .unwrap()
}

/// The set answers every query as the union of its segments loaded resident does,
/// over shapes that cross segments (a join along a chain), name graphs, share a
/// blank label between files, and use RDF 1.2 triple terms, reifiers and
/// annotations. The resident side is the independent whole-file reader over the
/// segments concatenated.
#[test]
fn set_answers_equal_the_union_loaded_resident() {
    let segments: Vec<Vec<u8>> = (0..SEGMENTS).map(segment).collect();
    let resident = read_gts_dataset(&segments.concat()).unwrap();
    let paged = open(Arc::new(segments.clone()), &segments);
    let engine = NativeSparqlEngine::new();
    for query in QUERIES {
        let query = request(query);
        let plan = engine.prepare_query(&query, None).unwrap();
        let SparqlResult::Solutions {
            variables, rows, ..
        } = engine
            .query_prepared(&resident, &plan, &[], &QueryOptions::EMPTY)
            .unwrap()
        else {
            panic!("SELECT returns solutions")
        };
        let (variables, rows) = normalized(&variables, &rows);
        let view = paged.query_view(PagedQueryLimits::UNBOUNDED).unwrap();
        let actual = engine
            .query_fallible_view(
                &view,
                SparqlRequest {
                    query: &query,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions::EMPTY,
            )
            .unwrap();
        let (actual_variables, actual_rows) = {
            let (variables, rows) = actual.result.solutions().expect("SELECT shape");
            normalized(&variables, rows)
        };
        assert_eq!(actual_variables, variables, "{query}");
        assert_eq!(actual_rows, rows, "{query}");
        assert!(
            !rows.is_empty() || query.contains("GRAPH ?g {}"),
            "{query} selects something"
        );
    }
    paged.verify_parts().unwrap();
}

/// Opening reads no segment, and a query bound to one subject decodes exactly the
/// segment whose summary admits it, while an unbound query touches every segment.
#[test]
fn opening_reads_no_segment_and_a_bound_query_decodes_only_its_segment() {
    let segments: Vec<Vec<u8>> = (0..SEGMENTS).map(segment).collect();
    let source = Arc::new(Recording {
        segments: segments.clone(),
        fetched: Mutex::new(Vec::new()),
    });
    let paged = open(source.clone(), &segments);
    assert!(
        source.fetched.lock().unwrap().is_empty(),
        "open must not read a segment body"
    );
    let engine = NativeSparqlEngine::new();
    let bound = request("SELECT ?o WHERE { ex:s3 ex:p ?o }");
    let view = paged.query_view(PagedQueryLimits::UNBOUNDED).unwrap();
    let answer = engine
        .query_fallible_view(
            &view,
            SparqlRequest {
                query: &bound,
                base_iri: None,
                substitutions: &[],
            },
            &QueryOptions::EMPTY,
        )
        .unwrap();
    assert_eq!(answer.result.solutions().unwrap().1.len(), 1);
    assert_eq!(answer.evidence.requested_pages, vec![PageId(3)]);
    assert_eq!(*source.fetched.lock().unwrap(), vec![3]);

    source.fetched.lock().unwrap().clear();
    let all = request("SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }");
    let view = paged.query_view(PagedQueryLimits::UNBOUNDED).unwrap();
    let answer = engine
        .query_fallible_view(
            &view,
            SparqlRequest {
                query: &all,
                base_iri: None,
                substitutions: &[],
            },
            &QueryOptions::EMPTY,
        )
        .unwrap();
    assert_eq!(answer.evidence.consumed_pages, SEGMENTS as u64);
}

/// A segment whose bytes differ from the bytes the index was built over fails the
/// operation with a typed fault instead of answering from them; the neighbouring
/// untouched segments still answer.
#[test]
fn a_changed_segment_is_refused_and_unrelated_segments_still_answer() {
    let segments: Vec<Vec<u8>> = (0..SEGMENTS).map(segment).collect();
    let engine = NativeSparqlEngine::new();
    let refused = request("SELECT ?o WHERE { ex:s1 ex:p ?o }");
    for shortened in [false, true] {
        let mut altered = segments.clone();
        let last = altered[1].len() - 1;
        let expected = if shortened {
            altered[1].truncate(last);
            SegmentMismatch::Length {
                expected: segments[1].len() as u64,
                actual: last as u64,
            }
        } else {
            altered[1][last] ^= 1;
            let digest = |bytes: &[u8]| {
                purrdf_hash::hex::Digest32::new(*purrdf_hash::blake3::hash(bytes).as_bytes())
            };
            SegmentMismatch::Digest {
                expected: digest(&segments[1]),
                actual: digest(&altered[1]),
            }
        };
        let paged = open(Arc::new(altered), &segments);
        let failure = paged.verify_parts().unwrap_err();
        let SegmentSetError::Seal(purrdf_core::PagedFreezeError::Page(fault)) = &*failure else {
            panic!("{failure}")
        };
        assert_eq!(fault.page, PageId(1));
        assert_eq!(
            fault.source().unwrap().downcast_ref::<SegmentMismatch>(),
            Some(&expected)
        );
        let view = paged.query_view(PagedQueryLimits::UNBOUNDED).unwrap();
        let Err(FallibleSparqlError::Operational { error, .. }) = engine.query_fallible_view(
            &view,
            SparqlRequest {
                query: &refused,
                base_iri: None,
                substitutions: &[],
            },
            &QueryOptions::EMPTY,
        ) else {
            panic!("changed segment must fail the operation")
        };
        assert!(matches!(
            error,
            purrdf_core::PagedQueryError::InvalidData {
                page: PageId(1),
                ..
            }
        ));
        assert_eq!(
            error.source().unwrap().downcast_ref::<SegmentMismatch>(),
            Some(&expected)
        );
        let view = paged.query_view(PagedQueryLimits::UNBOUNDED).unwrap();
        let neighbour = request("SELECT ?o WHERE { ex:s0 ex:p ?o }");
        let answer = engine
            .query_fallible_view(
                &view,
                SparqlRequest {
                    query: &neighbour,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions::EMPTY,
            )
            .unwrap();
        assert_eq!(answer.result.solutions().unwrap().1.len(), 1);
    }
}

struct MissingSegment(Vec<Vec<u8>>);

impl SegmentSource for MissingSegment {
    fn segment(
        &self,
        ordinal: u64,
    ) -> Result<std::borrow::Cow<'_, [u8]>, Box<dyn Error + Send + Sync>> {
        if ordinal == 1 {
            return Err(io::Error::from(io::ErrorKind::NotFound).into());
        }
        self.0.segment(ordinal)
    }
}

#[test]
fn a_segment_read_failure_keeps_its_native_cause() {
    let segments: Vec<Vec<u8>> = (0..SEGMENTS).map(segment).collect();
    let paged = open(Arc::new(MissingSegment(segments.clone())), &segments);
    let failure = paged.verify_parts().unwrap_err();
    let SegmentSetError::Seal(purrdf_core::PagedFreezeError::Page(fault)) = &*failure else {
        panic!("{failure}")
    };
    assert_eq!(fault.page, PageId(1));
    assert_eq!(
        fault
            .source()
            .unwrap()
            .downcast_ref::<io::Error>()
            .map(io::Error::kind),
        Some(io::ErrorKind::NotFound)
    );
    let engine = NativeSparqlEngine::new();
    for (subject, missing) in [("s0", false), ("s1", true)] {
        let view = paged.query_view(PagedQueryLimits::UNBOUNDED).unwrap();
        let query = request(&format!("SELECT ?o WHERE {{ ex:{subject} ex:p ?o }}"));
        let result = engine.query_fallible_view(
            &view,
            SparqlRequest {
                query: &query,
                base_iri: None,
                substitutions: &[],
            },
            &QueryOptions::EMPTY,
        );
        if missing {
            let Err(FallibleSparqlError::Operational { error, .. }) = result else {
                panic!("the missing segment must fail the query");
            };
            let cause = error
                .source()
                .and_then(|source| source.downcast_ref::<io::Error>());
            assert_eq!(cause.map(io::Error::kind), Some(io::ErrorKind::NotFound));
        } else {
            assert_eq!(result.unwrap().result.solutions().unwrap().1.len(), 1);
        }
    }
}

struct MeteredIndex {
    reader: Cursor<Vec<u8>>,
    bytes_read: Arc<AtomicUsize>,
}

impl Read for MeteredIndex {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let count = self.reader.read(output)?;
        self.bytes_read.fetch_add(count, Ordering::Relaxed);
        Ok(count)
    }
}

impl Seek for MeteredIndex {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.reader.seek(position)
    }
}

/// Opening needs only the bounded directory. Query preparation refuses damaged
/// metadata even in the last page, before any summary can suppress a page read.
#[test]
fn persisted_open_reads_only_the_directory_and_checks_payload_before_pruning() {
    let segments: Vec<Vec<u8>> = (0..SEGMENTS).map(segment).collect();
    let good = persist(&segments);
    let mut damaged = good.clone();
    let last = damaged.len() - 1;
    damaged[last] ^= 1;
    let source = Arc::new(Recording {
        segments,
        fetched: Mutex::new(Vec::new()),
    });
    for (bytes, intact) in [(good, true), (damaged, false)] {
        let index_bytes = bytes.len();
        let bytes_read = Arc::new(AtomicUsize::new(0));
        let reader = MeteredIndex {
            reader: Cursor::new(bytes),
            bytes_read: bytes_read.clone(),
        };
        let set = SegmentSetIndex::open_persisted(reader, source.clone(), ReadCapacity::default())
            .unwrap();
        assert!(bytes_read.load(Ordering::Relaxed) <= 128 * (SEGMENTS + 1));
        assert!(bytes_read.load(Ordering::Relaxed) < index_bytes);
        let view = set.query_view(PagedQueryLimits::UNBOUNDED);
        if intact {
            assert!(view.is_ok());
            assert_eq!(bytes_read.load(Ordering::Relaxed), index_bytes);
            assert!(set.query_view(PagedQueryLimits::UNBOUNDED).is_ok());
            assert_eq!(bytes_read.load(Ordering::Relaxed), index_bytes);
        } else {
            assert!(matches!(view, Err(cause) if matches!(&*cause, SegmentSetError::Format(_))));
        }
        assert!(source.fetched.lock().unwrap().is_empty());
    }
}

fn increase_directory_field(index: &mut [u8], ordinal: usize, offset: usize) {
    let start = 57 + ordinal * 88 + offset;
    let stored = &mut index[start..start + 8];
    let value = u64::from_le_bytes(stored.try_into().unwrap());
    stored.copy_from_slice(&(value + 1).to_le_bytes());
    let checksum = 57 + SEGMENTS * 88;
    let digest = purrdf_hash::blake3::hash(&index[..checksum]);
    index[checksum..checksum + 32].copy_from_slice(digest.as_bytes());
}

#[test]
fn a_charge_mismatch_is_refused_before_fetching_any_segment() {
    let segments: Vec<Vec<u8>> = (0..SEGMENTS).map(segment).collect();
    let mut index = persist(&segments);
    let source = Arc::new(Recording {
        segments,
        fetched: Mutex::new(Vec::new()),
    });
    assert!(SegmentSetIndex::decode(&index).is_ok());
    increase_directory_field(&mut index, 0, 32);
    let message = "segment length differs from the sealed page byte charge";
    assert!(matches!(
        SegmentSetIndex::decode(&index),
        Err(SegmentSetError::Format(reason)) if reason == message
    ));

    let set = SegmentSetIndex::open_persisted(
        Cursor::new(index),
        source.clone(),
        ReadCapacity::default(),
    )
    .unwrap();
    assert!(matches!(
        set.query_view(PagedQueryLimits::UNBOUNDED),
        Err(cause) if matches!(&*cause, SegmentSetError::Format(reason) if *reason == message)
    ));
    assert!(source.fetched.lock().unwrap().is_empty());
}

#[test]
fn cold_verification_checks_the_segment_blank_scope_count() {
    let segments: Vec<Vec<u8>> = (0..SEGMENTS).map(segment).collect();
    let mut index = persist(&segments);
    let source = Arc::new(segments);
    let capacity = ReadCapacity::default();
    SegmentSetIndex::open_persisted(Cursor::new(&index), source.clone(), capacity)
        .unwrap()
        .verify_parts()
        .unwrap();

    // Change only the last directory record, so no subsequent scope base moves.
    increase_directory_field(&mut index, SEGMENTS - 1, 40);

    let set = SegmentSetIndex::open_persisted(Cursor::new(index), source, capacity).unwrap();
    assert!(matches!(
        &*set.verify_parts().unwrap_err(),
        SegmentSetError::Seal(purrdf_core::PagedFreezeError::Page(fault))
            if fault.page == PageId((SEGMENTS - 1) as u64)
                && matches!(fault.source().and_then(|cause|cause.downcast_ref::<SegmentMismatch>()),Some(SegmentMismatch::BlankScopes{expected,actual}) if *expected==*actual+1)
    ));
}

/// A damaged persisted index is refused, and the intact index round-trips to the
/// same bytes.
#[test]
fn the_persisted_index_is_checksummed_and_deterministic() {
    let segments: Vec<Vec<u8>> = (0..3).map(segment).collect();
    let mut index = SegmentSetIndex::new();
    for bytes in &segments {
        index.push_segment(bytes, ReadCapacity::default()).unwrap();
    }
    let stored = index.encode().unwrap();
    let again = SegmentSetIndex::decode(&stored).unwrap().encode().unwrap();
    assert_eq!(stored, again);
    let mut damaged = stored.clone();
    damaged[20] ^= 1;
    assert!(matches!(
        SegmentSetIndex::decode(&damaged),
        Err(SegmentSetError::Format(_))
    ));
    assert!(SegmentSetIndex::decode(&stored[..stored.len() - 1]).is_err());
    // A segment that is not complete generation 2 RDF is not added.
    assert!(
        index
            .push_segment(b"not a segment", ReadCapacity::default())
            .is_err()
    );
    assert_eq!(index.len(), 3);
}
