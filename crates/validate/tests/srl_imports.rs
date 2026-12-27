// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A SPARQL 1.2 RL rule set's `IMPORTS`, through the shared rules boundary every host
//! calls: resolved from the request's import table, refused by name when the table does
//! not supply one, and refused as unused when the table supplies one nothing imports.

use purrdf_testkit::error_capture::{Capture, Event};
use purrdf_validate::{RulesRequest, ShapesError, apply_rules_to_ntriples};
use thin_rust_error::ErrorValue;

/// The syntax position belongs to the document. Native IRI or lexer
/// coordinates stay local to the underlying operand.
#[test]
fn rule_syntax_retains_native_causes() {
    use purrdf_validate::{CheckLevel, check_rules};
    let refused = |text| check_rules(text, None, &[], CheckLevel::Syntax).unwrap_err();
    let error = refused("DATA { ex:a ex:b ex:c }");
    let prefix = Capture::read(&error).child("cause").child("cause");
    assert_eq!(prefix.code, "srl-undeclared-prefix");
    assert!(matches!(prefix.field("prefix"), ErrorValue::Text("ex")));
    assert!(matches!(prefix.field("local"), ErrorValue::Text("a")));
    let error = refused("PREFIX ex: DATA {}");
    let grammar = Capture::read(&error).child("cause").child("cause");
    assert!(matches!(grammar.field("found"), ErrorValue::Text("DATA")));
    let rule = grammar.child("rule");
    assert_eq!(rule.code, "srl-grammar-prefix-iri");
    assert!(matches!(rule.field("prefix"), ErrorValue::Text("ex")));
    check_rules(
        "PREFIX ex: <http://example.org/> DATA {}",
        None,
        &[],
        CheckLevel::Syntax,
    )
    .expect("complete namespace declaration");
    let error = refused("RULE {} WHERE { FILTER(STR(1,2)) }");
    let arity = Capture::read(&error).child("cause").child("cause");
    assert_eq!(arity.code, "srl-function-arity");
    assert!(matches!(arity.field("name"), ErrorValue::Text("STR")));
    assert!(matches!(arity.field("min"), ErrorValue::Unsigned(1)));
    assert!(matches!(arity.field("max"), ErrorValue::Unsigned(1)));
    assert!(matches!(arity.field("actual"), ErrorValue::Unsigned(2)));
    check_rules(
        "RULE {} WHERE { FILTER(STR(1)) }",
        None,
        &[],
        CheckLevel::Syntax,
    )
    .expect("single argument");
    for (text, base, reason, native) in [
        ("%", None, "srl-lexer", "sparql-parse-lex"),
        (
            "PREFIX : <http://example.org/> DATA { :s :p \"a\"@abcdefghi }",
            None,
            "srl-language",
            "langtag-subtag-length-over-eight",
        ),
        (LONE, Some("relative"), "srl-base", "iri-non-absolute-base"),
        (
            "BASE <relative>",
            None,
            "srl-base-directive",
            "iri-non-absolute-base",
        ),
        (
            "IMPORTS <relative>",
            None,
            "srl-iri-reference",
            "iri-relative-no-base",
        ),
    ] {
        let error = check_rules(text, base, &[], CheckLevel::Syntax).expect_err("invalid document");
        let syntax = Capture::read(&error).child("cause");
        assert_eq!(syntax.code, "srl-syntax");
        let detail = syntax.child("cause");
        assert_eq!(detail.code, reason);
        assert_eq!(detail.child("cause").code, native);
    }
    check_rules(
        "BASE <relative>",
        Some("http://example.org/"),
        &[],
        CheckLevel::Syntax,
    )
    .expect("resolved");
    check_rules(
        "PREFIX : <http://example.org/> DATA { :s :p \"a\"@abcdefgh }",
        None,
        &[],
        CheckLevel::Syntax,
    )
    .expect("eight-letter language tag");
}

/// A named rule in an imported document keeps its combined index and
/// source location at both ends of a closed self-dependency.
#[test]
fn imported_rule_cycle_keeps_its_locations() {
    let importing = "http://example.org/more";
    let cyclic = "PREFIX ex: <http://example.org/ns#>\nRULE ex:bad { ?x ex:p ex:z } WHERE { ?x ex:q ex:o NOT { ?x ex:p ex:z } }";
    let error = run(IMPORTING, &[(importing, cyclic)]).expect_err("closed self-dependency");
    let failure = Capture::read(&error).child("cause");
    assert_eq!(failure.code, "srl-stratification");
    let cycle = failure.records("cycle");
    assert_eq!(cycle.len(), 1);
    for location in [
        &failure.child("rule"),
        &failure.child("depends_on"),
        &cycle[0],
    ] {
        assert!(matches!(location.field("index"), ErrorValue::Unsigned(1)));
        assert!(matches!(
            location.field("iri"),
            ErrorValue::Identifier("http://example.org/ns#bad")
        ));
        assert!(
            matches!(location.field("document"), ErrorValue::Identifier(iri) if iri == importing)
        );
        assert!(matches!(location.field("line"), ErrorValue::Unsigned(2)));
        assert!(matches!(location.field("column"), ErrorValue::Unsigned(1)));
    }
    assert!(error.to_string().contains(
        "rule <http://example.org/ns#bad> (line 2 column 1 of <http://example.org/more>)"
    ));
}

/// Selection failures must expose the supplied names before rule parsing.
#[test]
fn preflight_retains_the_unknown_level_and_misplaced_graph() {
    let level = purrdf_validate::parse_check_level(Some("stratify")).expect_err("unknown level");
    let refused = Capture::read(&level).child("cause");
    assert!(matches!(
        refused.field("level"),
        ErrorValue::Text("stratify")
    ));
    assert!(matches!(
        refused.events.get(1),
        Some(Event::BeginList(Some("allowed"), 3))
    ));
    let graph = apply_rules_to_ntriples(&RulesRequest {
        data_nt: DATA,
        srl: Some(LONE),
        shapes_graph: Some("http://example.org/shapes"),
        ..RulesRequest::default()
    })
    .expect_err("SPARQL rules have no shapes graph");
    let refused = Capture::read(&graph).child("cause");
    assert!(matches!(
        refused.field("graph"),
        ErrorValue::Identifier("http://example.org/shapes")
    ));
}

/// `ex:a ex:n 1`.
const DATA: &str = "<http://example.org/ns#a> <http://example.org/ns#n> \
\"1\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n";

/// A rule set importing `<http://example.org/more>`.
const IMPORTING: &str = "PREFIX ex: <http://example.org/ns#>\n\
IMPORTS <http://example.org/more>\n\
RULE { ?x ex:q ?y } WHERE { ?x ex:n ?y }\n";

/// The rule set `<http://example.org/more>` names: it reads the importer's inference.
const IMPORTED: &str = "PREFIX ex: <http://example.org/ns#>\n\
RULE { ?x ex:counted true } WHERE { ?x ex:q ?y }\n";

/// The importer's rule set without its `IMPORTS`.
const LONE: &str = "PREFIX ex: <http://example.org/ns#>\n\
RULE { ?x ex:q ?y } WHERE { ?x ex:n ?y }\n";

/// The refusal every host reports for the unsupplied import.
const UNRESOLVED: &str = "SPARQL 1.2 RL import <http://example.org/more> failed: no \
import-table entry supplies the rule set it names, and PurRDF fetches nothing it was not \
handed; supply that rule set's text under this IRI";

/// The refusal every host reports for the unused table entry.
const UNREACHED: &str = "the SPARQL 1.2 RL rule set's import closure never reaches \
<http://example.org/more>, so the import table's rule set would be read and never used; \
remove it";

/// The imported rule's inference, which only the resolved closure derives.
const COUNTED: &str = "<http://example.org/ns#a> <http://example.org/ns#counted> \
\"true\"^^<http://www.w3.org/2001/XMLSchema#boolean> .\n";

fn run(srl: &str, imports: &[(&str, &str)]) -> Result<String, ShapesError> {
    apply_rules_to_ntriples(&RulesRequest {
        data_nt: DATA,
        srl: Some(srl),
        imports,
        ..RulesRequest::default()
    })
    .map(|outcome| outcome.inferred_ntriples)
}

#[test]
fn an_srl_import_resolves_from_the_import_table() {
    let grouped = "PREFIX ex: <http://example.org/ns#> RULE { ex:a ex:count ?n } WHERE GROUND { GROUP { ?s ?p ?o } [ ?n := COUNT(*) ] }";
    let counted = run(IMPORTING, &[("http://example.org/more", grouped)]).expect("grouped import");
    assert!(
        counted.contains("<http://example.org/ns#count> \"1\""),
        "{counted}"
    );
    let legacy = grouped.replace("WHERE GROUND", "WHERE DATA");
    let error =
        run(IMPORTING, &[("http://example.org/more", &legacy)]).expect_err("historical qualifier");
    assert_eq!(Capture::read(&error).child("cause").code, "srl-import");
    let inferred = run(IMPORTING, &[("http://example.org/more", IMPORTED)]).expect("resolves");
    assert!(
        inferred.contains(COUNTED),
        "the imported rule ran:\n{inferred}"
    );
    assert!(
        inferred.contains("<http://example.org/ns#a> <http://example.org/ns#q> "),
        "{inferred}"
    );

    // An anonymous entry point can load a named root exactly once even
    // when the imported document refers back to it.
    let entry = "IMPORTS <https://example.org/root>";
    let back = format!("{entry}\n{IMPORTED}");
    let root = "https://example.org/root";
    let more = "http://example.org/more";
    let table = [(root, IMPORTING), (more, back.as_str())];
    let checked =
        purrdf_validate::check_rules(entry, None, &table, purrdf_validate::CheckLevel::Stratified)
            .expect("cyclic table");
    assert_eq!(checked.imported(), [root, more]);
    assert_eq!(checked.document().rules().len(), 2);
    assert_eq!(run(entry, &table).expect("named root"), inferred);
}

#[test]
fn an_srl_import_the_table_does_not_supply_is_refused_by_name() {
    let error = run(IMPORTING, &[]).expect_err("missing import");
    assert_eq!(error.to_string(), UNRESOLVED);
    assert!(
        std::error::Error::source(&error)
            .is_some_and(<dyn std::error::Error>::is::<purrdf_shapes::srl::SrlError>)
    );
    let cause = Capture::read(&error).child("cause");
    assert_eq!(cause.code, "srl-import");
    assert_eq!(cause.child("cause").code, "srl-import-missing-entry");
    assert!(matches!(
        cause.field("iri"),
        ErrorValue::Identifier("http://example.org/more")
    ));
    // An entry under another IRI supplies nothing this import names.
    let other = run(IMPORTING, &[("http://example.org/other", IMPORTED)]);
    assert_eq!(other.expect_err("wrong IRI").to_string(), UNRESOLVED);
}

/// Preserve table indices and syntax coordinates across both error wrappers.
#[test]
fn rejected_imports_keep_the_duplicate_positions_and_document_location() {
    let key = "http://example.org/more";
    let duplicate = run(IMPORTING, &[(key, IMPORTED), (key, LONE)]).expect_err("duplicate");
    let reason = Capture::read(&duplicate).child("cause").child("cause");
    assert!(matches!(reason.field("first"), ErrorValue::Unsigned(0)));
    assert!(matches!(reason.field("duplicate"), ErrorValue::Unsigned(1)));
    let broken = run(IMPORTING, &[(key, "\nRULE {")]).expect_err("malformed document");
    let syntax = Capture::read(&broken)
        .child("cause")
        .child("cause")
        .child("cause");
    assert_eq!(syntax.code, "srl-syntax");
    assert!(matches!(syntax.field("document"), ErrorValue::Identifier(iri) if iri == key));
    assert!(matches!(syntax.field("line"), ErrorValue::Unsigned(2)));
    assert!(matches!(syntax.field("offset"), ErrorValue::ByteCount(7)));
    let invalid = run(IMPORTING, &[("http://example.org/a b", IMPORTED)]).expect_err("invalid IRI");
    let reason = Capture::read(&invalid).child("cause").child("cause");
    assert_eq!(reason.code, "srl-import-invalid-key");
    assert!(matches!(
        reason.child("cause").field("character"),
        ErrorValue::Character(' ')
    ));
}

#[test]
fn an_import_table_entry_nothing_imports_is_refused_as_unused() {
    let error = run(LONE, &[("http://example.org/more", IMPORTED)]).expect_err("unused entry");
    assert_eq!(error.to_string(), UNREACHED);
    let cause = Capture::read(&error).child("cause");
    assert_eq!(cause.code, "srl-unreached-imports");
    assert!(matches!(
        cause.events.as_slice(),
        [
            Event::BeginList(Some("iris"), 1),
            Event::Value(None, ErrorValue::Identifier("http://example.org/more")),
            Event::EndList,
        ]
    ));
    // The same rule set with no table runs, and derives nothing the import would have.
    let lone = run(LONE, &[]).expect("runs");
    assert!(!lone.contains(COUNTED), "{lone}");
}
