// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The structure of every refusal `skolemize` and `deskolemize` can produce
//! from caller input, read through the public inspection interface.

use purrdf_core::{BlankScope, RdfDataset, RdfDatasetBuilder, RdfLiteral, deskolemize, skolemize};
use purrdf_testkit::error_capture::Capture;
use std::sync::Arc;
use thin_rust_error::ErrorValue;

const AUTHORITY: &str = "https://example.org";
const PREFIX: &str = "https://example.org/.well-known/genid/";
const P: &str = "http://example.org/p";

fn one_quad(subject: &str, predicate: &str, object: &str) -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let s = b.intern_iri(subject).unwrap();
    let p = b.intern_iri(predicate).unwrap();
    let o = b.intern_iri(object).unwrap();
    b.push_quad(s, p, o, None).unwrap();
    b.freeze().expect("valid")
}

#[test]
fn an_unusable_authority_names_the_text_and_the_rule_it_broke() {
    let ds = one_quad("http://example.org/s", P, "http://example.org/o");
    let error = skolemize(&ds, "https://example.org#frag").expect_err("a fragment is refused");
    let seen = Capture::read(&error);
    assert_eq!(seen.code, "skolem-invalid-authority");
    assert!(matches!(
        seen.field("authority"),
        ErrorValue::Text("https://example.org#frag")
    ));
    assert!(matches!(seen.field("reason"), ErrorValue::Code(reason) if !reason.is_empty()));
    let error = deskolemize(&ds, "no-scheme").expect_err("a schemeless authority is refused");
    let seen = Capture::read(&error);
    assert_eq!(seen.code, "skolem-invalid-authority");
    assert!(matches!(
        seen.field("authority"),
        ErrorValue::Text("no-scheme")
    ));
    skolemize(&ds, AUTHORITY).expect("the neighbouring valid authority succeeds");
}

#[test]
fn a_dataset_already_under_the_genid_space_is_refused_with_that_iri() {
    let genid = format!("{PREFIX}s0-x");
    let mut b = RdfDatasetBuilder::new();
    let s = b.intern_iri(&genid).unwrap();
    let p = b.intern_iri(P).unwrap();
    let o = b.intern_blank("b", BlankScope::DEFAULT).unwrap();
    b.push_quad(s, p, o, None).unwrap();
    let ds = b.freeze().expect("valid");
    let error = skolemize(&ds, AUTHORITY).expect_err("a reserved genid IRI is refused");
    let seen = Capture::read(&error);
    assert_eq!(seen.code, "skolem-reserved-genid");
    assert!(matches!(seen.field("iri"), ErrorValue::Identifier(iri) if iri == genid));
    // The same authority over a foreign genid space is a different namespace.
    let foreign = one_quad(
        "https://other.example/.well-known/genid/s0-x",
        P,
        "http://example.org/o",
    );
    skolemize(&foreign, AUTHORITY).expect("a foreign genid space is not reserved");
}

#[test]
fn a_genid_segment_outside_the_grammar_is_refused_with_iri_and_rule() {
    let corrupt = format!("{PREFIX}s0--4A");
    let ds = one_quad(&corrupt, P, "http://example.org/o");
    let error = deskolemize(&ds, AUTHORITY).expect_err("a corrupt segment is refused");
    let seen = Capture::read(&error);
    assert_eq!(seen.code, "skolem-malformed-genid");
    assert!(matches!(seen.field("iri"), ErrorValue::Identifier(iri) if iri == corrupt));
    assert!(matches!(seen.field("reason"), ErrorValue::Code(reason) if !reason.is_empty()));
    let valid = one_quad(&format!("{PREFIX}s0-x"), P, "http://example.org/o");
    deskolemize(&valid, AUTHORITY).expect("a canonical segment decodes");
}

#[test]
fn a_genid_in_a_predicate_or_datatype_is_refused_with_that_iri() {
    let genid = format!("{PREFIX}s0-x");
    let predicate = one_quad("http://example.org/s", &genid, "http://example.org/o");
    let error = deskolemize(&predicate, AUTHORITY).expect_err("a genid predicate is refused");
    let seen = Capture::read(&error);
    assert_eq!(seen.code, "skolem-genid-in-iri-only-position");
    assert!(matches!(seen.field("iri"), ErrorValue::Identifier(iri) if iri == genid));

    let mut b = RdfDatasetBuilder::new();
    let s = b.intern_iri("http://example.org/s").unwrap();
    let p = b.intern_iri(P).unwrap();
    let lit = b
        .intern_literal(RdfLiteral::typed("5", genid.clone()))
        .unwrap();
    b.push_quad(s, p, lit, None).unwrap();
    let datatype = b.freeze().expect("valid");
    let error = deskolemize(&datatype, AUTHORITY).expect_err("a genid datatype is refused");
    let seen = Capture::read(&error);
    assert_eq!(seen.code, "skolem-genid-in-iri-only-position");
    assert!(matches!(seen.field("iri"), ErrorValue::Identifier(iri) if iri == genid));

    // A genid in the object slot is a blank node and decodes.
    let object = one_quad("http://example.org/s", P, &genid);
    deskolemize(&object, AUTHORITY).expect("a genid object decodes to a blank node");
}

#[test]
fn a_decode_that_would_merge_with_a_live_blank_names_label_and_scope() {
    let mut b = RdfDatasetBuilder::new();
    let live = b.intern_blank("x", BlankScope::DEFAULT).unwrap();
    let genid = b.intern_iri(&format!("{PREFIX}s0-x")).unwrap();
    let p = b.intern_iri(P).unwrap();
    b.push_quad(live, p, genid, None).unwrap();
    let ds = b.freeze().expect("valid");
    let error = deskolemize(&ds, AUTHORITY).expect_err("a conflating decode is refused");
    let seen = Capture::read(&error);
    assert_eq!(seen.code, "skolem-blank-collision");
    assert!(matches!(seen.field("label"), ErrorValue::Text("x")));
    assert!(matches!(
        seen.field("scope"),
        ErrorValue::Unsigned(scope) if scope == u128::from(BlankScope::DEFAULT.ordinal())
    ));

    let mut b = RdfDatasetBuilder::new();
    let other = b.intern_blank("y", BlankScope::DEFAULT).unwrap();
    let genid = b.intern_iri(&format!("{PREFIX}s0-x")).unwrap();
    let p = b.intern_iri(P).unwrap();
    b.push_quad(other, p, genid, None).unwrap();
    let ds = b.freeze().expect("valid");
    deskolemize(&ds, AUTHORITY).expect("a distinct live blank does not collide");
}
