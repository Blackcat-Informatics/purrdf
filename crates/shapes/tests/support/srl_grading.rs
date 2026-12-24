// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
use purrdf_iri::vocab::rdf::REIFIES as RDF_REIFIES;
use purrdf_rdf::{RdfDataset, RdfDatasetBuilder, RdfQuad, try_canonicalize};
use purrdf_shacl_conformance::{
    file_iri, parse_turtle_file,
    report_grading::no_panic,
    shacl12::{InferExpected, SrlCase, SrlKind},
};
use purrdf_shapes::{
    srl::{self, SrlError},
    term::Term,
};
use std::{fs, sync::Arc};

/// The expected inferred triples as a dataset of their own.
pub(super) fn expected_triples(expected: &InferExpected) -> Result<Arc<RdfDataset>, String> {
    match expected {
        InferExpected::Failure => Err("an sht:Failure entry has no expected triples".to_owned()),
        InferExpected::File(path) => parse_turtle_file(path),
        InferExpected::Triples(triples) => {
            // Each expected triple goes into the layer a parsed graph would put it in:
            // `r rdf:reifies <<( s p o )>>` declares a reifier, a triple about a reifier
            // is its annotation, anything else is a quad. Comparing an RDF 1.2 graph
            // under canonical comparison compares those layers, so building every expected triple
            // as a quad would compare a graph with its reifications as plain triples
            // against the same graph parsed.
            let reifies = |p: &Term, o: &Term| {
                matches!(p, Term::NamedNode(p) if p.as_str() == RDF_REIFIES)
                    && matches!(o, Term::Triple(_))
            };
            let reifiers: Vec<&Term> = triples
                .iter()
                .filter(|[_, p, o]| reifies(p, o))
                .map(|[r, _, _]| r)
                .collect();
            let mut builder = RdfDatasetBuilder::new();
            for [s, p, o] in triples {
                let Term::NamedNode(predicate) = p else {
                    return Err(format!("expected triple has a non-IRI predicate {p}"));
                };
                if let Term::Triple(statement) = o
                    && reifies(p, o)
                {
                    builder
                        .push_owned_reifier(&purrdf_rdf::RdfReifier::new(
                            s.to_rdf_term(),
                            purrdf_rdf::RdfTriple::new(
                                statement.subject.to_rdf_term(),
                                statement.predicate.as_str(),
                                statement.object.to_rdf_term(),
                            ),
                        ))
                        .unwrap();
                } else if reifiers.contains(&s) {
                    builder
                        .push_owned_annotation(&purrdf_rdf::RdfAnnotation::new(
                            s.to_rdf_term(),
                            predicate.as_str(),
                            o.to_rdf_term(),
                        ))
                        .unwrap();
                } else {
                    builder
                        .push_owned_quad(&RdfQuad::new(
                            s.to_rdf_term(),
                            predicate.as_str(),
                            o.to_rdf_term(),
                        ))
                        .unwrap();
                }
            }
            builder.freeze().map_err(|e| e.to_string())
        }
    }
}

/// Grade a Rules entry at its declared check level or compare its inference graph.
pub(super) fn run_srl(tc: &SrlCase, draft: srl::Draft) -> (Result<(), String>, String) {
    let text = match fs::read_to_string(&tc.ruleset) {
        Ok(text) => text,
        Err(e) => {
            return (
                Err(format!("cannot read {}: {e}", tc.ruleset.display())),
                "not-run".to_owned(),
            );
        }
    };
    let base = file_iri(&tc.ruleset);
    let check = |level| draft.check(&text, Some(&base), &[], level);
    let refused = |error: &SrlError| format!("refused:{}", srl_stage(error));
    let positive = |level| match check(level) {
        Ok(_) => (Ok(()), "accepted".to_owned()),
        Err(error) => (Err(error.to_string()), refused(&error)),
    };
    let expect_stage = |stage: &str| match &check(srl::CheckLevel::Stratified) {
        Err(error) => {
            let actual = srl_stage(error);
            let grade = if actual == stage {
                Ok(())
            } else {
                Err(format!(
                    "expected a {stage} failure, but the {actual} stage refused: {error}"
                ))
            };
            (grade, refused(error))
        }
        Ok(_) => (
            Err(format!(
                "expected a {stage} failure, but every stage accepted it"
            )),
            "accepted".to_owned(),
        ),
    };
    match tc.kind {
        SrlKind::PositiveSyntax => positive(srl::CheckLevel::Syntax),
        SrlKind::PositiveWellFormedness => positive(srl::CheckLevel::WellFormed),
        SrlKind::PositiveStratification => positive(srl::CheckLevel::Stratified),
        SrlKind::NegativeSyntax => expect_stage("syntax"),
        SrlKind::NegativeWellFormedness => expect_stage("well-formedness"),
        SrlKind::NegativeStratification => expect_stage("stratification"),
        SrlKind::Eval => match check(srl::CheckLevel::Stratified) {
            Err(error) => (Err(error.to_string()), refused(&error)),
            Ok(checked) => grade_srl_eval(tc, &checked.into_document()),
        },
    }
}

/// Run SPARQL 1.2 RL's infer operation for an evaluation entry whose rule set passed
/// its stratified check, and grade its inference graph against `mf:result`. The
/// observed outcome is the infer operation's: `inferred`, its refusal stage, or
/// `not-run` when the entry's own data cannot be read.
fn grade_srl_eval(tc: &SrlCase, document: &srl::RuleSetDocument) -> (Result<(), String>, String) {
    let (Some(data), Some(result)) = (&tc.data, &tc.result) else {
        return (
            Err("an evaluation entry has srlt:data and mf:result".to_owned()),
            "not-run".to_owned(),
        );
    };
    let data = match parse_turtle_file(data) {
        Ok(data) => data,
        Err(error) => return (Err(error), "not-run".to_owned()),
    };
    let mut observed = "panicked".to_owned();
    let inference = no_panic(|| {
        srl::infer(document, &data, &srl::InferOptions::default()).map_err(|e| {
            observed = format!("refused:{}", srl_stage(&e));
            e.to_string()
        })
    });
    let inference = match inference {
        Ok(inference) => inference,
        Err(error) => return (Err(error), observed),
    };
    (
        grade_srl_inference(&inference, result),
        "inferred".to_owned(),
    )
}

/// Compare an inference graph with `mf:result` under RDF isomorphism.
fn grade_srl_inference(inference: &srl::Inference, result: &std::path::Path) -> Result<(), String> {
    let produced = expected_triples(&InferExpected::Triples(inference.inferred().to_vec()))?;
    let expected = parse_turtle_file(result)?;
    let produced_owner = try_canonicalize(
        produced.as_ref(),
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .unwrap();
    let produced = produced_owner.nquads();
    let expected_owner = try_canonicalize(
        expected.as_ref(),
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .unwrap();
    let expected = expected_owner.nquads();
    if produced == expected {
        return Ok(());
    }
    Err(format!(
        "canonical inference graph differs from canonical mf:result:\n  produced:\n{produced}\n  \
         expected:\n{expected}"
    ))
}

/// The preparation stage an SRL error comes from.
fn srl_stage(error: &SrlError) -> &'static str {
    match error {
        SrlError::Syntax { .. } => "syntax",
        SrlError::WellFormedness { .. } => "well-formedness",
        SrlError::Stratification { .. } => "stratification",
        SrlError::Import { .. } | SrlError::UnreachedImports { .. } => "import",
        _ => "evaluation",
    }
}
