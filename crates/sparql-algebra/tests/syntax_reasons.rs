// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A grammar refusal keeps the token, the name or the counts the parser refused, and its
//! presentation text is unchanged.

use purrdf_sparql_algebra::{NamedNode, ParseError, ParserOptions, Query, SparqlParser};
use purrdf_testkit::error_capture::Capture;
use thin_rust_error::ErrorValue;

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

fn reason_of(error: &ParseError) -> Capture<'_> {
    Capture::read(error).child("reason")
}

#[test]
fn a_prefix_declaration_with_a_local_part_is_refused_with_both_halves() {
    let error = refusal("PREFIX ex:local <https://example.org/> SELECT * WHERE { ?s ?p ?o }");
    let reason = reason_of(&error);
    assert_eq!(reason.code, "sparql-syntax-prefix-declaration-not-bare");
    assert!(matches!(reason.field("prefix"), ErrorValue::Text("ex")));
    assert!(matches!(reason.field("local"), ErrorValue::Text("local")));
    assert!(
        error
            .to_string()
            .ends_with(": PREFIX declaration must be a bare namespace, found ex:local"),
        "{error}"
    );
    SparqlParser::new()
        .parse_query("PREFIX ex: <https://example.org/> SELECT * WHERE { ?s ?p ?o }")
        .expect("a bare namespace declaration parses");
}

#[test]
fn an_empty_group_by_or_order_by_names_the_clause() {
    let error = refusal("SELECT * WHERE { ?s ?p ?o } GROUP BY");
    let reason = reason_of(&error);
    assert_eq!(reason.code, "sparql-syntax-empty-modifier-clause");
    assert_eq!(
        reason.child("clause").code,
        "sparql-modifier-clause-group-by"
    );
    assert!(
        error
            .to_string()
            .ends_with(": GROUP BY needs at least one GroupCondition"),
        "{error}"
    );
    let error = refusal("SELECT * WHERE { ?s ?p ?o } ORDER BY");
    let reason = reason_of(&error);
    assert_eq!(reason.code, "sparql-syntax-empty-modifier-clause");
    assert_eq!(
        reason.child("clause").code,
        "sparql-modifier-clause-order-by"
    );
    assert!(
        error
            .to_string()
            .ends_with(": ORDER BY needs at least one OrderCondition"),
        "{error}"
    );
    SparqlParser::new()
        .parse_query("SELECT ?s WHERE { ?s ?p ?o } GROUP BY ?s ORDER BY ?s")
        .expect("a clause with a condition parses");
}

#[test]
fn an_unknown_extension_function_names_its_iri() {
    let options = ParserOptions {
        extension_fn_namespaces: vec!["https://example.org/fn/".to_owned()],
        ..ParserOptions::default()
    };
    let query = "SELECT (<https://example.org/fn/nonesuch>(?o) AS ?x) WHERE { ?s ?p ?o }";
    let error = SparqlParser::new()
        .parse_query_with(query, &options)
        .expect_err("no extension function has that name");
    let reason = reason_of(&error);
    assert_eq!(reason.code, "sparql-syntax-unknown-extension-function");
    assert!(matches!(
        reason.field("iri"),
        ErrorValue::Identifier("https://example.org/fn/nonesuch")
    ));
    assert!(
        error
            .to_string()
            .ends_with(": unknown extension function <https://example.org/fn/nonesuch>"),
        "{error}"
    );
    SparqlParser::new()
        .parse_query("SELECT (<https://example.org/fn/nonesuch>(?o) AS ?x) WHERE { ?s ?p ?o }")
        .expect("outside a configured namespace the call is an ordinary custom function");
}

#[test]
fn a_star_outside_count_names_the_aggregate() {
    let error = refusal("SELECT (SUM(*) AS ?x) WHERE { ?s ?p ?o }");
    let reason = reason_of(&error);
    assert_eq!(reason.code, "sparql-syntax-star-outside-count");
    assert!(matches!(reason.field("function"), ErrorValue::Text("SUM")));
    assert!(
        error.to_string().ends_with(
            ": `*` is only valid inside COUNT(...); SUM does not accept an empty exprlist"
        ),
        "{error}"
    );
    SparqlParser::new()
        .parse_query("SELECT (COUNT(*) AS ?x) WHERE { ?s ?p ?o }")
        .expect("COUNT accepts the star");
}

#[test]
fn an_unfold_with_one_variable_for_both_targets_names_it() {
    let error = refusal("SELECT * WHERE { ?l ?p ?o . UNFOLD(?l AS ?e, ?e) }");
    let reason = reason_of(&error);
    assert_eq!(reason.code, "sparql-syntax-repeated-unfold-target");
    assert!(matches!(reason.field("variable"), ErrorValue::Text("e")));
    assert!(
        error
            .to_string()
            .ends_with(": UNFOLD binds ?e twice; its two targets must be distinct variables"),
        "{error}"
    );
    SparqlParser::new()
        .parse_query("SELECT * WHERE { ?l ?p ?o . UNFOLD(?l AS ?e, ?i) }")
        .expect("two distinct targets parse");
}

#[test]
fn a_refused_language_tag_or_direction_keeps_the_tag_and_the_grammar_cause() {
    let error = refusal("SELECT * WHERE { VALUES ?v { \"x\"@en--up } }");
    let reason = reason_of(&error);
    assert_eq!(reason.code, "sparql-syntax-invalid-base-direction");
    assert!(matches!(reason.field("direction"), ErrorValue::Text("up")));
    assert!(matches!(reason.field("tag"), ErrorValue::Text("en--up")));
    assert!(
        error.to_string().ends_with(
            ": invalid base direction `--up` in `@en--up`: must be exactly `ltr` or `rtl` (lower case)"
        ),
        "{error}"
    );
    let error = refusal("SELECT * WHERE { VALUES ?v { \"x\"@cantbethislong } }");
    let reason = reason_of(&error);
    assert_eq!(reason.code, "sparql-syntax-invalid-language-tag");
    assert!(matches!(
        reason.field("tag"),
        ErrorValue::Text("cantbethislong")
    ));
    assert_eq!(
        reason.child("cause").code,
        "langtag-subtag-length-over-eight"
    );
    assert!(
        error
            .to_string()
            .contains(": invalid language tag `@cantbethislong`: "),
        "{error}"
    );
    assert!(
        error
            .to_string()
            .ends_with(" [langtag-subtag-length-over-eight]"),
        "{error}"
    );
    SparqlParser::new()
        .parse_query("SELECT * WHERE { VALUES ?v { \"x\"@en--ltr } }")
        .expect("a lower-case direction parses");
}

#[test]
fn a_malformed_dataset_iri_in_assembled_algebra_keeps_the_iri_validator_cause() {
    let mut query = SparqlParser::new()
        .parse_query("SELECT * FROM <https://example.org/g> WHERE { ?s ?p ?o }")
        .expect("the parsed query is valid");
    query.validate().expect("an absolute dataset IRI validates");
    let Query::Select { dataset, .. } = &mut query else {
        panic!("a SELECT query parses to Query::Select");
    };
    dataset.default[0] = NamedNode::new_unchecked("https://exa mple.org/g");
    let error = query
        .validate()
        .expect_err("a space is not an IRI character");
    let reason = reason_of(&error);
    assert_eq!(reason.code, "sparql-syntax-iri");
    let iri = reason.child("reason");
    assert_eq!(iri.code, "sparql-iri-validation");
    assert!(matches!(
        iri.field("include_code"),
        ErrorValue::Boolean(false)
    ));
}
