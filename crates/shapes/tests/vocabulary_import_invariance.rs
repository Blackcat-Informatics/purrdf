// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! **Merging the W3C SHACL 1.2 vocabulary into a shapes graph changes nothing.**
//!
//! A shapes graph assembled by resolving `owl:imports` into one stand-alone graph
//! carries the W3C vocabularies — `shacl.ttl`, `shnex.ttl`, `shnex-sparql.ttl` —
//! whole: every built-in component and function DECLARED, with parameters, and
//! none of them implemented in RDF. The spec symbol table binds those
//! declarations to the engine's own implementations, so the merge must be a
//! no-op. This harness proves it over every shapes graph three corpora contain —
//! the first-party corpus, the W3C SHACL 1.0 suite and the `sht:Validate` entries
//! of the W3C SHACL 1.2 suite:
//!
//! * the validation report is byte-identical, as N-Triples, with and without the
//!   merge (and a shapes graph that failed to load fails identically);
//! * the merged vocabulary adds nothing to the custom-function index, claims no
//!   key parameter and registers no custom component — the linker's inspection
//!   surface is compared before and after;
//! * its `sh:Parameter` nodes stay inert: the merge adds no shape;
//! * a prepared product of the MERGED shapes graph, restored, answers exactly what
//!   the fresh parse does.
//!
//! The vocabulary is unioned into the SHAPES graph only, as its default graph and
//! never as a named graph. The DATA graph is untouched, even where a test uses one
//! file for both. The vocabulary text is appended AFTER the shapes text, so the
//! shapes' own blank nodes keep their labels and a byte comparison stays exact;
//! the document prefix map a SPARQL body falls back on is the original
//! document's, because a graph-level merge carries no prefix declarations.
//!
//! A case that ends in an error is compared on the error text with the byte offsets
//! it names normalized ([`normalize_offsets`]): the merge lengthens the prologue before a
//! SPARQL body, which moves the offset of a syntax error and nothing else.

use purrdf_shacl_conformance as shacl_corpora;

use std::fs;
use std::sync::Arc;

use purrdf_rdf::RdfDataset;
use purrdf_shapes::ShaclProfile;
use purrdf_shapes::engine::{PreparedShapes, validate_dataset_with_shapes_graph};
use purrdf_shapes::model::BoxRoleVocab;
use purrdf_shapes::product::{HostBindings, ShapesProduct, ShapesProfile};
use purrdf_shapes::shapes::{__linked_declarations, Shapes, from_dataset_with_options};
use purrdf_shapes::text_ingest::{
    parse_ntriples_to_dataset, parse_turtle_document, parse_turtle_to_dataset,
};

use shacl_corpora::shacl12::{Body, Case12, shacl12_cases};
use shacl_corpora::{
    Expected, file_iri, first_party_box_role_vocab, first_party_cases, parse_turtle_file, w3c_cases,
};

/// The three vocabulary files, as vendored.
const VOCABULARY: [&str; 3] = [
    include_str!("../spec/shacl.ttl"),
    include_str!("../spec/shnex.ttl"),
    include_str!("../spec/shnex-sparql.ttl"),
];

/// The built-in list-parameter functions the vocabulary declares:
/// `shnex:conformsToShape` and 77 `sparql:` functions.
const VOCABULARY_LIST_FUNCTIONS: usize = 78;

/// An error message with the byte offsets it names replaced by a placeholder.
///
/// The merged vocabulary's implicit prefix declarations lengthen the prologue the
/// engine puts before a SPARQL body, so a body that does not parse is refused for the
/// same syntax error at a different byte offset. Only the offset is normalized: the
/// rest of the message, which names the shape, the construct and the error, is compared
/// exactly, so a change of the answer on such a case is still seen.
fn normalize_offsets(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(at) = rest.find("at byte ") {
        let (head, tail) = rest.split_at(at + "at byte ".len());
        out.push_str(head);
        let digits = tail.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            out.push_str("<offset>");
        }
        rest = &tail[digits..];
    }
    out.push_str(rest);
    out
}

/// Every case the three corpora contribute (129 + 73 + 274).
const TOTAL_CASES: usize = 476;

/// The cases whose shapes graph loads and whose two reports — and restored
/// product — were compared, rather than two identical load errors: every case of
/// the three corpora except the [`DECLARED_REFUSAL_CASES`]. No other entry is
/// refused at load: the harness asserts that every case not compared on a report
/// is a declared refusal.
///
/// # Why the merge changes no answer where the vocabulary names a case's term
///
/// * The merged vocabulary adds `sh:ShapeClass rdfs:subClassOf sh:NodeShape,
///   rdfs:Class` to the shapes graph; the engine honours those two axioms whether
///   or not the graph asserts them, so `targetClassImplicit-002` answers the same.
/// * It declares `sh:defaultValue` itself (and no `sh:values`), never as a
///   statement about a shape, so `property-select-001` and
///   `property-sparqlExpr-001` compute the same value nodes.
/// * It declares `shnex:InstancesOfExpression` as a function, never as a statement
///   about `sparql/functions/instanceCount-example`'s custom function, so the
///   count is the same.
/// * It declares `sh:RulesEntailment` and `sh:entailment`, never as a statement
///   about `inference-rules/rules-entailment-validation`'s shapes graph, so the
///   merge changes no rule and no validation result.
///
/// `sparql/component/validator-001`, once in each vendored suite, carries an
/// `owl:imports <http://datashapes.org/dash>` on a node that is not an import anchor,
/// so the triple is data; both runs load it with an empty import table, and it is
/// compared on a report like every other case.
const COMPARED_ON_REPORT: usize = 457;

/// The inputs among [`TOTAL_CASES`] that must end in an error under their own law and are
/// compared on an identical error: the declared `sht:Failure` inputs (19; some are
/// refused at load, the SHACL 1.2 pre-binding ones at validation). With
/// [`COMPARED_ON_REPORT`] they account for every case.
const DECLARED_REFUSAL_CASES: usize = 19;

/// One case, reduced to what both parses need.
struct Input {
    id: String,
    shapes_text: String,
    base: Option<String>,
    /// The law the case is graded under (`tc.profile`); the first-party corpus runs the
    /// compatibility law.
    profile: ShaclProfile,
    box_role_vocab: Option<BoxRoleVocab>,
    shapes_graph: Option<String>,
    /// The manifest expects `sht:Failure`: the one reason a case may be compared on an
    /// identical load error rather than on a report.
    declared_failure: bool,
    /// The data graph, parsed once and shared by both runs.
    data: Result<Arc<RdfDataset>, String>,
}

/// The shapes graph of `input`, parsed from `text` — the original text, or the
/// original text with the vocabulary appended.
fn parse(input: &Input, text: &str) -> Result<(Arc<RdfDataset>, Shapes), String> {
    let dataset = parse_turtle_to_dataset(text, input.base.as_deref())
        .map_err(|errors| format!("shapes graph parse error: {errors}"))?;
    // The ORIGINAL document's prefix map, for both runs: appending the vocabulary adds
    // its own `@prefix` directives, and the invariance claim is about the graph it
    // merges, not about the fallback map a different document would declare.
    let prefixes = parse_turtle_document(&input.shapes_text, input.base.as_deref())
        .map_err(|errors| format!("shapes graph parse error: {errors}"))?
        .prefixes;
    let shapes = from_dataset_with_options(
        &dataset,
        None,
        &prefixes,
        input.box_role_vocab.clone(),
        input.shapes_graph.clone(),
        &purrdf_shapes::ShapesImports::new(),
        &purrdf_shapes::engine::ValidationOptions::default().with_profile(input.profile),
    )
    .map_err(|e| format!("shapes parse error: {e}"))?;
    Ok((dataset, shapes))
}

/// The N-Triples report `shapes` produces over the case's data, or the error.
fn report(input: &Input, shapes: &Shapes) -> Result<String, String> {
    let data = input.data.as_ref().map_err(Clone::clone)?;
    validate_dataset_with_shapes_graph(data, shapes, None)
        .and_then(|report| report.to_ntriples())
        .map_err(|error| error.to_string())
}

/// Every case of the three corpora.
fn inputs() -> Vec<Input> {
    let mut out = Vec::new();
    for case in first_party_cases() {
        let shapes_text = fs::read_to_string(&case.shapes_path).expect("shapes.ttl reads");
        let data_nt = fs::read_to_string(&case.data_path).expect("data.nt reads");
        out.push(Input {
            id: format!("corpus/{}", case.name),
            shapes_text,
            base: None,
            profile: ShaclProfile::LEGACY,
            box_role_vocab: Some(first_party_box_role_vocab()),
            shapes_graph: None,
            declared_failure: false,
            data: parse_ntriples_to_dataset(&data_nt).map_err(|errors| errors.to_string()),
        });
    }
    let w3c = w3c_cases()
        .into_iter()
        .map(|case| (format!("w3c/{}", case.id), case));
    let w3c12 = shacl12_cases()
        .into_iter()
        .filter(Case12::is_approved_shacl_root)
        .filter_map(|case| match case.body {
            Body::Validate(validate) => Some((format!("w3c12/{}", validate.id), validate)),
            _ => None,
        });
    for (id, case) in w3c.chain(w3c12) {
        let shapes_text = fs::read_to_string(&case.shapes_path).expect("shapes file reads");
        // The data graph is parsed from its own file even when that file is the
        // shapes file: the merge never reaches it.
        let data = parse_turtle_file(&case.data_path);
        out.push(Input {
            id,
            shapes_text,
            base: Some(file_iri(&case.shapes_path)),
            profile: case.profile,
            box_role_vocab: None,
            shapes_graph: case.shapes_graph_iri.clone(),
            declared_failure: matches!(case.expected, Expected::Failure),
            data,
        });
    }
    out
}

/// What went wrong with one case, if anything; `Ok(true)` when the two parses
/// were compared on an actual REPORT (and a restored product), not on an
/// identical load error.
fn check(input: &Input, vocabulary: &str) -> Result<bool, String> {
    let merged_text = format!("{}\n{vocabulary}", input.shapes_text);
    let original = parse(input, &input.shapes_text);
    let merged = parse(input, &merged_text);

    // The linker's view of the declarations, before and after.
    let linked = |result: &Result<(Arc<RdfDataset>, Shapes), String>, text: &str| {
        let dataset = match result {
            Ok((dataset, _)) => Arc::clone(dataset),
            Err(_) => parse_turtle_to_dataset(text, input.base.as_deref())
                .map_err(|errors| errors.to_string())?,
        };
        __linked_declarations(&dataset)
    };
    let before = linked(&original, &input.shapes_text);
    let after = linked(&merged, &merged_text);
    match (&before, &after) {
        (Ok(before), Ok(after)) => {
            if before.custom_functions != after.custom_functions
                || before.custom_key_parameters != after.custom_key_parameters
                || before.registered_components != after.registered_components
            {
                return Err(format!(
                    "the vocabulary changed the custom index or the component registry:\n  \
                     before {before:?}\n  after  {after:?}"
                ));
            }
            if after.native_list_functions.len()
                < before
                    .native_list_functions
                    .len()
                    .max(VOCABULARY_LIST_FUNCTIONS)
            {
                return Err(format!(
                    "the vocabulary's built-in list functions did not all bind: {:?}",
                    after.native_list_functions
                ));
            }
        }
        (Err(before), Err(after)) if before == after => {}
        (before, after) => {
            return Err(format!(
                "the linker answered differently:\n  before {before:?}\n  after  {after:?}"
            ));
        }
    }

    let (original_report, merged_report) = match (&original, &merged) {
        (Ok((_, original)), Ok((_, merged))) => {
            if original.node_shapes.len() != merged.node_shapes.len() {
                return Err(format!(
                    "the vocabulary added shapes: {} before, {} after",
                    original.node_shapes.len(),
                    merged.node_shapes.len()
                ));
            }
            (report(input, original), report(input, merged))
        }
        (Err(before), Err(after)) => (Err(before.clone()), Err(after.clone())),
        (Ok(_), Err(after)) => {
            return Err(format!(
                "the vocabulary made the shapes graph unloadable: {after}"
            ));
        }
        (Err(before), Ok(_)) => {
            return Err(format!(
                "the vocabulary made an unloadable shapes graph load: {before}"
            ));
        }
    };
    if original_report.clone().map_err(|e| normalize_offsets(&e))
        != merged_report.clone().map_err(|e| normalize_offsets(&e))
    {
        return Err(format!(
            "the report changed:\n  without the vocabulary: {}\n  with it:                {}",
            summary(&original_report),
            summary(&merged_report)
        ));
    }

    // A product of the MERGED graph restores to the fresh parse's answer.
    let compared_on_report = merged_report.is_ok();
    if let Ok((_, merged_shapes)) = merged {
        let merged_shapes = Arc::new(merged_shapes);
        let bytes = PreparedShapes::new(Arc::clone(&merged_shapes))
            .to_product(
                &ShapesProfile::CORE,
                &mut purrdf_core::CanonicalizationControl::new(
                    purrdf_core::CANON_CORPUS_POLICY,
                    None,
                ),
            )
            .map_err(|e| format!("the merged shapes graph does not pack: {e}"))?;
        let host = HostBindings::empty();
        let options =
            purrdf_shapes::engine::ValidationOptions::default().with_profile(input.profile);
        for lane in ["admit", "rebuild"] {
            let view = ShapesProduct::open(&bytes).map_err(|e| format!("{lane}: open: {e}"))?;
            let restored = if lane == "admit" {
                view.admit_with_options(&ShapesProfile::CORE, &host, &options)
            } else {
                view.rebuild_with_options(&ShapesProfile::CORE, &host, &options)
            }
            .map_err(|e| format!("{lane}: {e}"))?;
            let restored_report = report(input, restored.shapes());
            if restored_report != merged_report {
                return Err(format!(
                    "the {lane} lane disagrees with the fresh parse of the merged graph:\n  \
                     fresh: {}\n  {lane}: {}",
                    summary(&merged_report),
                    summary(&restored_report)
                ));
            }
        }
    }
    Ok(compared_on_report)
}

fn summary(report: &Result<String, String>) -> String {
    match report {
        Ok(nt) => format!("report of {} lines", nt.lines().count()),
        Err(e) => format!("error: {e}"),
    }
}

#[test]
fn merging_the_vocabulary_changes_no_answer() {
    // The corpus relation, installed exactly as the other corpus harnesses install
    // it: one first-party case reaches it.
    let (corpus_relations, _opens) = shacl_corpora::corpus_relations();
    let _relations = purrdf_shapes::sparql::enter_property_function_scope(corpus_relations);

    let vocabulary = VOCABULARY.join("\n");
    let inputs = inputs();
    assert_eq!(inputs.len(), TOTAL_CASES, "discovered case count");

    let mut failures: Vec<String> = Vec::new();
    let mut compared_on_report = 0usize;
    let mut not_on_report: Vec<&Input> = Vec::new();
    for input in &inputs {
        match check(input, &vocabulary) {
            Ok(true) => compared_on_report += 1,
            Ok(false) => not_on_report.push(input),
            Err(why) => failures.push(format!("[{}] {why}", input.id)),
        }
    }
    assert!(
        failures.is_empty(),
        "{} case(s) are not invariant under the vocabulary merge:\n{}",
        failures.len(),
        failures.join("\n\n")
    );
    println!(
        "VOCABULARY-INVARIANCE: {compared_on_report} compared on a report of {}",
        inputs.len()
    );
    // The ratchet gap: a case compared only on an identical error is a declared
    // `sht:Failure` input, never an entry that errors under its own law otherwise.
    let refused_at_load: Vec<&str> = not_on_report
        .iter()
        .filter(|input| !input.declared_failure)
        .map(|input| input.id.as_str())
        .collect();
    assert!(
        refused_at_load.is_empty(),
        "entries that end in an error under their own law must be declared `sht:Failure`: \
         {refused_at_load:?}"
    );
    assert_eq!(
        not_on_report.len(),
        DECLARED_REFUSAL_CASES,
        "the declared refusals compared on an identical error"
    );
    assert_eq!(
        compared_on_report, COMPARED_ON_REPORT,
        "the number of cases compared on an actual report (rather than an identical load \
         error) moved; a harness comparing only errors would be vacuous"
    );
}

/// The vocabulary ALONE, as a shapes graph: no shape, nothing indexed, nothing
/// registered — and every built-in list-parameter function bound natively.
#[test]
fn the_vocabulary_alone_indexes_and_registers_nothing() {
    let dataset =
        parse_turtle_to_dataset(&VOCABULARY.join("\n"), None).expect("the vocabulary parses");
    let linked = __linked_declarations(&dataset).expect("the vocabulary links");
    assert_eq!(linked.custom_functions, Vec::<String>::new());
    assert_eq!(linked.custom_key_parameters, Vec::<(String, String)>::new());
    assert_eq!(linked.registered_components, Vec::<String>::new());
    assert_eq!(
        linked.native_list_functions.len(),
        VOCABULARY_LIST_FUNCTIONS
    );
    let shapes = purrdf_shapes::shapes::from_dataset(&dataset).expect("the vocabulary loads");
    assert!(
        shapes.node_shapes.is_empty(),
        "the vocabulary's sh:Parameter nodes are not shapes"
    );
}

/// The offset normalization hides the offset and only the offset: two errors that
/// differ in it alone compare equal, and any other difference still shows.
#[test]
fn the_offset_normalization_hides_only_the_offset() {
    let at = |offset: u32, rest: &str| {
        format!(
            "shapes parse error: unparsable sh:select: SPARQL syntax error at byte {offset}: {rest}"
        )
    };
    assert_eq!(
        normalize_offsets(&at(536, "expected an RDF term, found None")),
        normalize_offsets(&at(650, "expected an RDF term, found None"))
    );
    assert_ne!(
        normalize_offsets(&at(536, "expected an RDF term, found None")),
        normalize_offsets(&at(536, "expected a variable, found None"))
    );
    assert_eq!(normalize_offsets("no offset here"), "no offset here");
}
