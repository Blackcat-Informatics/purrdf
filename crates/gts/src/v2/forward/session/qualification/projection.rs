// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P3 §10a compares the projected texts before any RDF interning.

use super::{Json, array, hex, registry, text};
use crate::v2::{
    Line, LiteralDirection, RdfFold, ReadGraph, ReferenceFold, Term, TermId, WholeFileRead,
    snapshot::{ProjectionVariant, project},
};
use purrdf_core::{RdfDatasetBuilder, RdfLiteral, RdfTextDirection, turtle};
use purrdf_lex::{cbor, json::write_compact};

pub(super) fn requested(job: &Json) -> bool {
    text(&job["id"]).starts_with("P3/project__")
        && array(&job["fields"])
            .iter()
            .any(|f| text(f) == "projection")
}

// The import has only reachable terms, with each dependency earlier in
// the arena. Validate the spelling but retain it even when RDF refuses it.
fn dictionary(fold: &RdfFold) -> (Vec<Json>, bool) {
    let mut terms: Vec<Json> = Vec::with_capacity(fold.terms().len());
    let mut valid = true;
    for term in fold.terms() {
        let value = match term {
            Term::Iri(iri) => {
                valid &= matches!(purrdf_iri::is_absolute(iri), Ok(true));
                Json::object([("iri", iri.as_ref())])
            }
            Term::Blank { segment, label } => {
                let bytes = cbor::encode(&cbor::Value::Array(vec![
                    cbor::Value::from(*segment),
                    cbor::Value::Bytes(label.to_vec()),
                ]));
                Json::object([("blank", hex::encode(&bytes))])
            }
            Term::Typed { lexical, datatype } => {
                let iri = text(&terms[datatype.index()]["iri"]);
                valid &= RdfLiteral::validate_components(iri, None, None).is_ok();
                Json::object([("literal", lexical.as_ref()), ("datatype", iri)])
            }
            Term::Language {
                lexical,
                language,
                direction,
            } => {
                let direction = direction.map(|d| match d {
                    LiteralDirection::LeftToRight => RdfTextDirection::Ltr,
                    LiteralDirection::RightToLeft => RdfTextDirection::Rtl,
                });
                valid &= RdfLiteral::validate_components(
                    RdfLiteral::language_datatype_iri(direction),
                    Some(language),
                    direction,
                )
                .is_ok();
                let mut fields = vec![
                    ("literal", lexical.as_ref()),
                    ("language", language.as_ref()),
                ];
                if let Some(d) = direction {
                    fields.push(("direction", d.as_str()));
                }
                Json::object(fields)
            }
            Term::Triple(ids) => Json::object([(
                "triple",
                Json::array(ids.map(|id| terms[id.index()].clone())),
            )]),
        };
        terms.push(value);
    }
    (terms, valid)
}

fn render(fold: &RdfFold) -> (Json, bool) {
    let (terms, valid) = dictionary(fold);
    let term = |id: TermId| terms[id.index()].clone();
    let mut quads = Vec::new();
    let mut names = Vec::new();
    for line in fold.lines() {
        match line {
            Line::Quad(ids, name) => {
                let [s, p, o] = ids.map(term);
                quads.push(Json::array([s, p, o, name.map_or(Json::Null, term)]));
            }
            Line::EmptyGraph(id) => names.push(term(id)),
            _ => panic!("non-projected line"),
        }
    }
    quads.sort_by_cached_key(write_compact);
    names.sort_by_cached_key(write_compact);
    (
        Json::object([
            ("quads", Json::array(quads)),
            ("empty_graph_names", Json::array(names)),
        ]),
        valid,
    )
}

fn read_projection(case: &Json, input: &[u8], variant: ProjectionVariant) -> (Vec<u8>, RdfFold) {
    registry::with_read(case, input, |file| {
        let mut wire = Vec::new();
        file.write_read_result(&mut wire, |_| panic!("generation one"))
            .unwrap();
        let WholeFileRead::Opened(opened) = file else {
            panic!("P3 opener")
        };
        let ReadGraph::Second(graph) = &mut opened.graph else {
            panic!("generation two")
        };
        let (fold, _, _) = project(
            std::mem::take(&mut graph.rdf),
            &graph.references,
            graph.blobs.len(),
            variant,
        )
        .unwrap();
        (wire, fold)
    })
    .unwrap()
}

fn empty_graphs(dataset: &Json, variant: ProjectionVariant) -> RdfFold {
    assert_eq!(array(&dataset["quads"]).len(), 0);
    let mut fold = RdfFold::default();
    for name in array(&dataset["empty_graph_names"]) {
        let id = fold
            .intern_term(Term::Iri(text(&name["iri"]).into()))
            .unwrap();
        fold.add_line(Line::EmptyGraph(id)).unwrap();
    }
    project(fold, &ReferenceFold::default(), 0, variant)
        .unwrap()
        .0
}

fn export(whole: &Json, valid: bool) -> Json {
    assert_eq!(array(&whole["quads"]).len(), 0);
    let dataset = RdfDatasetBuilder::new().freeze().unwrap();
    let mut out = String::new();
    for quad in dataset.quads() {
        turtle::write_dataset_nquad(&dataset, quad, &mut out);
    }
    let (_, quads_valid) = render(&RdfFold::default());
    Json::object([
        (
            "complete_projection",
            Json::object([("rdf_claim_permitted", valid)]),
        ),
        (
            "quads_only",
            Json::object([
                ("rdf_claim_permitted", Json::from(quads_valid)),
                (
                    "represents_full_projection",
                    Json::from(array(&whole["empty_graph_names"]).is_empty()),
                ),
                (
                    "example_nquads_utf8_hex",
                    Json::String(hex::encode(out.as_bytes())),
                ),
            ]),
        ),
    ])
}

pub(super) fn observe(job: &Json, case: &Json, input: &[u8]) -> Vec<(&'static str, Json)> {
    let mut fields = Vec::new();
    let [visible, whole] = [ProjectionVariant::Visible, ProjectionVariant::Whole];
    let operation = text(&job["access"]) == "operation";
    let (visible, whole) = if operation {
        let dataset = &case["dataset"];
        (empty_graphs(dataset, visible), empty_graphs(dataset, whole))
    } else {
        assert_eq!(text(&job["access"]), "whole");
        let (wire, lower) = read_projection(case, input, visible);
        let (second, all) = read_projection(case, input, whole);
        assert_eq!(wire, second);
        fields.push(("read_result", Json::String(hex::encode(&wire))));
        (lower, all)
    };
    let (visible, visible_valid) = render(&visible);
    let (whole, whole_valid) = render(&whole);
    if operation {
        assert_eq!(visible, whole);
        fields.push(("result", export(&whole, whole_valid)));
    } else if let Some(source) = case.get("dataset") {
        // The round trip has one blank subject. Compare the imported
        // dataset modulo that name and preserve its actual label on output.
        assert_eq!(visible, whole);
        let mut renamed = whole.clone();
        assert!(renamed["quads"][0][0]["blank"].as_str().is_some());
        renamed["quads"][0][0]["blank"] = source["quads"][0][0]["blank"].clone();
        assert_eq!(&renamed, source);
    }
    fields.push((
        "projection",
        Json::object([
            ("visible", visible),
            ("whole", whole),
            ("rdf_dataset", Json::from(whole_valid && visible_valid)),
        ]),
    ));
    fields
}
