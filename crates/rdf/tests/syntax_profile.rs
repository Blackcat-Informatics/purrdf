// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
//! Source admission and profile-specific attestation boundaries.

use purrdf_core::{CANON_CORPUS_POLICY, CanonicalizationControl, StopSignal};
use purrdf_rdf::{
    AttestationAlgorithm, AttestationError, CanonError, CanonicalAttestation, DocumentHash,
    NativeParseError, NativeRdfFormat, ParseOptions, RdfProduction, Rdfc10Refusal, SyntaxProfile,
    SyntaxRefusal, canonical_rdfc10, parse_dataset, parse_dataset_controlled_with_syntax,
    parse_dataset_from_reader_with_syntax, parse_dataset_with,
    rdfc12::{CanonHash, CanonPresentation, try_canonicalize_with},
};
use std::error::Error;

const PLAIN: &str = r#"<urn:s> <urn:p> "VERSION @direction <<"@en ."#;
const STRICT: ParseOptions<'static> = ParseOptions {
    syntax: SyntaxProfile::Rdf11,
    track_source_spans: true,
    yaml_ld: None,
    yaml_ld_context: None,
};

fn check(media: &str, document: &str, marker: &str, production: RdfProduction, neighbor: &str) {
    let (before, _) = document.split_once(marker).unwrap();
    let expected = SyntaxRefusal {
        production,
        line: before.split('\n').count() as u64,
        column: u32::try_from(before.rsplit('\n').next().unwrap().chars().count()).unwrap() + 1,
    };
    check_at(media, document, expected, neighbor);
}

fn check_at(media: &str, document: &str, expected: SyntaxRefusal, neighbor: &str) {
    let bytes = document.as_bytes();
    parse_dataset(bytes, media, None).unwrap_or_else(|e| panic!("{media} {document}: {e}"));
    for error in [
        parse_dataset_with(bytes, media, None, &STRICT).unwrap_err(),
        parse_dataset_from_reader_with_syntax(bytes, media, None, STRICT.syntax).unwrap_err(),
    ] {
        assert_eq!(
            error
                .source()
                .and_then(|e| e.downcast_ref::<SyntaxRefusal>()),
            Some(&expected),
            "{media} {document}: {error:?}"
        );
    }
    parse_dataset_with(neighbor.as_bytes(), media, None, &STRICT).unwrap();
}

#[test]
fn strict_text_rejects_before_directives_and_sugar_disappear() {
    use RdfProduction::{
        Annotation, BaseDirection, ReifiedTriple, Reifier, TripleTerm, VersionDirective,
    };
    for media in [
        "application/n-triples",
        "application/n-quads",
        "text/turtle",
        "application/trig",
    ] {
        check(
            media,
            &format!("# preface\r\n  VERSION \"1.2\" # version\n{PLAIN}"),
            "VERSION",
            VersionDirective,
            PLAIN,
        );
        check(
            media,
            "<urn:s> <urn:p> \"é\"@en--rtl .",
            "@en",
            BaseDirection,
            PLAIN,
        );
        check(
            media,
            "<urn:s> <urn:p> <<( <urn:a> <urn:b> <urn:c> )>> .",
            "<<",
            TripleTerm,
            PLAIN,
        );
    }
    for media in ["application/n-triples", "application/n-quads"] {
        for literal in ["'short'", "'''long'''", "\"\"\"long\"\"\""] {
            check(
                media,
                &format!("<urn:s> <urn:p> {literal} ."),
                literal,
                RdfProduction::LineLiteral,
                r#"<urn:s> <urn:p> "escaped \"quote\"" ."#,
            );
        }
        for invalid in [
            "VERSION 1.2",
            "VERSION '1.2'",
            "VERSION \"1.2\" .",
            "Version \"1.2\"",
        ] {
            assert!(
                parse_dataset(invalid.as_bytes(), media, None).is_err(),
                "{media} {invalid}"
            );
        }
    }
    for (doc, mark, production) in [
        ("@version \"1.2\" .", "@version", VersionDirective),
        (
            "<urn:s> <urn:p> << <urn:a> <urn:b> <urn:c> >> .",
            "<<",
            ReifiedTriple,
        ),
        ("<urn:s> <urn:p> <urn:o> ~ <urn:r> .", "~", Reifier),
        (
            "<urn:s> <urn:p> <urn:o> {| <urn:q> <urn:a> |} .",
            "{|",
            Annotation,
        ),
    ] {
        check("text/turtle", doc, mark, production, PLAIN);
        let refusal = parse_dataset_controlled_with_syntax(
            doc.as_bytes(),
            NativeRdfFormat::Turtle,
            None,
            STRICT.syntax,
            purrdf_lex::allocation::Resident,
            purrdf_lex::control::Unmetered,
        )
        .unwrap_err();
        assert!(
            matches!(refusal.cause(), purrdf_lex::control::ControlledError::Native(
            NativeParseError::Syntax(reason)) if reason.production == production)
        );
    }
}

#[test]
fn yaml_refusals_locate_the_key_occurrence_across_line_endings() {
    // The anchor is ordinary data in a JSON literal. Only the later
    // occurrence acts as a direction on an RDF literal.
    let plain = r#""@context": {j: {"@id": "urn:j", "@type": "@json"}}
"@id": "urn:s"
j:
  &dir "@direction": "opaque"
"urn:p":
  "@value": "x"
  "@language": "en""#;
    for newline in ["\n", "\r\n", "\r"] {
        let neighbor = plain.replace('\n', newline);
        for key in [r#""@direction""#, "*dir"] {
            check_at(
                "application/ld+yaml",
                &format!("{neighbor}{newline}  {key} : rtl"),
                SyntaxRefusal {
                    production: RdfProduction::BaseDirection,
                    line: 8,
                    column: 3,
                },
                &neighbor,
            );
        }
    }
}

#[test]
fn strict_document_grammars_inspect_semantic_members_and_resolved_xml_attributes() {
    use RdfProduction::{BaseDirection, TripleTerm, VersionDirective};
    let plain = r#"{"@id":"urn:s","urn:p":{"@value":"@direction","@language":"en"}}"#;
    for media in ["application/ld+json", "application/ld+yaml"] {
        check(
            media,
            r#"{"@id":"urn:s","urn:p":{"@value":"x","@language":"en","@direction":"rtl"}}"#,
            "\"@direction\"",
            BaseDirection,
            plain,
        );
        check(
            media,
            r#"{"@id":"urn:s","urn:p":{"@triple":{"@subject":{"@id":"urn:a"},"@predicate":"urn:b","@object":{"@id":"urn:c"}}}}"#,
            "\"@triple\"",
            TripleTerm,
            plain,
        );
    }
    let xml = |attr: &str| {
        format!(
            r#"<r:RDF xmlns:r="{}" xmlns:i="{}" {attr}><r:Description r:about="urn:s"/></r:RDF>"#,
            purrdf_core::vocab::rdf::NS,
            purrdf_core::vocab::its::NS
        )
    };
    check(
        "application/rdf+xml",
        &xml("r:version=\"1.2\""),
        "r:version",
        VersionDirective,
        &xml(""),
    );
    check(
        "application/rdf+xml",
        &xml("i:dir=\"ltr\""),
        "i:dir",
        BaseDirection,
        &xml(""),
    );
    // Only a property can make its children opaque XML literal content.
    let document = |wrapper: &str, node: &str, property: &str| {
        format!(
            r#"<r:RDF xmlns:r="{}" xmlns:i="{}" xmlns:e="urn:example:" {wrapper}>
<r:Description r:about="urn:s" {node}>{property}</r:Description></r:RDF>"#,
            purrdf_core::vocab::rdf::NS,
            purrdf_core::vocab::its::NS
        )
    };
    let literal = r#"r:parseType="Literal""#;
    let opaque = document(
        "",
        "",
        r#"<e:p r:parseType="Resource"><e:q r:parseType="Literal">
<e:v xmlns:e="urn:opaque:" i:dir="ltr">x</e:v></e:q></e:p>"#,
    );
    let outcome =
        parse_dataset_with(opaque.as_bytes(), "application/rdf+xml", None, &STRICT).unwrap();
    assert_eq!(outcome.dataset.quad_count(), 2);
    assert_eq!(
        outcome
            .document_prefixes
            .iter()
            .find(|(prefix, _)| prefix == "e")
            .map(|(_, uri)| uri.as_str()),
        Some("urn:example:")
    );
    for (wrapper, node) in [(literal, ""), ("", literal)] {
        check(
            "application/rdf+xml",
            &document(wrapper, node, r#"<e:p xml:lang="en" i:dir="ltr">x</e:p>"#),
            "i:dir",
            BaseDirection,
            &document("", "", r#"<e:p xml:lang="en">x</e:p>"#),
        );
    }
    for (media, doc) in [
        (
            "application/trix",
            r#"<TriX xmlns="http://www.w3.org/2004/03/trix/trix-1/"><graph><triple><uri>urn:s</uri><uri>urn:p</uri><plainLiteral>VERSION</plainLiteral></triple></graph></TriX>"#,
        ),
        (
            "application/x-hextuples",
            r#"["urn:s","urn:p","urn:o","globalId","",""]"#,
        ),
    ] {
        assert_eq!(
            parse_dataset_with(doc.as_bytes(), media, None, &STRICT)
                .unwrap()
                .dataset
                .quad_count(),
            1
        );
    }
}

#[test]
fn a_shadowed_import_still_records_the_restricted_context_production() {
    use purrdf_rdf::{
        CompiledJsonLdContext, JsonLdContextRegistry,
        native_codecs::jsonld::parse_jsonld_with_context_and_syntax,
    };
    let registry = JsonLdContextRegistry::new([(
        "https://example.org/c",
        br#"{"@context":{"p":{"@id":"urn:p","@context":[{"@direction":"rtl"}]}}}"#.as_slice(),
    )])
    .unwrap();
    let context = CompiledJsonLdContext::compile_json_with_registry(
        br#"{"@import":"https://example.org/c","p":"urn:p"}"#,
        None,
        &registry,
    )
    .unwrap();
    let bytes = br#"{"@id":"urn:s","p":"ordinary"}"#;
    parse_jsonld_with_context_and_syntax(bytes, &context, SyntaxProfile::Rdf12).unwrap();
    let error =
        parse_jsonld_with_context_and_syntax(bytes, &context, SyntaxProfile::Rdf11).unwrap_err();
    assert_eq!(
        error
            .source()
            .and_then(|e| e.downcast_ref::<SyntaxRefusal>())
            .unwrap()
            .production,
        RdfProduction::BaseDirection
    );
}

#[test]
fn verification_dispatches_by_recorded_algorithm_and_refuses_unknown_versions() {
    let mut control = CanonicalizationControl::new(CANON_CORPUS_POLICY, None);
    let input = include_bytes!("fixtures/rdfc/test003-in.nq");
    let dataset = parse_dataset_with(input, "application/n-quads", None, &STRICT)
        .unwrap()
        .dataset;
    let strict = AttestationAlgorithm::Rdfc10 {
        hash: CanonHash::Sha256,
        digest: DocumentHash::Sha256,
    };
    let record = CanonicalAttestation::issue(&dataset, strict, &mut control).unwrap();
    assert_eq!(
        record.digest.to_hex(),
        "30184874c972fe137cd54a93b2bfd5d44ce1d4f3cc3783213928ec68a3004bc3"
    );
    let other = parse_dataset(PLAIN.as_bytes(), "text/turtle", None).unwrap();
    for algorithm in [
        strict,
        AttestationAlgorithm::NestedRefinement,
        AttestationAlgorithm::Rdfc12 {
            hash: CanonHash::Sha384,
            presentation: CanonPresentation::Overlay,
            digest: DocumentHash::Blake3,
        },
    ] {
        let mut record = CanonicalAttestation::issue(&dataset, algorithm, &mut control).unwrap();
        assert!(record.verify(&dataset, &mut control).unwrap());
        assert!(!record.verify(&other, &mut control).unwrap());
        record.algorithm_version += 1;
        assert!(matches!(
            record.verify(&dataset, &mut control),
            Err(AttestationError::Version { .. })
        ));
    }
}

#[derive(Debug)]
struct Stopped;
impl StopSignal for Stopped {
    fn stopped(&self) -> bool {
        true
    }
}

#[test]
fn strict_canonicalization_preserves_standard_escapes_and_its_own_domain() {
    let mut control = CanonicalizationControl::new(CANON_CORPUS_POLICY, None);
    let hash = CanonHash::Sha256;
    let data = parse_dataset(
        "_:s <urn:p> \"\u{fffe}\u{ffff}\" .\n_:t <urn:p> \"a\" .".as_bytes(),
        "text/turtle",
        None,
    )
    .unwrap();
    let strict = canonical_rdfc10(&data, hash, &mut control).unwrap();
    assert_eq!(
        strict.nquads(),
        "_:c14n0 <urn:p> \"a\" .\n_:c14n1 <urn:p> \"\\uFFFE\\uFFFF\" .\n"
    );
    let extended = try_canonicalize_with(&data, hash, &mut control).unwrap();
    assert_eq!(
        extended.nquads(),
        "_:c14n0 <urn:p> \"\u{fffe}\u{ffff}\" .\n_:c14n1 <urn:p> \"a\" .\n"
    );
    // A version 1 pack retains the overlay spelling even for RDF 1.1 data.
    let mut pack = purrdf_core::ir::pack::PackBuilder::build_bytes(&data, &mut control).unwrap();
    pack[8..12].copy_from_slice(&1_u32.to_le_bytes());
    let overlay = purrdf_hash::sha2::Sha256::digest(extended.nquads().as_bytes());
    pack[32..64].copy_from_slice(&overlay);
    let verified = purrdf_core::verify_pack(&pack, &mut control).unwrap();
    assert_eq!(verified.as_bytes(), &overlay);
    let standard = purrdf_hash::sha2::Sha256::digest(strict.nquads().as_bytes());
    pack[32..64].copy_from_slice(&standard);
    assert!(matches!(
        purrdf_core::verify_pack(&pack, &mut control),
        Err(purrdf_core::ir::pack::PackError::RdfcDigestMismatch { expected, computed })
            if expected == standard && computed == overlay
    ));
    let mut stopped = CanonicalizationControl::new(CANON_CORPUS_POLICY, Some(&Stopped));
    assert!(matches!(
        canonical_rdfc10(&data, hash, &mut stopped),
        Err(AttestationError::Canon(CanonError::Stopped))
    ));
    for (doc, expected) in [
        ("<urn:s> <urn:p> \"x\"@en--ltr .", Rdfc10Refusal::Direction),
        (
            "<urn:s> <urn:p> <<( <urn:a> <urn:b> <urn:c> )>> .",
            Rdfc10Refusal::TripleTerm,
        ),
        (
            "<urn:s> <urn:p> <urn:o> ~ <urn:r> .",
            Rdfc10Refusal::Reifier,
        ),
        ("<urn:g> {}", Rdfc10Refusal::EmptyGraph),
    ] {
        let data = parse_dataset(doc.as_bytes(), "application/trig", None).unwrap();
        assert!(
            matches!(canonical_rdfc10(&data, hash, &mut control), Err(AttestationError::Domain(reason)) if reason == expected),
            "{doc}"
        );
    }
}
