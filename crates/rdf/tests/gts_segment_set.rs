// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A set of GTS v2 segment files queried as one lazily materialized dataset.
//!
//! The behavior under test is the equality of the set's answers with the answers of
//! the union of the same segments loaded resident, and the laziness that justifies
//! the set: opening reads no segment, and a query decodes only the segments whose
//! summaries admit its patterns.

use std::num::NonZeroU64;
use std::sync::{Arc, Mutex};

use purrdf_core::{PageId, PagedQueryLimits, SparqlRequest, SparqlResult};
use purrdf_gts::v2::{
    Line, LiteralDirection, RdfFold, ReadCapacity, SegmentWriter, Term, TermId as WireId,
};
use purrdf_rdf::gts::{SegmentSetError, SegmentSetIndex, SegmentSource, read_gts_dataset};
use purrdf_sparql_eval::{NativeSparqlEngine, QueryOptions};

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
    ) -> Result<std::borrow::Cow<'_, [u8]>, Box<dyn std::error::Error + Send + Sync>> {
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

fn open(source: Arc<dyn SegmentSource>, segments: &[Vec<u8>]) -> purrdf_core::PagedDataset {
    let mut index = SegmentSetIndex::new();
    for bytes in segments {
        index.push_segment(bytes, ReadCapacity::default()).unwrap();
    }
    // Persist and reopen, so the dataset under test is built only from the stored
    // index and never from the in-memory build state.
    let stored = index.encode().unwrap();
    SegmentSetIndex::decode(&stored)
        .unwrap()
        .open(source, ReadCapacity::default())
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
        let view = paged.query_view(PagedQueryLimits::UNBOUNDED);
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
    let view = paged.query_view(PagedQueryLimits::UNBOUNDED);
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
    let view = paged.query_view(PagedQueryLimits::UNBOUNDED);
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
    let mut altered = segments.clone();
    let last = altered[1].len() - 1;
    altered[1][last] ^= 1;
    let paged = open(Arc::new(altered), &segments);
    let engine = NativeSparqlEngine::new();
    let view = paged.query_view(PagedQueryLimits::UNBOUNDED);
    let refused = request("SELECT ?o WHERE { ex:s1 ex:p ?o }");
    assert!(
        engine
            .query_fallible_view(
                &view,
                SparqlRequest {
                    query: &refused,
                    base_iri: None,
                    substitutions: &[]
                },
                &QueryOptions::EMPTY,
            )
            .is_err()
    );
    let view = paged.query_view(PagedQueryLimits::UNBOUNDED);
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
