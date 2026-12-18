// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A grammar refusal keeps the token, the name or the counts the parser refused, and its
//! presentation text is unchanged.

use purrdf_hash::error::ErrorValue;
use purrdf_sparql_algebra::{ParseError, SparqlParser};
use purrdf_testkit::error_capture::Capture;

fn refusal(query: &str) -> ParseError {
    SparqlParser::new()
        .parse_query(query)
        .expect_err("the query violates the grammar")
}

#[test]
fn an_undeclared_prefix_is_refused_with_the_prefix_and_its_position() {
    let error = refusal("SELECT * WHERE { ?s ex:p ?o }");
    let capture = Capture::read(&error);
    assert_eq!(capture.code, "sparql-parse-syntax");
    let reason = capture.child("reason");
    assert_eq!(reason.code, "sparql-syntax-undeclared-prefix");
    assert!(matches!(reason.field("prefix"), ErrorValue::Text("ex")));
    assert!(matches!(capture.field("at"), ErrorValue::ByteCount(at) if at > 0));
    assert!(
        error.to_string().ends_with(": undeclared prefix \"ex\""),
        "{error}"
    );
    SparqlParser::new()
        .parse_query("PREFIX ex: <https://example.org/> SELECT * WHERE { ?s ex:p ?o }")
        .expect("the declared prefix parses");
}

#[test]
fn a_values_row_of_the_wrong_width_is_refused_with_both_counts() {
    let error = refusal("SELECT * WHERE { VALUES (?a ?b) { (1) } }");
    let reason = Capture::read(&error).child("reason");
    assert_eq!(reason.code, "sparql-syntax-values-row-width");
    assert!(matches!(reason.field("cells"), ErrorValue::Unsigned(1)));
    assert!(matches!(reason.field("variables"), ErrorValue::Unsigned(2)));
    assert!(
        error
            .to_string()
            .ends_with(": VALUES row has 1 cells for 2 variable(s)"),
        "{error}"
    );
    SparqlParser::new()
        .parse_query("SELECT * WHERE { VALUES (?a ?b) { (1 2) } }")
        .expect("a row of the declared width parses");
}

#[test]
fn a_missing_group_brace_names_the_token_required_and_the_token_found() {
    let error = refusal("SELECT * WHERE ?s");
    let reason = Capture::read(&error).child("reason");
    assert_eq!(reason.code, "sparql-syntax-expected");
    let expected = reason.child("expected");
    assert_eq!(expected.code, "sparql-expected-token");
    assert!(matches!(
        expected.child("token").field("kind"),
        ErrorValue::Code("LBrace")
    ));
    let found = reason.child("found");
    assert!(matches!(found.field("kind"), ErrorValue::Code("Variable")));
    assert!(matches!(found.field("text"), ErrorValue::Text("s")));
    assert!(
        error
            .to_string()
            .ends_with(": expected LBrace, found Some(Variable(\"s\"))"),
        "{error}"
    );
}

#[test]
fn a_repeated_limit_clause_names_the_keyword_that_repeated() {
    let error = refusal("SELECT * WHERE { ?s ?p ?o } LIMIT 1 LIMIT 2");
    let reason = Capture::read(&error).child("reason");
    assert_eq!(reason.code, "sparql-syntax-repeated-bound-clause");
    assert!(matches!(reason.field("keyword"), ErrorValue::Text("LIMIT")));
}
