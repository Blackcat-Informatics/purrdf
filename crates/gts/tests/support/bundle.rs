// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_gts::v2::{self as fixture_v2, Profile};

pub(super) fn source(member: Option<&[u8]>) -> Vec<u8> {
    source_with(|writer| member.map(|bytes| writer.add_blob(bytes, None).unwrap()))
}

pub(super) fn source_with(
    bind: impl FnOnce(&mut fixture_v2::SegmentWriter<Vec<u8>>) -> Option<[u8; 32]>,
) -> Vec<u8> {
    use fixture_v2::{
        Binding, Line, RdfFold, ReferenceFold, Referent, ResolvedLeaf, SegmentWriter, Term,
    };
    use std::borrow::Cow;

    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    let mut fold = RdfFold::default();
    let terms = [
        "urn:m",
        purrdf_iri::vocab::rdf::TYPE,
        "https://w3id.org/gts/pf/bundle#NestedFile",
    ]
    .map(|iri| fold.intern_term(Term::Iri(Cow::Borrowed(iri))).unwrap());
    fold.add_line(Line::Quad(terms, None)).unwrap();
    let mut references = ReferenceFold::default();
    if let Some(digest) = bind(&mut writer) {
        references.bindings.push(Binding {
            term: ResolvedLeaf::Named(terms[0]),
            referent: Referent::Blob(digest),
        });
    }
    writer.add_rdf_with_references(&fold, &references).unwrap();
    writer.add_commit().unwrap();
    writer.into_inner()
}

// Declare the Bundle on the wire so a foreign descendant can exercise
// the reader without passing through the checked authoring path.
pub(super) fn declared(member: &[u8]) -> Vec<u8> {
    let mut bytes = source(Some(member));
    fixture_v2::write_header(&mut bytes, Some(Profile::Bundle), None, None).unwrap();
    bytes
}
