// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Production-surface tests for the bidirectional native OKF codec.

use purrdf_rdf::{
    BlankScope, DatasetSink, OkfBundle, OkfConfig, OkfWriter, RdfDataset, RdfDatasetBuilder,
    RdfLiteral, assert_ledger_complete, assert_ledger_sound, datasets_isomorphic, lift_okf_bundle,
    write_okf_bundle,
};

fn config() -> OkfConfig {
    OkfConfig::new(
        "https://example.org/okf#",
        "https://example.org/doc/",
        ["type", "title", "resource", "tags", "active", "producer"],
    )
    .expect("valid caller profile")
}

fn lift(bundle: &OkfBundle, config: &OkfConfig) -> std::sync::Arc<RdfDataset> {
    let mut sink = DatasetSink::new();
    let outcome = lift_okf_bundle(bundle, config, &mut sink).expect("lift bundle");
    assert!(outcome.losses.is_empty());
    sink.into_dataset().expect("finished sink")
}

#[test]
fn failures_retain_native_causes_document_identity_and_limits() {
    let config = config();
    let invalid = OkfConfig::new("relative#", "https://example.org/doc/", ["type"]).unwrap_err();
    let original = std::error::Error::source(&invalid)
        .unwrap()
        .downcast_ref::<purrdf_iri::IriError>()
        .unwrap();
    let fields = purrdf_testkit::error_capture::Capture::read(&invalid);
    assert_eq!(fields.child("cause").code, original.diagnostic_code());
    assert!(matches!(
        fields.field("value"),
        purrdf_hash::error::ErrorValue::Iri("relative#")
    ));
    let missing = OkfBundle::from_documents([("missing.md", "---\ntitle: Events\n---\n")]).unwrap();
    let invalid = lift_okf_bundle(&missing, &config, &mut DatasetSink::new()).unwrap_err();
    let fields = purrdf_testkit::error_capture::Capture::read(&invalid);
    assert_eq!(fields.code, "okf-missing-field");
    assert!(matches!(
        fields.field("key"),
        purrdf_hash::error::ErrorValue::Text("type")
    ));
    for (markdown, code) in [
        ("No header", "okf-missing-frontmatter"),
        (
            "---\ntype: Schema\nunknown: value\n---\n",
            "okf-unknown-key",
        ),
        (
            "---\ntype: Schema\n---\n[link](other.md#here)",
            "okf-dangling-link",
        ),
    ] {
        let invalid = OkfBundle::from_documents([("missing.md", markdown)]).unwrap();
        let error = lift_okf_bundle(&invalid, &config, &mut DatasetSink::new()).unwrap_err();
        let fields = purrdf_testkit::error_capture::Capture::read(&error);
        assert_eq!(fields.code, code);
        assert!(matches!(
            fields.field("path"),
            purrdf_hash::error::ErrorValue::Text("missing.md")
        ));
        if code == "okf-dangling-link" {
            assert!(matches!(
                fields.field("target"),
                purrdf_hash::error::ErrorValue::Text("other.md#here")
            ));
            assert!(matches!(
                fields.field("resolved"),
                purrdf_hash::error::ErrorValue::Text("other.md")
            ));
        }
    }
    let mut paths = OkfBundle::default();
    let limit = purrdf_rdf::native_codecs::okf::MAX_OKF_PATH_BYTES;
    paths
        .insert(format!("{}.md", "a".repeat(limit - 3)), "")
        .unwrap();
    let error = paths
        .insert(format!("{}.md", "a".repeat(limit - 2)), "")
        .unwrap_err();
    let fields = purrdf_testkit::error_capture::Capture::read(&error);
    assert!(
        matches!(fields.field("actual"),purrdf_hash::error::ErrorValue::ByteCount(n) if n==limit as u128+1)
    );
    assert!(
        matches!(fields.field("maximum"),purrdf_hash::error::ErrorValue::ByteCount(n) if n==limit as u128)
    );
    let duplicates =
        OkfBundle::from_documents([("bad.md", "---\ntype: Schema\ntype: Table\n---\n")]).unwrap();
    let invalid = lift_okf_bundle(&duplicates, &config, &mut DatasetSink::new()).unwrap_err();
    let fields = purrdf_testkit::error_capture::Capture::read(&invalid);
    assert_eq!(
        fields.child("cause").child("kind").code,
        "yaml-duplicate-key"
    );
    assert!(matches!(
        fields.field("path"),
        purrdf_hash::error::ErrorValue::Text("bad.md")
    ));
}
#[test]
fn public_visitor_and_sink_surfaces_are_bidirectional_and_stable() {
    let config = config();
    let bundle=OkfBundle::from_documents([
        (
            "schema.md",
            "---\ntype: Schema\ntitle: Events\n---\nColumns.\n",
        ),
        (
            "table.md",
            "---\ntype: Table\nresource: https://example.org/data/events\ntags: [stable, analytics]\nactive: true\nproducer:\n  name: fixture\n---\nSee [schema](schema.md).\n",
        ),
    ])
    .expect("valid OKF bundle");
    let dataset = lift(&bundle, &config);

    let convenience = write_okf_bundle(&dataset, &config).expect("write bundle");
    let mut visitor = OkfWriter::new(&config);
    dataset.emit(&mut visitor);
    let direct = visitor.finish().expect("finish visitor");
    assert_eq!(direct, convenience);
    assert!(direct.losses.is_empty());

    let reparsed = lift(&direct.bundle, &config);
    assert!(
        datasets_isomorphic(
            &dataset,
            &reparsed,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None)
        )
        .unwrap()
    );
    let stable = write_okf_bundle(&reparsed, &config).expect("rewrite bundle");
    assert_eq!(direct.bundle, stable.bundle);
}

#[test]
fn public_writer_reports_the_closed_loss_profile() {
    let config = config();
    let mut builder = RdfDatasetBuilder::new();
    let subject = builder
        .intern_iri("https://example.org/doc/concept.md")
        .unwrap();
    let path_predicate = builder.intern_iri(config.path_predicate()).unwrap();
    let body_predicate = builder.intern_iri(config.body_predicate()).unwrap();
    let type_predicate = builder
        .intern_iri(config.predicate_iri("type").expect("type IRI"))
        .unwrap();
    let path = builder
        .intern_literal(RdfLiteral::simple("concept.md"))
        .unwrap();
    let body = builder
        .intern_literal(RdfLiteral::simple("Body.\n"))
        .unwrap();
    let kind = builder
        .intern_literal(RdfLiteral::simple("Concept"))
        .unwrap();
    builder
        .push_quad(subject, path_predicate, path, None)
        .unwrap();
    builder
        .push_quad(subject, body_predicate, body, None)
        .unwrap();
    builder
        .push_quad(subject, type_predicate, kind, None)
        .unwrap();

    let owl = builder
        .intern_iri("http://www.w3.org/2002/07/owl#equivalentClass")
        .unwrap();
    let other = builder.intern_iri("https://example.org/Other").unwrap();
    let graph = builder.intern_iri("https://example.org/graph").unwrap();
    builder.push_quad(subject, owl, other, None).unwrap();
    builder.push_quad(subject, owl, other, Some(graph)).unwrap();
    let triple = builder.intern_triple(subject, owl, other).unwrap();
    let reifier = builder
        .intern_blank("unrelated", BlankScope::DEFAULT)
        .unwrap();
    builder.push_reifier(reifier, triple).unwrap();
    let note_predicate = builder.intern_iri("https://example.org/note").unwrap();
    let note = builder
        .intern_literal(RdfLiteral::simple("metadata"))
        .unwrap();
    builder
        .push_annotation(reifier, note_predicate, note)
        .unwrap();

    let dataset = builder.freeze().expect("valid RDF dataset");
    let outcome = write_okf_bundle(&dataset, &config).expect("lossy projection");
    assert_ledger_complete(
        &outcome.losses,
        &[
            "named-graph-dropped",
            "okf-annotation-dropped",
            "okf-non-profile-quad-dropped",
            "okf-reifier-dropped",
        ],
    );
    assert_ledger_sound(&outcome.losses, "rdf-1.2-dataset", "okf");
}
