// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Compare named public states with the upstream bytewise projection and RDF admission cases.

use std::path::Path;

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_core::{LossDetail, LossSite, LossSubject, LossTerm};
use purrdf_gts::v2::snapshot::{ProjectionLoss, ProjectionVariant, SnapshotProjection};
use purrdf_gts::v2::{Line, LiteralDirection, ReadCapacity, ReadGraph, Term, read};
use purrdf_lex::json::Value;
use purrdf_rdf::gts::dataset_from_gts_v2_snapshot;

fn compare_loss(actual: &ProjectionLoss, expected: &Value) {
    let fields = [
        ("hidden_lines_omitted", actual.hidden_lines_omitted as u128),
        ("reifier_lines", actual.reifier_lines as u128),
        ("annotation_lines", actual.annotation_lines as u128),
        ("annotation_multiplicity", actual.annotation_multiplicity),
        ("coincident_rows", actual.coincident_rows as u128),
        ("typed_value_pairs", actual.typed_value_pairs as u128),
        ("bindings", actual.bindings as u128),
        ("suppressions", actual.suppressions as u128),
        ("blob_entries", actual.blob_entries as u128),
    ];
    for (name, value) in fields {
        assert_eq!(
            value,
            u128::from(expected.get(name).map_or(0, |v| v.as_u64().unwrap())),
            "{name}"
        );
    }
}

fn check_strict(projection: &SnapshotProjection, expected: &Value) {
    let result = dataset_from_gts_v2_snapshot(projection);
    if let Some(reason) = expected.get("refused") {
        let diagnostic = result.unwrap_err();
        assert_eq!(reason.as_str(), Some("invalid_iri"));
        assert_eq!(diagnostic.code, "iri-relative-no-base");
        let index = diagnostic.location.unwrap().gts_term_id.unwrap();
        let term = projection
            .import()
            .terms()
            .nth(usize::try_from(index).unwrap())
            .unwrap();
        let term_value = expected["term"].as_array().unwrap();
        assert_eq!(term_value[0].as_str(), Some("iri"));
        assert!(matches!(term, Term::Iri(iri) if Some(iri.as_ref()) == term_value[1].as_str()));
        assert_eq!(expected["site"].as_str(), Some("empty_graph"));
        assert!(
            projection
                .import()
                .lines()
                .any(|l| matches!(l, Line::EmptyGraph(g) if g.index() as u64 == index))
        );
        return;
    }
    let result = result.unwrap();
    let dataset = result.import();
    assert_eq!(
        dataset
            .lines()
            .filter(|line| matches!(line, Line::Quad(..)))
            .count() as u64,
        expected["quads"].as_u64().unwrap()
    );
    assert_eq!(
        result.coalesced_quads as u64,
        expected
            .get("coalesced_quads")
            .map_or(0, |v| v.as_u64().unwrap())
    );
    let pairs = expected
        .get("normalized_languages")
        .map_or(&[][..], |v| v.as_array().unwrap());
    assert_eq!(result.losses.entries().len(), pairs.len());
    for (loss, pair) in result.losses.entries().iter().zip(pairs) {
        let tags = pair.as_array().unwrap();
        let (source, normalized) = (tags[0].as_str().unwrap(), tags[1].as_str().unwrap());
        assert!(
            matches!(&loss.subject, LossSubject::Term(LossTerm::Literal { language: Some(tag), .. }) if tag == source)
        );
        assert!(
            loss.detail
                .contains(&LossDetail::identifier("held-tag", normalized))
        );
        let LossSite::Gts {
            term: Some(index), ..
        } = loss.site
        else {
            panic!("missing language term reference")
        };
        assert!(
            matches!(projection.import().terms().nth(usize::try_from(index).unwrap()), Some(Term::Language { language, .. }) if language == source)
        );
    }
    if let Some(names) = expected.get("empty_graphs") {
        let actual: Vec<_> = dataset
            .lines()
            .filter_map(|line| match line {
                Line::EmptyGraph(id) => match dataset.term(id) {
                    Some(Term::Iri(iri)) => Some(iri.as_ref()),
                    _ => panic!("expected an empty named graph identified by IRI"),
                },
                _ => None,
            })
            .collect();
        let expected: Vec<_> = names
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(actual, expected);
    }
    if let Some(absent) = expected.get("absent_graph") {
        assert!(
            dataset
                .lines()
                .filter_map(|line| match line {
                    Line::EmptyGraph(id) | Line::Quad(_, Some(id)) => dataset.term(id),
                    _ => None,
                })
                .all(
                    |term| !matches!(term, Term::Iri(iri) if Some(iri.as_ref()) == absent.as_str())
                )
        );
    }
    if let Some(directions) = expected.get("directions") {
        let mut actual: Vec<_> = dataset
            .lines()
            .filter_map(|line| match line {
                Line::Quad([_, _, object], _) => dataset.term(object),
                _ => None,
            })
            .map(|term| {
                let Term::Language {
                    language,
                    direction: Some(direction),
                    ..
                } = term
                else {
                    panic!("expected a normalized directional literal")
                };
                assert_eq!(language, "en");
                match direction {
                    LiteralDirection::LeftToRight => "ltr",
                    LiteralDirection::RightToLeft => "rtl",
                }
            })
            .collect();
        actual.sort_unstable();
        assert_eq!(
            actual,
            directions
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn selected_state_projection_matches_the_independent_fidelity_corpus() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../gts/tests/fixtures/v2/proposals/snapshot-projection-fidelity");
    let entries =
        purrdf_lex::json::read(&std::fs::read_to_string(base.join("cases.json")).unwrap()).unwrap();
    let cases = entries["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 10);
    for case in cases {
        let filename = case["input_file"].as_str().unwrap();
        let input = std::fs::read(base.join(filename)).unwrap();
        let ReadGraph::Second(graph) = read(&input, ReadCapacity::default()).unwrap() else {
            panic!("expected GTS v2")
        };
        let selector = purrdf_hash::hex::decode_32(case["state"].as_str().unwrap()).unwrap();
        for (key, variant) in [
            ("visible", ProjectionVariant::Visible),
            ("whole", ProjectionVariant::Whole),
        ] {
            let capacity = &case["capacity"];
            let projection = graph
                .snapshot_projection(
                    selector,
                    variant,
                    Limit::new(capacity["labelling_units"].as_u64().unwrap()),
                    &mut LabellingCapacity::new(
                        capacity["labelled_lines"].as_u64().unwrap(),
                        capacity["labelled_bytes_per_read"].as_u64().unwrap(),
                    ),
                )
                .unwrap();
            let expected = &case[key];
            assert_eq!(
                purrdf_hash::hex::encode(projection.dataset_digest()),
                expected["dataset_digest"].as_str().unwrap(),
                "{filename}, {key}"
            );
            let quads = projection
                .import()
                .lines()
                .filter(|l| matches!(l, Line::Quad(..)))
                .count();
            let empty = projection
                .import()
                .lines()
                .filter(|l| matches!(l, Line::EmptyGraph(_)))
                .count();
            assert_eq!(quads as u64, expected["quads"].as_u64().unwrap());
            assert_eq!(empty as u64, expected["empty_graphs"].as_u64().unwrap());
            compare_loss(projection.loss(), &expected["loss"]);
            if variant == ProjectionVariant::Visible
                && let Some(strict) = case.get("strict_visible")
            {
                check_strict(&projection, strict);
            }
        }
    }
}

/// Reversing dictionary order leaves the canonical dataset unchanged. In an orbit,
/// the source identifiers determine which physical blank gets each canonical position.
#[test]
fn symmetric_blank_positions_follow_scoped_source_identifiers() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../gts/tests/fixtures/v2/proposals/snapshot-projection-fidelity");
    let cases =
        purrdf_lex::json::read(&std::fs::read_to_string(base.join("twins.json")).unwrap()).unwrap();
    for case in cases["cases"].as_array().unwrap() {
        let bytes = std::fs::read(base.join(case["input_file"].as_str().unwrap())).unwrap();
        let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
            panic!("expected GTS v2")
        };
        let selector = purrdf_hash::hex::decode_32(case["state"].as_str().unwrap()).unwrap();
        let projection = graph
            .snapshot_projection(
                selector,
                ProjectionVariant::Whole,
                Limit::new(1_000_000),
                &mut LabellingCapacity::new(2, 4096),
            )
            .unwrap();
        assert_eq!(
            purrdf_hash::hex::encode(projection.dataset_digest()),
            case["dataset_digest"].as_str().unwrap()
        );
        let positions = case["blank_positions"].as_array().unwrap();
        assert_eq!(projection.quad_count(), positions.len());
        for line in projection.import().lines() {
            let Line::Quad([_, _, id], _) = line else {
                panic!("expected a quad")
            };
            let Some(Term::Blank { segment, label }) = projection.import().term(id) else {
                panic!("expected a blank")
            };
            let key = purrdf_hash::hex::encode(label);
            let row = positions
                .iter()
                .map(|p| p.as_array().unwrap())
                .find(|row| row[0].as_u64() == Some(*segment) && row[1].as_str() == Some(&key))
                .unwrap();
            assert_eq!(projection.blank_position(id), row[2].as_u64());
        }
    }
}

#[test]
fn strict_language_admission_checks_rfc_5646_and_keeps_opaque_datatype_lexicals() {
    use purrdf_gts::v2::{RdfFold, SegmentWriter};

    for (language, admitted) in [("en-a", false), ("en-a-aa", true), ("EN-a-AA", true)] {
        let mut fold = RdfFold::default();
        let subject = fold.intern_term(Term::Iri("urn:s".into())).unwrap();
        let predicate = fold.intern_term(Term::Iri("urn:p".into())).unwrap();
        for tag in [language, "en-a-aa"] {
            let lang = fold
                .intern_term(Term::Language {
                    lexical: "x".into(),
                    language: tag.into(),
                    direction: None,
                })
                .unwrap();
            let triple = fold
                .intern_term(Term::Triple([subject, predicate, lang]))
                .unwrap();
            fold.add_line(Line::Quad([subject, predicate, triple], None))
                .unwrap();
        }
        let datatype = fold
            .intern_term(Term::Iri(purrdf_cdt::CDT_LIST.into()))
            .unwrap();
        for lexical in ["[_:x]", "[1,"] {
            let literal = fold
                .intern_term(Term::Typed {
                    lexical: lexical.into(),
                    datatype,
                })
                .unwrap();
            fold.add_line(Line::Quad([subject, predicate, literal], None))
                .unwrap();
        }
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_rdf(&fold).unwrap();
        let selector = writer.add_commit().unwrap();
        let bytes = writer.into_inner();
        let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
            panic!("expected GTS v2")
        };
        let projection = graph
            .snapshot_projection(
                selector,
                ProjectionVariant::Visible,
                Limit::new(0),
                &mut LabellingCapacity::new(4, 4096),
            )
            .unwrap();
        let result = dataset_from_gts_v2_snapshot(&projection);
        if admitted {
            let admitted = result.unwrap();
            let import = admitted.import();
            assert_eq!(import.lines().count(), 3);
            assert_eq!(admitted.coalesced_quads, usize::from(language == "EN-a-AA"));
            assert!(import.terms().any(|term| matches!(
                term, Term::Triple([_, _, id])
                    if matches!(import.term(*id), Some(Term::Language { language, .. }) if language == "en-a-aa")
            )));
            assert!(
                import
                    .terms()
                    .all(|term| !matches!(term, Term::Blank { .. }))
            );
            let mut literals: Vec<_> = import.lines().filter_map(|line| {
                let Line::Quad([_, _, id], _) = line else { return None };
                match import.term(id)? {
                    Term::Typed { lexical, datatype } => {
                        assert!(matches!(import.term(*datatype), Some(Term::Iri(iri)) if iri == purrdf_cdt::CDT_LIST));
                        Some(lexical.as_ref())
                    }
                    _ => None,
                }
            }).collect();
            literals.sort_unstable();
            assert_eq!(literals, ["[1,", "[_:x]"]);
        } else {
            let error = result.unwrap_err();
            assert_eq!(
                error.code,
                purrdf_iri::langtag::parse(language)
                    .unwrap_err()
                    .diagnostic_code()
            );
            let index = usize::try_from(error.location.unwrap().gts_term_id.unwrap()).unwrap();
            assert!(
                matches!(projection.import().terms().nth(index), Some(Term::Language { language: tag, .. }) if tag == language)
            );
        }
    }
}
