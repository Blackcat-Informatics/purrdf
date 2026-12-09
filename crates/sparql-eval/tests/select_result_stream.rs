// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A SELECT cursor written row by row is the resident document, byte for byte.
//!
//! `PreparedSelectCursor::write_results` is the row-at-a-time spelling of
//! `purrdf_sparql_results::serialize_into` over the resident result of the same query. The
//! corpus holds every cell shape a results document spells differently per format: IRIs,
//! blank nodes, plain, quoted, language-tagged, directional and typed literals, text that
//! CSV, TSV, JSON and XML each escape, a triple term holding a directional literal, and an
//! unbound cell. A source whose reads fail mid-stream is driven through the fallible cursor.

use purrdf_core::{
    BlankScope, InMemoryPageProvider, PageGeneration, PagedDataset, PagedQueryLimits, RdfDataset,
    RdfDatasetBuilder, RdfLiteral, RdfTextDirection, SparqlRequest, SparqlResult,
};
use purrdf_sparql_eval::engine::SelectStreamError;
use purrdf_sparql_eval::eval::SelectCompletion;
use purrdf_sparql_eval::{FallibleSparqlError, NativeSparqlEngine, QueryGovernors, QueryOptions};
use purrdf_sparql_results::{
    Error, ProvenanceNamespace, ResultProvenance, SolutionProvenance, SparqlResultsFormat,
    serialize_into,
};
mod support;
use std::io::Write;
use std::sync::Arc;
use support::fallible::{ScriptedFault, two_page_faulting_dataset};

const EX: &str = "http://example.org/";

fn corpus(with_direction: bool) -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let p = b.intern_iri(&format!("{EX}p")).unwrap();
    let q = b.intern_iri(&format!("{EX}q")).unwrap();
    let mut literals = vec![
        RdfLiteral::simple("plain"),
        RdfLiteral::simple("quote \" comma , tab \t newline \n cr \r back \\ angle <&>"),
        RdfLiteral::simple("non-ascii \u{e9}\u{4e2d}\u{1f600}"),
        RdfLiteral {
            lexical_form: "tagged".into(),
            language: Some("en-GB".into()),
            direction: None,
            datatype: None,
        },
        RdfLiteral::typed("42", "http://www.w3.org/2001/XMLSchema#integer"),
    ];
    if with_direction {
        literals.push(RdfLiteral {
            lexical_form: "ltr text".into(),
            language: Some("ar".into()),
            direction: Some(RdfTextDirection::Ltr),
            datatype: None,
        });
    }
    for (i, literal) in literals.into_iter().enumerate() {
        let s = b.intern_iri(&format!("{EX}s{i}")).unwrap();
        let o = b.intern_literal(literal).unwrap();
        b.push_quad(s, p, o, None).unwrap();
        if i % 2 == 0 {
            let r = b.intern_iri(&format!("{EX}r{i}")).unwrap();
            b.push_quad(s, q, r, None).unwrap();
        }
    }
    let s = b.intern_iri(&format!("{EX}sb")).unwrap();
    let blank = b.intern_blank("b0", BlankScope::DEFAULT).unwrap();
    b.push_quad(s, p, blank, None).unwrap();
    b.freeze().unwrap()
}

const QUERIES: [&str; 4] = [
    "SELECT ?s ?o ?r WHERE { ?s <http://example.org/p> ?o OPTIONAL { ?s <http://example.org/q> ?r } } ORDER BY ?s",
    "SELECT ?o WHERE { ?s <http://example.org/p> ?o } ORDER BY ?o",
    "SELECT ?s WHERE { ?s <http://example.org/missing> ?o }",
    "SELECT ?t WHERE { BIND(<<( <http://example.org/a> <http://example.org/b> \"d\"@ar--ltr )>> AS ?t) }",
];

fn resident(
    engine: &NativeSparqlEngine,
    dataset: &Arc<RdfDataset>,
    query: &str,
    format: SparqlResultsFormat,
    provenance: &ResultProvenance,
    namespace: Option<&ProvenanceNamespace>,
) -> (Vec<u8>, bool) {
    let prepared = engine.prepare_query(query, None).unwrap();
    let result: SparqlResult = engine
        .query_prepared(dataset, &prepared, &[], &QueryOptions::EMPTY)
        .unwrap();
    let mut out = Vec::new();
    let outcome = serialize_into(&result, format, provenance, namespace, &mut out).unwrap();
    (out, outcome.provenance_dropped)
}

fn streamed(
    engine: &NativeSparqlEngine,
    dataset: &Arc<RdfDataset>,
    query: &str,
    format: SparqlResultsFormat,
    provenance: &ResultProvenance,
    namespace: Option<&ProvenanceNamespace>,
) -> (Vec<u8>, bool) {
    let prepared = engine.prepare_query(query, None).unwrap();
    let mut cursor = engine
        .open_select_cursor(dataset.as_ref(), &prepared, &[], &QueryOptions::EMPTY)
        .unwrap();
    let mut out = Vec::new();
    let outcome = cursor
        .write_results(format, provenance, namespace, &mut out)
        .unwrap();
    assert_eq!(outcome.bytes_written, out.len() as u64);
    (out, outcome.provenance_dropped)
}

/// Streamed equals resident for every format, query and provenance request, with and
/// without a directional literal in the data.
#[test]
fn streamed_results_equal_resident_results_in_every_format() {
    let engine = NativeSparqlEngine::new();
    let namespace = ProvenanceNamespace::new("prov", "http://example.org/ns#").unwrap();
    let provenance = ResultProvenance {
        query_hash: Some("abc123".into()),
        engine: Some("purrdf".into()),
        solutions: vec![SolutionProvenance {
            sources: vec!["src-1".into(), "src<2>".into()],
        }],
    };
    for with_direction in [false, true] {
        let dataset = corpus(with_direction);
        for query in QUERIES {
            for format in SparqlResultsFormat::ALL {
                for (prov, ns) in [
                    (&ResultProvenance::default(), None),
                    (&provenance, None),
                    (&provenance, Some(&namespace)),
                ] {
                    let expected = resident(&engine, &dataset, query, format, prov, ns);
                    let actual = streamed(&engine, &dataset, query, format, prov, ns);
                    assert_eq!(
                        (String::from_utf8_lossy(&actual.0), actual.1),
                        (String::from_utf8_lossy(&expected.0), expected.1),
                        "{format:?} with_direction={with_direction}: {query}"
                    );
                }
            }
        }
    }
}

/// A governor that ends the cursor after rows were written is an error and the document is
/// never closed; the same query ungoverned completes.
#[test]
fn a_cursor_the_governor_ended_is_never_reported_complete() {
    let engine = NativeSparqlEngine::new();
    let dataset = corpus(false);
    let prepared = engine.prepare_query(QUERIES[1], None).unwrap();
    for format in SparqlResultsFormat::ALL {
        let mut cursor = engine
            .open_select_cursor_governed_view(
                dataset.as_ref(),
                &prepared,
                &[],
                &QueryOptions::EMPTY,
                &QueryGovernors::UNBOUNDED.with_max_answers(2),
            )
            .unwrap();
        let mut out = Vec::new();
        let refusal = cursor
            .write_results(format, &ResultProvenance::default(), None, &mut out)
            .unwrap_err();
        assert!(
            matches!(
                refusal,
                SelectStreamError::Incomplete(SelectCompletion::Truncated { .. })
            ),
            "{format:?}: {refusal:?}"
        );
        assert!(
            cursor.settle().unwrap().delivered >= 1,
            "{format:?}: rows were delivered before the trip"
        );
        let text = String::from_utf8(out).unwrap();
        assert!(
            !text.ends_with('}') && !text.contains("</sparql>"),
            "{format:?}: {text}"
        );
    }
    let ok = streamed(
        &engine,
        &dataset,
        QUERIES[1],
        SparqlResultsFormat::Json,
        &ResultProvenance::default(),
        None,
    );
    assert!(ok.0.ends_with(b"]}}"));
}

/// A failing destination is the writer's typed `Write` error, not a complete document.
#[test]
fn a_failing_destination_is_a_write_error() {
    struct Broken;
    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "closed",
            ))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let engine = NativeSparqlEngine::new();
    let dataset = corpus(false);
    let prepared = engine.prepare_query(QUERIES[1], None).unwrap();
    let mut cursor = engine
        .open_select_cursor(dataset.as_ref(), &prepared, &[], &QueryOptions::EMPTY)
        .unwrap();
    let refusal = cursor
        .write_results(
            SparqlResultsFormat::Csv,
            &ResultProvenance::default(),
            None,
            &mut Broken,
        )
        .unwrap_err();
    assert!(matches!(
        refusal,
        SelectStreamError::Serialize(Error::Write { .. })
    ));
}

fn page(subject: &str, predicate: &str, object: &str) -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let (s, p, o) = (
        b.intern_iri(&format!("{EX}{subject}")).unwrap(),
        b.intern_iri(&format!("{EX}{predicate}")).unwrap(),
        b.intern_iri(&format!("{EX}{object}")).unwrap(),
    );
    b.push_quad(s, p, o, None).unwrap();
    b.freeze().unwrap()
}

const PAGED_QUERY: &str = "SELECT ?s ?p ?o WHERE { ?s ?p ?o }";

/// Over a paged source whose second page cannot be read, the fallible cursor streams the
/// first row, then returns the cursor's own typed operational error and writes no tail.
/// The same query over a healthy source equals the resident bytes.
#[test]
fn a_source_failing_mid_stream_returns_the_original_error_and_no_tail() {
    let engine = NativeSparqlEngine::new();
    let prepared = engine.prepare_query(PAGED_QUERY, None).unwrap();
    for format in SparqlResultsFormat::ALL {
        let paged = two_page_faulting_dataset(ScriptedFault::Provider);
        let view = paged.query_view(PagedQueryLimits::UNBOUNDED);
        let mut cursor = engine
            .open_select_cursor_fallible_view(&view, &prepared, &[], &QueryOptions::EMPTY)
            .unwrap();
        let mut out = Vec::new();
        let refusal = cursor
            .write_results(format, &ResultProvenance::default(), None, &mut out)
            .unwrap_err();
        let SelectStreamError::Evaluation(FallibleSparqlError::Operational { error, evidence }) =
            refusal
        else {
            panic!("{format:?}: the provider failure keeps its operational type");
        };
        assert_eq!(evidence.consumed_pages, 1);
        // The cursor reports the same original failure when asked directly.
        let FallibleSparqlError::Operational {
            error: repeated, ..
        } = cursor.settle().unwrap_err()
        else {
            panic!("a failed cursor keeps its operational failure");
        };
        assert_eq!(error, repeated);
        let text = String::from_utf8(out).unwrap();
        assert!(
            !text.ends_with('}') && !text.contains("</sparql>"),
            "{format:?}: {text}"
        );
    }

    let healthy = PagedDataset::from_provider(Arc::new(InMemoryPageProvider::with_byte_lengths(
        vec![(page("a", "p", "b"), 10), (page("b", "q", "c"), 20)],
        PageGeneration(3),
    )))
    .unwrap();
    for format in SparqlResultsFormat::ALL {
        let view = healthy.query_view(PagedQueryLimits::UNBOUNDED);
        let complete = engine
            .query_fallible_view(
                &view,
                SparqlRequest {
                    query: PAGED_QUERY,
                    base_iri: None,
                    substitutions: &[],
                },
                &QueryOptions::EMPTY,
            )
            .unwrap();
        let (variables, rows) = complete.result.solutions().expect("SELECT shape");
        let resident = SparqlResult::Solutions {
            variables: variables.to_vec(),
            rows: rows.to_vec(),
            aux: RdfDatasetBuilder::new().freeze().unwrap().into(),
        };
        let mut expected = Vec::new();
        let _ = serialize_into(
            &resident,
            format,
            &ResultProvenance::default(),
            None,
            &mut expected,
        )
        .unwrap();
        let view = healthy.query_view(PagedQueryLimits::UNBOUNDED);
        let mut cursor = engine
            .open_select_cursor_fallible_view(&view, &prepared, &[], &QueryOptions::EMPTY)
            .unwrap();
        let mut out = Vec::new();
        let _ = cursor
            .write_results(format, &ResultProvenance::default(), None, &mut out)
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out),
            String::from_utf8_lossy(&expected),
            "{format:?}"
        );
    }
}

/// Each variant of the streaming error is inspectable through the visitor, with a stable
/// code, its wrapped cause or record, and the completion as semantic fields.
#[test]
fn the_stream_error_exposes_every_variant_to_structured_inspection() {
    use purrdf_hash::error::{ErrorValue, ErrorVisitor, StructuredError};

    #[derive(Default)]
    struct Fields {
        codes: Vec<&'static str>,
        names: Vec<&'static str>,
    }
    impl<'e> ErrorVisitor<'e> for Fields {
        fn variant(&mut self, code: &'static str) {
            self.codes.push(code);
        }
        fn begin_list(&mut self, _: Option<&'static str>, _: usize) {}
        fn end_list(&mut self) {}
        fn begin_record(&mut self, _: Option<&'static str>, code: &'static str) {
            self.codes.push(code);
        }
        fn end_record(&mut self) {}
        fn value(&mut self, name: Option<&'static str>, value: ErrorValue<'e>) {
            self.names.extend(name);
            if let ErrorValue::Cause(inner) | ErrorValue::Record(inner) = value {
                inner.visit(self);
            }
        }
    }
    let inspect = |error: &SelectStreamError| {
        let mut fields = Fields::default();
        error.visit(&mut fields);
        fields
    };

    let evaluation = inspect(&SelectStreamError::Evaluation(
        purrdf_sparql_eval::EvalError::config("refused"),
    ));
    assert_eq!(evaluation.codes[0], "sparql-select-stream-evaluation");
    assert_eq!(evaluation.names[0], "cause");

    let serialize = inspect(&SelectStreamError::Serialize(Error::TsvHeader {
        variable: "a\tb".into(),
    }));
    assert_eq!(serialize.codes[0], "sparql-select-stream-serialize");
    assert!(serialize.codes.contains(&"sparql-results-tsv-header"));

    let stopped = inspect(&SelectStreamError::Incomplete(
        SelectCompletion::ConsumerStopped,
    ));
    assert_eq!(
        stopped.codes,
        [
            "sparql-select-stream-incomplete",
            "sparql-select-consumer-stopped"
        ]
    );
    assert_eq!(stopped.names[0], "completion");

    // A real governor trip reaches the visitor with its trip and answer bound.
    let engine = NativeSparqlEngine::new();
    let dataset = corpus(false);
    let prepared = engine.prepare_query(QUERIES[1], None).unwrap();
    let mut cursor = engine
        .open_select_cursor_governed_view(
            dataset.as_ref(),
            &prepared,
            &[],
            &QueryOptions::EMPTY,
            &QueryGovernors::UNBOUNDED.with_max_answers(2),
        )
        .unwrap();
    let truncated = cursor
        .write_results(
            SparqlResultsFormat::Csv,
            &ResultProvenance::default(),
            None,
            &mut Vec::new(),
        )
        .unwrap_err();
    let fields = inspect(&truncated);
    assert_eq!(fields.codes[0], "sparql-select-stream-incomplete");
    assert!(fields.codes.contains(&"sparql-select-truncated"));
    assert!(fields.names.contains(&"tripped") && fields.names.contains(&"answers"));
}
