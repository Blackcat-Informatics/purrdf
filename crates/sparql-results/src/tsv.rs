// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! W3C SPARQL Results TSV serializer
//! (<https://www.w3.org/TR/sparql11-results-csv-tsv/>).
//!
//! TSV is defined **only** for SELECT variable bindings; ASK (`Boolean`) and
//! CONSTRUCT (`Graph`) have no TSV representation and hard-fail with
//! [`Error::UnsupportedResult`]. The header is the `?`-prefixed variable names, rows are
//! separated by LF, and each bound cell uses SPARQL/Turtle term syntax via the
//! kernel-backed [`crate::term::ntriples_token`] (`<iri>`, `"lex"` /
//! `"lex"@lang` / `"lex"^^<dt>`, `_:label`, or the non-asserting triple term
//! `<<( … )>>`). Unbound cells are the
//! empty string. Tab/newline characters inside literals are escaped by the
//! kernel's literal emitter, so no field-level quoting is needed for bound
//! values.
//!
//! TSV has NO quoting mechanism at all, unlike CSV's RFC-4180 quoting — so a
//! variable NAME containing a raw tab/CR/LF (which would silently shift a
//! later column, or start a phantom record) is a hard [`Error::TsvHeader`] at
//! the header rather than emitted raw; see [`to_tsv`].
//!
//! TSV is a flat exit gate with no extension point: a populated
//! [`ResultProvenance`] is trimmed and signalled via
//! [`SerializeOutcome::provenance_dropped`].

use crate::SerializeOutcome;
use crate::error::Error;
use crate::model::ResultProvenance;
use crate::term::ntriples_token;
use purrdf_core::sink::TextOut;
use purrdf_core::{SparqlResult, TermValue};

/// Serialize a [`SparqlResult`] to W3C SPARQL Results TSV.
///
/// # Errors
///
/// Returns [`Error::UnsupportedResult`] for `Boolean` (ASK) and `Graph` (CONSTRUCT)
/// results, which W3C TSV does not define, and [`Error::TsvHeader`] for a variable name that
/// contains a literal tab, CR, or LF — TSV has no quoting mechanism to escape
/// one inside the header, so emitting it raw would silently corrupt the
/// column/record structure a reader relies on.  Returns
/// [`Error::MalformedTerm`] if any solution row contains more bindings than
/// there are projected variables (over-wide rows are an invariant violation;
/// short rows are intentional and padded with empty fields for unbound
/// variables), or if a triple-term cell (at any nesting depth) carries a
/// predicate that is not an IRI — RDF 1.2 requires predicates to be IRIs, so a
/// malformed predicate is rejected rather than laundered into a fabricated
/// IRI cell.
pub fn to_tsv(
    result: &SparqlResult,
    provenance: &ResultProvenance,
) -> Result<SerializeOutcome, Error> {
    let mut out = String::new();
    write_tsv(result, provenance, &mut out)?;
    Ok(SerializeOutcome {
        bytes: out.into_bytes(),
        provenance_dropped: !provenance.is_empty(),
    })
}

/// The ONE TSV body. The whole-`String` spelling above is this function over a
/// `String`; the streaming entry point is the same function over a bounded sink.
pub(crate) fn write_tsv<W: TextOut + ?Sized>(
    result: &SparqlResult,
    provenance: &ResultProvenance,
    out: &mut W,
) -> Result<(), Error> {
    // TSV has no provenance extension point at all; the caller's request is
    // reported as dropped by the outcome rather than emitted here.
    let _ = provenance;

    let (variables, rows) = match result {
        SparqlResult::Solutions {
            variables, rows, ..
        } => (variables, rows),
        SparqlResult::Boolean(_) => {
            return Err(Error::UnsupportedResult {
                format: crate::SparqlResultsFormat::Tsv,
                ask: true,
            });
        }
        SparqlResult::Graph(_) => {
            return Err(Error::UnsupportedResult {
                format: crate::SparqlResultsFormat::Tsv,
                ask: false,
            });
        }
    };

    // Cheap lower-bound pre-size (capacity is unobservable): one line
    // terminator per line plus a modest per-cell estimate.

    // Every structural refusal is decided BEFORE the first byte. Eagerly a rejected
    // variable name or over-wide row left a partial document to be discarded; an
    // incremental sink has already sent those bytes. The scans below pick the same
    // first offender in the same order the interleaved checks did, so the reported
    // error is unchanged.
    for var in variables {
        check_var_header(var)?;
    }
    for row in rows {
        check_row_width(row.len(), variables.len())?;
    }

    write_header(variables, out);
    for row in rows {
        write_solution(variables.len(), row, out)?;
    }

    Ok(())
}

/// Write the header line: `?`-prefixed variable names, tab-separated, LF-terminated.
/// Validity is decided by [`check_var_header`], which the caller runs first.
pub(crate) fn write_header<W: TextOut + ?Sized>(variables: &[String], out: &mut W) {
    for (i, var) in variables.iter().enumerate() {
        if i > 0 {
            out.push('\t');
        }
        push_var_header(var, out);
    }
    out.push('\n');
}

/// Write one solution line. `variable_count` is the projection width; a row may be
/// narrower (the missing cells are unbound) and never wider.
///
/// # Errors
///
/// [`Error::MalformedTerm`] for an over-wide row or a triple term whose predicate is
/// not an IRI.
pub(crate) fn write_solution<W: TextOut + ?Sized>(
    variable_count: usize,
    row: &[Option<TermValue>],
    out: &mut W,
) -> Result<(), Error> {
    check_row_width(row.len(), variable_count)?;
    for column in 0..variable_count {
        if column > 0 {
            out.push('\t');
        }
        if let Some(Some(value)) = row.get(column) {
            out.push_str(&ntriples_token(value)?);
        }
        // None or missing column → empty field.
    }
    out.push('\n');
    Ok(())
}

/// Append one `?`-prefixed TSV header field.
///
/// # Errors
///
/// Returns [`Error::TsvHeader`] if `var` contains a literal tab, CR, or LF. TSV
/// (unlike CSV) has no quoting mechanism, so those bytes cannot be escaped —
/// emitting one raw would either shift every later header field (a tab) or
/// start a phantom header record (a CR/LF), which no conformant reader could
/// distinguish from the caller's intended column/row boundary. This mirrors
/// the XML/JSON writers, which reject/escape the same class of caller-
/// controlled structural character rather than splicing it in unescaped.
pub(crate) fn check_var_header(var: &str) -> Result<(), Error> {
    if var.contains(['\t', '\n', '\r']) {
        return Err(Error::TsvHeader {
            variable: var.to_owned(),
        });
    }
    Ok(())
}

/// Refuse a row carrying more bindings than the projection has variables.
///
/// Split out of the emission loop for the same reason as [`check_var_header`]: the
/// refusal has to precede byte one.
pub(crate) fn check_row_width(row_len: usize, variable_count: usize) -> Result<(), Error> {
    if row_len > variable_count {
        return Err(Error::MalformedTerm(crate::MalformedResult::RowWidth {
            bindings: row_len,
            variables: variable_count,
        }));
    }
    Ok(())
}

/// Emit one `?`-prefixed header field. Validity was decided by
/// [`check_var_header`] before emission began.
fn push_var_header<W: TextOut + ?Sized>(var: &str, out: &mut W) {
    out.push('?');
    out.push_str(var);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SolutionProvenance;
    use purrdf_core::TermBox;
    use purrdf_core::{BlankScope, RdfDatasetBuilder, RdfQuad, RdfTerm, TermValue};

    use purrdf_core::datatype::XSD_INTEGER;
    use purrdf_core::datatype::XSD_STRING;
    use purrdf_core::vocab::rdf::LANG_STRING as RDF_LANGSTRING;

    fn tsv_outcome(result: &SparqlResult, prov: &ResultProvenance) -> SerializeOutcome {
        to_tsv(result, prov).expect("serialization succeeds")
    }

    fn tsv_text(result: &SparqlResult, prov: &ResultProvenance) -> String {
        String::from_utf8(tsv_outcome(result, prov).bytes).expect("UTF-8 output")
    }

    fn lit(lex: &str, datatype: &str) -> TermValue {
        TermValue::Literal {
            lexical_form: lex.to_string(),
            datatype: datatype.to_string(),
            language: None,
            direction: None,
        }
    }

    #[test]
    fn select_full_shape_lf_and_question_header() {
        let result = SparqlResult::Solutions {
            variables: vec![
                "s".to_string(),
                "b".to_string(),
                "name".to_string(),
                "age".to_string(),
                "label".to_string(),
            ],
            rows: vec![
                vec![
                    Some(TermValue::Iri("http://example.org/s".to_string())),
                    Some(TermValue::Blank {
                        label: "b0".to_string(),
                        scope: BlankScope(0),
                    }),
                    Some(lit("Ada", XSD_STRING)),
                    Some(lit("42", XSD_INTEGER)),
                    Some(TermValue::Literal {
                        lexical_form: "bonjour".to_string(),
                        datatype: RDF_LANGSTRING.to_string(),
                        language: Some("fr".to_string()),
                        direction: None,
                    }),
                ],
                vec![
                    Some(TermValue::Iri("http://example.org/s2".to_string())),
                    None,
                    Some(lit("Bob", XSD_STRING)),
                    None,
                    Some(lit("Grace", XSD_STRING)),
                ],
            ],
            aux: RdfDatasetBuilder::new().freeze().expect("empty aux").into(),
        };
        let expected = concat!(
            "?s\t?b\t?name\t?age\t?label\n",
            "<http://example.org/s>\t_:b0\t\"Ada\"\t\"42\"^^<http://www.w3.org/2001/XMLSchema#integer>\t\"bonjour\"@fr\n",
            "<http://example.org/s2>\t\t\"Bob\"\t\t\"Grace\"\n",
        );
        assert_eq!(tsv_text(&result, &ResultProvenance::default()), expected);
    }

    #[test]
    fn typed_and_lang_tokens() {
        let result = SparqlResult::Solutions {
            variables: vec!["n".to_string(), "g".to_string()],
            rows: vec![vec![
                Some(lit("5", XSD_INTEGER)),
                Some(TermValue::Literal {
                    lexical_form: "x".to_string(),
                    datatype: RDF_LANGSTRING.to_string(),
                    language: Some("en".to_string()),
                    direction: None,
                }),
            ]],
            aux: RdfDatasetBuilder::new().freeze().expect("empty aux").into(),
        };
        let text = tsv_text(&result, &ResultProvenance::default());
        assert!(
            text.contains("\"5\"^^<http://www.w3.org/2001/XMLSchema#integer>"),
            "typed token: {text}"
        );
        assert!(text.contains("\"x\"@en"), "lang token: {text}");
    }

    #[test]
    fn triple_term_literal_predicate_is_malformed_term_error() {
        let triple = TermValue::Triple {
            s: TermBox::new(TermValue::Iri("http://example.org/s".to_string())),
            p: TermBox::new(lit("not-a-predicate", XSD_STRING)),
            o: TermBox::new(TermValue::Iri("http://example.org/o".to_string())),
        };
        let result = SparqlResult::Solutions {
            variables: vec!["t".to_string()],
            rows: vec![vec![Some(triple)]],
            aux: RdfDatasetBuilder::new().freeze().expect("empty aux").into(),
        };
        let err = to_tsv(&result, &ResultProvenance::default())
            .expect_err("literal predicate must be rejected");
        assert!(
            matches!(err, Error::MalformedTerm(_)),
            "expected MalformedTerm: {err:?}"
        );
    }

    #[test]
    fn triple_term_blank_predicate_is_malformed_term_error() {
        let triple = TermValue::Triple {
            s: TermBox::new(TermValue::Iri("http://example.org/s".to_string())),
            p: TermBox::new(TermValue::Blank {
                label: "b0".to_string(),
                scope: BlankScope(0),
            }),
            o: TermBox::new(TermValue::Iri("http://example.org/o".to_string())),
        };
        let result = SparqlResult::Solutions {
            variables: vec!["t".to_string()],
            rows: vec![vec![Some(triple)]],
            aux: RdfDatasetBuilder::new().freeze().expect("empty aux").into(),
        };
        let err = to_tsv(&result, &ResultProvenance::default())
            .expect_err("blank-node predicate must be rejected");
        assert!(
            matches!(err, Error::MalformedTerm(_)),
            "expected MalformedTerm: {err:?}"
        );
    }

    #[test]
    fn nested_triple_term_non_iri_predicate_is_malformed_term_error() {
        // The inner triple term (used as the outer subject) carries a
        // non-IRI predicate; the outer triple term's own predicate is fine.
        let inner = TermValue::Triple {
            s: TermBox::new(TermValue::Iri("http://example.org/s".to_string())),
            p: TermBox::new(TermValue::Blank {
                label: "b0".to_string(),
                scope: BlankScope(0),
            }),
            o: TermBox::new(TermValue::Iri("http://example.org/o".to_string())),
        };
        let outer = TermValue::Triple {
            s: TermBox::new(inner),
            p: TermBox::new(TermValue::Iri("http://example.org/concludes".to_string())),
            o: TermBox::new(TermValue::Iri("http://example.org/o2".to_string())),
        };
        let result = SparqlResult::Solutions {
            variables: vec!["t".to_string()],
            rows: vec![vec![Some(outer)]],
            aux: RdfDatasetBuilder::new().freeze().expect("empty aux").into(),
        };
        let err = to_tsv(&result, &ResultProvenance::default())
            .expect_err("nested malformed predicate must be rejected");
        assert!(
            matches!(err, Error::MalformedTerm(_)),
            "expected MalformedTerm: {err:?}"
        );
    }

    #[test]
    fn boolean_is_format_error() {
        let err = to_tsv(&SparqlResult::Boolean(false), &ResultProvenance::default())
            .expect_err("ask rejected");
        assert!(
            matches!(err, Error::UnsupportedResult { ask: true, .. }),
            "expected result-form refusal: {err:?}"
        );
    }

    #[test]
    fn graph_is_format_error() {
        let mut builder = RdfDatasetBuilder::new();
        builder
            .push_owned_quad(&RdfQuad {
                subject: RdfTerm::iri("http://example.org/s"),
                predicate: "http://example.org/p".to_string(),
                object: RdfTerm::iri("http://example.org/o"),
                graph_name: None,
                location: None,
            })
            .unwrap();
        let dataset = builder.freeze().expect("dataset freezes");
        let err = to_tsv(
            &SparqlResult::Graph(dataset.into()),
            &ResultProvenance::default(),
        )
        .expect_err("graph rejected");
        assert!(
            matches!(err, Error::UnsupportedResult { ask: false, .. }),
            "expected result-form refusal: {err:?}"
        );
    }

    #[test]
    fn short_row_pads_trailing_unbound() {
        // Row has only 1 bound cell for 3 variables; trailing 2 fields must be empty.
        let result = SparqlResult::Solutions {
            variables: vec!["a".to_string(), "b".to_string(), "c".to_string()],
            rows: vec![vec![Some(TermValue::Iri(
                "http://example.org/x".to_string(),
            ))]],
            aux: RdfDatasetBuilder::new().freeze().expect("empty aux").into(),
        };
        let expected = concat!("?a\t?b\t?c\n", "<http://example.org/x>\t\t\n",);
        assert_eq!(tsv_text(&result, &ResultProvenance::default()), expected);
    }

    #[test]
    fn over_wide_row_is_malformed_error() {
        // 1 variable but row supplies 2 bound cells — over-wide rows must hard-fail.
        let iri = TermValue::Iri("http://example.org/x".to_string());
        let result = SparqlResult::Solutions {
            variables: vec!["a".to_string()],
            rows: vec![vec![Some(iri.clone()), Some(iri)]],
            aux: RdfDatasetBuilder::new().freeze().expect("empty aux").into(),
        };
        let err = to_tsv(&result, &ResultProvenance::default())
            .expect_err("over-wide row must be rejected");
        assert!(
            matches!(err, Error::MalformedTerm(_)),
            "expected MalformedTerm: {err:?}"
        );
    }

    #[test]
    fn variable_name_with_tab_is_format_error() {
        // TSV has no quoting mechanism: a raw tab in a variable name would
        // silently shift every later header field, so it must hard-fail
        // rather than be emitted verbatim.
        let result = SparqlResult::Solutions {
            variables: vec!["a\tb".to_string()],
            rows: vec![vec![Some(TermValue::Iri(
                "http://example.org/x".to_string(),
            ))]],
            aux: RdfDatasetBuilder::new().freeze().expect("empty aux").into(),
        };
        let err = to_tsv(&result, &ResultProvenance::default())
            .expect_err("tab in variable name must be rejected");
        assert!(
            matches!(err, Error::TsvHeader { .. }),
            "expected header refusal: {err:?}"
        );
    }

    #[test]
    fn variable_name_with_newline_is_format_error() {
        let result = SparqlResult::Solutions {
            variables: vec!["a\nb".to_string()],
            rows: vec![vec![Some(TermValue::Iri(
                "http://example.org/x".to_string(),
            ))]],
            aux: RdfDatasetBuilder::new().freeze().expect("empty aux").into(),
        };
        let err = to_tsv(&result, &ResultProvenance::default())
            .expect_err("newline in variable name must be rejected");
        assert!(
            matches!(err, Error::TsvHeader { .. }),
            "expected header refusal: {err:?}"
        );
    }

    #[test]
    fn variable_name_with_cr_is_format_error() {
        let result = SparqlResult::Solutions {
            variables: vec!["a\rb".to_string()],
            rows: vec![vec![Some(TermValue::Iri(
                "http://example.org/x".to_string(),
            ))]],
            aux: RdfDatasetBuilder::new().freeze().expect("empty aux").into(),
        };
        let err = to_tsv(&result, &ResultProvenance::default())
            .expect_err("CR in variable name must be rejected");
        assert!(
            matches!(err, Error::TsvHeader { .. }),
            "expected header refusal: {err:?}"
        );
    }

    #[test]
    fn populated_provenance_drops() {
        let result = SparqlResult::Solutions {
            variables: vec!["s".to_string()],
            rows: vec![vec![Some(TermValue::Iri(
                "http://example.org/s".to_string(),
            ))]],
            aux: RdfDatasetBuilder::new().freeze().expect("empty aux").into(),
        };
        let provenance = ResultProvenance {
            query_hash: Some("deadbeef".to_string()),
            engine: Some("purrdf-sparql-eval".to_string()),
            solutions: vec![SolutionProvenance {
                sources: vec!["http://example.org/g1".to_string()],
            }],
        };
        let outcome = tsv_outcome(&result, &provenance);
        assert!(outcome.provenance_dropped, "expected provenance_dropped");
        let text = String::from_utf8(outcome.bytes).expect("UTF-8");
        assert!(!text.contains("purrdf"), "TSV must stay pure W3C: {text}");
        assert_eq!(text, "?s\n<http://example.org/s>\n");
    }
}
