// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Reciprocal SHACL profile admission through prepared models and products.

use std::sync::Arc;

use crate as purrdf_shapes;
use purrdf_core::{CANON_CORPUS_POLICY, CanonicalizationControl};
use purrdf_rdf::RdfDataset;
use purrdf_shapes::engine::{PreparedShapes, ValidationOptions, parse_shapes_with_options};
use purrdf_shapes::product::{
    HostBindings, ProductDimension, ShapesProduct, ShapesProductError, ShapesProfile,
};
use purrdf_shapes::report::{CompleteValidationError, ValidationReport};
use purrdf_shapes::term::Term;
use purrdf_shapes::text_ingest::parse_turtle_to_dataset;
use purrdf_shapes::{PreparationRefusal, ShaclProfile, ShapesError, ShapesImports};

const REC: ShaclProfile = ShaclProfile::REC_20170720;
const LEGACY: ShaclProfile = ShaclProfile::LEGACY;
const PREFIXES: &str = "@prefix ex: <http://example.org/> .
@prefix sh: <http://www.w3.org/ns/shacl#> .\n";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refusal {
    NativeRole,
    MissingContext,
    Annotation,
    Entailment,
    EntailmentSelection,
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Report(Report),
    Refused(Refusal),
    Deferred(Refusal),
    Other(String),
}

#[derive(Debug, PartialEq, Eq, Clone)]
struct Report {
    conforms: bool,
    triples: String,
}

impl Report {
    fn capture(report: &ValidationReport) -> Self {
        Self {
            conforms: report.conforms,
            triples: report.to_ntriples().unwrap(),
        }
    }
}

fn options(profile: ShaclProfile) -> ValidationOptions {
    ValidationOptions::default().with_profile(profile)
}

fn compile(profile: ShaclProfile, body: &str) -> Result<PreparedShapes, CompleteValidationError> {
    parse_shapes_with_options(
        &format!("{PREFIXES}{body}"),
        None,
        None,
        None,
        &ShapesImports::new(),
        &options(profile),
    )
    .map(|shapes| PreparedShapes::new(Arc::new(shapes)))
}

fn fingerprint(error: &ShapesError, requested: ShaclProfile) -> Outcome {
    use PreparationRefusal::{
        IncompatibleConstraintParameterAnnotations, IncompatibleEntailmentSelection,
        IncompatibleNativeRole, MissingContextualExecution, UnsupportedEntailment,
    };
    let refuses = match error {
        ShapesError::Preparation(IncompatibleNativeRole { profile, term, .. })
            if *profile == requested && *term == purrdf_shapes::model::sh::VALUES =>
        {
            Refusal::NativeRole
        }
        ShapesError::Preparation(MissingContextualExecution { profile, term, .. })
            if *profile == requested && *term == purrdf_shapes::model::sh::DEFAULT_VALUE =>
        {
            Refusal::MissingContext
        }
        ShapesError::Preparation(IncompatibleConstraintParameterAnnotations {
            profile, ..
        }) if *profile == requested => Refusal::Annotation,
        ShapesError::Preparation(UnsupportedEntailment {
            profile, regime, ..
        }) if *profile == requested
            && matches!(regime.as_ref(), Term::NamedNode(iri) if iri.as_str() == "http://example.org/Set") =>
        {
            Refusal::Entailment
        }
        ShapesError::Preparation(IncompatibleEntailmentSelection {
            subject,
            regime,
            profile,
        }) if *profile == requested
            && matches!(subject.as_ref(), Term::NamedNode(iri) if iri.as_str() == "http://example.org/G")
            && matches!(regime.as_ref(), Term::NamedNode(iri) if iri.as_str() == purrdf_shapes::model::sh::RULES) =>
        {
            Refusal::EntailmentSelection
        }
        _ => return Outcome::Other(error.to_string()),
    };
    Outcome::Refused(refuses)
}

fn product_refusal(error: &ShapesProductError, requested: ShaclProfile) -> Outcome {
    match error.preparation_refusal() {
        Some(refusal) if error.dimension() == ProductDimension::Profile => {
            fingerprint(&ShapesError::Preparation(refusal.clone()), requested)
        }
        _ => Outcome::Other(error.to_string()),
    }
}

fn report(prepared: &PreparedShapes, data: &Arc<RdfDataset>) -> Report {
    let report = prepared
        .bind_shared_dataset(Arc::clone(data))
        .unwrap()
        .validate()
        .unwrap();
    Report::capture(&report)
}

fn memo(prepared: &PreparedShapes) -> Vec<u8> {
    prepared
        .to_product(
            &ShapesProfile::CORE,
            &mut CanonicalizationControl::new(CANON_CORPUS_POLICY, None),
        )
        .unwrap()
}

struct Case {
    label: &'static str,
    shapes: &'static str,
    data: &'static str,
    rec: bool,
    legacy: bool,
    to_rec: Option<Refusal>,
    to_legacy: Option<Refusal>,
}

const CASES: &[Case] = &[
    Case {
        label: "2017 ignores a later native computed-value role",
        shapes: "ex:S sh:targetNode ex:n; sh:property ex:P .
                 ex:P sh:path ex:p; sh:values ex:missing; sh:minCount 1 .",
        data: "",
        rec: false,
        legacy: true,
        to_rec: Some(Refusal::NativeRole),
        to_legacy: Some(Refusal::NativeRole),
    },
    Case {
        label: "data-side explicit target follows the execution request",
        shapes: "ex:S a sh:NodeShape; sh:nodeKind sh:Literal .",
        data: "ex:n sh:shape ex:S .",
        rec: true,
        legacy: false,
        to_rec: None,
        to_legacy: None,
    },
    Case {
        label: "2017 treats defaultValue as metadata",
        shapes: "ex:S sh:targetNode ex:n; sh:property ex:P .
                 ex:P sh:path ex:p; sh:defaultValue ex:missing; sh:minCount 1 .",
        data: "",
        rec: false,
        legacy: true,
        to_rec: None,
        to_legacy: Some(Refusal::MissingContext),
    },
    Case {
        label: "2017 ignores the asserted parameter's reifier override",
        shapes: "ex:S sh:targetNode ex:n; sh:hasValue ex:required {| sh:deactivated true |} .",
        data: "",
        rec: false,
        legacy: true,
        to_rec: Some(Refusal::Annotation),
        to_legacy: Some(Refusal::Annotation),
    },
    Case {
        label: "a false override changes no effective annotation",
        shapes: "ex:S sh:targetNode ex:n; sh:hasValue ex:required {| sh:deactivated false |} .",
        data: "",
        rec: false,
        legacy: false,
        to_rec: None,
        to_legacy: None,
    },
];

const NAMED_SET: &str = "
    ex:G sh:entailment ex:Set .
    ex:S sh:targetNode ex:n; sh:rule ex:R; sh:property [ sh:path ex:p; sh:minCount 1 ] .
    ex:Set a sh:RuleSet; sh:hasRule ex:R .
    ex:R a sh:TripleRule; sh:subject ex:n; sh:predicate ex:p; sh:object ex:yes .
";

fn retarget(
    original: PreparedShapes,
    bytes: &[u8],
    requested: ShaclProfile,
    data: &Arc<RdfDataset>,
) -> [(&'static str, Outcome); 2] {
    let requested_options = options(requested);
    let bound = original
        .with_validation_options(requested_options.clone())
        .bind_shared_dataset(Arc::clone(data));
    let raw = match bound {
        Ok(bound) => Outcome::Report(Report::capture(&bound.validate().unwrap())),
        Err(error) => fingerprint(&error, requested),
    };
    let admitted = ShapesProduct::open(bytes).unwrap().admit_with_options(
        &ShapesProfile::CORE,
        &HostBindings::empty(),
        &requested_options,
    );
    let product = match admitted {
        Ok(prepared) => match prepared.bind_shared_dataset(Arc::clone(data)) {
            Ok(bound) => Outcome::Report(Report::capture(&bound.validate().unwrap())),
            Err(error) => match fingerprint(&error, requested) {
                Outcome::Refused(kind) => Outcome::Deferred(kind),
                other => other,
            },
        },
        Err(CompleteValidationError::Shapes(error)) => fingerprint(&error, requested),
        Err(CompleteValidationError::Preparation(error)) => product_refusal(&error, requested),
        Err(other) => Outcome::Other(other.to_string()),
    };
    [("raw bind", raw), ("product admit", product)]
}

#[test]
fn explicit_rec_and_legacy_retargeting_does_not_run_a_stale_model() {
    let mut failures = Vec::new();
    let host = HostBindings::empty();
    for case in CASES {
        let data = parse_turtle_to_dataset(&format!("{PREFIXES}{}", case.data), None).unwrap();
        for (authored, source_answer, requested, target_answer, refuse) in [
            (REC, case.rec, LEGACY, case.legacy, case.to_legacy),
            (LEGACY, case.legacy, REC, case.rec, case.to_rec),
        ] {
            let original = compile(authored, case.shapes).unwrap();
            let source = report(&original, &data);
            let fresh = report(&compile(requested, case.shapes).unwrap(), &data);
            assert_eq!(source.conforms, source_answer, "{}", case.label);
            assert_eq!(fresh.conforms, target_answer, "{}", case.label);
            let bytes = memo(&original);
            let open = || ShapesProduct::open(&bytes).unwrap();
            let same_law = open()
                .admit_with_options(&ShapesProfile::CORE, &host, &options(authored))
                .unwrap();
            assert_eq!(report(&same_law, &data), source, "{}", case.label);
            if authored == LEGACY {
                let warm = open().admit(&ShapesProfile::CORE, &host).unwrap();
                assert_eq!(report(&warm, &data), source, "{}", case.label);
            }
            let rebuilt = open()
                .rebuild_with_options(&ShapesProfile::CORE, &host, &options(requested))
                .unwrap();
            assert_eq!(report(&rebuilt, &data), fresh, "{}", case.label);
            let wanted = refuse.map_or(Outcome::Report(fresh), Outcome::Refused);
            if requested == LEGACY {
                let actual = match open().admit(&ShapesProfile::CORE, &host) {
                    Ok(prepared) => match prepared.bind_shared_dataset(Arc::clone(&data)) {
                        Ok(bound) => Outcome::Report(Report::capture(&bound.validate().unwrap())),
                        Err(error) => match fingerprint(&error, LEGACY) {
                            Outcome::Refused(kind) => Outcome::Deferred(kind),
                            other => other,
                        },
                    },
                    Err(error) => product_refusal(&error, LEGACY),
                };
                if actual != wanted {
                    failures.push(format!(
                        "{label}, {authored} to {requested}, default product admit: expected {wanted:?}, got {actual:?}",
                        label = case.label,
                    ));
                }
            }
            for (route, actual) in retarget(original, &bytes, requested, &data) {
                if actual != wanted {
                    failures.push(format!(
                        "{label}, {authored} to {requested}, {route}: expected {wanted:?}, got {actual:?}",
                        label = case.label,
                    ));
                }
            }
        }
    }

    // This input has no REC-authored model to restore. REC must refuse the
    // declared regime at source, not manufacture an inverse retarget.
    let Err(CompleteValidationError::Shapes(fresh_rec)) = compile(REC, NAMED_SET) else {
        panic!("REC cannot author the named-set declaration");
    };
    assert_eq!(
        fingerprint(&fresh_rec, REC),
        Outcome::Refused(Refusal::Entailment)
    );
    let data = parse_turtle_to_dataset("", None).unwrap();
    let original = compile(LEGACY, NAMED_SET).unwrap();
    let fresh = report(&original, &data);
    assert!(fresh.conforms);
    let bytes = memo(&original);
    let open = || ShapesProduct::open(&bytes).unwrap();
    for restored in [
        open().admit(&ShapesProfile::CORE, &host).unwrap(),
        open()
            .admit_with_options(&ShapesProfile::CORE, &host, &options(LEGACY))
            .unwrap(),
        open()
            .rebuild_with_options(&ShapesProfile::CORE, &host, &options(LEGACY))
            .unwrap(),
    ] {
        assert_eq!(report(&restored, &data), fresh);
    }
    let Err(CompleteValidationError::Shapes(rebuilt_rec)) =
        open().rebuild_with_options(&ShapesProfile::CORE, &host, &options(REC))
    else {
        panic!("rebuilding under REC cannot make the named regime legal");
    };
    assert_eq!(
        fingerprint(&rebuilt_rec, REC),
        Outcome::Refused(Refusal::Entailment)
    );
    for (route, actual) in retarget(original, &bytes, REC, &data) {
        if actual != Outcome::Refused(Refusal::Entailment) {
            failures.push(format!(
                "named rule set, Legacy to REC, {route}: {actual:?}"
            ));
        }
    }

    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn retained_admission_refuses_entailment_then_contextual_then_annotations() {
    const ANNOTATED: &str = "ex:S sh:targetNode ex:n; sh:property ex:P;
        sh:rule ex:Inside, ex:Outside;
        sh:hasValue ex:required {| sh:deactivated true |} .
        ex:P sh:path ex:p; sh:minCount 1 .
        ex:Inside a sh:TripleRule; sh:subject ex:n; sh:predicate ex:q; sh:object ex:yes .
        ex:Outside a sh:TripleRule; sh:subject ex:n; sh:predicate ex:r; sh:object ex:yes .";
    const CONTEXTUAL: &str = "ex:P sh:defaultValue ex:missing .";
    const ALIAS: &str = "ex:G sh:entailment sh:Rules .
        sh:Rules a sh:RuleSet; sh:hasRule ex:Inside .";
    const ED: ShaclProfile = ShaclProfile::ED_20261016;

    let data = parse_turtle_to_dataset("", None).unwrap();
    let rec = compile(REC, ANNOTATED).unwrap();
    for (contextual, entailment, expected) in [
        (CONTEXTUAL, ALIAS, Refusal::EntailmentSelection),
        (CONTEXTUAL, "", Refusal::MissingContext),
        ("", "", Refusal::Annotation),
    ] {
        let source = format!("{ANNOTATED}\n{contextual}\n{entailment}");
        let ed = compile(ED, &source).expect("the authored source is valid under the draft");
        // REC cannot author this entailment declaration. Carry the draft's
        // named selection and full RDF with the REC-compiled shape body so that
        // both omitted execution roles remain observable in the same replay.
        let mut carried = ed.shapes().as_ref().clone();
        carried.owner = Arc::clone(&rec.shapes().owner);
        carried.node_shapes = rec.shapes().node_shapes.clone();
        let retained = PreparedShapes::new(Arc::new(carried));
        let bytes = memo(&retained);
        for (route, result) in retarget(retained, &bytes, LEGACY, &data) {
            assert_eq!(result, Outcome::Refused(expected), "{route}");
        }
        let host = HostBindings::empty();
        let error = ShapesProduct::open(&bytes)
            .unwrap()
            .admit(&ShapesProfile::CORE, &host)
            .expect_err("default Legacy admission also refuses before exposing a model");
        assert_eq!(product_refusal(&error, LEGACY), Outcome::Refused(expected));
    }
}

#[test]
fn standalone_rules_keep_explicit_selection_despite_a_validation_entailment_alias() {
    use purrdf_shapes::rules::{RuleOptions, RuleSource, run_rules_with_options};
    use purrdf_shapes::term::NamedNode;

    let authored = compile(
        ShaclProfile::ED_20261016,
        "ex:G sh:entailment sh:Rules .
         sh:Rules a sh:RuleSet; sh:hasRule ex:Inside .
         ex:S sh:targetNode ex:n; sh:rule ex:Inside, ex:Outside .
         ex:Inside a sh:TripleRule; sh:subject ex:n; sh:predicate ex:p; sh:object ex:yes .
         ex:Outside a sh:TripleRule; sh:subject ex:n; sh:predicate ex:q; sh:object ex:yes .",
    )
    .unwrap();
    let mut shapes = authored.shapes().as_ref().clone();
    shapes.set_validation_options(options(LEGACY));
    let data = parse_turtle_to_dataset("", None).unwrap();
    let inference = run_rules_with_options(
        RuleSource::Shapes(&shapes),
        &data,
        &RuleOptions::default().with_rule_sets([NamedNode::from(crate::model::sh::RULES)]),
    )
    .unwrap();
    let [triple] = inference.inferred() else {
        panic!("the explicit rule set must produce exactly its one triple");
    };
    assert_eq!(
        triple[1],
        NamedNode::from("http://example.org/p").into_term()
    );
}

#[test]
fn removing_a_native_global_rule_invalidates_warmed_legacy_admission() {
    const GLOBAL: &str = "ex:G sh:entailment sh:Rules .
        ex:R a sh:TripleRule; sh:subject ex:n; sh:predicate ex:p; sh:object ex:yes .
        ex:S sh:targetNode ex:n; sh:property [ sh:path ex:p; sh:minCount 1 ] .";
    let data = parse_turtle_to_dataset("", None).unwrap();
    let legacy = compile(LEGACY, GLOBAL).unwrap();
    assert!(report(&legacy, &data).conforms);

    let mut shapes = legacy.shapes().as_ref().clone();
    shapes.rules.global_rules.clear();
    let error = PreparedShapes::new(Arc::new(shapes))
        .bind_shared_dataset(data)
        .expect_err("a warmed admission cannot hide an omitted authored TripleRule");
    assert!(
        matches!(
            error,
            ShapesError::Preparation(PreparationRefusal::MissingContextualExecution {
                profile: LEGACY,
                term: crate::model::sh::TRIPLE_RULE,
                ref node,
            }) if matches!(node.as_ref(), Term::NamedNode(iri) if iri.as_str() == "http://example.org/R")
        ),
        "{error}"
    );
}
