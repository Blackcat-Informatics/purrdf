// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A SELECT cursor written row by row is the resident document, byte for byte.
//!
//! `PreparedSelectCursor::write_results` is the row-at-a-time spelling of
//! `purrdf_sparql_results::serialize_into` over the resident result of the same query. The
//! corpus holds every cell shape a results document spells differently per format: IRIs,
//! blank nodes, plain, quoted, language-tagged, directional and typed literals, text that
//! CSV, TSV, JSON and XML each escape, and an unbound cell.

use purrdf_core::{
    BlankScope, RdfDataset, RdfDatasetBuilder, RdfLiteral, RdfTextDirection, SparqlResult,
};
use purrdf_sparql_eval::eval::SelectCompletion;
use purrdf_sparql_eval::{NativeSparqlEngine, QueryGovernors, QueryOptions};
use purrdf_sparql_results::{
    Error, ItsDeclaration, ProvenanceNamespace, ResultProvenance, SolutionProvenance,
    SparqlResultsFormat, serialize_into,
};
use std::io::Write;
use std::sync::Arc;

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

const QUERIES: [&str; 3] = [
    "SELECT ?s ?o ?r WHERE { ?s <http://example.org/p> ?o OPTIONAL { ?s <http://example.org/q> ?r } } ORDER BY ?s",
    "SELECT ?o WHERE { ?s <http://example.org/p> ?o } ORDER BY ?o",
    "SELECT ?s WHERE { ?s <http://example.org/missing> ?o }",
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
    its: ItsDeclaration,
) -> (Vec<u8>, bool) {
    let prepared = engine.prepare_query(query, None).unwrap();
    let mut cursor = engine
        .open_select_cursor(dataset.as_ref(), &prepared, &[], &QueryOptions::EMPTY)
        .unwrap();
    let mut out = Vec::new();
    let outcome = cursor
        .write_results(format, provenance, namespace, its, &mut out)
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
                    // The resident root declares the ITS namespace exactly when a row
                    // holds a directional literal; the caller states that for a stream.
                    let its = if String::from_utf8_lossy(&expected.0).contains("xmlns:its") {
                        ItsDeclaration::Declare
                    } else {
                        ItsDeclaration::Omit
                    };
                    let actual = streamed(&engine, &dataset, query, format, prov, ns, its);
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

/// An XML root without the ITS declaration cannot carry a directional literal: the row is
/// refused, and the neighbouring declared root writes it.
#[test]
fn an_undeclared_directional_literal_is_refused_and_a_declared_one_written() {
    let engine = NativeSparqlEngine::new();
    let dataset = corpus(true);
    let query = QUERIES[1];
    let prepared = engine.prepare_query(query, None).unwrap();
    let mut cursor = engine
        .open_select_cursor(dataset.as_ref(), &prepared, &[], &QueryOptions::EMPTY)
        .unwrap();
    let mut out = Vec::new();
    let refusal = cursor
        .write_results(
            SparqlResultsFormat::Xml,
            &ResultProvenance::default(),
            None,
            ItsDeclaration::Omit,
            &mut out,
        )
        .unwrap_err();
    assert!(
        matches!(
            refusal,
            purrdf_sparql_eval::engine::SelectStreamError::Serialize(Error::UndeclaredDirection {
                column: 0
            })
        ),
        "{refusal:?}"
    );
    assert!(!String::from_utf8_lossy(&out).contains("</sparql>"));
    let declared = streamed(
        &engine,
        &dataset,
        query,
        SparqlResultsFormat::Xml,
        &ResultProvenance::default(),
        None,
        ItsDeclaration::Declare,
    );
    assert!(String::from_utf8(declared.0).unwrap().contains("its:dir"));
}

/// A governor that ends the cursor is an error and the document is never closed; the same
/// query ungoverned completes.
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
                &QueryGovernors::UNBOUNDED.with_max_intermediate_cells(0),
            )
            .unwrap();
        let mut out = Vec::new();
        let refusal = cursor
            .write_results(
                format,
                &ResultProvenance::default(),
                None,
                ItsDeclaration::Declare,
                &mut out,
            )
            .unwrap_err();
        assert!(
            matches!(
                refusal,
                purrdf_sparql_eval::engine::SelectStreamError::Incomplete(
                    SelectCompletion::Truncated { .. }
                )
            ),
            "{format:?}: {refusal:?}"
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
        ItsDeclaration::Declare,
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
            ItsDeclaration::Declare,
            &mut Broken,
        )
        .unwrap_err();
    assert!(matches!(
        refusal,
        purrdf_sparql_eval::engine::SelectStreamError::Serialize(Error::Write { .. })
    ));
}
